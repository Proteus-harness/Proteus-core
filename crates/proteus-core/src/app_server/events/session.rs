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
use std::ops::Range;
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
    // While storage is still projecting, short turns can settle into the preview.
    // Count only these local rows, never the unverified storage tail.
    settled_preview_rows: usize,
    preview_archive: Option<Arc<CompletedTranscript>>,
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
    resident: Range<usize>,
    progress_preview: TextPreview,
}

// Apply the archive overlap once to the combined completed + live rows
// for presence, catalogue and full-summary reads.
fn resident_rows(history: &CompletedTranscript, progress: &TurnProgress) -> Range<usize> {
    let end = history.messages.len() + progress.snapshot_len();
    let skip = if cfg!(unix) && history.archived_revision().is_some() {
        super::super::ARCHIVED_TRANSCRIPT_TAIL
    } else {
        0
    };
    skip.min(end)..end
}

impl TranscriptSummaryParts {
    fn capture(history: Arc<CompletedTranscript>, progress: &TurnProgress) -> Self {
        let resident = resident_rows(&history, progress);
        let progress_preview =
            progress.preview_after(resident.start.saturating_sub(history.messages.len()));
        Self {
            history,
            resident,
            progress_preview,
        }
    }

    pub(in crate::app_server) fn finish(
        self,
        (archive_count, mut preview): (usize, TextPreview),
    ) -> (usize, Option<String>) {
        preview.observe_rows(preview_rows(&self.history.messages).skip(self.resident.start));
        preview.append(self.progress_preview);
        (archive_count + self.resident.len(), preview.finish())
    }
}

impl SessionView {
    pub(super) fn install_followup_prefix(&mut self, history: CompletedTranscript) {
        self.history = Ok(Arc::new(history));
        self.preview_archive = None;
        self.settled_preview_rows = 0;
    }

