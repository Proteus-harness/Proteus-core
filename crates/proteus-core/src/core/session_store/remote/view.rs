//! Disposable display projections over immutable backend snapshots.
use std::{borrow::Cow, sync::Arc};

use anyhow::Result;
use proteus_contracts::{
    app_protocol::{
        AppContextHistorySummary, AppLatestToolState, AppSessionSummary, AppTranscriptCursor,
        AppTranscriptMessage, AppTranscriptPage, AppTranscriptTurns,
    },
    contracts::ConversationSnapshot,
    domain::{ModelRequestUsage, SessionId, SessionUsageSnapshot},
};
use serde::{Deserialize, Serialize};

use super::{
    RemoteSessionStore,
    snapshot::{RemoteJournalSnapshot, RemoteValidatedRead},
};

mod cache;
mod committed;
mod incremental;
pub(crate) use committed::CommittedDisplay;
mod prefix;
mod publishing;
use proteus_session_semantics::session_preview::TextPreview;
pub(super) use publishing::PublishingTranscript;
mod startup_history;
mod text_rows;
pub(crate) use cache::RemoteCacheSource;
pub(crate) use prefix::PrefixIdentities;
use startup_history::StartupHistory;
pub(crate) use text_rows::{CompactTextRow, DisplayRows, transcript_role};

#[cfg(test)]
mod tests;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SessionReadModel<T = Vec<AppTranscriptMessage>> {
    pub summary: AppSessionSummary,
    pub conversation: ConversationSnapshot,
    pub transcript: T,
    pub usage: SessionUsageSnapshot,
    #[serde(skip)]
    pub(super) prefix: Option<PrefixIdentities>,
}

// A validated revision can prove a position invalid without permitting cache recovery.
enum CachedTranscriptPage {
    Ready(AppTranscriptPage),
    Outside,
}

impl CachedTranscriptPage {
    fn into_page(self) -> Option<AppTranscriptPage> {
        match self {
            Self::Ready(page) => Some(page),
            Self::Outside => None,
        }
    }
}

#[derive(Debug)]
pub(crate) struct SessionReadView {
    pub summary: AppSessionSummary,
    pub revision: u64,
    pub transcript: Vec<AppTranscriptMessage>,
    pub cursor: Option<AppTranscriptCursor>,
}

enum FreshUsage {
    Publishing(Arc<SessionUsageSnapshot>),
    Saved(SessionUsageSnapshot),
}

#[derive(Debug)]
pub(crate) struct SessionTranscriptAppend {
    pub transcript: Vec<AppTranscriptMessage>,
    pub conversation_appended: usize,
}

impl<T> SessionReadModel<T> {
    pub(crate) fn from_validated(
        store: &RemoteSessionStore,
        read: RemoteValidatedRead,
        render: impl FnOnce(&mut RemoteJournalSnapshot, &[ModelRequestUsage]) -> Result<T>,
    ) -> Result<Self> {
        let (mut snapshot, state) = read.into_parts();
        let transcript = render(&mut snapshot, &state.usage.requests)?;
        let prefix = display_prefix(&mut snapshot, &state.conversation.messages, Vec::new())?;
        Ok(Self {
            summary: cache::summary(store, &state.conversation.messages)?,
            conversation: ConversationSnapshot {
                revision: state.conversation.revision.history_revision,
                messages: state.conversation.messages,
                model_context: state.conversation.model_context,
            },
            transcript,
            usage: state.usage,
            prefix: Some(prefix),
        })
    }
}

impl SessionReadModel {
    fn matches_parts(
        store: &RemoteSessionStore,
        summary: &AppSessionSummary,
        usage_session_id: SessionId,
        message_count: usize,
    ) -> bool {
        summary.session_id == store.session_id()
            && summary.parent_session_id == store.parent_session_id()
            && summary.session_dir == store.session_dir()
            && usage_session_id == store.session_id()
            && summary.message_count == message_count
            && store
                .workspace_path()
                .is_ok_and(|path| path == summary.workspace_path)
    }
}

