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
use proteus_contracts::app_protocol::{AppExecutionState, AppSessionSnapshot, AppTranscriptCursor};
use proteus_session_semantics::session_preview::TextPreview;
use std::ops::Range;
use std::sync::{Arc, MutexGuard, OnceLock, Weak};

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

pub(in crate::app_server) struct SettledPreview {
    ticket: Weak<CompletedTranscript>,
    _retired_history: Result<CompletedTranscript, Arc<CompletedTranscript>>,
    _retired_archive: Option<Arc<CompletedTranscript>>,
    _clipped_rows: Vec<AppTranscriptMessage>,
}

impl SettledPreview {
    pub(in crate::app_server) fn into_ticket(self) -> Weak<CompletedTranscript> {
        self.ticket
    }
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
        self.into_rows_with_prefix(&[], skip)
    }

    fn into_rows_with_prefix(
        self,
        prefix: &[AppTranscriptMessage],
        skip: usize,
    ) -> Vec<AppTranscriptMessage> {
        let completed = &self.history.messages;
        if prefix.is_empty()
            && skip == completed.len()
            && self.progress.len() == self.progress.capacity()
        {
            return self.progress;
        }
        let completed_tail = &completed[skip.min(completed.len())..];
        let live_skip = skip.saturating_sub(completed.len());
        let mut live_tail = self.progress.into_iter();
        if live_skip != 0 {
            drop(live_tail.nth(live_skip - 1));
        }
        // A just-attached archive owns its prefix. Copy that prefix and the
        // surviving completed rows into the final array, then move live rows
        // directly; don't build a temporary suffix before growing the prefix.
        let mut rows = Vec::with_capacity(prefix.len() + completed_tail.len() + live_tail.len());
        rows.extend_from_slice(prefix);
        rows.extend_from_slice(completed_tail);
        // Keep the Vec's IntoIter so extend can move the remaining
        // payload owners in bulk instead of stepping through a Skip adaptor.
        rows.extend(live_tail);
        rows
    }
}

// A captured snapshot owns the live suffix and borrows the immutable completed
// page through an Arc. The wire reader need not materialize that page again.
#[derive(serde::Serialize)]
pub(in crate::app_server) struct SnapshotCapture {
    session_id: SessionId,
    stream_id: String,
    pub(in crate::app_server) seq: u64,
    root_thread_id: Option<crate::domain::ThreadId>,
    transcript: SnapshotTranscript,
    history: Option<AppTranscriptCursor>,
    execution: AppExecutionState,
}

struct SnapshotTranscript {
    parts: TranscriptParts,
    archive: Option<Arc<CompletedTranscript>>,
    skip: usize,
}

impl serde::Serialize for SnapshotTranscript {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        let archived = self
            .archive
            .iter()
            .flat_map(|archive| archive.messages.iter());
        serializer.collect_seq(archived.chain(self.parts.rows().skip(self.skip)))
    }
}

impl SnapshotCapture {
    pub(super) fn into_snapshot(self) -> AppSessionSnapshot {
        let Self {
            session_id,
            stream_id,
            seq,
            root_thread_id,
            transcript,
            history,
            execution,
        } = self;
        let SnapshotTranscript {
            parts,
            archive,
            skip,
        } = transcript;
        let transcript = if let Some(archive) = archive {
            parts.into_rows_with_prefix(&archive.messages, skip)
        } else {
            parts.into_rows()
        };
        AppSessionSnapshot {
            session_id,
            stream_id,
            seq,
            root_thread_id,
            transcript,
            history,
            execution,
        }
    }
}

#[cfg(test)]
mod snapshot_splice_tests {
    use super::*;

    #[test]
    fn materialized_archive_splice_matches_the_borrowed_wire_and_keeps_order() {
        let make = |label: &str, count: usize| {
            (0..count)
                .map(|index| AppTranscriptMessage {
                    message_id: None,
                    timestamp_ms: Some(index as i64),
                    phase: None,
                    role: "assistant".into(),
                    text: format!("{label}-{index} 🦀"),
                    images: Vec::new(),
                    tool: None,
                    subagent: None,
                    streaming: label == "live",
                    turn_metrics: None,
                })
                .collect::<Vec<_>>()
        };
        for skip in [0usize, 2, 4, 6, 11, usize::MAX] {
            let capture = SnapshotCapture {
                session_id: SessionId::from_u128(42),
                stream_id: "fixture".into(),
                seq: 9,
                root_thread_id: None,
                transcript: SnapshotTranscript {
                    parts: TranscriptParts {
                        history: Arc::new(CompletedTranscript {
                            messages: make("known", 4),
                            ..Default::default()
                        }),
                        progress: make("live", 6),
                    },
                    archive: Some(Arc::new(CompletedTranscript {
                        messages: make("archive", 3),
                        ..Default::default()
                    })),
                    skip,
                },
                history: Some(AppTranscriptCursor {
                    revision: "archive-revision".into(),
                    before: 20,
                    base: None,
                }),
                execution: AppExecutionState::default(),
            };
            let expected = serde_json::to_vec(&capture).unwrap();
            let result = capture.into_snapshot();
            assert_eq!(serde_json::to_vec(&result).unwrap(), expected);
            assert_eq!(result.transcript.len(), 3 + 10usize.saturating_sub(skip));
            assert_eq!(result.transcript.len(), result.transcript.capacity());
        }
    }
}

