//! Disposable display projections over immutable backend snapshots.
use std::borrow::Cow;

use anyhow::Result;
use proteus_contracts::{
    app_protocol::{
        AppContextHistorySummary, AppLatestToolState, AppSessionSummary, AppTranscriptCursor,
        AppTranscriptMessage, AppTranscriptPage, AppTranscriptTurns,
    },
    contracts::{ConversationSnapshot, StorageResumeState, UsageSummary, UsageSummaryQuery},
    domain::{ModelRequestUsage, SessionId, SessionUsageSnapshot},
    model_standard::CanonicalMessage,
};
use serde::{Deserialize, Serialize};

use super::{
    RemoteSessionStore,
    snapshot::{RemoteJournalSnapshot, RemoteValidatedRead},
};

mod cache;
mod committed;
mod context_counts;
pub(super) use context_counts::ContextCountMemo;
mod incremental;
pub(crate) use committed::{CommittedDisplay, SealedDisplayCapture};
mod prefix;
mod publishing;
use proteus_session_semantics::session_preview::TextPreview;
pub(crate) use publishing::PendingRows;
pub(super) use publishing::PublishingTranscript;
mod startup_history;
mod text_rows;
pub(crate) use cache::RemoteCacheSource;
pub(crate) use prefix::PrefixIdentities;
use startup_history::StartupHistory;
pub(crate) use text_rows::{
    CompactTextRow, DisplayRows, TranscriptRowRef, WIDE_TEXT_BYTES, full_transcript_row_bytes,
    transcript_role,
};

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
    /// Number of leading rows also present in the named revision. A suffix
    /// appended after a failed cache write is not part of that revision.
    pub archived_rows: usize,
}

/// The previous display format has compatible rows, not a usable revision.
/// Only an exact storage match can show those rows, and only provisionally.
pub(super) enum StartupTail {
    Current(SessionReadView),
    Preview(SessionReadView),
}

