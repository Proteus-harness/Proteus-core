//! Stale display state refreshes independently, without acquiring write ownership.
use super::{
    AppServerEvent, AppServerHandle, journal_transcript_append_from_source,
    journal_transcript_from_source,
};
use crate::{
    contracts::ConversationSnapshot,
    core::{
        SessionReadView, SessionStore, session_read_cache::SourceFingerprint,
        summarize_context_history,
    },
};

use proteus_contracts::app_protocol::{
    AppContextHistorySummary, AppTranscriptCursor, AppTranscriptMessage,
};

#[derive(Default)]
pub(super) struct CompletedTranscript {
    pub messages: Vec<AppTranscriptMessage>,
    pub cursor: Option<AppTranscriptCursor>,
    pub provisional: bool,
    pub(super) archived_rows: usize,
    // The catalogue preview belongs to this same source-checked display view.
    // Keep it only when the resident rows omit its archived prefix.
    pub(super) paged_catalog_preview: Option<Box<str>>,
}

impl CompletedTranscript {
    pub(super) fn from_projection(view: SessionReadView, provisional: bool) -> Self {
        let paged_catalog_preview = view
            .summary
            .preview
            .filter(|_| {
                !provisional && view.cursor.as_ref().is_some_and(|cursor| cursor.before > 0)
            })
            .map(String::into_boxed_str);
        Self {
            messages: view.transcript,
            cursor: view.cursor,
            archived_rows: view.archived_rows,
            provisional,
            paged_catalog_preview,
        }
    }

    pub(super) fn archived_revision(&self) -> Option<&str> {
        self.cursor
            .as_ref()
            .filter(|cursor| cursor.before > 0)
            .map(|cursor| cursor.revision.as_str())
    }
}

impl From<Vec<AppTranscriptMessage>> for CompletedTranscript {
    fn from(messages: Vec<AppTranscriptMessage>) -> Self {
        Self {
            messages,
            cursor: None,
            provisional: false,
            archived_rows: 0,
            paged_catalog_preview: None,
        }
    }
}

#[cfg(test)]
mod catalog_preview_tests {
    use super::*;

    #[test]
    fn only_complete_paged_projections_retain_the_catalog_preview() {
        for (before, provisional, expected) in [
            (Some(300), false, Some("first prompt")),
            (Some(300), true, None),
            (Some(0), false, None),
            (None, false, None),
        ] {
            let cursor = before.map(|before| AppTranscriptCursor {
                revision: "assembled view".into(),
                before,
                base: None,
            });
            let history = CompletedTranscript::from_projection(
                SessionReadView {
                    summary: proteus_contracts::app_protocol::AppSessionSummary::new(
                        "session".into(),
                        crate::domain::SessionId::from_u128(1),
                        "workspace".into(),
                        0,
                        None,
                        Some("first prompt".into()),
                    ),
                    revision: 1,
                    transcript: Vec::new(),
                    archived_rows: 0,
                    cursor,
                },
                provisional,
            );
            assert_eq!(history.paged_catalog_preview.as_deref(), expected);
        }
    }
}

/// Read a complete named display revision. A disposable cache miss must not
/// make the canonical history unreadable, but a newer source is not that revision.
#[cfg(unix)]
pub(super) fn transcript_at_revision(
    store: &SessionStore,
    revision: &str,
) -> anyhow::Result<Vec<AppTranscriptMessage>> {
    if let Some(messages) = store.saved_transcript(revision) {
        return Ok(messages);
    }
    rebuild_full_transcript(store, Some(revision))
}

#[cfg(unix)]
pub(super) fn transcript_summary_at_revision(
    store: &SessionStore,
    revision: &str,
) -> anyhow::Result<(
    usize,
    proteus_session_semantics::session_preview::TextPreview,
)> {
    if let Some(summary) = store.saved_transcript_summary(revision) {
        return Ok(summary);
    }
    let (_, summary) = rebuild_transcript(store, Some(revision), |rows| {
        let mut preview = proteus_session_semantics::session_preview::TextPreview::default();
        preview.observe_rows(super::transcript::preview_rows(&rows));
        (rows.len(), preview)
    })?;
    Ok(summary)
}

