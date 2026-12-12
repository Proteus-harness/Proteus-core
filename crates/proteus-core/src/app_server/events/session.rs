//! The view is updated inline with event delivery, before a producer can move
//! on. A subscription snapshot and its sequence are sampled under that same lock.
use super::{AppEventPublisher, AppServerEvent};
use crate::app_server::read_model::CompletedTranscript;
use crate::app_server::transcript::preview_rows;
use crate::app_server::{AppTranscriptMessage, TurnProgress};
use crate::{
    contracts::EventSink,
    core::AgentRuntime,
    domain::{EventEnvelope, SessionId},
};
use anyhow::{Result, anyhow};
use proteus_contracts::app_protocol::{AppExecutionState, AppSessionSnapshot};
use proteus_session_semantics::session_preview::TextPreview;
use std::sync::{Arc, MutexGuard, OnceLock, Weak};

#[derive(Clone)]
pub(in crate::app_server) struct SequencedEvent {
    pub seq: u64,
    pub event: Arc<AppServerEvent>,
}

pub(super) struct SessionView {
    session_id: SessionId,
    stream_id: String,
    pub seq: u64,
    runtime: Weak<AgentRuntime>,
    progress: TurnProgress,
    execution: AppExecutionState,
    // Completed turns are projected from the validated journal at attachment
    // and each turn boundary. Reconnect snapshots must not reread it under this lock.
    pub(super) history: Result<Arc<CompletedTranscript>, Arc<String>>,
}

struct SnapshotParts {
    session_id: SessionId,
    stream_id: String,
    seq: u64,
    root_thread_id: Option<crate::domain::ThreadId>,
    transcript: TranscriptParts,
    execution: AppExecutionState,
}

pub(in crate::app_server) struct TranscriptParts {
    pub history: Arc<CompletedTranscript>,
    progress: Vec<AppTranscriptMessage>,
}

impl TranscriptParts {
    pub(in crate::app_server) fn into_rows(self) -> Vec<AppTranscriptMessage> {
        self.into_rows_after(0)
    }

    pub(in crate::app_server) fn rows(&self) -> impl Iterator<Item = &AppTranscriptMessage> {
        self.history.messages.iter().chain(&self.progress)
    }

    pub(in crate::app_server) fn into_rows_after(self, skip: usize) -> Vec<AppTranscriptMessage> {
        let completed = &self.history.messages;
        if skip == completed.len() && self.progress.len() == self.progress.capacity() {
            return self.progress;
        }
        let archived_tail = &completed[skip.min(completed.len())..];
        let live_tail = self
            .progress
            .into_iter()
            .skip(skip.saturating_sub(completed.len()));
        let mut rows = Vec::with_capacity(archived_tail.len() + live_tail.len());
        rows.extend_from_slice(archived_tail);
        rows.extend(live_tail);
        rows
    }
}

pub(in crate::app_server) struct TranscriptSummaryParts {
    pub history: Arc<CompletedTranscript>,
    skip: usize,
    progress_count: usize,
    progress_preview: TextPreview,
}

impl TranscriptSummaryParts {
    fn overlap_skip(history: &CompletedTranscript) -> usize {
        if cfg!(unix) && history.archived_revision().is_some() {
            super::super::ARCHIVED_TRANSCRIPT_TAIL
        } else {
            0
        }
    }

    fn has_resident_rows(history: &CompletedTranscript, progress: &TurnProgress) -> bool {
        let skip = Self::overlap_skip(history);
        let completed = history.messages.len();
        completed > skip || progress.snapshot_len() > skip.saturating_sub(completed)
    }

    fn capture(history: Arc<CompletedTranscript>, progress: &TurnProgress) -> Self {
        let skip = Self::overlap_skip(&history);
        let (progress_count, progress_preview) =
            progress.summary_after(skip.saturating_sub(history.messages.len()));
        Self {
            history,
            skip,
            progress_count,
            progress_preview,
        }
    }

    pub(in crate::app_server) fn finish(
        self,
        (archive_count, mut preview): (usize, TextPreview),
    ) -> (usize, Option<String>) {
        let completed = &self.history.messages[self.skip.min(self.history.messages.len())..];
        preview.observe_rows(preview_rows(completed));
        preview.append(self.progress_preview);
        (
            archive_count + completed.len() + self.progress_count,
            preview.finish(),
        )
    }
}

