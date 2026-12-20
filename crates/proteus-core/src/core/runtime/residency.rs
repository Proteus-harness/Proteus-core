//! Persisted sessions retain their identity/lease while idle, not decoded history.
use std::sync::atomic::Ordering;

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
        if self.history_resident.load(Ordering::SeqCst) {
            self.history_count.store(history.len(), Ordering::SeqCst);
        }
        #[cfg(feature = "memory-diagnostics")]
        crate::memory_diagnostics::point(
            "release.before_history_drop",
            &[("history", history.len())],
        );
        *history = Default::default();
        #[cfg(feature = "memory-diagnostics")]
        crate::memory_diagnostics::point("release.after_history_drop", &[]);
        *self.model_context.lock().await = Default::default();
        #[cfg(feature = "memory-diagnostics")]
        crate::memory_diagnostics::point("release.after_model_context_drop", &[]);
        self.history_resident.store(false, Ordering::SeqCst);
        if defer_writer {
            self.writer_retirement_pending.store(true, Ordering::SeqCst);
        } else {
            store.hibernate_writer().await;
            self.writer_retirement_pending.store(false, Ordering::SeqCst);
        }
        #[cfg(feature = "memory-diagnostics")]
        crate::memory_diagnostics::point("release.after_writer_hibernate", &[]);
        drop(history);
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

    pub(crate) async fn release_idle_component_workers(&self) -> anyhow::Result<usize> {
        let Ok(_run) = self.session.run_lock.try_lock() else {
            return Ok(0);
        };
        // Retain one generation without holding the settings lock across
        // storage or broker I/O. History reclamation already trims the heap.
        let runtime = self.snapshot().await;
        let released = runtime.registry.tools.release_idle_validators();
        if self.session.session_store.is_some()
            && (self.session.history_resident.load(Ordering::SeqCst)
                || self.session.writer_retirement_pending.load(Ordering::SeqCst))
        {
            self.session.release_history().await;
        } else if released != 0 {
            crate::release_unused_allocator_pages();
        }
        runtime.registry.release_idle_component_workers().await
    }
}
