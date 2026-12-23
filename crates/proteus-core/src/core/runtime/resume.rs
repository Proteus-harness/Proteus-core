//! Cached display state is reconciled before its first execution, under the
//! existing OS writer lease. A read-only background refresh never takes it.
use std::sync::atomic::Ordering::SeqCst;

use crate::{
    contracts::StorageResumeState,
    core::{
        DisplayRestore, RefreshedDisplay, SessionReadView, SessionStore,
        model_context::ModelContextState, session_read_cache::SourceFingerprint,
    },
};

use super::{AgentRuntime, residency::SessionPages};

impl AgentRuntime {
    #[cfg(test)]
    pub(crate) async fn lock_resume_validation_for_test(
        &self,
    ) -> tokio::sync::MutexGuard<'_, bool> {
        self.session.deferred_resume_validation.lock().await
    }

    pub(super) async fn validate_cached_resume(&self) -> anyhow::Result<()> {
        let mut deferred = self
            .session
            .deferred_resume_validation
            .clone()
            .lock_owned()
            .await;
        if !*deferred && self.session.history_resident.load(SeqCst) {
            return Ok(());
        }
        if let Some(store) = &self.session.session_store {
            let mut state = store.prepare_resume_state().await?;
            if state.conversation.messages.is_empty() {
                self.apply_resumed_state(state, None).await;
            } else {
                // The scratch spill may write large bodies. Keep its admission
                // owned until it finishes even if the current turn stops, and
                // don't retain the unpublished file in the active generation.
                let (prepared, pages, admission) = tokio::task::spawn_blocking(move || {
                    let pages = SessionPages::default();
                    pages.cool(&mut state.conversation.messages);
                    (state, pages.take_generation(), deferred)
                })
                .await?;
                deferred = admission;
                self.apply_resumed_state(prepared, Some(pages)).await;
            }
        }
        *deferred = false;
        Ok(())
    }

    pub(crate) fn matches_initial_display(&self, revision: &str) -> bool {
        // Until capture begins the admitted send cannot have written anything.
        // A failed capture (Some(None)) is not evidence of a matching source.
        self.session
            .initial_display
            .get()
            .is_none_or(|source| source.as_deref() == Some(revision))
    }

    pub(crate) async fn refresh_cached_resume(
        &self,
        restore: DisplayRestore,
        extend: impl FnOnce(
            &SessionStore,
            SourceFingerprint,
            SessionReadView,
        ) -> Option<(SourceFingerprint, SessionReadView)>
        + Send
        + 'static,
    ) -> anyhow::Result<Option<RefreshedDisplay>> {
        let preview = restore.is_preview();
        if !preview
            && self
                .session
                .deferred_resume_validation
                .try_lock()
                .is_ok_and(|deferred| !*deferred)
        {
            return Ok(None);
        }
        let Some(store) = self.session.session_store.clone() else {
            return Ok(None);
        };
        let display =
            tokio::task::spawn_blocking(move || restore.reconcile(store, extend)).await??;
        // Refresh only the display hints while the writer has yet to validate.
        // All journal I/O is outside this gate, and only the writer can install
        // the conversation and context used by execution.
        let deferred = self.session.deferred_resume_validation.try_lock();
        if deferred.as_ref().is_ok_and(|deferred| !**deferred) {
            // Execution owns its state now. A preview still needs its archive;
            // the event publisher checks its source against the writer boundary.
            return Ok(if preview { display } else { None });
        }
        if deferred.is_ok()
            && let Some(display) = &display
        {
            let (count, revision) = match display {
                RefreshedDisplay::ConfirmedPreview(_, view) => {
                    (view.summary.message_count, view.revision)
                }
                RefreshedDisplay::Project(read) => (read.history().len(), read.history_revision()),
            };
            self.session.history_count.store(count, SeqCst);
            self.session.history_revision.store(revision, SeqCst);
        }
        Ok(display)
    }

    async fn apply_resumed_state(
        &self,
        state: StorageResumeState,
        pages: Option<crate::model_standard::HistoryPages>,
    ) {
        let context = ModelContextState::from_snapshot(state.conversation.model_context);
        let mut history = self.session.history.lock().await;
        let mut model_context = self.session.model_context.lock().await;
        // Acquire every guard before installing state. A canceled resume must
        // never leave history and its turn identity at different revisions.
        let mut history_turn = self.session.history_turn.lock().await;
        self.session
            .history_count
            .store(state.conversation.messages.len(), SeqCst);
        // The writer owns validation history; this is the sole additional owned
        // history for execution. No raw projection or third copy is created.
        let retired_history = std::mem::replace(&mut *history, state.conversation.messages.into());
        let retired_context = std::mem::replace(&mut *model_context, context);
        let retired_pages = pages.map(|pages| self.session.pages.replace_generation(pages));
        self.session.history_resident.store(true, SeqCst);
        self.session
            .history_revision
            .store(state.conversation.revision.history_revision, SeqCst);
        *history_turn = state.last_history_turn;
        #[cfg(feature = "memory-diagnostics")]
        let history_rows = history.len();
        drop(history_turn);
        drop(model_context);
        drop(history);
        drop(retired_history);
        drop(retired_context);
        drop(retired_pages);
        #[cfg(feature = "memory-diagnostics")]
        crate::memory_diagnostics::point(
            "resume.compact_state_moved",
            &[("history", history_rows)],
        );
    }
}
