//! Cached display state is reconciled before its first execution, under the
//! existing OS writer lease. A read-only background refresh never takes it.
use std::sync::atomic::Ordering::SeqCst;

use crate::{
    contracts::StorageResumeState,
    core::{
        DisplayRestore, SessionReadView, model_context::ModelContextState,
        session_journal::ValidatedJournalRead,
    },
};

use super::AgentRuntime;

pub(crate) enum RefreshedDisplay {
    Cached(SessionReadView),
    Project(ValidatedJournalRead),
}

impl AgentRuntime {
    #[cfg(test)]
    pub(crate) async fn lock_resume_validation_for_test(
        &self,
    ) -> tokio::sync::MutexGuard<'_, bool> {
        self.session.deferred_resume_validation.lock().await
    }

    pub(super) async fn validate_cached_resume(&self) -> anyhow::Result<()> {
        let mut deferred = self.session.deferred_resume_validation.lock().await;
        if !*deferred && self.session.history_resident.load(SeqCst) {
            return Ok(());
        }
        if let Some(store) = &self.session.session_store {
            let state = store.prepare_resume_state().await?;
            self.apply_resumed_state(state).await;
        }
        *deferred = false;
        Ok(())
    }

    pub(crate) async fn refresh_cached_resume(
        &self,
        restore: DisplayRestore,
    ) -> anyhow::Result<Option<RefreshedDisplay>> {
        if self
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
        let (source, candidate, prefer_records) = match restore {
            DisplayRestore::Cached(source) => (Some(source), None, false),
            DisplayRestore::Preview {
                candidate: Some(candidate),
                ..
            } => {
                let (source, view) = *candidate;
                (Some(source), Some(view), false)
            }
            DisplayRestore::Preview {
                candidate: None,
                prefer_records,
            } => (None, None, prefer_records),
        };
        let read = tokio::task::spawn_blocking(move || match source {
            Some(source) => ValidatedJournalRead::open_for_display_if_changed(store, &source),
            None if prefer_records => ValidatedJournalRead::open_display_records(store).map(Some),
            None => ValidatedJournalRead::open_for_display(store).map(Some),
        })
        .await?;
        // Refresh only the display hints while the writer has yet to validate.
        // All journal I/O is outside this gate, and only the writer can install
        // the conversation and context used by execution.
        let deferred = self.session.deferred_resume_validation.try_lock();
        if deferred.as_ref().is_ok_and(|deferred| !**deferred) {
            return Ok(None);
        }
        let display = match read? {
            Some(read) => Some(RefreshedDisplay::Project(read)),
            None => candidate.map(RefreshedDisplay::Cached),
        };
        if deferred.is_ok()
            && let Some(display) = &display
        {
            let (count, revision) = match display {
                RefreshedDisplay::Cached(view) => (view.summary.message_count, view.revision),
                RefreshedDisplay::Project(read) => (read.history().len(), read.history_revision()),
            };
            self.session.history_count.store(count, SeqCst);
            self.session.history_revision.store(revision, SeqCst);
        }
        Ok(display)
    }

    async fn apply_resumed_state(&self, state: StorageResumeState) {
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
        *history = state.conversation.messages;
        *model_context = ModelContextState::from_snapshot(state.conversation.model_context);
        self.session.history_resident.store(true, SeqCst);
        self.session
            .history_revision
            .store(state.conversation.revision.history_revision, SeqCst);
        *history_turn = state.last_history_turn;
        #[cfg(feature = "memory-diagnostics")]
        crate::memory_diagnostics::point(
            "resume.compact_state_moved",
            &[("history", history.len())],
        );
    }
}