/// Read a bounded page, repairing a missing/corrupt index at most once.
#[cfg(unix)]
pub(super) fn transcript_page(
    store: &SessionStore,
    window: impl Into<crate::core::session_read_cache::TranscriptWindow>,
    expected: Option<&str>,
) -> anyhow::Result<proteus_contracts::app_protocol::AppTranscriptPage> {
    let window = window.into();
    if let Some(page) = store.read_saved_transcript_page(window, expected)? {
        return Ok(page);
    }
    let (revision, page) = rebuild_transcript(store, expected, |messages| {
        let total = messages.len();
        window.range(total).map(|mut range| {
            window.bound_live_tail(&messages, &mut range);
            // Do not let the response reuse the full archive allocation.
            let mut page = Vec::with_capacity(range.len());
            page.extend(messages.into_iter().skip(range.start).take(range.len()));
            (total, range.start, page)
        })
    })?;
    // Preserve source errors ahead of a bad position, including on cache repair.
    let (total, start, window) = page.map_err(anyhow::Error::msg)?;
    Ok(proteus_contracts::app_protocol::AppTranscriptPage {
        revision,
        start,
        total,
        messages: window,
        // Rebuilding cannot prove a relationship to a lost display projection.
        base: None,
    })
}

#[cfg(unix)]
fn rebuild_transcript<T>(
    store: &SessionStore,
    expected: Option<&str>,
    project: impl FnOnce(Vec<AppTranscriptMessage>) -> T,
) -> anyhow::Result<(String, T)> {
    use crate::core::session_read_cache::SourceFingerprint;

    // Reject an unavailable named revision before rebuilding anything. An
    // unnamed cold page needs no preliminary OpenSnapshot: its strict display
    // read already captures the input fingerprint (also on canonical fallback).
    let named = if let Some(expected) = expected {
        let source = SourceFingerprint::try_read(store)?;
        anyhow::ensure!(
            source.revision().as_deref() == Some(expected),
            "history revision changed; refresh the session snapshot"
        );
        Some(source)
    } else {
        None
    };
    let (source, transcript) =
        store.project_sourced_transcript(named.as_ref(), journal_transcript_from_source)?;
    // Only the requested result must survive the final storage round-trip.
    // Nothing is returned unless the source still matches.
    let result = project(transcript);
    anyhow::ensure!(
        SourceFingerprint::try_read(store)? == source,
        "history source changed during recovery; refresh the session snapshot"
    );
    let revision = source
        .revision()
        .ok_or_else(|| anyhow::anyhow!("history source revision is unavailable"))?;
    // Cache writes are best effort (e.g. disk full). The verified in-memory
    // result remains usable without retrying indefinitely or requiring a writer lease.
    Ok((revision, result))
}

/// Rebuild only after the caller's probe of the verified cache failed.
pub(super) fn rebuild_conversation(store: &SessionStore) -> anyhow::Result<ConversationSnapshot> {
    store
        .project_read_model(journal_transcript_from_source)
        .map(|(model, _)| model.conversation)
}

pub(super) fn current_context_summary(
    store: &SessionStore,
) -> anyhow::Result<AppContextHistorySummary> {
    let (conversation, published_context) =
        store.read_conversation_and_summary(journal_transcript_from_source)?;
    // A complete projection already wrote the counts for these exact rows.
    Ok(published_context.unwrap_or_else(|| summarize_context_history(&conversation.messages)))
}

/// Read the current full transcript without retaining unrelated cached sections.
pub(super) fn current_transcript(
    store: &SessionStore,
) -> anyhow::Result<Vec<AppTranscriptMessage>> {
    match store.fresh_read_transcript() {
        Some(transcript) => Ok(transcript),
        None => rebuild_full_transcript(store, None),
    }
}

