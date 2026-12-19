//! Disposable display projections over immutable backend snapshots.
use std::borrow::Cow;

use anyhow::Result;
use proteus_contracts::{
    app_protocol::{
        AppContextHistorySummary, AppLatestToolState, AppSessionSummary, AppTranscriptCursor,
        AppTranscriptMessage, AppTranscriptPage, AppTranscriptTurns,
    },
    contracts::{ConversationSnapshot, StorageResumeState},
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
pub(crate) use committed::{CommittedDisplay, FinishedDisplayCapture, SealedDisplayCapture};
mod prefix;
mod publishing;
use proteus_session_semantics::session_preview::TextPreview;
pub(super) use publishing::PublishingTranscript;
mod startup_history;
mod text_rows;
pub(crate) use cache::RemoteCacheSource;
pub(crate) use prefix::PrefixIdentities;
use startup_history::StartupHistory;
pub(crate) use text_rows::{CompactTextRow, DisplayRows, TranscriptRowRef, transcript_role};

#[cfg(test)]
mod tests;

type Transcript = Vec<AppTranscriptMessage>;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SessionReadModel {
    pub summary: AppSessionSummary,
    pub conversation: ConversationSnapshot,
    pub transcript: Transcript,
    pub usage: SessionUsageSnapshot,
    #[serde(skip)]
    pub(super) prefix: Option<PrefixIdentities>,
}

// None from a lookup is a cache miss. A bad position in a verified revision is not.
type CachedTranscriptPage = Result<AppTranscriptPage, &'static str>;

#[derive(Debug)]
pub(crate) struct SessionReadView {
    pub summary: AppSessionSummary,
    pub revision: u64,
    pub transcript: Transcript,
    pub cursor: Option<AppTranscriptCursor>,
}

impl SessionReadView {
    fn from_page(summary: AppSessionSummary, revision: u64, page: AppTranscriptPage) -> Self {
        Self {
            summary,
            revision,
            transcript: page.messages,
            cursor: Some(AppTranscriptCursor {
                revision: page.revision,
                before: page.start,
                base: page.base,
            }),
        }
    }
}

#[derive(Debug)]
pub(crate) struct SessionTranscriptAppend {
    pub transcript: Transcript,
    pub conversation_appended: usize,
}

impl SessionReadModel {
    fn from_validated(
        store: &RemoteSessionStore,
        read: RemoteValidatedRead,
        render: impl FnOnce(&mut RemoteJournalSnapshot, &[ModelRequestUsage]) -> Result<Transcript>,
    ) -> Result<Self> {
        let (mut snapshot, state) = read.into_parts();
        let transcript = render(&mut snapshot, &state.usage.requests)?;
        Self::from_rows(store, &mut snapshot, state, transcript)
    }

    fn from_rows(
        store: &RemoteSessionStore,
        snapshot: &mut RemoteJournalSnapshot,
        state: StorageResumeState,
        transcript: Transcript,
    ) -> Result<Self> {
        let prefix = display_prefix(snapshot, &state.conversation.messages, Vec::new())?;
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

    fn matches_parts(
        store: &RemoteSessionStore,
        summary: &AppSessionSummary,
        usage_session_id: SessionId,
        message_count: usize,
    ) -> bool {
        cache::summary_matches(&store.descriptor, summary)
            && usage_session_id == store.session_id()
            && summary.message_count == message_count
    }
}

impl RemoteSessionStore {
    pub(super) fn preview_view(
        &self,
        count: usize,
        revision: u64,
        transcript: Transcript,
    ) -> Result<SessionReadView> {
        let summary = cache::summary_with(self, count, || {
            let rows = transcript
                .iter()
                .map(|row| (row.role == "user", row.text.as_str()));
            cache::text_rows_preview(rows)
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
        render: impl FnOnce(&mut RemoteJournalSnapshot, &[ModelRequestUsage]) -> Result<Transcript>,
    ) -> Result<SessionReadView> {
        self.project_startup_view(read, paged, false, |snapshot, requests, _| {
            render(snapshot, requests).map(DisplayRows::Full)
        })
    }

    pub(crate) fn project_startup_view(
        &self,
        read: RemoteValidatedRead,
        paged: bool,
        defer_publication: bool,
        render: impl FnOnce(
            &mut RemoteJournalSnapshot,
            &[ModelRequestUsage],
            &mut dyn FnMut(usize, &mut CompactTextRow),
        ) -> Result<DisplayRows>,
    ) -> Result<SessionReadView> {
        self.project_startup_view_with_receipt(read, paged, defer_publication, render)
            .map(|(view, _)| view)
    }

    pub(crate) fn project_startup_view_with_receipt(
        &self,
        read: RemoteValidatedRead,
        paged: bool,
        defer_publication: bool,
        render: impl FnOnce(
            &mut RemoteJournalSnapshot,
            &[ModelRequestUsage],
            &mut dyn FnMut(usize, &mut CompactTextRow),
        ) -> Result<DisplayRows>,
    ) -> Result<(SessionReadView, Option<RemoteCacheSource>)> {
        #[cfg(feature = "memory-diagnostics")]
        let trace = crate::memory_diagnostics::Scope::new("startup.display.cold");
        let source = RemoteCacheSource::from_cursor(read.cursor());
        let (history, transcript, prefix, summary, revision, context, usage) = {
            let (mut snapshot, state) = read.into_parts();
            let mut history = StartupHistory::prepare(state.conversation.messages, paged);
            #[cfg(feature = "memory-diagnostics")]
            trace.sample("startup.display.history_prepared", &[]);
            // Hash the independent canonical rows before sharing any equal
            // strings. The typed digest scratch can still take each string.
            let fingerprints = (matches!(history, StartupHistory::Plain { .. })
                && snapshot.staged_text_append_rows().is_some()
                && state.usage.requests.is_empty())
            .then(|| history.fingerprints())
            .transpose()?;
            let transcript = render(&mut snapshot, &state.usage.requests, &mut |index, row| {
                if let StartupHistory::Plain { rows, .. } = &mut history
                    && let Some(donor) = rows.get_mut(index)
                {
                    donor.share_matching_text(row);
                }
            })?;
            #[cfg(feature = "memory-diagnostics")]
            trace.sample("startup.display.transcript_rendered", &[]);
            let mut prefix = snapshot.scan_display_prefix()?;
            prefix.history = match fingerprints {
                Some(planned) => planned,
                None => history.fingerprints()?,
            };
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
            && defer_publication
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
                .expect("tail of validated transcript");
            *self.handles.publishing.lock().unwrap() = Some(pending.clone());
            let store = self.clone();
            runtime.spawn_blocking(move || {
                // The foreground scope ends when the initial page is ready, not
                // when the background writer releases its projection.
                #[cfg(feature = "memory-diagnostics")]
                let trace =
                    crate::memory_diagnostics::Scope::new("startup.display.background_publish");
                let saved =
                    projection.save(&store, &source, &pending.usage, pending.rows.for_cache());
                #[cfg(feature = "memory-diagnostics")]
                trace.sample(
                    "startup.display.background_save_returned",
                    &[("saved", usize::from(saved.is_some()))],
                );
                // If the cache filled up or the journal advanced, the old cursor
                // still addresses its immutable rows for the life of the session.
                if saved.is_some() {
                    // The large transcript is still resident. Build the gutter
                    // positions before releasing it so reopening the chat never
                    // has to fetch each archive page just to find user rows.
                    cache::save_turns(&store, &source, &pending.turns());
                    store.handles.publishing.lock().unwrap().take();
                }
                drop(pending);
                crate::release_unused_allocator_pages();
            });
            return Ok((SessionReadView::from_page(summary, revision, page), None));
        }
        #[cfg(feature = "memory-diagnostics")]
        trace.sample("startup.display.cache_publish.begin", &[]);
        let context_summary = projection.context_summary.clone();
        let saved = projection.save(self, &source, &usage, transcript.for_cache());
        // A send can advance the journal between opening the snapshot and
        // saving its index. Serve that immutable revision to scrolling clients
        // under the same memory budget as deferred publication, never as HEAD.
        if saved.is_none()
            && paged
            && defer_publication
            && self.has_live_display_writer()
            && transcript.len() > proteus_contracts::app_protocol::HISTORY_PAGE_ROWS
            && let Some((permit, key)) = publishing::reserve(&source)
        {
            let pending = std::sync::Arc::new(PublishingTranscript::new(
                key,
                transcript,
                context_summary,
                usage,
                permit,
            ));
            let page = pending
                .page(None.into())
                .expect("tail of validated transcript");
            *self.handles.publishing.lock().unwrap() = Some(pending);
            return Ok((SessionReadView::from_page(summary, revision, page), None));
        }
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
        Ok(match page {
            Some(page) => (
                SessionReadView::from_page(summary, revision, page),
                saved.is_some().then_some(source),
            ),
            None => (
                SessionReadView {
                    summary,
                    revision,
                    transcript: transcript.into_full(),
                    cursor: None,
                },
                None,
            ),
        })
    }

    #[cfg(test)]
    pub(crate) fn fresh_read_model(&self) -> Option<SessionReadModel> {
        cache::load_model(self)
    }

    pub(crate) fn fresh_read_conversation(&self) -> Option<ConversationSnapshot> {
        cache::load_conversation(self)
    }

    pub(crate) fn fresh_read_transcript(&self) -> Option<Transcript> {
        cache::load_transcript(self)
    }

    /// On a miss discard all rows already visited, including on late corruption.
    pub(crate) fn visit_cached_transcript(
        &self,
        revision: Option<&str>,
        visit: impl FnMut(TranscriptRowRef<'_>),
    ) -> Option<()> {
        if let Some(revision) = revision {
            return cache::NamedTranscript::read(self, revision)?.visit(visit);
        }
        cache::visit_transcript(self, visit)
    }

    /// Keep the refreshed display rows, usage and source inside the store.
    /// A cache hit returns only the conversation; a rebuild can also return
    /// the exact context counts published for those messages.
    pub(crate) fn read_conversation_and_summary(
        &self,
        render: impl FnOnce(&mut RemoteJournalSnapshot, &[ModelRequestUsage]) -> Result<Transcript>,
    ) -> Result<(ConversationSnapshot, Option<AppContextHistorySummary>)> {
        if let Some(conversation) = self.fresh_read_conversation() {
            return Ok((conversation, None));
        }
        let (model, published_context) = self.project_read_model(render)?;
        Ok((model.conversation, published_context))
    }

    /// A transcript-only caller can let publication consume the unused
    /// canonical buffers without changing how the source is validated.
    pub(crate) fn project_sourced_transcript(
        &self,
        expected: Option<&RemoteCacheSource>,
        render: impl FnOnce(&mut RemoteJournalSnapshot, &[ModelRequestUsage]) -> Result<Transcript>,
    ) -> Result<(RemoteCacheSource, Transcript)> {
        let (source, model) = self.prepare_sourced_read_model(expected, render)?;
        let (view, _) = cache::save_owned_view(self, &source, model, None);
        Ok((source, view.transcript))
    }

    pub(crate) fn project_read_model(
        &self,
        render: impl FnOnce(&mut RemoteJournalSnapshot, &[ModelRequestUsage]) -> Result<Transcript>,
    ) -> Result<(SessionReadModel, Option<AppContextHistorySummary>)> {
        let (source, model) = self.prepare_sourced_read_model(None, render)?;
        let published_context = cache::save_model(self, &source, &model, None);
        Ok((model, published_context))
    }

    fn prepare_sourced_read_model(
        &self,
        expected: Option<&RemoteCacheSource>,
        render: impl FnOnce(&mut RemoteJournalSnapshot, &[ModelRequestUsage]) -> Result<Transcript>,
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

    #[cfg(unix)]
    pub(crate) fn current_startup_receipt_view(
        &self,
        expected: &RemoteCacheSource,
    ) -> Option<SessionReadView> {
        cache::load_startup_receipt_view(self, expected)
    }

    pub(super) fn cached_startup_view(&self) -> Option<(RemoteCacheSource, SessionReadView)> {
        cache::load_startup_view(self)
    }

    pub(super) fn saved_startup_candidate(&self) -> Option<(RemoteCacheSource, SessionReadView)> {
        cache::read_saved_startup_view(self)
    }

    pub(crate) async fn project_usage<T: Send + 'static>(
        self,
        project: impl FnOnce(Cow<'_, SessionUsageSnapshot>) -> T + Send + 'static,
    ) -> Result<T> {
        tokio::task::spawn_blocking(move || {
            if self.has_live_display_writer() {
                return Ok(project(Cow::Owned(self.read_current_usage_blocking()?)));
            }
            self.with_cached_usage(false, |cached| {
                let usage = match cached {
                    Some(usage) => usage,
                    None => Cow::Owned(self.read_current_usage_blocking()?),
                };
                Ok(project(usage))
            })
        })
        .await?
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
            tokio::task::spawn_blocking(move || store.with_cached_usage(last_published, project))
                .await?,
        )
    }

    fn with_cached_usage<T>(
        &self,
        last_published: bool,
        project: impl FnOnce(Option<Cow<'_, SessionUsageSnapshot>>) -> T,
    ) -> T {
        // Keep only the report, not the display rows or publication permit, through projection.
        let publishing = if last_published {
            if let Some(usage) = cache::header(self).map(|header| header.usage) {
                return project(Some(Cow::Owned(usage)));
            }
            self.publishing_transcript(None)
                .map(|pending| pending.usage.clone())
        } else {
            self.current_publishing_metadata(|pending| pending.usage.clone())
        };
        project(match publishing.as_deref() {
            Some(usage) => Some(Cow::Borrowed(usage)),
            None if last_published => None,
            None => cache::fresh_header(self).map(|header| Cow::Owned(header.usage)),
        })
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
        source.display_is_current(self).then_some(summary)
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
        self.lookup_saved_transcript_page(window, revision)
            .transpose()
            .map_err(anyhow::Error::msg)
    }

    fn lookup_saved_transcript_page(
        &self,
        window: crate::core::session_read_cache::TranscriptWindow,
        revision: Option<&str>,
    ) -> Option<CachedTranscriptPage> {
        if let Some(revision) = revision {
            return cache::NamedTranscript::read(self, revision)?.page(window);
        }
        if let Some(pending) = self.publishing_transcript(None)
            && PublishingTranscript::revision_is_current(self, &pending.revision)?
        {
            return Some(pending.page(window));
        }
        cache::latest_transcript_page(self, window, false)
    }

    pub(crate) fn saved_display_page(&self) -> Option<AppTranscriptPage> {
        cache::latest_transcript_page(self, None.into(), true)
            .or_else(|| {
                self.publishing_transcript(None)
                    .map(|pending| pending.page(None.into()))
            })
            .and_then(Result::ok)
    }

    pub(crate) fn saved_transcript(&self, revision: &str) -> Option<Vec<AppTranscriptMessage>> {
        cache::NamedTranscript::read(self, revision)?.rows()
    }

    pub(crate) fn saved_transcript_summary(&self, revision: &str) -> Option<(usize, TextPreview)> {
        cache::NamedTranscript::read(self, revision)?.summary()
    }

    pub(crate) fn saved_transcript_turns(&self, revision: &str) -> Option<AppTranscriptTurns> {
        cache::NamedTranscript::read(self, revision)?.turns()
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