impl SnapshotParts {
    fn into_snapshot(self) -> AppSessionSnapshot {
        let history = self.transcript.history.cursor.clone();
        AppSessionSnapshot {
            session_id: self.session_id,
            stream_id: self.stream_id,
            seq: self.seq,
            root_thread_id: self.root_thread_id,
            transcript: self.transcript.into_rows(),
            history,
            execution: self.execution,
        }
    }
}

impl SessionView {
    pub(super) fn history_identity(&self) -> Option<Weak<CompletedTranscript>> {
        self.history.as_ref().ok().map(Arc::downgrade)
    }

    pub(super) fn session_store(&self) -> Option<crate::core::SessionStore> {
        self.runtime
            .upgrade()
            .and_then(|runtime| runtime.session_store().cloned())
    }

    pub(super) fn run_is_active(&self) -> bool {
        // A durably canceled run has already sent its terminal status. The
        // owner must still replace its live rows together with the prefix.
        self.execution.active.is_some() || self.progress.turn_identity().is_some()
    }

    pub(super) fn session_dir(&self) -> Option<std::path::PathBuf> {
        self.runtime
            .upgrade()
            .and_then(|runtime| runtime.session_dir().map(std::path::Path::to_owned))
    }

    pub fn new(session_id: SessionId, stream_id: String) -> Self {
        Self {
            session_id,
            stream_id,
            seq: 0,
            runtime: Weak::new(),
            progress: TurnProgress::default(),
            execution: AppExecutionState::default(),
            history: Ok(Arc::new(CompletedTranscript::default())),
        }
    }

    pub fn apply(&mut self, event: &AppServerEvent) {
        self.seq = self.seq.checked_add(1).expect("session sequence");
        match event {
            AppServerEvent::Runtime { envelope } => self.progress.apply(envelope),
            AppServerEvent::UserMessageSubmitted { text, images } => {
                self.progress.submit_input(text.clone(), images.clone())
            }
            AppServerEvent::ExecutionUpdated { execution } => self.execution = execution.clone(),
            _ => {}
        }
    }

    fn transcript_history(&self) -> Result<Arc<CompletedTranscript>> {
        self.history
            .as_ref()
            .map(Arc::clone)
            .map_err(|error| anyhow!("{error}"))
    }

    fn transcript_parts(&self) -> Result<TranscriptParts> {
        Ok(TranscriptParts {
            history: self.transcript_history()?,
            progress: self.progress.snapshot(),
        })
    }

    fn snapshot_parts(&self) -> Result<SnapshotParts> {
        Ok(SnapshotParts {
            session_id: self.session_id,
            stream_id: self.stream_id.clone(),
            seq: self.seq,
            root_thread_id: self.progress.thread_id(),
            transcript: self.transcript_parts()?,
            execution: self.execution.clone(),
        })
    }
}

impl AppEventPublisher {
    pub(in crate::app_server) fn history_is_provisional(&self) -> bool {
        self.0
            .view
            .lock()
            .expect("session view lock")
            .history
            .as_ref()
            .is_ok_and(|history| history.provisional)
    }

    pub(in crate::app_server) fn completed_history_identity(
        &self,
    ) -> Option<Weak<CompletedTranscript>> {
        self.0
            .view
            .lock()
            .expect("session view lock")
            .history_identity()
    }

    #[cfg(test)]
    pub(in crate::app_server) fn completed_history(&self) -> Option<Arc<CompletedTranscript>> {
        self.0
            .view
            .lock()
            .expect("session view lock")
            .history
            .as_ref()
            .ok()
            .cloned()
    }

    pub(in crate::app_server) fn refresh_history(
        &self,
        expected: &Weak<CompletedTranscript>,
        history: CompletedTranscript,
    ) -> Result<()> {
        self.publish_refreshed_history(expected, history, false)
            .map(|_| ())
    }

    pub(super) fn refresh_idle_history(
        &self,
        expected: &Weak<CompletedTranscript>,
        history: CompletedTranscript,
    ) -> Result<bool> {
        self.publish_refreshed_history(expected, history, true)
    }

