//! Stale display state refreshes independently, without acquiring write ownership.
use super::{
    AppServerEvent, AppServerHandle, journal_transcript_append_from_source,
    journal_transcript_from_source,
};
use crate::{
    contracts::ConversationSnapshot,
    core::{SessionReadView, SessionStore, summarize_context_history},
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
    Ok(rebuild_transcript(store, Some(revision), |rows| rows)?.1)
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
        let range = window.range(total)?;
        // Do not let the response reuse the full archive allocation.
        let mut window = Vec::with_capacity(range.len());
        window.extend(messages.into_iter().skip(range.start).take(range.len()));
        Some((total, range.start, window))
    })?;
    // Preserve source errors ahead of a bad position, including on cache repair.
    let (total, start, window) =
        page.ok_or_else(|| anyhow::anyhow!("history position is outside the requested revision"))?;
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
    let (source, transcript) = store
        .project_sourced_transcript(named.as_ref(), |snapshot, requests| {
            journal_transcript_from_source(snapshot, None, requests)
        })?;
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
    read_conversation_and_summary(store).map(|(conversation, _)| conversation)
}

pub(super) fn current_context_summary(
    store: &SessionStore,
) -> anyhow::Result<AppContextHistorySummary> {
    let (conversation, published_context) = read_conversation_and_summary(store)?;
    // A complete projection already wrote the counts for these exact rows.
    Ok(published_context.unwrap_or_else(|| summarize_context_history(&conversation.messages)))
}

// Return the two owned sections. On a rebuild, unrelated display rows and
// usage can be released before the caller scans the conversation.
fn read_conversation_and_summary(
    store: &SessionStore,
) -> anyhow::Result<(ConversationSnapshot, Option<AppContextHistorySummary>)> {
    if let Some(conversation) = store.fresh_read_conversation() {
        return Ok((conversation, None));
    }
    let (_, model, published_context) = store
        .project_sourced_read_model(None, |source, requests| {
            journal_transcript_from_source(source, None, requests)
        })?;
    Ok((model.conversation, published_context))
}

/// Read the current full transcript without retaining unrelated cached sections.
pub(super) fn current_transcript(
    store: &SessionStore,
) -> anyhow::Result<Vec<AppTranscriptMessage>> {
    match store.fresh_read_transcript() {
        Some(transcript) => Ok(transcript),
        None => rebuild_current_transcript(store),
    }
}

pub(super) fn rebuild_current_transcript(
    store: &SessionStore,
) -> anyhow::Result<Vec<AppTranscriptMessage>> {
    store
        .project_sourced_transcript(None, |source, requests| {
            journal_transcript_from_source(source, None, requests)
        })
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
            |source, requests| journal_transcript_from_source(source, None, requests),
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

pub(super) type DisplayRefresh =
    tokio::sync::watch::Receiver<Option<Result<(), std::sync::Arc<str>>>>;

pub(super) fn refresh_in_background(
    server: &AppServerHandle,
    cached_source: Option<crate::core::session_read_cache::SourceFingerprint>,
    ready: tokio::sync::watch::Sender<Option<Result<(), std::sync::Arc<str>>>>,
) {
    let server = server.clone();
    let Some(baseline) = server.events.completed_history_identity() else {
        return;
    };
    tokio::spawn(async move {
        let result: anyhow::Result<()> = async {
            let Some(store) = server.runtime.session_store().cloned() else {
                return Ok(());
            };
            let Some(read) = server.runtime.refresh_cached_resume(cached_source).await? else {
                return Ok(());
            };
            let transcript = tokio::task::spawn_blocking(move || {
                // Use the same compact display rows as a cold open. Finish the
                // cache here before replacing the provisional transcript.
                let view = store.project_startup_view(
                    read,
                    cfg!(unix),
                    false,
                    super::journal_transcript_for_startup,
                )?;
                Ok::<_, anyhow::Error>(CompletedTranscript::from_projection(view, false))
            })
            .await??;
            server.events.refresh_history(&baseline, transcript)?;
            Ok(())
        }
        .await;
        ready.send_replace(Some(
            result
                .as_ref()
                .map(|_| ())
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