// Keep any evicted rows alive until the caller releases the view lock.
fn append_previous_preview_rows(
    old: &mut Result<CompletedTranscript, Arc<CompletedTranscript>>,
    keep: usize,
    next: &mut Vec<AppTranscriptMessage>,
) {
    match old {
        Ok(previous) => {
            let start = previous.messages.len() - keep;
            next.extend(previous.messages.drain(start..));
        }
        Err(previous) => {
            let start = previous.messages.len() - keep;
            next.extend_from_slice(&previous.messages[start..]);
        }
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
        history.archived_rows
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

pub(super) type RetiredTranscript = (
    Result<Arc<CompletedTranscript>, Arc<String>>,
    Option<Arc<CompletedTranscript>>,
);

impl SessionView {
    fn replace_history(
        &mut self,
        history: Result<Arc<CompletedTranscript>, Arc<String>>,
    ) -> RetiredTranscript {
        let previous = std::mem::replace(&mut self.history, history);
        let archive = self.preview_archive.take();
        self.settled_preview_rows = 0;
        (previous, archive)
    }

    pub(super) fn install_followup_prefix(
        &mut self,
        history: CompletedTranscript,
    ) -> RetiredTranscript {
        self.replace_history(Ok(Arc::new(history)))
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
            AppServerEvent::Runtime { envelope } => {
                if matches!(
                    envelope.event,
                    crate::domain::Event::SteeringDelivered {
                        kind: crate::domain::SteeringDeliveryKind::Steering,
                        ..
                    }
                ) && self.progress.turn_identity()
                    == envelope.turn_id.map(|turn| (envelope.thread_id, turn))
                    && let Some(usage) = self
                        .runtime
                        .upgrade()
                        .and_then(|runtime| runtime.live_turn_usage())
                {
                    self.progress.close_steering_block(&usage);
                }
                self.progress.apply(envelope);
            }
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

    // A single view lock samples both the sequence and the visible live rows.
    // Completed archives stay immutable after we release the lock.
    pub(super) fn capture_snapshot(&self) -> Result<SnapshotCapture> {
        Self::capture_snapshot_from_view(self.lock_view())
    }

    fn capture_snapshot_from_view(view: MutexGuard<'_, SessionView>) -> Result<SnapshotCapture> {
        let session_id = view.session_id;
        let stream_id = view.stream_id.clone();
        let seq = view.seq;
        let root_thread_id = view.progress.thread_id();
        let parts = view.transcript_parts()?;
        let archive = parts
            .history
            .provisional
            .then(|| view.preview_archive.clone())
            .flatten();
        let settled = view.settled_preview_rows;
        let execution = view.execution.clone();
        drop(view);

        let (skip, history) = if let Some(archive) = &archive {
            (
                parts.history.messages.len() - settled,
                archive.cursor.clone(),
            )
        } else {
            (0, parts.history.cursor.clone())
        };
        Ok(SnapshotCapture {
            session_id,
            stream_id,
            seq,
            root_thread_id,
            transcript: SnapshotTranscript {
                parts,
                archive,
                skip,
            },
            history,
            execution,
        })
    }

    #[cfg(test)]
    pub(in crate::app_server) fn session_snapshot(&self) -> Result<AppSessionSnapshot> {
        Ok(self.capture_snapshot()?.into_snapshot())
    }

    pub(in crate::app_server) fn publish_snapshot(&self) -> Result<()> {
        if !self.projects_transcript() {
            return Ok(());
        }
        loop {
            let mut view = self.lock_view();
            let session = self.session();
            if session.sequenced.receiver_count() == 0 {
                let mut raw = session.raw_events.lock().expect("raw event channel lock");
                // Registration and this decision share the publication lock.
                // A later subscriber captures the newly advanced sequence
                // from the view instead of receiving a historical event.
                if session.sequenced.receiver_count() == 0
                    && !raw
                        .as_ref()
                        .is_some_and(|sender| sender.receiver_count() != 0)
                {
                    view.transcript_history()?;
                    view.seq = view.seq.checked_add(1).expect("session sequence");
                    *raw = None;
                    return Ok(());
                }
            }
            let captured = Self::capture_snapshot_from_view(view)?;
            let rendered_history = Arc::downgrade(&captured.transcript.parts.history);
            let mut snapshot = captured.into_snapshot();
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
    pub(in crate::app_server) fn settle_preview(&self) -> Option<SettledPreview> {
        let mut guard = self.lock_view();
        let view = &mut *guard;
        view.progress.turn_identity()?;
        let previous = view.history.as_mut().ok()?;
        let prior_rows = view.settled_preview_rows;
        let mut rows = view.progress.take_completed_rows();
        view.settled_preview_rows = view.settled_preview_rows.saturating_add(rows.len());
        const WINDOW: usize = proteus_contracts::app_protocol::HISTORY_PAGE_ROWS;
        // A confirmed page can still serve scrollback while we display the
        // local suffix. Never attach its cursor to a clipped, gapped window.
        let retired_archive = if view.settled_preview_rows > WINDOW {
            view.preview_archive.take()
        } else if !previous.provisional && previous.cursor.is_some() {
            view.preview_archive.replace(Arc::clone(previous))
        } else {
            None
        };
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
        let mut retired = Arc::try_unwrap(std::mem::replace(
            previous,
            Arc::new(CompletedTranscript {
                messages: Vec::with_capacity(prior + live),
                provisional: true,
                ..Default::default()
            }),
        ));
        let messages = &mut Arc::get_mut(previous)
            .expect("unpublished preview")
            .messages;
        // A pinned archive or concurrent snapshot must keep the previous
        // rows. A weak refresh ticket alone does not own their payloads.
        append_previous_preview_rows(&mut retired, prior, messages);
        let skip = rows.len() - live;
        messages.extend(rows.drain(skip..));
        let ticket = Arc::downgrade(previous);
        view.seq = view.seq.checked_add(1).expect("session sequence");
        Some(SettledPreview {
            ticket,
            _retired_history: retired,
            _retired_archive: retired_archive,
            _clipped_rows: rows,
        })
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
    let retired = view.replace_history(history);
    drop(view);
    drop(retired);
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
            let steering = matches!(
                envelope.event,
                crate::domain::Event::SteeringDelivered {
                    kind: crate::domain::SteeringDeliveryKind::Steering,
                    ..
                }
            );
            let delivered = events.send_with_history(
                AppServerEvent::Runtime {
                    envelope: Box::new(envelope),
                },
                history,
            );
            // TurnStarted replaces progress, but it carries no committed
            // rows. Give already connected readers the same timestamps and
            // model totals as a fresh subscriber before the next delta.
            if (followup || steering) && delivered.is_ok() {
                events.publish_snapshot()?;
            }
            if child_bound {
                events.refresh_idle_child_binding();
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod preview_reuse_tests {
    use super::*;
    use crate::app_server::transcript::message_row;

    #[test]
    fn captured_wire_snapshot_matches_archive_overlap_and_owned_cursor() {
        let publisher = AppEventPublisher::new(4, crate::domain::new_session_id(), None);
        let cursor = AppTranscriptCursor {
            revision: "named archive".into(),
            before: 10,
            base: None,
        };
        {
            let row = |text: &str| message_row("assistant", text.into(), Some(12));
            let mut view = publisher.lock_view();
            view.seq = 17;
            view.history = Ok(Arc::new(CompletedTranscript {
                messages: vec![row("not repeated"), row("settled")],
                provisional: true,
                ..Default::default()
            }));
            view.settled_preview_rows = 1;
            view.preview_archive = Some(Arc::new(CompletedTranscript {
                messages: vec![row("archive 🧪")],
                cursor: Some(cursor.clone()),
                ..Default::default()
            }));
            view.progress.submit_input("draft".into(), vec![]);
        }
        let captured = publisher.capture_snapshot().unwrap();
        let owned = publisher.session_snapshot().unwrap();
        // Once captured, neither the following cursor nor a live edit can
        // change an in-flight reader's snapshot.
        publisher.finish_progress(Ok(CompletedTranscript::default()));
        assert_eq!(captured.seq, 17);
        assert_eq!(owned.history, Some(cursor));
        let text: Vec<_> = owned
            .transcript
            .iter()
            .map(|row| row.text.as_str())
            .collect();
        assert_eq!(text, ["archive 🧪", "settled", "draft"]);
        assert_eq!(
            serde_json::to_vec(&captured).unwrap(),
            serde_json::to_vec(&owned).unwrap()
        );
    }

    #[test]
    fn preview_moves_retained_payloads_without_owning_old_weak_tickets() {
        let first = message_row("assistant", "evicted".repeat(1_024), None);
        let last = message_row("assistant", "retained".repeat(1_024), None);
        let address = last.text.as_ptr();
        let old = Arc::new(CompletedTranscript::from(vec![first, last]));
        let ticket = Arc::downgrade(&old);
        let mut retired = Arc::try_unwrap(old);
        let mut next = Vec::new();
        append_previous_preview_rows(&mut retired, 1, &mut next);
        assert!(ticket.upgrade().is_none());
        assert_eq!(next[0].text.as_ptr(), address);
        assert_eq!(
            retired.ok().unwrap().messages[0].text,
            "evicted".repeat(1_024)
        );
    }

    #[test]
    fn preview_retains_clipped_rows_and_archive_until_run_unlock() {
        use crate::domain::{Event, EventContext, new_session_id, new_thread_id, new_turn_id};

        let session_id = new_session_id();
        let thread_id = new_thread_id();
        let turn_id = new_turn_id();
        let publisher = AppEventPublisher::new(4, session_id, None);
        let archive = {
            let mut view = publisher.lock_view();
            view.history = Ok(Arc::new(CompletedTranscript {
                provisional: true,
                ..Default::default()
            }));
            let archive = Arc::new(CompletedTranscript::from(vec![message_row(
                "assistant",
                "archive".repeat(1_024),
                None,
            )]));
            let ticket = Arc::downgrade(&archive);
            view.preview_archive = Some(archive);
            let context = || EventContext::new(session_id, thread_id, Some(turn_id));
            view.progress.apply(&EventEnvelope::new(
                context(),
                1,
                Event::TurnStarted {
                    session_id,
                    thread_id,
                    turn_id,
                },
            ));
            for i in 0..=proteus_contracts::app_protocol::HISTORY_PAGE_ROWS as u128 {
                view.progress.apply(&EventEnvelope::new(
                    context(),
                    i as u64 + 2,
                    Event::AssistantMessageCompleted {
                        message_id: uuid::Uuid::from_u128(i + 1),
                        phase: None,
                        text: format!("live row {i}"),
                    },
                ));
            }
            ticket
        };

        let retired = publisher.settle_preview().unwrap();
        assert_eq!(retired._clipped_rows.len(), 1);
        assert_eq!(retired._clipped_rows[0].text, "live row 0");
        assert_eq!(archive.strong_count(), 1);
        let ticket = retired.into_ticket();
        assert_eq!(archive.strong_count(), 0);
        let current = ticket.upgrade().unwrap();
        assert_eq!(
            current.messages.len(),
            proteus_contracts::app_protocol::HISTORY_PAGE_ROWS
        );
        assert_eq!(current.messages[0].text, "live row 1");
        assert!(publisher.lock_view().preview_archive.is_none());
    }

    #[test]
    fn preview_leaves_pinned_rows_intact_for_a_concurrent_reader() {
        let row = message_row("assistant", "archived".repeat(1_024), None);
        let old = Arc::new(CompletedTranscript::from(vec![row]));
        let reader = Arc::clone(&old);
        let mut retired = Arc::try_unwrap(old);
        let mut next = Vec::new();
        append_previous_preview_rows(&mut retired, 1, &mut next);
        assert_eq!(next[0].text, reader.messages[0].text);
        assert_ne!(next[0].text.as_ptr(), reader.messages[0].text.as_ptr());
    }
}

#[cfg(test)]
mod followup_prefix_tests {
    use super::*;

    #[test]
    fn replacing_followup_prefix_defers_retirement_while_installing_new_state() {
        let id = crate::domain::new_session_id();
        let publisher = AppEventPublisher::new(4, id, None);
        let (retired, old, archive) = {
            let mut view = publisher.lock_view();
            let old = view.history_identity().unwrap();
            let prior_archive = Arc::new(CompletedTranscript::default());
            let archive = Arc::downgrade(&prior_archive);
            view.preview_archive = Some(prior_archive);
            view.settled_preview_rows = 2;
            let next = CompletedTranscript {
                provisional: true,
                ..Default::default()
            };
            let retired = view.install_followup_prefix(next);
            assert!(view.history.as_ref().unwrap().provisional);
            assert!(view.preview_archive.is_none());
            assert_eq!(view.settled_preview_rows, 0);
            assert_ne!(view.history_identity().unwrap().as_ptr(), old.as_ptr());
            assert_eq!(old.strong_count(), 1);
            assert_eq!(archive.strong_count(), 1);
            (retired, old, archive)
        };
        drop(retired);
        assert_eq!(old.strong_count(), 0);
        assert_eq!(archive.strong_count(), 0);
    }
}