    fn is_idle_window(&self, expected: &Weak<CompletedTranscript>) -> bool {
        !self.run_is_active()
            && self
                .history
                .as_ref()
                .is_ok_and(|current| std::ptr::eq(Arc::as_ptr(current), expected.as_ptr()))
    }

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
            settled_preview_rows: 0,
            preview_archive: None,
        }
    }

    pub fn apply(&mut self, event: &AppServerEvent) {
        self.seq = self.seq.checked_add(1).expect("session sequence");
        match event {
            AppServerEvent::Runtime { envelope } => self.progress.apply(envelope),
            AppServerEvent::UserMessageSubmitted { text, images } => {
                self.progress.submit_input(text.clone(), images.clone())
            }
            AppServerEvent::TurnOutput { output } => {
                self.progress.complete_preview(&output.text);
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
}

impl AppEventPublisher {
    pub(in crate::app_server) fn history_is_provisional(&self) -> bool {
        self.lock_view()
            .history
            .as_ref()
            .is_ok_and(|history| history.provisional)
    }

    pub(in crate::app_server) fn completed_history_identity(
        &self,
    ) -> Option<Weak<CompletedTranscript>> {
        self.lock_view().history_identity()
    }

    #[cfg(test)]
    pub(in crate::app_server) fn completed_history(&self) -> Option<Arc<CompletedTranscript>> {
        self.lock_view().history.as_ref().ok().cloned()
    }

    pub(in crate::app_server) fn is_idle_window(
        &self,
        expected: &Weak<CompletedTranscript>,
    ) -> bool {
        self.lock_view().is_idle_window(expected)
    }

    pub(in crate::app_server) fn refresh_idle_history(
        &self,
        expected: &Weak<CompletedTranscript>,
        history: CompletedTranscript,
    ) -> Result<bool> {
        // A dead ticket cannot win. While we hold the lock the current rows
        // are owned by the view, and the weak ticket prevents address reuse.
        if expected.strong_count() == 0 {
            return Ok(false);
        }
        let view = self.lock_view();
        if !view.is_idle_window(expected) {
            return Ok(false);
        }
        replace_history_and_unlock(view, Ok(history));
        self.publish_snapshot()?;
        Ok(true)
    }

    pub(in crate::app_server) fn refresh_startup_history(
        &self,
        baseline: &Weak<CompletedTranscript>,
        history: CompletedTranscript,
        source: Option<&str>,
    ) -> Result<()> {
        let mut view = self.lock_view();
        let Ok(current) = &view.history else {
            return Ok(());
        };
        let original = std::ptr::eq(Arc::as_ptr(current), baseline.as_ptr());
        if !original || view.run_is_active() {
            // A snapshot opened after TurnStarted can include the live input.
            // Only join an archive that ends exactly where this writer started.
            if !current.provisional
                || !view.runtime.upgrade().is_some_and(|runtime| {
                    source.is_some_and(|key| runtime.matches_initial_display(key))
                })
            {
                return Ok(());
            }
        }
        if original {
            replace_history_and_unlock(view, Ok(history));
        } else {
            // Keep the post-turn repair ticket and its provisional status. A
            // clipped local suffix cannot be spliced without hiding a gap.
            if view.settled_preview_rows > current.messages.len() {
                return Ok(());
            }
            view.preview_archive = Some(Arc::new(history));
            view.seq = view.seq.checked_add(1).expect("session sequence");
            drop(view);
        }
        self.publish_snapshot()
    }

    pub(in crate::app_server) fn attach_runtime(
        &self,
        runtime: &Arc<AgentRuntime>,
        history: CompletedTranscript,
    ) {
        let mut view = self.lock_view();
        view.runtime = Arc::downgrade(runtime);
        replace_history_and_unlock(view, Ok(history));
    }

    pub(in crate::app_server) fn confirmed_transcript_parts(
        &self,
    ) -> Result<Option<TranscriptParts>> {
        let view = self.lock_view();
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
        let view = self.lock_view();
        view.history
            .as_ref()
            .is_ok_and(|history| !resident_rows(history, &view.progress).is_empty())
    }

    pub(in crate::app_server) fn transcript_summary_parts(&self) -> Result<TranscriptSummaryParts> {
        let view = self.lock_view();
        Ok(TranscriptSummaryParts::capture(
            view.transcript_history()?,
            &view.progress,
        ))
    }

    // The catalogue is advisory: a failed projection has no resident summary.
    pub(in crate::app_server) fn resident_catalog_summary(&self) -> (usize, Option<String>) {
        let view = self.lock_view();
        let Ok(history) = view.history.as_ref().map(Arc::clone) else {
            return (0, None);
        };
        // A provisional catalogue row hides its excerpt. A validated paged
        // view already has one from the same source; its tail cannot replace it.
        if history.provisional || history.paged_catalog_preview.is_some() {
            let count = resident_rows(&history, &view.progress).len();
            drop(view);
            let preview = if history.provisional {
                None
            } else {
                history.paged_catalog_preview.as_deref().map(str::to_owned)
            };
            return (count, preview);
        }
        let parts = TranscriptSummaryParts::capture(history, &view.progress);
        drop(view);
        parts.finish(Default::default())
    }

    // Sample once. Only publication needs a weak ticket; both paths clone
    // the cursor and render the captured rows after releasing the view lock.
    fn capture_snapshot<T>(
        &self,
        ticket: impl FnOnce(&Arc<CompletedTranscript>) -> T,
    ) -> Result<(AppSessionSnapshot, T)> {
        let view = self.lock_view();
        let session_id = view.session_id;
        let stream_id = view.stream_id.clone();
        let seq = view.seq;
        let root_thread_id = view.progress.thread_id();
        let transcript = view.transcript_parts()?;
        let archive = transcript
            .history
            .provisional
            .then(|| view.preview_archive.clone())
            .flatten();
        let settled = view.settled_preview_rows;
        let execution = view.execution.clone();
        drop(view);

        let ticket = ticket(&transcript.history);
        let (history, transcript) = if let Some(archive) = archive {
            let skip = transcript.history.messages.len() - settled;
            let mut rows = archive.messages.clone();
            rows.extend(transcript.into_rows_after(skip));
            (archive.cursor.clone(), rows)
        } else {
            (transcript.history.cursor.clone(), transcript.into_rows())
        };
        let snapshot = AppSessionSnapshot {
            session_id,
            stream_id,
            seq,
            root_thread_id,
            transcript,
            history,
            execution,
        };
        Ok((snapshot, ticket))
    }

    pub(in crate::app_server) fn session_snapshot(&self) -> Result<AppSessionSnapshot> {
        self.capture_snapshot(|_| ()).map(|(snapshot, ())| snapshot)
    }

    pub(in crate::app_server) fn publish_snapshot(&self) -> Result<()> {
        if !self.projects_transcript() {
            return Ok(());
        }
        loop {
            let (mut snapshot, rendered_history) = self.capture_snapshot(Arc::downgrade)?;
            let previous_seq = snapshot.seq;
            snapshot.seq = previous_seq.checked_add(1).expect("session sequence");
            // Render the snapshot before taking the event lock, then validate
            // the sampled revision.
            let event = AppServerEvent::SessionSnapshot {
                snapshot: Box::new(snapshot),
            };
            let mut view = self.lock_view();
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
        let mut view = self.lock_view();
        view.seq = view.seq.checked_add(1).expect("session sequence");
        view.progress.finish_parent_turn();
        replace_history_and_unlock(view, history);
    }

    #[cfg(test)]
    pub(in crate::app_server) fn has_unstarted_input(&self) -> bool {
        self.lock_view().progress.has_unstarted_input()
    }

    /// Keep the visible turn when the archive is still being reconstructed.
    /// This local window has no cursor and never authorizes a historical read.
    pub(in crate::app_server) fn settle_preview(&self) -> Option<Weak<CompletedTranscript>> {
        let mut guard = self.lock_view();
        let view = &mut *guard;
        view.progress.turn_identity()?;
        let previous = view.history.as_ref().ok()?;
        // A confirmed page can still serve scrollback while we display the
        // local suffix. Never attach its cursor to a clipped, gapped window.
        if !previous.provisional && previous.cursor.is_some() {
            view.preview_archive = Some(Arc::clone(previous));
        }
        let prior_rows = view.settled_preview_rows;
        let rows = view.progress.take_completed_rows();
        view.settled_preview_rows = view.settled_preview_rows.saturating_add(rows.len());
        const WINDOW: usize = super::super::ARCHIVED_TRANSCRIPT_TAIL;
        if view.settled_preview_rows > WINDOW {
            view.preview_archive = None;
        }
        // Take only rows that survive the same window trim. An evicted row
        // can contain a large response and never needs its text cloned.
        let live = rows.len().min(WINDOW);
        // A pinned archive already owns its page. Only the local suffix
        // needs to survive in the new preview allocation.
        let available = if view.preview_archive.is_some() {
            prior_rows
        } else {
            previous.messages.len()
        };
        let prior = available.min(WINDOW - live);
        let mut messages = Vec::with_capacity(prior + live);
        messages.extend_from_slice(&previous.messages[previous.messages.len() - prior..]);
        let skip = rows.len() - live;
        messages.extend(rows.into_iter().skip(skip));
        let history = Arc::new(CompletedTranscript {
            messages,
            provisional: true,
            ..Default::default()
        });
        let ticket = Arc::downgrade(&history);
        view.seq = view.seq.checked_add(1).expect("session sequence");
        let old = std::mem::replace(&mut view.history, Ok(history));
        drop(guard);
        drop(old);
        Some(ticket)
    }

    pub(in crate::app_server) fn finish_run_progress(&self, history: Result<CompletedTranscript>) {
        let mut view = self.lock_view();
        view.seq = view.seq.checked_add(1).expect("session sequence");
        if view.progress.turn_identity().is_none() && view.progress.has_unstarted_input() {
            // Admission echoed the input, but execution failed before TurnStarted
            // could consume it. Keep that non-durable row. Install a verified
            // prefix over a provisional one if display recovery succeeded.
            if view
                .history
                .as_ref()
                .is_ok_and(|history| history.provisional)
                && history.is_ok()
            {
                replace_history_and_unlock(view, history);
            }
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
    let archive = view.preview_archive.take();
    view.settled_preview_rows = 0;
    drop(view);
    drop(archive);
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
                let view = events.lock_view();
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