impl RemoteSessionStore {
    pub(super) fn preview_view(
        &self,
        count: usize,
        revision: u64,
        transcript: Vec<AppTranscriptMessage>,
    ) -> Result<SessionReadView> {
        let summary = cache::summary_with(self, count, || {
            proteus_session_semantics::session_preview::from_text_rows(
                &transcript,
                |row| row.role == "user",
                |row| row.text.as_str(),
            )
        })?;
        Ok(SessionReadView {
            summary,
            revision,
            transcript,
            cursor: None,
        })
    }

    pub(super) fn project_validated_view(
        &self,
        read: RemoteValidatedRead,
        paged: bool,
        render: impl FnOnce(
            &mut RemoteJournalSnapshot,
            &[ModelRequestUsage],
        ) -> Result<Vec<AppTranscriptMessage>>,
    ) -> Result<SessionReadView> {
        self.project_startup_view(read, paged, false, |snapshot, requests| {
            render(snapshot, requests).map(DisplayRows::Full)
        })
    }

    pub(crate) fn project_startup_view(
        &self,
        read: RemoteValidatedRead,
        paged: bool,
        initial_open: bool,
        render: impl FnOnce(&mut RemoteJournalSnapshot, &[ModelRequestUsage]) -> Result<DisplayRows>,
    ) -> Result<SessionReadView> {
        #[cfg(feature = "memory-diagnostics")]
        let trace = crate::memory_diagnostics::Scope::new("startup.display.cold");
        let source = RemoteCacheSource::from_cursor(read.cursor());
        let (history, transcript, prefix, summary, revision, context, usage) = {
            let (mut snapshot, state) = read.into_parts();
            // A paged refresh owns the same validated history as a cold open.
            // Only deferring publication depends on initial_open.
            let mut history = StartupHistory::prepare(state.conversation.messages, paged);
            #[cfg(feature = "memory-diagnostics")]
            trace.sample("startup.display.history_prepared", &[]);
            let transcript = render(&mut snapshot, &state.usage.requests)?;
            #[cfg(feature = "memory-diagnostics")]
            trace.sample("startup.display.transcript_rendered", &[]);
            let mut prefix = snapshot.scan_display_prefix()?;
            prefix.history = history.fingerprints()?;
            #[cfg(feature = "memory-diagnostics")]
            trace.sample("startup.display.prefix_ready", &[]);
            let summary = cache::summary_with(self, history.len(), || history.preview())?;
            let context = state.conversation.model_context;
            (
                history,
                transcript,
                prefix,
                summary,
                state.conversation.revision.history_revision,
                context,
                state.usage,
            )
            // Preserve snapshot drop/release after Describe and before saving.
        };
        let projection = cache::StartupProjection {
            summary: summary.clone(),
            revision,
            context_summary: history.context_summary(),
            history,
            context,
            prefix: Some(prefix),
        };
        if paged
            && initial_open
            && let Some((runtime, permit, revision_key)) = publishing::admit(&transcript, &source)
        {
            let pending = std::sync::Arc::new(PublishingTranscript::new(
                revision_key,
                transcript,
                projection.context_summary.clone(),
                usage,
                permit,
            ));
            let page = pending
                .page(None.into())
                .into_page()
                .expect("tail of validated transcript");
            *self.handles.publishing.lock().unwrap() = Some(pending.clone());
            let store = self.clone();
            runtime.spawn_blocking(move || {
                // The foreground scope ends when the initial page is ready, not
                // when the background writer releases its projection.
                #[cfg(feature = "memory-diagnostics")]
                let trace =
                    crate::memory_diagnostics::Scope::new("startup.display.background_publish");
                let saved = projection.save(&store, &source, &pending.usage, &pending.rows);
                #[cfg(feature = "memory-diagnostics")]
                trace.sample(
                    "startup.display.background_save_returned",
                    &[("saved", usize::from(saved.is_some()))],
                );
                // If the cache filled up or the journal advanced, the old cursor
                // still addresses its immutable rows for the life of the session.
                if saved.is_some() {
                    store.handles.publishing.lock().unwrap().take();
                }
                drop(pending);
                crate::release_unused_allocator_pages();
            });
            return Ok(SessionReadView {
                summary,
                revision,
                transcript: page.messages,
                cursor: Some(AppTranscriptCursor {
                    revision: page.revision,
                    before: page.start,
                    base: None,
                }),
            });
        }
        #[cfg(feature = "memory-diagnostics")]
        trace.sample("startup.display.cache_publish.begin", &[]);
        let _ = projection.save(self, &source, &usage, &transcript);
        // Reading the named page can decode the same request ledger again.
        drop(usage);
        #[cfg(feature = "memory-diagnostics")]
        trace.sample("startup.display.cache_publish.finished", &[]);
        // A concurrent projection may have advanced HEAD. Only this immutable
        // revision can provide a page for the model's summary, revision and usage.
        let page = if paged {
            // Keep the complete rendered transcript until the named page is
            // actually available, even when publishing the cache failed.
            source
                .revision()
                .and_then(|revision| self.saved_transcript_page(None, Some(&revision)))
        } else {
            None
        };
        let (transcript, cursor) = match page {
            Some(page) => (
                page.messages,
                Some(AppTranscriptCursor {
                    revision: page.revision,
                    before: page.start,
                    base: page.base,
                }),
            ),
            None => (transcript.into_full(), None),
        };
        Ok(SessionReadView {
            summary,
            revision,
            transcript,
            cursor,
        })
    }

