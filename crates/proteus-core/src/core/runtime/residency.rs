//! Persisted sessions retain their identity/lease while idle, not decoded history.
use std::sync::atomic::Ordering;

// Rotation releases all unreferenced file space at unload or replacement.
// Outstanding immutable display and checkpoint snapshots retain their own
// descriptors until the last reader drops them.
#[derive(Clone, Default)]
pub(super) struct SessionPages(
    std::sync::Arc<std::sync::Mutex<crate::model_standard::HistoryPages>>,
);

impl SessionPages {
    pub(super) fn rotate(&self) {
        drop(self.take_generation());
    }

    pub(super) fn take_generation(&self) -> crate::model_standard::HistoryPages {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub(super) fn replace_generation(
        &self,
        pages: crate::model_standard::HistoryPages,
    ) -> crate::model_standard::HistoryPages {
        std::mem::replace(
            &mut *self.0.lock().unwrap_or_else(|e| e.into_inner()),
            pages,
        )
    }

    pub(super) fn cool(&self, rows: &mut [crate::model_standard::CanonicalMessage]) {
        let pages = self.0.lock().unwrap_or_else(|e| e.into_inner()).clone();
        // A full scratch volume cannot invalidate an acknowledged checkpoint:
        // evict only swaps out a body after its backing record is complete.
        if pages
            .evict(rows)
            .is_ok_and(|bytes| bytes >= 4 * 1024 * 1024)
        {
            crate::release_unused_allocator_pages();
        }
    }
}

impl super::SessionState {
    pub(super) async fn release_history(&self) {
        self.unload_history(false).await;
    }

    /// A failed run must revalidate before continuing. Its last display can
    /// still use the verified storage fold until HTTP idle retirement.
    pub(super) async fn unload_history(&self, defer_writer: bool) {
        let Some(store) = &self.session_store else {
            return;
        };
        // Serialize with admission and display hint updates. A newly reserved run
        // rechecks residency after acquiring the run lock.
        let _gate = self.deferred_resume_validation.lock().await;
        let mut history = self.history.lock().await;
        // Cancellation while waiting for context must leave the still-resident
        // conversation intact. Acquire both locks before evicting either.
        let mut context = self.model_context.lock().await;
        if self.history_resident.load(Ordering::SeqCst) {
            self.history_count.store(history.len(), Ordering::SeqCst);
        }
        #[cfg(feature = "memory-diagnostics")]
        crate::memory_diagnostics::point(
            "release.before_history_drop",
            &[("history", history.len())],
        );
        let retired_history = std::mem::take(&mut *history);
        let retired_pages = self.pages.take_generation();
        let retired_context = std::mem::take(&mut *context);
        self.history_resident.store(false, Ordering::SeqCst);
        // Core's decoded history and the storage writer's cached state are
        // released independently. If the storage request fails or this
        // waiter is canceled, another admitted idle pass may finish it.
        self.writer_retirement_pending.store(true, Ordering::SeqCst);
        drop(context);
        drop(history);
        // Cold readers already see a coherent empty resident slot. Free the
        // old generation without holding either reader lock; the admission
        // gate still orders writer hibernation against resume.
        drop(retired_history);
        drop(retired_pages);
        #[cfg(feature = "memory-diagnostics")]
        crate::memory_diagnostics::point("release.after_history_drop", &[]);
        drop(retired_context);
        #[cfg(feature = "memory-diagnostics")]
        crate::memory_diagnostics::point("release.after_model_context_drop", &[]);
        if !defer_writer {
            if store.hibernate_writer().await.is_ok() {
                self.writer_retirement_pending
                    .store(false, Ordering::SeqCst);
            } else {
                eprintln!(
                    "warning: storage writer hibernation remains pending for the next idle cleanup"
                );
            }
        }
        #[cfg(feature = "memory-diagnostics")]
        crate::memory_diagnostics::point("release.after_writer_hibernate", &[]);
        #[cfg(feature = "memory-diagnostics")]
        crate::memory_diagnostics::point("release.before_trim", &[]);
        crate::release_unused_allocator_pages();
        #[cfg(feature = "memory-diagnostics")]
        crate::memory_diagnostics::point("release.after_trim", &[]);
    }
}

impl super::AgentRuntime {
    pub(super) async fn release_history_if_idle(&self) {
        if let Ok(_run) = self.session.run_lock.try_lock() {
            self.session.release_history().await;
        }
    }

    #[cfg(test)]
    pub(crate) async fn release_idle_component_workers(&self) -> anyhow::Result<usize> {
        Ok(self.release_idle_workers_after(None).await?.0)
    }

    pub(crate) async fn release_idle_workers_after(
        &self,
        http_idle: Option<crate::core::model_residency::HttpIdle<'_>>,
    ) -> anyhow::Result<(usize, Option<std::time::Duration>)> {
        let Ok(_run) = self.session.run_lock.try_lock() else {
            return Ok((0, None));
        };
        // Retain one generation without holding the settings lock across
        // storage or broker I/O. History reclamation already trims the heap.
        let runtime = self.snapshot().await;
        let released = runtime.registry.tools.release_idle_validators();
        if self.session.session_store.is_some()
            && (self.session.history_resident.load(Ordering::SeqCst)
                || self
                    .session
                    .writer_retirement_pending
                    .load(Ordering::SeqCst))
        {
            self.session.release_history().await;
        } else if released != 0 {
            crate::release_unused_allocator_pages();
        }
        runtime.registry.release_idle_workers_after(http_idle).await
    }
}