impl SessionReadView {
    fn from_page(summary: AppSessionSummary, revision: u64, page: AppTranscriptPage) -> Self {
        Self {
            summary,
            revision,
            archived_rows: if page.start > 0 {
                page.messages.len()
            } else {
                0
            },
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
            archived_rows: 0,
        })
    }

    pub(super) fn project_validated_view(
        &self,
        read: RemoteValidatedRead,
        paged: bool,
        render: impl FnOnce(&mut RemoteJournalSnapshot, &[ModelRequestUsage]) -> Result<Transcript>,
    ) -> Result<SessionReadView> {
        self.project_startup_view(read, paged, false, |snapshot, requests, _, _| {
            render(snapshot, requests)
                .map(DisplayRows::Full)
                .map(PendingRows::Memory)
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
            &[CanonicalMessage],
        ) -> Result<PendingRows>,
    ) -> Result<SessionReadView> {
        self.project_startup_view_with_receipt(read, paged, defer_publication, None.into(), render)
            .map(|(view, _)| view)
    }

    pub(crate) fn project_startup_view_with_receipt(
        &self,
        read: RemoteValidatedRead,
        paged: bool,
        defer_publication: bool,
        window: crate::core::session_read_cache::TranscriptWindow,
        render: impl FnOnce(
            &mut RemoteJournalSnapshot,
            &[ModelRequestUsage],
            &mut dyn FnMut(usize, &mut CompactTextRow),
            &[CanonicalMessage],
        ) -> Result<PendingRows>,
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
            let (plain, candidates) = match &mut history {
                StartupHistory::Plain { rows, .. } => (rows.as_mut_slice(), &[][..]),
                StartupHistory::Full(rows) => (&mut [][..], rows.as_slice()),
            };
            let transcript = render(
                &mut snapshot,
                &state.usage.requests,
                &mut |index, row| {
                    if let Some(donor) = plain.get_mut(index) {
                        donor.share_matching_text(row);
                    }
                },
                if paged { candidates } else { &[] },
            )?;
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
        let mut projection = cache::StartupProjection {
            summary: summary.clone(),
            revision,
            context_summary: history.context_summary(),
            history,
            context,
            prefix: Some(prefix),
        };
        if paged
            && defer_publication
            && let Some((runtime, reservation)) = publishing::admit(&transcript, &source)
        {
            let pending = std::sync::Arc::new(PublishingTranscript::new(
                reservation,
                transcript,
                projection.context_summary.clone(),
                usage,
                projection.prefix.take(),
            ));
            let page = pending.page(window).map_err(anyhow::Error::msg)?;
            *self.handles.publishing.lock().unwrap() = Some(pending.clone());
            let store = self.clone();
            runtime.spawn_blocking(move || {
                // The foreground scope ends when the initial page is ready, not
                // when the background writer releases its projection.
                #[cfg(feature = "memory-diagnostics")]
                let trace =
                    crate::memory_diagnostics::Scope::new("startup.display.background_publish");
                let saved = projection.save(
                    &store,
                    &source,
                    &pending.usage,
                    pending.rows.for_cache(),
                    Some(&pending),
                );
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
        let saved = projection.save(self, &source, &usage, transcript.for_cache(), None);
        // A send can advance the journal between opening the snapshot and
        // saving its index. Serve that immutable revision to scrolling clients
        // under the same memory budget as deferred publication, never as HEAD.
        if saved.is_none()
            && paged
            && defer_publication
            && self.has_live_display_writer()
            && transcript.len() > proteus_contracts::app_protocol::HISTORY_PAGE_ROWS
            && let Some(reservation) = publishing::pin(&transcript, &source)
        {
            let pending = std::sync::Arc::new(PublishingTranscript::new(
                reservation,
                transcript,
                context_summary,
                usage,
                None,
            ));
            let page = pending.page(window).map_err(anyhow::Error::msg)?;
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
            source.revision().and_then(|revision| {
                self.read_saved_transcript_page(window, Some(&revision))
                    .ok()
                    .flatten()
            })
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
                    transcript: transcript.into_full()?,
                    cursor: None,
                    archived_rows: 0,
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

    /// Project typed rows from the checked cache without assembling another
    /// complete conversation vector. An incomplete read invalidates the result.
    pub(crate) fn project_cached_conversation<T>(
        &self,
        project: impl FnOnce(
            u64,
            &[proteus_contracts::contracts::ModelContextObservation],
            &dyn Fn(&mut dyn FnMut(CanonicalMessage)) -> Option<()>,
        ) -> T,
    ) -> Option<T> {
        cache::project_conversation(self, project)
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

    pub(crate) fn cached_startup_view(&self) -> Option<(RemoteCacheSource, SessionReadView)> {
        cache::load_startup_view(self)
    }

    pub(super) fn saved_startup_candidate(&self) -> Option<(RemoteCacheSource, StartupTail)> {
        cache::read_startup_candidate(self)
    }

    pub(crate) async fn project_usage<T: Send + 'static>(
        self,
        project: impl FnOnce(Cow<'_, SessionUsageSnapshot>) -> T + Send + 'static,
    ) -> Result<T> {
        tokio::task::spawn_blocking(move || self.with_current_usage(|usage, _| project(usage)))
            .await?
    }

    /// Summary polls may reuse only a projection of this exact journal source.
    /// A response can finish an exchange without changing the request count.
    pub(crate) fn project_usage_if_changed(
        &self,
        previous: Option<&str>,
        cached: Option<&RemoteCacheSource>,
        query: &UsageSummaryQuery,
    ) -> Result<(RemoteCacheSource, Option<UsageSummary>)> {
        let unchanged = |source: &RemoteCacheSource| {
            cached == Some(source)
                || previous.is_some_and(|tag| source.revision().as_deref() == Some(tag))
        };
        let compact = self.service.supports_usage_summary();
        // A stale display probe returns actual transcript rows. During an
        // active turn use the writer's pin directly, including for conditional
        // reads. In idle sessions the display proof still avoids cold replay.
        if let Some(source) = cached
            && (!compact || !self.has_live_display_writer())
            && source.snapshot.session == self.descriptor.session
            && source.confirmed_display(self)
        {
            return Ok((source.clone(), None));
        }
        if compact {
            // A display header also embeds the full ledger. Do not read it for
            // a small summary, even if the caller has no conditional token.
            return self.read_usage_summary_blocking(query, unchanged);
        }
        // A legacy backend has not agreed to the compact response shape.
        if self.has_live_display_writer() {
            // Avoid turning a concurrent append into a historical usage replay.
            let (usage, source) = self.read_current_usage_blocking()?;
            let result = (!unchanged(&source)).then(|| query.summarize(&usage.requests));
            return Ok((source, result));
        }

        // A cold request can often use the published header without a snapshot.
        // On a failed confirmation, don't probe the same source a second time.
        let probe_header = self.service.supports_display_tail();
        let header = probe_header.then(|| cache::header(self)).flatten();
        if let Some(header) = &header
            && cached != Some(&header.source)
            && header.source.confirmed_display(self)
        {
            let source = &header.source;
            let result = (!unchanged(source)).then(|| query.summarize(&header.usage.requests));
            return Ok((source.clone(), result));
        }

        // Pin once, even on a stale HEAD. This idle read needs no writer lock:
        // both the ledger and its stamp come from the same immutable prefix.
        let snapshot = self.snapshot()?;
        let source = RemoteCacheSource::from_cursor(snapshot.cursor());
        if unchanged(&source) {
            return Ok((source, None));
        }
        let revision = source.revision();
        if let Some(tag) = revision.as_deref()
            && let Some(pending) = self.publishing_transcript(Some(tag))
        {
            let totals = query.summarize(&pending.usage.requests);
            return Ok((source, Some(totals)));
        }
        let header = if probe_header {
            header
        } else {
            cache::header(self)
        };
        let usage = match header {
            Some(header) if header.source == source => header.usage,
            _ => {
                let request = super::Request::ReadUsage {
                    snapshot: snapshot.descriptor().clone(),
                };
                let response = self.request(request.clone())?;
                request.validate_response(&response)?;
                let super::Response::Usage { usage } = response else {
                    anyhow::bail!("storage returned an unexpected usage response")
                };
                usage
            }
        };
        drop(snapshot);
        Ok((source, Some(query.summarize(&usage.requests))))
    }

    fn with_current_usage<T>(
        &self,
        project: impl FnOnce(Cow<'_, SessionUsageSnapshot>, Option<String>) -> T,
    ) -> Result<T> {
        let current = |cached: Option<Cow<'_, SessionUsageSnapshot>>, revision: Option<String>| {
            match cached {
                Some(usage) => Ok(project(usage, revision)),
                None => {
                    let (usage, source) = self.read_current_usage_blocking()?;
                    Ok(project(Cow::Owned(usage), source.revision()))
                }
            }
        };
        if self.has_live_display_writer() {
            current(None, None)
        } else {
            self.with_cached_usage(false, current)
        }
    }

    /// An open session can reuse its published report while a turn appends to
    /// the journal. A closed session still verifies the saved report's source.
    pub(crate) async fn project_cached_usage<T: Send + 'static>(
        &self,
        last_published: bool,
        project: impl FnOnce(Option<Cow<'_, SessionUsageSnapshot>>) -> T + Send + 'static,
    ) -> Result<T> {
        let store = self.clone();
        Ok(tokio::task::spawn_blocking(move || {
            store.with_cached_usage(last_published, |usage, _| project(usage))
        })
        .await?)
    }

    pub(crate) async fn project_cached_latest_usage<T: Send + 'static>(
        self,
        last_published: bool,
        model: Option<(String, String)>,
        project: impl FnOnce(Option<Cow<'_, SessionUsageSnapshot>>) -> T + Send + 'static,
    ) -> Result<T> {
        Ok(tokio::task::spawn_blocking(move || {
            self.with_cached_usage_header(
                last_published,
                |store, published| {
                    let model = model.as_ref().map(|(p, m)| (p.as_str(), m.as_str()));
                    cache::latest_usage_header(store, published, model)
                },
                |usage, _| project(usage),
            )
        })
        .await?)
    }

    fn with_cached_usage<T>(
        &self,
        last_published: bool,
        project: impl FnOnce(Option<Cow<'_, SessionUsageSnapshot>>, Option<String>) -> T,
    ) -> T {
        self.with_cached_usage_header(
            last_published,
            |store, published| {
                if published {
                    cache::header(store)
                } else {
                    cache::fresh_header(store)
                }
            },
            project,
        )
    }

    fn with_cached_usage_header<T>(
        &self,
        last_published: bool,
        read_header: impl FnOnce(&Self, bool) -> Option<cache::Header>,
        project: impl FnOnce(Option<Cow<'_, SessionUsageSnapshot>>, Option<String>) -> T,
    ) -> T {
        // Do not retain display rows or a publication permit through projection.
        if last_published {
            let saved = read_header(self, true).map(|h| h.usage);
            if let Some(usage) = saved {
                return project(Some(Cow::Owned(usage)), None);
            }
            let pending = self.publishing_transcript(None).map(|p| p.usage.clone());
            return project(pending.as_deref().map(Cow::Borrowed), None);
        }
        if let Some((usage, revision)) =
            self.current_publishing_metadata(|p| (p.usage.clone(), p.revision.clone()))
        {
            return project(Some(Cow::Borrowed(&usage)), Some(revision));
        }
        match read_header(self, false) {
            Some(header) => project(Some(Cow::Owned(header.usage)), header.source.revision()),
            None => project(None, None),
        }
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

    #[cfg(test)]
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