    fn publish_refreshed_history(
        &self,
        expected: &Weak<CompletedTranscript>,
        history: CompletedTranscript,
        idle_only: bool,
    ) -> Result<bool> {
        // A dead ticket cannot win. While we hold the lock the current rows
        // are owned by the view, and the weak ticket prevents address reuse.
        if expected.strong_count() == 0 {
            return Ok(false);
        }
        let view = self.0.view.lock().expect("session view lock");
        if (idle_only && view.run_is_active())
            || !view
                .history
                .as_ref()
                .is_ok_and(|current| std::ptr::eq(Arc::as_ptr(current), expected.as_ptr()))
        {
            return Ok(false);
        }
        replace_history_and_unlock(view, Ok(history));
        self.publish_snapshot()?;
        Ok(true)
    }

    pub(in crate::app_server) fn attach_runtime(
        &self,
        runtime: &Arc<AgentRuntime>,
        history: CompletedTranscript,
    ) {
        let mut view = self.0.view.lock().expect("session view lock");
        view.runtime = Arc::downgrade(runtime);
        replace_history_and_unlock(view, Ok(history));
    }

    pub(in crate::app_server) fn confirmed_transcript_parts(
        &self,
    ) -> Result<Option<TranscriptParts>> {
        let view = self.0.view.lock().expect("session view lock");
        // A provisional full-history request reads storage instead. Don't copy
        // the live progress rows that would be discarded on that branch.
        if view
            .history
            .as_ref()
            .is_ok_and(|history| history.provisional)
        {
            return Ok(None);
        }
        view.transcript_parts().map(Some)
    }

    pub(in crate::app_server) fn has_resident_transcript_rows(&self) -> bool {
        let view = self.0.view.lock().expect("session view lock");
        view.history
            .as_ref()
            .is_ok_and(|history| TranscriptSummaryParts::has_resident_rows(history, &view.progress))
    }

    pub(in crate::app_server) fn transcript_summary_parts(&self) -> Result<TranscriptSummaryParts> {
        let view = self.0.view.lock().expect("session view lock");
        Ok(TranscriptSummaryParts::capture(
            view.transcript_history()?,
            &view.progress,
        ))
    }

    pub(in crate::app_server) fn resident_catalog_summary(
        &self,
    ) -> Result<(usize, Option<String>)> {
        let view = self.0.view.lock().expect("session view lock");
        let history = view.transcript_history()?;
        // A provisional catalogue row hides its excerpt. A validated paged
        // view already has one from the same source; its tail cannot replace it.
        if history.provisional || history.paged_catalog_preview.is_some() {
            let count = (history.messages.len() + view.progress.snapshot_len())
                .saturating_sub(TranscriptSummaryParts::overlap_skip(&history));
            drop(view);
            let preview = if history.provisional {
                None
            } else {
                history.paged_catalog_preview.as_deref().map(str::to_owned)
            };
            return Ok((count, preview));
        }
        let parts = TranscriptSummaryParts::capture(history, &view.progress);
        drop(view);
        Ok(parts.finish(Default::default()))
    }

    pub(in crate::app_server) fn session_snapshot(&self) -> Result<AppSessionSnapshot> {
        let parts = self
            .0
            .view
            .lock()
            .expect("session view lock")
            .snapshot_parts()?;
        Ok(parts.into_snapshot())
    }

    pub(in crate::app_server) fn publish_snapshot(&self) -> Result<()> {
        if !self.projects_transcript() {
            return Ok(());
        }
        loop {
            let parts = self
                .0
                .view
                .lock()
                .expect("session view lock")
                .snapshot_parts()?;
            let previous_seq = parts.seq;
            let rendered_history = Arc::downgrade(&parts.transcript.history);
            let mut snapshot = parts.into_snapshot();
            snapshot.seq = previous_seq.checked_add(1).expect("session sequence");
            // Render the snapshot before taking the event lock, then validate
            // the sampled revision.
            let event = AppServerEvent::SessionSnapshot {
                snapshot: Box::new(snapshot),
            };
            let mut view = self.0.view.lock().expect("session view lock");
            // Refresh can install a different history before its notification advances seq.
            // A weak ticket identifies this allocation without keeping obsolete rows alive.
            if view.seq != previous_seq
                || !view.history.as_ref().is_ok_and(|current| {
                    std::ptr::eq(Arc::as_ptr(current), rendered_history.as_ptr())
                })
            {
                continue;
            }
            view.seq = previous_seq + 1;
            let _ = self.publish_event(view.seq, event);
            return Ok(());
        }
    }