pub(super) fn rebuild_full_transcript(
    store: &SessionStore,
    revision: Option<&str>,
) -> anyhow::Result<Vec<AppTranscriptMessage>> {
    #[cfg(unix)]
    if revision.is_some() {
        return Ok(rebuild_transcript(store, revision, |rows| rows)?.1);
    }
    #[cfg(not(unix))]
    anyhow::ensure!(
        revision.is_none(),
        "named history requires a source fingerprint"
    );
    store
        .project_sourced_transcript(None, journal_transcript_from_source)
        .map(|(_, transcript)| transcript)
}

pub(super) fn project_completed_transcript(
    store: &SessionStore,
) -> anyhow::Result<CompletedTranscript> {
    // The incremental path retains only the new display rows and the bounded
    // completed page. Uncertain dependencies use the full verified projector.
    let result = (|| {
        let view = store.project_read_view(
            super::journal_transcript_for_view,
            journal_transcript_append_from_source,
        )?;
        Ok(CompletedTranscript::from_projection(view, false))
    })();
    #[cfg(feature = "memory-diagnostics")]
    crate::memory_diagnostics::point("completed.full_model_dropped", &[]);
    crate::release_unused_allocator_pages();
    #[cfg(feature = "memory-diagnostics")]
    crate::memory_diagnostics::point("completed.after_trim", &[]);
    result
}

pub(super) struct DisplayFailure {
    pub message: std::sync::Arc<str>,
    baseline: std::sync::Weak<CompletedTranscript>,
    prefer_records: bool,
}

type StartupDisplayResult = Result<Option<SourceFingerprint>, DisplayFailure>;
pub(super) type DisplayRefresh = tokio::sync::watch::Sender<Option<StartupDisplayResult>>;

/// Only the latest idle window can replace its rows. The execution queue
/// never joins this work, but shutdown owns it until the last read finishes.
pub(super) async fn refresh_after_turn(
    server: &AppServerHandle,
    ticket: std::sync::Weak<CompletedTranscript>,
    mut committed: Option<crate::core::SealedDisplayCapture>,
    superseded: crate::contracts::CancellationToken,
) {
    let Some(store) = server.runtime.session_store().cloned() else {
        return;
    };
    let cold = server
        .display_refresh
        .as_ref()
        .is_some_and(|r| r.borrow().is_none());
    if cold {
        committed = None;
    }
    let mut receipt = tokio::select! {
        _ = server.profile_stop.cancelled() => return,
        _ = superseded.cancelled() => return,
        result = server.wait_for_display_refresh() => result.ok().flatten(),
    };
    if cold {
        tokio::select! {
            biased;
            _ = server.profile_stop.cancelled() => return,
            _ = superseded.cancelled() => return,
            _ = tokio::time::sleep(std::time::Duration::from_millis(80)) => {},
        }
    }
    while server
        .events
        .completed_history_identity()
        .is_some_and(|view| view.ptr_eq(&ticket))
    {
        // A pre-start cancellation may leave the same preview current. Only
        // retry that window; a newer settled turn owns a different ticket.
        let barrier = tokio::select! {
            biased;
            _ = server.profile_stop.cancelled() => return,
            _ = superseded.cancelled() => return,
            barrier = server.active_display_barrier() => barrier,
        };
        if let Some(mut barrier) = barrier {
            committed = None;
            tokio::select! {
                biased;
                _ = server.profile_stop.cancelled() => return,
                _ = superseded.cancelled() => return,
                result = barrier.wait_for(|done| *done) => if result.is_err() { return; },
            }
            continue;
        }
        #[cfg(unix)]
        let repair = tokio::select! {
            _ = server.profile_stop.cancelled() => return,
            _ = superseded.cancelled() => return,
            guard = store.lock_display_repair() => guard,
        };
        let events = server.events.clone();
        let expected = ticket.clone();
        let store = store.clone();
        let committed = committed.take();
        let receipt = receipt.take();
        let stop = server.profile_stop.clone();
        let obsolete = superseded.clone();
        let result = tokio::task::spawn_blocking(move || {
            #[cfg(unix)]
            let _repair = repair;
            if stop.is_cancelled() || obsolete.is_cancelled() || !events.is_idle_window(&expected) {
                return Ok(None);
            }
            if let Some(capture) = committed
                && let Some(view) = store.publish_sealed_view(
                    capture,
                    super::transcript::journal_transcript_append_committed,
                    &|| stop.is_cancelled() || obsolete.is_cancelled(),
                )
            {
                crate::release_unused_allocator_pages();
                return Ok(Some(CompletedTranscript::from_projection(view, false)));
            }
            // A newer commit vetoes cache publication. Do not start a full
            // replay of that new turn on behalf of the obsolete capture.
            if stop.is_cancelled() || obsolete.is_cancelled() || !events.is_idle_window(&expected) {
                return Ok(None);
            }
            #[cfg(unix)]
            if let Some(view) = receipt
                .as_ref()
                .and_then(|source| store.current_startup_receipt_view(source))
            {
                return Ok(Some(CompletedTranscript::from_projection(view, false)));
            }
            #[cfg(not(unix))]
            let _ = receipt;
            project_completed_transcript(&store).map(Some)
        })
        .await;
        // An admitted storage operation still drains; its result no longer
        // belongs to this view once the profile or cleanup has been canceled.
        if server.profile_stop.is_cancelled() || superseded.is_cancelled() {
            return;
        }
        match result {
            Ok(Ok(Some(history))) => {
                if matches!(
                    server.events.refresh_idle_history(&ticket, history),
                    Ok(false)
                ) {
                    continue;
                }
            }
            Ok(Ok(None)) => continue,
            Ok(Err(error)) => eprintln!("warning: post-turn archive repair failed: {error:#}"),
            Err(error) => eprintln!("warning: post-turn archive task failed: {error}"),
        }
        return;
    }
}

