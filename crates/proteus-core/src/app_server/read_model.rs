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
        window.range(total).map(|range| {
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

/// Read the current conversation without retaining the cached display transcript.
pub(super) fn current_conversation(store: &SessionStore) -> anyhow::Result<ConversationSnapshot> {
    store
        .read_conversation_and_summary(journal_transcript_from_source)
        .map(|(conversation, _)| conversation)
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

pub(super) fn project_committed_transcript(
    store: &SessionStore,
    committed: Option<crate::core::CommittedDisplay>,
) -> anyhow::Result<CompletedTranscript> {
    if let Some(committed) = committed
        && let Some(view) = store.publish_committed_view(
            committed,
            super::transcript::journal_transcript_append_committed,
        )
    {
        crate::release_unused_allocator_pages();
        return Ok(CompletedTranscript::from_projection(view, false));
    }
    project_completed_transcript(store)
}

pub(super) fn project_completed_transcript(
    store: &SessionStore,
) -> anyhow::Result<CompletedTranscript> {
    // The incremental path retains only the new display rows and the bounded
    // completed page. Uncertain dependencies use the full verified projector.
    let result = (|| {
        let view = store.project_read_view(
            journal_transcript_from_source,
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

type StartupDisplayResult = Result<Option<SourceFingerprint>, std::sync::Arc<str>>;
pub(super) type DisplayRefresh = tokio::sync::watch::Receiver<Option<StartupDisplayResult>>;

/// Coalesce turns sent during cold recovery. Only the latest idle window
/// can replace its rows. The execution queue never joins this work.
pub(super) fn refresh_after_turn(
    server: &AppServerHandle,
    ticket: std::sync::Weak<CompletedTranscript>,
    mut committed: Option<crate::core::FinishedDisplayCapture>,
) {
    let server = server.clone();
    tokio::spawn(async move {
        // Do not hydrate or retain another capture behind a cold read.
        if server
            .display_refresh
            .as_ref()
            .is_some_and(|r| r.borrow().is_none())
        {
            committed = None;
        }
        let receipt = server.wait_for_display_refresh().await.ok().flatten();
        // Let an immediately following /send acquire its reservation. Never
        // hold the display repair lock while waiting for a run to finish.
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        // Readers may still own an old window after the next turn superseded it.
        let current = || {
            server
                .events
                .completed_history_identity()
                .is_some_and(|view| view.ptr_eq(&ticket))
        };
        while current()
            && let Some(mut barrier) = server.active_display_barrier().await
        {
            committed = None;
            if barrier.wait_for(|done| *done).await.is_err() {
                break;
            }
        }
        if !current() {
            return;
        }
        let Some(store) = server.runtime.session_store().cloned() else {
            return;
        };
        let committed = match committed {
            Some(capture) => server.runtime.hydrate_run_display(capture).await,
            None => None,
        };
        #[cfg(unix)]
        let _repair = store.lock_display_repair().await;
        if !current() {
            return;
        }
        let result = tokio::task::spawn_blocking(move || {
            #[cfg(unix)]
            if committed.is_none()
                && let Some(view) = receipt
                    .as_ref()
                    .and_then(|source| store.current_startup_receipt_view(source))
            {
                return Ok(CompletedTranscript::from_projection(view, false));
            }
            #[cfg(not(unix))]
            let _ = receipt;
            project_committed_transcript(&store, committed)
        })
        .await;
        match result {
            Ok(Ok(history)) => {
                let _ = server.events.refresh_idle_history(&ticket, history);
            }
            Ok(Err(error)) => eprintln!("warning: post-turn archive repair failed: {error:#}"),
            Err(error) => eprintln!("warning: post-turn archive task failed: {error}"),
        }
    });
}

pub(super) fn refresh_in_background(
    server: &AppServerHandle,
    restore: crate::core::DisplayRestore,
    ready: tokio::sync::watch::Sender<Option<StartupDisplayResult>>,
) {
    let server = server.clone();
    let Some(baseline) = server.events.completed_history_identity() else {
        return;
    };
    tokio::spawn(async move {
        let result: anyhow::Result<Option<SourceFingerprint>> = async {
            let Some(store) = server.runtime.session_store().cloned() else {
                return Ok(None);
            };
            let Some(display) = server
                .runtime
                .refresh_cached_resume(restore, |store, base, page| {
                    store.resume_appended_view(
                        base,
                        page,
                        super::transcript::journal_transcript_append_committed,
                    )
                })
                .await?
            else {
                return Ok(None);
            };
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
            server
                .events
                .refresh_startup_history(&baseline, transcript, source.as_deref())?;
            Ok(receipt)
        }
        .await;
        ready.send_replace(Some(
            result
                .as_ref()
                .map(Clone::clone)
                .map_err(|error| format!("{error:#}").into()),
        ));
        if let Err(error) = result {
            let message = format!("Не удалось обновить сохранённую историю: {error:#}");
            eprintln!("warning: {message}");
            let _ = server.events.send(AppServerEvent::Error { message });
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