    pub(in crate::app_server) fn finish_progress(&self, history: Result<CompletedTranscript>) {
        let mut view = self.0.view.lock().expect("session view lock");
        view.seq = view.seq.checked_add(1).expect("session sequence");
        view.progress.finish_parent_turn();
        replace_history_and_unlock(view, history);
    }

    #[cfg(test)]
    pub(in crate::app_server) fn has_unstarted_input(&self) -> bool {
        self.0
            .view
            .lock()
            .expect("session view lock")
            .progress
            .has_unstarted_input()
    }

    pub(in crate::app_server) fn finish_run_progress(&self, history: Result<CompletedTranscript>) {
        let mut view = self.0.view.lock().expect("session view lock");
        view.seq = view.seq.checked_add(1).expect("session sequence");
        if view.progress.turn_identity().is_none() && view.progress.has_unstarted_input() {
            // Admission echoed the input, but execution failed before TurnStarted
            // could consume it. Keep that non-durable row and the last validated
            // prefix; a corrupt/locked resume must still publish its terminal
            // execution error and a usable snapshot. The next submission replaces
            // this input, while explicit clear_history uses finish_progress.
            return;
        }
        view.progress.finish_started_turn();
        replace_history_and_unlock(view, history);
    }
}

// Replacing the last owner can free every row of the previous transcript.
// Publish the new state atomically, but let readers proceed during that release.
fn replace_history_and_unlock(
    mut view: MutexGuard<'_, SessionView>,
    history: Result<CompletedTranscript>,
) {
    let history = history
        .map(Arc::new)
        .map_err(|error| Arc::new(format!("{error:#}")));
    let previous = std::mem::replace(&mut view.history, history);
    drop(view);
    drop(previous);
}

/// Bound after runtime assembly, before start_session/admission. No intermediate
/// broadcast queue can lose deltas from the authoritative in-memory view.
#[derive(Default)]
pub(in crate::app_server) struct RuntimeEventSink(pub OnceLock<AppEventPublisher>);

#[async_trait::async_trait]
impl EventSink for RuntimeEventSink {
    async fn append(&self, envelope: EventEnvelope) -> Result<()> {
        if let Some(events) = self.0.get() {
            if !events.projects_transcript() {
                if crate::core::process_peer_observes(&envelope.event) {
                    events
                        .send_required(AppServerEvent::Runtime {
                            envelope: Box::new(envelope),
                        })
                        .await?;
                }
                return Ok(());
            }
            let child_bound = matches!(
                envelope.event,
                crate::domain::Event::SubagentSessionBound { .. }
            );
            // Queued follow-ups share one app-server run, but commit separate
            // root turns. Preserve the completed prefix before TurnStarted
            // replaces live progress. The first turn already has its attached
            // prefix and must not trigger another journal projection.
            let runtime = if matches!(envelope.event, crate::domain::Event::TurnStarted { .. }) {
                let view = events.0.view.lock().expect("session view lock");
                match (&envelope.event, view.progress.turn_identity()) {
                    (
                        crate::domain::Event::TurnStarted { turn_id, .. },
                        Some((thread, previous)),
                    ) if thread == envelope.thread_id && previous != *turn_id => {
                        view.runtime.upgrade()
                    }
                    _ => None,
                }
            } else {
                None
            };
            // Root turns are serialized by the runtime reservation: the next
            // turn cannot advance while this sink awaits its prefix. Projection
            // runs outside the view lock; installation, reset and delivery below
            // share that lock so subscribers never sample an incomplete boundary.
            let history = match runtime {
                Some(runtime) => Some(crate::app_server::completed_transcript(runtime).await?),
                None => None,
            };
            let followup = history.is_some();
            let delivered = events.send_with_history(
                AppServerEvent::Runtime {
                    envelope: Box::new(envelope),
                },
                history,
            );
            // TurnStarted replaces progress, but it carries no committed
            // rows. Give already connected readers the same timestamps and
            // model totals as a fresh subscriber before the next delta.
            if followup && delivered.is_ok() {
                events.publish_snapshot()?;
            }
            if child_bound {
                events.refresh_idle_child_binding();
            }
        }
        Ok(())
    }
}