    #[cfg(test)]
    pub(crate) fn fresh_read_model(&self) -> Option<SessionReadModel> {
        cache::load_model(self)
    }

    pub(crate) fn fresh_read_conversation(&self) -> Option<ConversationSnapshot> {
        cache::load_conversation(self)
    }

    pub(crate) fn fresh_read_transcript(&self) -> Option<Vec<AppTranscriptMessage>> {
        cache::load_transcript(self)
    }

    /// A projection is usable only if this returns Some after the final source check.
    pub(crate) fn visit_fresh_transcript(
        &self,
        visit: impl FnMut(&AppTranscriptMessage),
    ) -> Option<()> {
        cache::visit_transcript(self, visit)
    }

    #[cfg(test)]
    pub(crate) fn project_read_model(
        &self,
        render: impl FnOnce(
            &mut RemoteJournalSnapshot,
            &[ModelRequestUsage],
        ) -> Result<Vec<AppTranscriptMessage>>,
    ) -> Result<SessionReadModel> {
        self.project_sourced_read_model(None, render)
            .map(|(_, model, _)| model)
    }

    /// A transcript-only caller can let publication consume the unused
    /// canonical buffers without changing how the source is validated.
    pub(crate) fn project_sourced_transcript(
        &self,
        expected: Option<&RemoteCacheSource>,
        render: impl FnOnce(
            &mut RemoteJournalSnapshot,
            &[ModelRequestUsage],
        ) -> Result<Vec<AppTranscriptMessage>>,
    ) -> Result<(RemoteCacheSource, Vec<AppTranscriptMessage>)> {
        let (source, model) = self.prepare_sourced_read_model(expected, render)?;
        let (view, _) = cache::save_owned_view(self, &source, model, None);
        Ok((source, view.transcript))
    }

    /// Report the source actually validated and rendered. If the caller is
    /// repairing a named revision, do not publish a different projection.
    /// A completed cache write returns the exact context counts it published.
    pub(crate) fn project_sourced_read_model(
        &self,
        expected: Option<&RemoteCacheSource>,
        render: impl FnOnce(
            &mut RemoteJournalSnapshot,
            &[ModelRequestUsage],
        ) -> Result<Vec<AppTranscriptMessage>>,
    ) -> Result<(
        RemoteCacheSource,
        SessionReadModel,
        Option<AppContextHistorySummary>,
    )> {
        let (source, model) = self.prepare_sourced_read_model(expected, render)?;
        let published_context = cache::save_model(self, &source, &model, None);
        Ok((source, model, published_context))
    }