/// A failed read does not make a provisional tail authoritative. A later
/// explicit resume can start one new read, but never for a post-turn ticket.
pub(super) fn retry_failed_preview(server: &AppServerHandle) {
    let Some(ready) = server.display_refresh.as_ref() else {
        return;
    };
    let (baseline, prefer_records) = match &*ready.borrow() {
        Some(Err(failure)) => (failure.baseline.clone(), failure.prefer_records),
        _ => return,
    };
    if server.profile_stop.is_cancelled()
        || !baseline.upgrade().is_some_and(|page| page.provisional)
        || !server
            .events
            .completed_history_identity()
            .is_some_and(|page| page.ptr_eq(&baseline))
    {
        return;
    }
    if ready.send_if_modified(|state| {
        if matches!(state, Some(Err(failed)) if failed.baseline.ptr_eq(&baseline)) {
            *state = None;
            true
        } else {
            false
        }
    }) {
        refresh_in_background(
            server,
            crate::core::DisplayRestore::RebuildPreview { prefer_records },
            baseline,
        );
    }
}

pub(super) fn refresh_in_background(
    server: &AppServerHandle,
    restore: crate::core::DisplayRestore,
    baseline: std::sync::Weak<CompletedTranscript>,
) {
    let ready = server
        .display_refresh
        .as_ref()
        .expect("startup display refresh")
        .clone();
    let window = crate::core::session_read_cache::TranscriptWindow::startup(
        baseline
            .upgrade()
            .filter(|h| h.provisional)
            .map_or(0, |h| h.messages.len()),
    );
    let owner = std::sync::Arc::downgrade(&server.inner);
    let runtime = std::sync::Arc::downgrade(&server.runtime);
    let stop = server.profile_stop.clone();
    tokio::spawn(async move {
        // Never clone the potentially large cached projection for retries.
        // After a failure, ask storage for a fresh, verified view instead.
        let preview = restore.is_preview();
        let prefer_records = matches!(
            &restore,
            crate::core::DisplayRestore::RebuildPreview {
                prefer_records: true
            }
        );
        let attempt = async |restore| {
            if stop.is_cancelled() || owner.strong_count() == 0 {
                return Ok(None);
            }
            let Some(runtime) = runtime.upgrade() else {
                return Ok(None);
            };
            let Some(store) = runtime.session_store().cloned() else {
                return Ok(None);
            };
            let display = runtime
                .refresh_cached_resume(restore, |store, base, page| {
                    store.resume_appended_view(
                        base,
                        page,
                        super::transcript::journal_transcript_append_committed,
                    )
                })
                .await;
            drop(runtime);
            let Some(display) = display? else {
                return Ok(None);
            };
            if stop.is_cancelled() || owner.strong_count() == 0 {
                return Ok(None);
            }
            let (transcript, source, receipt) = tokio::task::spawn_blocking(move || {
                use crate::core::RefreshedDisplay;
                let source = match &display {
                    RefreshedDisplay::ConfirmedPreview(source, _) => source.revision(),
                    RefreshedDisplay::Project(read) => {
                        crate::core::session_read_cache::SourceFingerprint::from_cursor(
                            read.cursor(),
                        )
                        .revision()
                    }
                };
                let (view, receipt) = match display {
                    RefreshedDisplay::ConfirmedPreview(_, view) => Ok((view, None)),
                    RefreshedDisplay::Project(read) => {
                        // A verified preview refresh can serve the same pinned
                        // pages as initial startup while its disk cache fills.
                        let large = read.history().len() >= 4_096;
                        let result = store.project_startup_view_with_receipt(
                            read,
                            cfg!(unix),
                            true,
                            window,
                            super::journal_transcript_for_startup,
                        );
                        if large {
                            crate::release_unused_allocator_pages();
                        }
                        result
                    }
                }?;
                Ok::<_, anyhow::Error>((
                    CompletedTranscript::from_projection(view, false),
                    source,
                    receipt,
                ))
            })
            .await??;
            let Some(server) = owner.upgrade() else {
                return Ok(None);
            };
            // Only publication needs a live app owner. The run lock orders
            // this short step against close_runs, never against disk I/O.
            let _runs = server.runs.lock().await;
            if stop.is_cancelled() {
                return Ok(None);
            }
            server
                .events
                .refresh_startup_history(&baseline, transcript, source.as_deref())?;
            Ok(receipt)
        };
        let mut result: anyhow::Result<Option<SourceFingerprint>> = attempt(restore).await;
        if preview {
            for delay in [300, 1500] {
                if result.is_ok() || baseline.strong_count() == 0 || owner.strong_count() == 0 {
                    break;
                }
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = tokio::time::sleep(std::time::Duration::from_millis(delay)) => {},
                }
                if baseline.strong_count() == 0 {
                    break;
                }
                result =
                    attempt(crate::core::DisplayRestore::RebuildPreview { prefer_records }).await;
            }
        }
        ready.send_replace(Some(result.as_ref().cloned().map_err(|error| {
            DisplayFailure {
                message: format!("{error:#}").into(),
                baseline: baseline.clone(),
                prefer_records,
            }
        })));
        if let Err(error) = result
            && let Some(server) = owner.upgrade()
        {
            let _runs = server.runs.lock().await;
            if !stop.is_cancelled()
                && server
                    .events
                    .completed_history_identity()
                    .is_some_and(|page| page.ptr_eq(&baseline))
            {
                let message = format!(
                    "Не удалось обновить сохранённую историю: {error:#}. Откройте чат заново для повторной проверки."
                );
                eprintln!("warning: {message}");
                let _ = server.events.send(AppServerEvent::Error { message });
            }
        }
    });
}

#[cfg(all(test, unix))]
mod tests;

/// A current validated display must exist before compact tool state is readable.
#[derive(Debug)]
pub(super) struct ToolStateNotReady;

impl std::fmt::Display for ToolStateNotReady {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("tool state is not ready; refresh the session history snapshot before retrying")
    }
}

impl std::error::Error for ToolStateNotReady {}

#[cfg(unix)]
pub(super) fn latest_tool_state(
    store: &SessionStore,
    name: &str,
) -> anyhow::Result<proteus_contracts::app_protocol::AppLatestToolState> {
    store
        .saved_tool_state(name)
        .ok_or_else(|| ToolStateNotReady.into())
}

#[cfg(test)]
pub(crate) mod faults;