    fn prepare_sourced_read_model(
        &self,
        expected: Option<&RemoteCacheSource>,
        render: impl FnOnce(
            &mut RemoteJournalSnapshot,
            &[ModelRequestUsage],
        ) -> Result<Vec<AppTranscriptMessage>>,
    ) -> Result<(RemoteCacheSource, SessionReadModel)> {
        let read = RemoteValidatedRead::open_for_display(self.clone())?;
        let source = RemoteCacheSource::from_cursor(read.cursor());
        anyhow::ensure!(
            expected.is_none_or(|expected| expected == &source),
            "history source changed during recovery; refresh the session snapshot"
        );
        let model = SessionReadModel::from_validated(self, read, render)?;
        Ok((source, model))
    }

    #[cfg(test)]
    pub(crate) fn save_read_model(&self, source: &RemoteCacheSource, model: &SessionReadModel) {
        let _ = cache::save_model(self, source, model, None);
    }

    pub(super) fn cached_startup_view(&self) -> Option<(RemoteCacheSource, SessionReadView)> {
        cache::load_startup_view(self)
    }

    pub(super) fn saved_startup_candidate(&self) -> Option<(RemoteCacheSource, SessionReadView)> {
        cache::read_saved_startup_view(self)
    }

    pub(super) fn project_usage_blocking<T>(
        &self,
        project: impl FnOnce(Cow<'_, SessionUsageSnapshot>) -> T,
    ) -> Result<T> {
        match self.fresh_read_usage() {
            Some(FreshUsage::Publishing(usage)) => {
                // The projection retains the report, not the display rows or publication permit.
                return Ok(project(Cow::Borrowed(&usage)));
            }
            Some(FreshUsage::Saved(usage)) => return Ok(project(Cow::Owned(usage))),
            None => {}
        }
        let usage = self.read_current_usage_blocking()?;
        Ok(project(Cow::Owned(usage)))
    }

    /// An open session can reuse its published report while a turn appends to
    /// the journal. A closed session still verifies the saved report's source.
    pub(crate) async fn project_cached_usage<T: Send + 'static>(
        &self,
        last_published: bool,
        project: impl FnOnce(Option<Cow<'_, SessionUsageSnapshot>>) -> T + Send + 'static,
    ) -> Result<T> {
        let store = self.clone();
        Ok(
            tokio::task::spawn_blocking(move || {
                let usage = if last_published {
                    cache::header(&store)
                        .map(|header| FreshUsage::Saved(header.usage))
                        .or_else(|| {
                            store.publishing_transcript(None).map(|pending| {
                                FreshUsage::Publishing(pending.usage.clone())
                            })
                        })
                } else {
                    store.fresh_read_usage()
                };
                match usage {
                    Some(FreshUsage::Publishing(usage)) => project(Some(Cow::Borrowed(&usage))),
                    Some(FreshUsage::Saved(usage)) => project(Some(Cow::Owned(usage))),
                    None => project(None),
                }
            })
            .await?,
        )
    }

    fn fresh_read_usage(&self) -> Option<FreshUsage> {
        if let Some(usage) = self.current_publishing_metadata(|pending| pending.usage.clone()) {
            return Some(FreshUsage::Publishing(usage));
        }
        Some(FreshUsage::Saved(cache::fresh_header(self)?.usage))
    }

    pub(crate) fn fresh_context_summary(&self) -> Option<AppContextHistorySummary> {
        if let Some(summary) =
            self.current_publishing_metadata(|pending| pending.context_summary.clone())
        {
            return Some(summary);
        }
        // Validate every usage entry as on append, but keep only the source
        // and context counts across the live snapshot check.
        let (source, summary) =
            cache::header_for_append(self).map(|header| (header.source, header.context_summary))?;
        (RemoteCacheSource::read(self)? == source).then_some(summary)
    }

    pub(crate) fn saved_transcript_page(
        &self,
        before: Option<usize>,
        revision: Option<&str>,
    ) -> Option<AppTranscriptPage> {
        self.read_saved_transcript_page(before.into(), revision)
            .ok()
            .flatten()
    }

    #[cfg(unix)]
    pub(crate) async fn lock_display_repair(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.handles
            .display_repair
            .get_or_init(Default::default)
            .clone()
            .lock_owned()
            .await
    }

    pub(crate) fn read_saved_transcript_page(
        &self,
        window: crate::core::session_read_cache::TranscriptWindow,
        revision: Option<&str>,
    ) -> Result<Option<AppTranscriptPage>> {
        match self.lookup_saved_transcript_page(window, revision) {
            Some(CachedTranscriptPage::Outside) => {
                anyhow::bail!("history position is outside the requested revision")
            }
            page => Ok(page.and_then(CachedTranscriptPage::into_page)),
        }
    }

    fn lookup_saved_transcript_page(
        &self,
        window: crate::core::session_read_cache::TranscriptWindow,
        revision: Option<&str>,
    ) -> Option<CachedTranscriptPage> {
        if let Some(pending) = self.publishing_transcript(revision)
            && (revision.is_some()
                || PublishingTranscript::revision_is_current(self, &pending.revision)?)
        {
            return Some(pending.page(window));
        }
        cache::transcript_page(self, window, revision, false)
    }

    pub(crate) fn saved_display_page(&self) -> Option<AppTranscriptPage> {
        cache::transcript_page(self, None.into(), None, true)
            .or_else(|| {
                self.publishing_transcript(None)
                    .map(|pending| pending.page(None.into()))
            })
            .and_then(CachedTranscriptPage::into_page)
    }

    pub(crate) fn saved_transcript(&self, revision: &str) -> Option<Vec<AppTranscriptMessage>> {
        if let Some(pending) = self.publishing_transcript(Some(revision)) {
            return Some(pending.rows.copy_range(0..pending.rows.len()));
        }
        cache::load_named_transcript(self, revision)
    }

    pub(crate) fn saved_transcript_summary(&self, revision: &str) -> Option<(usize, TextPreview)> {
        if let Some(pending) = self.publishing_transcript(Some(revision)) {
            return Some((pending.rows.len(), pending.rows.preview()));
        }
        cache::load_named_transcript_summary(self, revision)
    }

    pub(crate) fn saved_transcript_turns(&self, revision: &str) -> Option<AppTranscriptTurns> {
        if let Some(pending) = self.publishing_transcript(Some(revision)) {
            return Some(AppTranscriptTurns {
                revision: pending.revision.clone(),
                total: pending.rows.len(),
                user_rows: pending.rows.user_rows(),
            });
        }
        cache::load_named_transcript_turns(self, revision)
    }

    pub(crate) fn saved_tool_state(&self, name: &str) -> Option<AppLatestToolState> {
        cache::tool_state(self, name)
    }
}

fn display_prefix(
    snapshot: &mut RemoteJournalSnapshot,
    history: &[crate::model_standard::CanonicalMessage],
    fingerprints: Vec<[u8; 32]>,
) -> Result<PrefixIdentities> {
    let mut prefix = snapshot.scan_display_prefix()?;
    prefix.history = history_fingerprints(history, fingerprints)?;
    Ok(prefix)
}

fn history_fingerprints(
    history: &[crate::model_standard::CanonicalMessage],
    mut fingerprints: Vec<[u8; 32]>,
) -> Result<Vec<[u8; 32]>> {
    // Reuse storage, never previous digest values. Even an accepted append
    // is fingerprinted against the final canonical messages.
    fingerprints.clear();
    // One digest per validated row, including mixed and non-paged histories.
    // If the reservation fails, fall back to the usual push growth.
    let _ = fingerprints.try_reserve_exact(history.len());
    for message in history {
        fingerprints.push(crate::core::history_message_sha256(message)?);
    }
    Ok(fingerprints)
}
