//! Immutable content pages with a source-bound header published last.
use std::{
    borrow::{Borrow, Cow},
    cell::Cell,
    collections::BTreeMap,
    sync::Arc,
};

use anyhow::{Result, bail, ensure};
use proteus_contracts::{
    app_protocol::{AppLatestToolState, AppToolState, AppTranscriptBase},
    contracts::{
        ModelContextObservation, SessionStorageRequest as Request,
        SessionStorageResponse as Response, StorageSessionDescriptor, StorageSnapshot,
    },
    model_standard::{CanonicalMessage, MessageRole},
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

use super::super::StorageService;
use super::super::plain_history::PlainHistoryMessage;
use super::publishing::{PendingRows, Staged};
use super::*;
use crate::core::session_store::remote::snapshot::RemoteJournalCursor;
pub(super) use proteus_session_semantics::session_preview::canonical as session_preview;

// Rebuild older projections to split journal usage at steering boundaries.
const FORMAT: u32 = 4;
pub(super) const PAGE_ROWS: usize = 50;
const HEAD: &str = "display-view-v2-head";
const PREFIX: &str = "display-view-v2-prefix";
const LEGACY_CATALOG_HEAD: &str = "display-view-v1-head";

mod pages;
#[cfg(test)]
pub(super) use pages::append_section;
pub(super) use pages::{
    Section, append_transcript, extend_known_section, read_section, visit_section, write_section,
    write_transcript,
};
use pages::{valid_section, write_transcript_iter};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RemoteCacheSource {
    pub(crate) snapshot: StorageSnapshot,
}

impl PartialEq for RemoteCacheSource {
    fn eq(&self, other: &Self) -> bool {
        self.matches_snapshot_source(&other.snapshot)
    }
}
impl Eq for RemoteCacheSource {}

impl RemoteCacheSource {
    pub(in crate::core::session_store::remote) fn matches_snapshot_source(
        &self,
        snapshot: &StorageSnapshot,
    ) -> bool {
        self.snapshot.session == snapshot.session
            && self.snapshot.revision == snapshot.revision
            && self.snapshot.content_sha256 == snapshot.content_sha256
    }

    // Display checks cannot supply a snapshot handle for execution or writes.
    pub(super) fn confirmed_display(&self, store: &RemoteSessionStore) -> bool {
        if !store.service.supports_display_tail() {
            return false;
        }
        store
            .read_display_tail(Some(self.snapshot.clone()))
            .is_ok_and(|(_, source_matches)| source_matches)
    }

    pub(super) fn display_is_current(&self, store: &RemoteSessionStore) -> bool {
        self.confirmed_display(store) || Self::read(store).as_ref() == Some(self)
    }

    pub(crate) fn read(store: &RemoteSessionStore) -> Option<Self> {
        Self::try_read(store).ok()
    }
    pub(crate) fn try_read(store: &RemoteSessionStore) -> Result<Self> {
        Ok(Self {
            snapshot: store.journal_snapshot()?,
        })
    }
    pub(crate) fn from_cursor(cursor: RemoteJournalCursor) -> Self {
        Self {
            snapshot: cursor.snapshot,
        }
    }
    pub(crate) fn revision(&self) -> Option<String> {
        hash(
            &serde_json::to_value((
                &self.snapshot.session,
                self.snapshot.revision,
                &self.snapshot.content_sha256,
                FORMAT,
            ))
            .ok()?,
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
// Reads own the usage report. A save can serialize the already available report.
pub(super) struct Header<U = SessionUsageSnapshot> {
    pub(super) format: u32,
    pub(super) source: RemoteCacheSource,
    pub(super) summary: AppSessionSummary,
    pub(super) revision: u64,
    pub(super) usage: U,
    pub(super) context_summary: AppContextHistorySummary,
    pub(super) conversation: Section,
    pub(super) transcript: Section,
    pub(super) context: Section,
    pub(super) cursor: Option<RemoteJournalCursor>,
    pub(super) base: Option<AppTranscriptBase>,
    pub(super) tools: BTreeMap<String, String>,
    #[serde(default)]
    pub(super) prefix: Option<String>,
}

impl<U> Header<U> {
    /// Retain the validated header sections while replacing their usage owner.
    pub(super) fn with_usage<V>(self, usage: V) -> Header<V> {
        Header {
            format: self.format,
            source: self.source,
            summary: self.summary,
            revision: self.revision,
            usage,
            context_summary: self.context_summary,
            conversation: self.conversation,
            transcript: self.transcript,
            context: self.context,
            cursor: self.cursor,
            base: self.base,
            tools: self.tools,
            prefix: self.prefix,
        }
    }
}

fn hash(value: &Value) -> Option<String> {
    proteus_contracts::contracts::storage_value_etag(value).ok()
}

fn read_value(store: &RemoteSessionStore, key: &str) -> Option<Value> {
    match store
        .request(Request::ReadCache {
            session: store.descriptor.session.clone(),
            key: key.to_owned(),
            source: None,
        })
        .ok()?
    {
        Response::Metadata {
            document: Some(document),
        } => Some(document.value),
        _ => None,
    }
}

/// Bind display metadata to the observed locator without claiming freshness.
pub(super) fn summary_matches(
    descriptor: &StorageSessionDescriptor,
    summary: &AppSessionSummary,
) -> bool {
    summary.session_id == descriptor.session.session_id
        && summary.parent_session_id == descriptor.parent_session_id
        && descriptor.local_path.as_deref() == Some(summary.session_dir.as_path())
        && summary.workspace_path == descriptor.workspace_path
}

impl RemoteSessionStore {
    /// A sidebar hint may lag behind an append. Only the candidate descriptor
    /// supplies identity, location and ordering for this metadata-only view.
    pub(in crate::core::session_store::remote) fn catalog_hint(
        service: &StorageService,
        descriptor: &StorageSessionDescriptor,
    ) -> Option<(usize, Option<String>)> {
        #[derive(Deserialize)]
        struct CatalogHeader {
            format: u32,
            source: RemoteCacheSource,
            summary: AppSessionSummary,
        }

        // The sidebar fields are unchanged across these formats. Transcript
        // readers still require the current header and its current sections.
        [(HEAD, 2..=FORMAT), (LEGACY_CATALOG_HEAD, 1..=1)]
            .into_iter()
            .find_map(|(key, supported_formats)| {
                let Response::Metadata {
                    document: Some(document),
                } = service
                    .execute_blocking(Request::ReadCache {
                        session: descriptor.session.clone(),
                        key: key.to_owned(),
                        source: None,
                    })
                    .ok()?
                else {
                    return None;
                };
                let CatalogHeader {
                    format,
                    source,
                    summary,
                } = serde_json::from_value(document.value).ok()?;
                (supported_formats.contains(&format)
                    && source.snapshot.session == descriptor.session
                    && summary_matches(descriptor, &summary))
                .then_some((summary.message_count, summary.preview))
            })
    }
}

fn write_value(
    store: &RemoteSessionStore,
    source: &RemoteCacheSource,
    key: &str,
    value: Value,
) -> Option<()> {
    match store
        .request(Request::WriteCache {
            session: store.descriptor.session.clone(),
            key: key.to_owned(),
            source: source.snapshot.clone(),
            value,
        })
        .ok()?
    {
        Response::CacheWritten { etag: Some(_) } => Some(()),
        _ => None,
    }
}

pub(super) fn read_content<T: DeserializeOwned>(
    store: &RemoteSessionStore,
    expected: &str,
) -> Option<T> {
    serde_json::from_value(read_content_value(store, expected)?).ok()
}

fn read_content_value(store: &RemoteSessionStore, expected: &str) -> Option<Value> {
    read_content_value_with_hint(store, expected, None)
}

fn read_content_value_with_hint(
    store: &RemoteSessionStore,
    expected: &str,
    raw_len_hint: Option<usize>,
) -> Option<Value> {
    let value = pages::decode_singleton(
        read_value(store, &format!("display-data-{expected}"))?,
        raw_len_hint,
    )?;
    (hash(&value).as_deref() == Some(expected)).then_some(value)
}

pub(super) fn read_prefix(store: &RemoteSessionStore, expected: &str) -> Option<PrefixIdentities> {
    let value = read_value(store, PREFIX)?;
    (hash(&value).as_deref() == Some(expected)).then_some(())?;
    PrefixIdentities::decode_cache(value)
}

pub(super) fn write_prefix(
    store: &RemoteSessionStore,
    source: &RemoteCacheSource,
    prefix: &PrefixIdentities,
) -> Option<String> {
    // Only the latest projection appends to this index. Keep one copy even
    // when old revisions still serve their immutable display pages.
    write_prefix_value(store, source, prefix.encode_cache()?.into_bounded_value()?)
}

fn write_prefix_value(
    store: &RemoteSessionStore,
    source: &RemoteCacheSource,
    value: Value,
) -> Option<String> {
    let digest = hash(&value)?;
    write_value(store, source, PREFIX, value)?;
    Some(digest)
}

fn bounded_value(value: &impl Serialize) -> Option<Value> {
    // Reject oversized groups before building an owned Value copy. The common
    // path serializes at most one display page; larger caches remain misses.
    crate::json_size::encoded_len(
        value,
        proteus_contracts::contracts::SESSION_STORAGE_MAX_CACHE_BYTES,
    )?;
    serde_json::to_value(value).ok()
}

pub(super) fn write_content<T: Serialize>(
    store: &RemoteSessionStore,
    source: &RemoteCacheSource,
    value: &T,
) -> Option<String> {
    let value = bounded_value(value)?;
    let digest = hash(&value)?;
    write_content_value(store, source, &digest, value)?;
    Some(digest)
}

fn write_content_value(
    store: &RemoteSessionStore,
    source: &RemoteCacheSource,
    digest: &str,
    value: Value,
) -> Option<()> {
    let key = format!("display-data-{digest}");
    // Unchanged payload pages remain in the backend; only new content is sent.
    if read_content_value(store, digest).is_some() {
        return Some(());
    }
    write_value(store, source, &key, value)
}

fn matches<U: Borrow<SessionUsageSnapshot>>(
    store: &RemoteSessionStore,
    header: &Header<U>,
) -> bool {
    header.format == FORMAT && matches_contents(store, header)
}

fn matches_contents<U: Borrow<SessionUsageSnapshot>>(
    store: &RemoteSessionStore,
    header: &Header<U>,
) -> bool {
    header.source.snapshot.session == store.descriptor.session
        && summary_matches(&store.descriptor, &header.summary)
        && header.summary.message_count == header.conversation.rows
        && header.revision == header.source.snapshot.revision.history_revision
        && header.usage.borrow().session_id == store.session_id()
        && [&header.conversation, &header.transcript, &header.context]
            .into_iter()
            .all(valid_section)
        && header.tools.len() <= 16_384
}

// Paging may use a section without rescanning it, but only after the
// complete source and section checks on this owned, immutable header.
struct CheckedHeader<U = SessionUsageSnapshot>(Header<U>);

struct CheckedSection<'a>(&'a Section);

impl CheckedHeader {
    fn read(store: &RemoteSessionStore, key: &str) -> Option<Self> {
        let header = serde_json::from_value(read_value(store, key)?).ok()?;
        matches(store, &header).then_some(Self(header))
    }
}

impl<U> CheckedHeader<U> {
    fn conversation(&self) -> CheckedSection<'_> {
        CheckedSection(&self.0.conversation)
    }

    fn transcript(&self) -> CheckedSection<'_> {
        CheckedSection(&self.0.transcript)
    }

    fn context(&self) -> CheckedSection<'_> {
        CheckedSection(&self.0.context)
    }

    // The checked header already binds these immutable sections to the
    // handle. Decoding supplies the row count; the source can have advanced.
    fn confirm_read(&self, store: &RemoteSessionStore, message_count: usize) -> bool {
        self.0.summary.message_count == message_count && self.0.source.display_is_current(store)
    }
}

pub(super) fn header(store: &RemoteSessionStore) -> Option<Header> {
    CheckedHeader::read(store, HEAD).map(|checked| checked.0)
}

pub(super) fn latest_usage_header(
    store: &RemoteSessionStore,
    last_published: bool,
    model: Option<(&str, &str)>,
) -> Option<Header> {
    let header = decode_latest_usage_header(read_value(store, HEAD)?, model).ok()?;
    (matches(store, &header) && (last_published || header.source.display_is_current(store)))
        .then_some(header)
}

fn decode_latest_usage_header(
    mut value: Value,
    model: Option<(&str, &str)>,
) -> serde_json::Result<Header> {
    use proteus_contracts::{contracts::ModelCallOrigin, domain::ModelUsageStatus};

    let mut latest = None;
    if let Some(Value::Array(rows)) = value
        .get_mut("usage")
        .and_then(|usage| usage.get_mut("requests"))
    {
        // Validate every row, even after finding a winner. The surrounding
        // header still uses its ordinary decoder and all source/shape checks.
        // Keep the last row on equal finish timestamps.
        let mut latest_finish = None;
        for raw in std::mem::take(rows) {
            let row: ModelRequestUsage = serde_json::from_value(raw)?;
            if row.origin == ModelCallOrigin::Direct
                && row.status == ModelUsageStatus::Completed
                && let Some(finish) = row.finished_at_ms
                && latest_finish.is_none_or(|previous| finish >= previous)
                && model.is_none_or(|(provider, model)| {
                    row.model.provider == provider && row.model.model == model
                })
            {
                latest_finish = Some(finish);
                latest = Some(row);
            }
        }
    }
    // Other encodings retain the old decoder and projection path.
    let mut header: Header = serde_json::from_value(value)?;
    if let Some(row) = latest {
        header.usage.requests.push(row);
    }
    Ok(header)
}

/// Append writers replace usage; display readers only need its validated identity.
fn checked_header_without_ledger(
    store: &RemoteSessionStore,
    key: &str,
) -> Option<CheckedHeader<SessionId>> {
    check_without_ledger(store, read_value(store, key)?)
}

fn check_without_ledger(
    store: &RemoteSessionStore,
    value: Value,
) -> Option<CheckedHeader<SessionId>> {
    let header = decode_without_ledger(store, value)?;
    (header.format == FORMAT).then_some(CheckedHeader(header))
}

fn decode_without_ledger(
    store: &RemoteSessionStore,
    mut value: Value,
) -> Option<Header<SessionId>> {
    if let Some(Value::Array(rows)) = value
        .get_mut("usage")
        .and_then(|usage| usage.get_mut("requests"))
    {
        // Leave the field present as an empty array. The existing header reader
        // still validates the surrounding schema and usage identity. Non-object
        // encodings fall through to the same full decoder.
        for row in std::mem::take(rows) {
            let _: proteus_contracts::domain::ModelRequestUsage =
                serde_json::from_value(row).ok()?;
        }
    }
    let header: Header = serde_json::from_value(value).ok()?;
    if !matches_contents(store, &header) {
        return None;
    }
    let usage_id = header.usage.session_id;
    Some(header.with_usage(usage_id))
}

pub(super) fn header_for_append(store: &RemoteSessionStore) -> Option<Header<()>> {
    Some(checked_header_without_ledger(store, HEAD)?.0.with_usage(()))
}

#[cfg(test)]
pub(super) fn header_at_revision(
    store: &RemoteSessionStore,
    revision: &str,
) -> Option<Header<SessionId>> {
    checked_header_at_revision(store, revision).map(|(checked, _)| checked.0)
}

fn checked_header_at_revision(
    store: &RemoteSessionStore,
    revision: &str,
) -> Option<(CheckedHeader<SessionId>, String)> {
    if revision.len() != 64 || !revision.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    // The named copy can be evicted separately from HEAD. Both were published
    // from the same manifest; accept HEAD only for the exact requested source.
    let value = read_value(store, &format!("display-revision-{revision}"))
        .or_else(|| read_value(store, HEAD))?;
    let header = check_without_ledger(store, value)?;
    let verified_revision = header.0.source.revision()?;
    (verified_revision == revision).then_some((header, verified_revision))
}

pub(super) fn fresh_header(store: &RemoteSessionStore) -> Option<Header> {
    fresh_checked_header(store).map(|checked| checked.0)
}

fn fresh_checked_header(store: &RemoteSessionStore) -> Option<CheckedHeader> {
    let checked = CheckedHeader::read(store, HEAD)?;
    (checked.0.source.display_is_current(store)).then_some(checked)
}

pub(super) fn publish<U: Borrow<SessionUsageSnapshot> + Serialize>(
    store: &RemoteSessionStore,
    header: &Header<U>,
) -> Option<()> {
    if !matches(store, header) {
        return None;
    }
    let revision = header.source.revision()?;
    write_value(
        store,
        &header.source,
        &format!("display-revision-{revision}"),
        serde_json::to_value(header).ok()?,
    )?;
    // Readers only use sections referenced by the final committed header.
    write_value(
        store,
        &header.source,
        HEAD,
        serde_json::to_value(header).ok()?,
    )?;
    if store.service.supports_display_tail() {
        super::super::catalog::notify_update();
    }
    Some(())
}

fn load_cached<T>(
    store: &RemoteSessionStore,
    read: impl FnOnce(&CheckedHeader<SessionId>) -> Option<(T, usize)>,
) -> Option<T> {
    let checked = checked_header_without_ledger(store, HEAD)?;
    if RemoteCacheSource::read(store).as_ref() != Some(&checked.0.source) {
        return None;
    }
    let (value, message_count) = read(&checked)?;
    checked.confirm_read(store, message_count).then_some(value)
}

fn read_conversation<U>(
    store: &RemoteSessionStore,
    checked: &CheckedHeader<U>,
) -> Option<ConversationSnapshot> {
    Some(ConversationSnapshot {
        revision: checked.0.revision,
        messages: checked.conversation().read_full(store)?,
        model_context: checked.context().read_full(store)?,
    })
}

#[cfg(test)]
pub(super) fn load_model(store: &RemoteSessionStore) -> Option<SessionReadModel> {
    let checked = fresh_checked_header(store)?;
    let conversation = read_conversation(store, &checked)?;
    let transcript = checked.transcript().read_full(store)?;
    checked
        .confirm_read(store, conversation.messages.len())
        .then_some(())?;
    let CheckedHeader(header) = checked;
    Some(SessionReadModel {
        summary: header.summary,
        conversation,
        transcript,
        usage: header.usage,
        prefix: None,
    })
}

pub(super) fn load_conversation(store: &RemoteSessionStore) -> Option<ConversationSnapshot> {
    load_cached(store, |checked| {
        let conversation = read_conversation(store, checked)?;
        let message_count = conversation.messages.len();
        // Keep typed and hash validation of every transcript page without
        // retaining a second complete projection beside the conversation.
        checked
            .transcript()
            .validate_full::<AppTranscriptMessage>(store)?;
        Some((conversation, message_count))
    })
}

pub(super) fn project_conversation<T>(
    store: &RemoteSessionStore,
    project: impl FnOnce(
        u64,
        &[ModelContextObservation],
        &dyn Fn(&mut dyn FnMut(CanonicalMessage)) -> Option<()>,
    ) -> T,
) -> Option<T> {
    load_cached(store, |checked| {
        let context = checked.context().read_full(store)?;
        let walked = Cell::new(None);
        let visit = |consume: &mut dyn FnMut(CanonicalMessage)| {
            let mut count = 0;
            let result = checked.conversation().visit_from(store, 0, |row| {
                count += 1;
                consume(row);
                Some(())
            });
            walked.set(result.map(|()| count));
            result
        };
        let response = project(checked.0.revision, &context, &visit);
        // Preserve the complete typed display check and the final source check.
        // Nothing assembled from a partial read escapes this function.
        let count = walked.get()?;
        checked
            .transcript()
            .validate_full::<AppTranscriptMessage>(store)?;
        Some((response, count))
    })
}

pub(super) fn load_transcript(store: &RemoteSessionStore) -> Option<Vec<AppTranscriptMessage>> {
    project_transcript(store, |section| section.read_full(store))
}

pub(super) fn visit_transcript(
    store: &RemoteSessionStore,
    mut visit: impl FnMut(TranscriptRowRef<'_>),
) -> Option<()> {
    project_transcript(store, |section| {
        section.visit_from(store, 0, |row: AppTranscriptMessage| {
            visit(TranscriptRowRef::Full(&row));
            Some(())
        })
    })
}

fn project_transcript<T>(
    store: &RemoteSessionStore,
    project: impl FnOnce(CheckedSection<'_>) -> Option<T>,
) -> Option<T> {
    load_cached(store, |checked| {
        // Verify the same typed rows and pages, but keep neither unused output vector.
        let message_count = checked
            .conversation()
            .validate_full::<CanonicalMessage>(store)?;
        checked
            .context()
            .validate_full::<ModelContextObservation>(store)?;
        Some((project(checked.transcript())?, message_count))
    })
}

// Read a retained revision from the immutable publication in memory, or from
// the *same* validated revision on disk. Never substitute the latest source.
pub(super) enum NamedTranscript<'a> {
    Pending(Arc<PublishingTranscript>),
    Saved(StoredTranscript<'a>),
}

impl<'a> NamedTranscript<'a> {
    pub(super) fn read(store: &'a RemoteSessionStore, revision: &str) -> Option<Self> {
        if let Some(pending) = store.publishing_transcript(Some(revision)) {
            return Some(Self::Pending(pending));
        }
        StoredTranscript::read_named(store, revision).map(Self::Saved)
    }

    pub(super) fn rows(self) -> Option<Vec<AppTranscriptMessage>> {
        match self {
            Self::Pending(pending) => match &pending.rows {
                PendingRows::Memory(rows) => Some(rows.copy_range(0..rows.len())),
                PendingRows::Staged(rows) => rows.range(0..rows.len()),
            },
            Self::Saved(saved) => CheckedSection(&saved.section).read_full(saved.store),
        }
    }

    pub(super) fn visit(self, mut visit: impl FnMut(TranscriptRowRef<'_>)) -> Option<()> {
        match self {
            Self::Pending(pending) => match &pending.rows {
                PendingRows::Memory(rows) => rows.visit(visit),
                PendingRows::Staged(rows) => {
                    rows.visit(|row| visit(TranscriptRowRef::Full(row)))?;
                }
            },
            Self::Saved(saved) => saved.visit(|row| visit(TranscriptRowRef::Full(row)))?,
        }
        Some(())
    }

    pub(super) fn summary(self) -> Option<(usize, TextPreview)> {
        match self {
            Self::Pending(pending) => match &pending.rows {
                PendingRows::Memory(rows) => Some((rows.len(), rows.preview())),
                PendingRows::Staged(rows) => {
                    let mut preview = TextPreview::default();
                    rows.visit(|row| preview.observe(row.role == "user", &row.text))?;
                    Some((rows.len(), preview))
                }
            },
            Self::Saved(saved) => {
                let mut preview = TextPreview::default();
                saved.visit(|row| preview.observe(row.role == "user", &row.text))?;
                Some((saved.section.rows, preview))
            }
        }
    }

    pub(super) fn turns(self) -> Option<AppTranscriptTurns> {
        match self {
            Self::Pending(pending) => Some(pending.turns()),
            Self::Saved(saved) => saved.turns(),
        }
    }

    pub(super) fn page(
        self,
        window: crate::core::session_read_cache::TranscriptWindow,
    ) -> Option<CachedTranscriptPage> {
        match self {
            Self::Pending(pending) => Some(pending.page(window)),
            Self::Saved(saved) => saved.page(window),
        }
    }
}

// Only the verified transcript index survives the header read. In particular,
// neither a second header lookup nor the usage ledger crosses page I/O.
pub(super) struct StoredTranscript<'a> {
    store: &'a RemoteSessionStore,
    section: Section,
    source: RemoteCacheSource,
    base: Option<AppTranscriptBase>,
    verified_revision: Option<String>,
}

impl<'a> StoredTranscript<'a> {
    fn from_header(
        store: &'a RemoteSessionStore,
        checked: CheckedHeader<SessionId>,
        verified_revision: Option<String>,
    ) -> Self {
        let CheckedHeader(header) = checked;
        Self {
            store,
            section: header.transcript,
            source: header.source,
            base: header.base,
            verified_revision,
        }
    }

    fn read_named(store: &'a RemoteSessionStore, revision: &str) -> Option<Self> {
        let (header, verified_revision) = checked_header_at_revision(store, revision)?;
        Some(Self::from_header(store, header, Some(verified_revision)))
    }

    fn visit(&self, mut visit: impl FnMut(&AppTranscriptMessage)) -> Option<()> {
        // Validate every typed row, even after the consumer has enough metadata.
        CheckedSection(&self.section).visit_from(self.store, 0, |row: AppTranscriptMessage| {
            visit(&row);
            Some(())
        })
    }

    fn page(
        self,
        window: crate::core::session_read_cache::TranscriptWindow,
    ) -> Option<CachedTranscriptPage> {
        let range = match window.range(self.section.rows) {
            Ok(range) if window.has_byte_limit() => self.section.bounded_range(range),
            Ok(range) => range,
            Err(error) => return Some(Err(error)),
        };
        CheckedSection(&self.section)
            .read_page(
                self.store,
                range,
                self.base,
                &self.source,
                self.verified_revision,
            )
            .map(Ok)
    }

    fn cached_turns(&self) -> Option<AppTranscriptTurns> {
        let revision = self.verified_revision.as_deref()?;
        let key = format!("display-turns-v1-{revision}");
        let turns: AppTranscriptTurns =
            serde_json::from_value(read_value(self.store, &key)?).ok()?;
        (turns.revision == revision
            && turns.total == self.section.rows
            && turns
                .user_rows
                .last()
                .is_none_or(|&last| last < turns.total)
            && turns.user_rows.windows(2).all(|pair| pair[0] < pair[1]))
        .then_some(turns)
    }

    /// A new turn normally rewrites just the partial last page. Reuse the
    /// previous navigation index only over identical whole pages of this
    /// session. Never chase an ancestor chain or trust the prefix hint alone.
    fn indexed_prefix(&self) -> Option<(usize, Vec<usize>)> {
        let base = self.base.as_ref()?;
        if base.common_prefix < 2 * PAGE_ROWS
            || base.common_prefix > self.section.rows
            || base.revision == self.verified_revision.as_deref()?
        {
            return None;
        }
        let previous = Self::read_named(self.store, &base.revision)?;
        let mut start = 0;
        for (old, current) in previous.section.pages.iter().zip(&self.section.pages) {
            if old.rows != current.rows
                || old.hash != current.hash
                || start + current.rows > base.common_prefix
            {
                break;
            }
            start += current.rows;
        }
        if start == 0 || start < previous.section.rows / 2 {
            return None;
        }
        let mut positions = previous.cached_turns()?.user_rows;
        positions.truncate(positions.partition_point(|&row| row < start));
        // Deserialization often yields a full vector. A single new prompt
        // should not double the allocation for an entire long conversation.
        let remaining = self.section.rows - start;
        if remaining <= PAGE_ROWS && positions.len() >= PAGE_ROWS {
            let _ = positions.try_reserve_exact(remaining);
        }
        Some((start, positions))
    }

    /// Keep the navigation index separate so page reads and startup never decode it.
    fn turns(self) -> Option<AppTranscriptTurns> {
        if let Some(turns) = self.cached_turns() {
            return Some(turns);
        }
        let total = self.section.rows;
        let (mut ix, mut user_rows) = self.indexed_prefix().unwrap_or_default();
        CheckedSection(&self.section).visit_from(self.store, ix, |row: AppTranscriptMessage| {
            if row.role == "user" {
                user_rows.push(ix);
            }
            ix += 1;
            Some(())
        })?;
        let turns = AppTranscriptTurns {
            revision: self.verified_revision?,
            total,
            user_rows,
        };
        // The validated positions no longer need the page index during encoding or I/O.
        drop(self.section);
        // A retained older revision can still be read if its pages survive.
        // Its source-bound cache write may be rejected after the journal advances.
        save_turns(self.store, &self.source, &turns);
        Some(turns)
    }
}

pub(super) fn save_turns(
    store: &RemoteSessionStore,
    source: &RemoteCacheSource,
    turns: &AppTranscriptTurns,
) {
    if let Some(value) = bounded_value(turns) {
        let key = format!("display-turns-v1-{}", turns.revision);
        let _ = write_value(store, source, &key, value);
    }
}

pub(super) fn load_published_view(
    store: &RemoteSessionStore,
    expected: &RemoteCacheSource,
) -> Option<SessionReadView> {
    let checked = checked_header_without_ledger(store, HEAD)?;
    if &checked.0.source != expected {
        return None;
    }
    let (_, view) = read_saved_view(store, checked)?;
    // Verify the journal only after reading all pages for this view.
    (expected.display_is_current(store)).then_some(view)
}

#[cfg(unix)]
pub(super) fn load_startup_receipt_view(
    store: &RemoteSessionStore,
    expected: &RemoteCacheSource,
) -> Option<SessionReadView> {
    if store.publishing_transcript(None).is_some() {
        return None;
    }
    let revision = expected.revision()?;
    // Startup publishes identical named and HEAD values, including usage,
    // context, tool indexes and the original base. Compare the actual bodies
    // one at a time, not metadata hints from the worker.
    let head_digest = hash(&read_value(store, HEAD)?)?;
    let named = read_value(store, &format!("display-revision-{revision}"))?;
    if hash(&named)? != head_digest {
        return None;
    }
    let checked = check_without_ledger(store, named)?;
    if &checked.0.source != expected {
        return None;
    }
    let (_, view) = read_saved_view(store, checked)?;
    // A source witness is only authoritative after the actual named tail read.
    (expected.display_is_current(store) && store.publishing_transcript(None).is_none())
        .then_some(view)
}

pub(super) fn load_startup_view(
    store: &RemoteSessionStore,
) -> Option<(RemoteCacheSource, SessionReadView)> {
    let (source, view) = read_saved_startup_view(store)?;
    // Check after reading the tail: the journal can advance while the cache
    // pages are loading. Resume must never start at a known-older revision.
    (source.display_is_current(store)).then_some((source, view))
}

/// HTTP can show the old display tail while rebuilding block metrics. Do
/// not issue a cursor, promote the header, or reuse this view for appends.
pub(super) fn read_startup_candidate(
    store: &RemoteSessionStore,
) -> Option<(RemoteCacheSource, StartupTail)> {
    let header = decode_without_ledger(store, read_value(store, HEAD)?)?;
    match header.format {
        FORMAT => {
            let (source, view) = read_saved_view(store, CheckedHeader(header))?;
            Some((source, StartupTail::Current(view)))
        }
        3 => {
            let section = header.transcript;
            let tail = section.bounded_range(section.rows.saturating_sub(PAGE_ROWS)..section.rows);
            let transcript = read_section(store, &section, tail.start, tail.end)?;
            let preview = SessionReadView {
                summary: header.summary,
                revision: header.revision,
                transcript,
                cursor: None,
                archived_rows: 0,
            };
            Some((header.source, StartupTail::Preview(preview)))
        }
        _ => None,
    }
}

fn read_saved_startup_view(
    store: &RemoteSessionStore,
) -> Option<(RemoteCacheSource, SessionReadView)> {
    read_saved_view(store, checked_header_without_ledger(store, HEAD)?)
}

fn read_saved_view(
    store: &RemoteSessionStore,
    checked: CheckedHeader<SessionId>,
) -> Option<(RemoteCacheSource, SessionReadView)> {
    // The tail page needs only its validated section and the returned metadata.
    // Release usage, other section inventories and tools before worker I/O.
    let (source, summary, revision, section, base) = {
        let CheckedHeader(header) = checked;
        (
            header.source,
            header.summary,
            header.revision,
            header.transcript,
            header.base,
        )
    };
    // Startup uses the internal tail, not a client-selected window.
    let tail = section.bounded_range(section.rows.saturating_sub(PAGE_ROWS)..section.rows);
    let page = CheckedSection(&section).read_page(store, tail, base, &source, None)?;
    Some((source, SessionReadView::from_page(summary, revision, page)))
}

pub(super) fn latest_transcript_page(
    store: &RemoteSessionStore,
    window: crate::core::session_read_cache::TranscriptWindow,
    stale_display: bool,
) -> Option<CachedTranscriptPage> {
    let head =
        StoredTranscript::from_header(store, checked_header_without_ledger(store, HEAD)?, None);
    if stale_display {
        return head.page(window);
    }
    // All page content is addressed by hash. Check the complete source identity
    // AFTER the read: an earlier probe adds no proof to a successful final check.
    let source = head.source.clone();
    let page = head.page(window);
    if page.is_some() && source.confirmed_display(store) {
        return page;
    }
    let current = RemoteCacheSource::read(store)?;
    if source == current {
        return page;
    }
    drop(page);
    // A publisher stores the named index before HEAD. If the last write failed,
    // a complete index for the current source may survive behind an older HEAD.
    // This remains a latest-page request; recheck after reading that index too.
    let saved = StoredTranscript::read_named(store, &current.revision()?)?;
    if saved.source != current {
        return None;
    }
    let page = saved.page(window)?;
    (RemoteCacheSource::read(store)? == current).then_some(page)
}

pub(super) fn save_model(
    store: &RemoteSessionStore,
    source: &RemoteCacheSource,
    model: &SessionReadModel,
    cursor: Option<&RemoteJournalCursor>,
) -> Option<AppContextHistorySummary> {
    save_model_sections(
        store,
        source,
        ReadMetadata {
            summary: &model.summary,
            revision: model.conversation.revision,
            usage: &model.usage,
        },
        cursor,
        CacheConversation::Borrowed(&model.conversation.messages),
        Cow::Borrowed(&model.conversation.model_context),
        ProjectionRows::Full(RowsRef::Full(&model.transcript)),
        model.prefix.as_ref().map(CachePrefix::Borrowed),
    )
}

pub(super) fn save_replay(
    store: &RemoteSessionStore,
    source: &RemoteCacheSource,
    summary: &AppSessionSummary,
    state: StorageResumeState,
    rows: &PendingRows,
    prefix: PrefixIdentities,
    cursor: &RemoteJournalCursor,
) -> bool {
    save_model_sections(
        store,
        source,
        ReadMetadata {
            summary,
            revision: state.conversation.revision.history_revision,
            usage: &state.usage,
        },
        Some(cursor),
        CacheConversation::Owned(state.conversation.messages),
        Cow::Owned(state.conversation.model_context),
        ProjectionRows::Full(rows.for_cache()),
        Some(CachePrefix::Owned(prefix)),
    )
    .is_some()
}

// Only display rows survive a full repair or a failed tail read-back.
// Consume canonical rows and the prefix as their sections are written.
pub(super) fn save_owned_view(
    store: &RemoteSessionStore,
    source: &RemoteCacheSource,
    model: SessionReadModel,
    cursor: Option<&RemoteJournalCursor>,
) -> (SessionReadView, bool) {
    let SessionReadModel {
        summary,
        conversation,
        transcript,
        usage,
        prefix,
    } = model;
    let saved = save_model_sections(
        store,
        source,
        ReadMetadata {
            summary: &summary,
            revision: conversation.revision,
            usage: &usage,
        },
        cursor,
        CacheConversation::Owned(conversation.messages),
        Cow::Owned(conversation.model_context),
        ProjectionRows::Full(RowsRef::Full(&transcript)),
        prefix.map(CachePrefix::Owned),
    )
    .is_some();
    let view = SessionReadView {
        summary,
        revision: conversation.revision,
        transcript,
        cursor: None,
        archived_rows: 0,
    };
    (view, saved)
}

/// The cache owns the validated conversation and borrows the rendered rows
/// from the same immutable projection used by the initial page.
pub(super) struct StartupProjection {
    pub(super) summary: AppSessionSummary,
    pub(super) revision: u64,
    pub(super) history: StartupHistory,
    pub(super) context_summary: AppContextHistorySummary,
    pub(super) context: Vec<ModelContextObservation>,
    pub(super) prefix: Option<PrefixIdentities>,
}

impl StartupProjection {
    pub(super) fn save(
        self,
        store: &RemoteSessionStore,
        source: &RemoteCacheSource,
        usage: &SessionUsageSnapshot,
        rows: RowsRef<'_>,
        pending: Option<&PublishingTranscript>,
    ) -> Option<AppContextHistorySummary> {
        let saved = save_model_sections(
            store,
            source,
            ReadMetadata {
                summary: &self.summary,
                revision: self.revision,
                usage,
            },
            None,
            CacheConversation::Startup(self.history, self.context_summary),
            Cow::Owned(self.context),
            ProjectionRows::Full(rows),
            match pending {
                Some(pending) => Some(CachePrefix::Startup(pending)),
                None => self.prefix.map(CachePrefix::Owned),
            },
        );
        if saved.is_none()
            && let Some(pending) = pending
        {
            pending.stage_unclaimed();
        }
        saved
    }
}

#[cfg(test)]
pub(super) fn save_startup_model(
    store: &RemoteSessionStore,
    source: &RemoteCacheSource,
    model: &mut SessionReadModel,
) -> Option<AppContextHistorySummary> {
    let rows = RowsRef::Full(&model.transcript);
    let history = StartupHistory::Full(std::mem::take(&mut model.conversation.messages));
    StartupProjection {
        summary: model.summary.clone(),
        revision: model.conversation.revision,
        context_summary: history.context_summary(),
        history,
        context: std::mem::take(&mut model.conversation.model_context),
        prefix: model.prefix.take(),
    }
    .save(store, source, &model.usage, rows, None)
}

#[derive(Clone, Copy)]
pub(super) enum RowsRef<'a> {
    Full(&'a [AppTranscriptMessage]),
    Text(&'a [CompactTextRow]),
    Staged(&'a Staged),
}

impl DisplayRows {
    pub(super) fn for_cache(&self) -> RowsRef<'_> {
        match self {
            DisplayRows::Full(rows) => RowsRef::Full(rows),
            DisplayRows::Text(rows) => RowsRef::Text(rows),
        }
    }
}

enum CachePrefix<'a> {
    Startup(&'a PublishingTranscript),
    Borrowed(&'a PrefixIdentities),
    Owned(PrefixIdentities),
}

impl CachePrefix<'_> {
    // A claimed prefix cancels the old publication, unlike a failed optional
    // prefix write, which still permits a valid, non-extendible display.
    fn write(
        self,
        store: &RemoteSessionStore,
        source: &RemoteCacheSource,
    ) -> Option<Option<String>> {
        let owned = match self {
            Self::Startup(pending) => pending.take_prefix()?,
            Self::Borrowed(prefix) => return Some(write_prefix(store, source, prefix)),
            Self::Owned(prefix) => prefix,
        };
        Some(
            owned
                .into_encoded_cache()
                .and_then(|encoded| encoded.into_bounded_value())
                .and_then(|value| write_prefix_value(store, source, value)),
        )
    }
}

struct ReadMetadata<'a> {
    summary: &'a AppSessionSummary,
    revision: u64,
    usage: &'a SessionUsageSnapshot,
}

enum CacheConversation<'a> {
    Borrowed(&'a [CanonicalMessage]),
    Owned(Vec<CanonicalMessage>),
    Startup(StartupHistory, AppContextHistorySummary),
}

impl<'a> CacheConversation<'a> {
    fn len(&self) -> usize {
        match self {
            Self::Borrowed(rows) => rows.len(),
            Self::Owned(rows) => rows.len(),
            Self::Startup(history, _) => history.len(),
        }
    }

    fn write(
        self,
        store: &RemoteSessionStore,
        source: &RemoteCacheSource,
        cancelled: &dyn Fn() -> bool,
    ) -> Option<(Section, SavedContextSummary<'a>)> {
        let (section, summary) = match self {
            Self::Borrowed(rows) => (
                write_transcript(store, source, rows)?,
                SavedContextSummary::Borrowed(rows),
            ),
            Self::Owned(rows) => {
                // Consume long histories page by page. For a short history,
                // keep the small borrowed page buffer instead of staging full rows.
                let summary = crate::core::summarize_context_history(&rows);
                let section = if rows.len() <= PAGE_ROWS {
                    write_transcript(store, source, &rows)
                } else {
                    write_transcript_iter(store, source, rows.into_iter(), cancelled)
                }?;
                (section, SavedContextSummary::Computed(summary))
            }
            Self::Startup(history, summary) => {
                // Startup already counted these rows. Give the writer their
                // owners so written pages can release the original messages.
                let section = match history {
                    StartupHistory::Full(rows) => {
                        write_transcript_iter(store, source, rows.into_iter(), cancelled)
                    }
                    StartupHistory::Plain { rows, .. } => {
                        pages::write_plain_history(store, source, rows, cancelled)
                    }
                }?;
                (section, SavedContextSummary::Computed(summary))
            }
        };
        Some((section, summary))
    }
}

enum SavedContextSummary<'a> {
    Borrowed(&'a [CanonicalMessage]),
    Computed(AppContextHistorySummary),
}

impl SavedContextSummary<'_> {
    fn finish(self) -> AppContextHistorySummary {
        match self {
            Self::Borrowed(rows) => crate::core::summarize_context_history(rows),
            Self::Computed(summary) => summary,
        }
    }
}

pub(super) struct PendingAppend<'a> {
    pub(super) original: &'a PublishingTranscript,
    pub(super) added: &'a [AppTranscriptMessage],
    pub(super) cancelled: &'a dyn Fn() -> bool,
}

enum ProjectionRows<'a> {
    Full(RowsRef<'a>),
    Append(PendingAppend<'a>),
}

pub(super) fn save_pending_append(
    store: &RemoteSessionStore,
    source: &RemoteCacheSource,
    conversation: proteus_contracts::contracts::StorageConversation,
    usage: &SessionUsageSnapshot,
    append: PendingAppend<'_>,
    prefix: PrefixIdentities,
) -> Option<SessionReadView> {
    if (append.cancelled)() {
        return None;
    }
    let summary = summary(store, &conversation.messages).ok()?;
    let cursor = RemoteJournalCursor {
        snapshot: source.snapshot.clone(),
    };
    save_model_sections(
        store,
        source,
        ReadMetadata {
            summary: &summary,
            revision: conversation.revision.history_revision,
            usage,
        },
        Some(&cursor),
        CacheConversation::Owned(conversation.messages),
        Cow::Owned(conversation.model_context),
        ProjectionRows::Append(append),
        Some(CachePrefix::Owned(prefix)),
    )?;
    load_published_view(store, source)
}

fn save_model_sections(
    store: &RemoteSessionStore,
    source: &RemoteCacheSource,
    metadata: ReadMetadata<'_>,
    cursor: Option<&RemoteJournalCursor>,
    messages: CacheConversation<'_>,
    observations: Cow<'_, [ModelContextObservation]>,
    rows: ProjectionRows<'_>,
    prefix: Option<CachePrefix<'_>>,
) -> Option<AppContextHistorySummary> {
    if !SessionReadModel::matches_parts(
        store,
        metadata.summary,
        metadata.usage.session_id,
        messages.len(),
    ) {
        return None;
    }
    // As for an append, validate the old HEAD without retaining its model
    // request ledger. Only its source and transcript establish the base.
    let (rows, previous, append) = match rows {
        ProjectionRows::Full(rows) => (
            rows,
            header_for_append(store).map(|header| (header.source, header.transcript)),
            None,
        ),
        ProjectionRows::Append(append) => (append.original.rows.for_cache(), None, Some(append)),
    };
    // A pending projection can span the entire archive. Shutdown and newer
    // turns drain the admitted RPC, not every remaining page of stale work.
    let append_cancelled = || append.as_ref().is_some_and(|a| (a.cancelled)());
    // The next completed turn may already have claimed the prefix while we
    // are still reading cached pages. Drain only the in-flight request.
    let cancelled = || {
        append_cancelled() || matches!(&prefix, Some(CachePrefix::Startup(p)) if !p.publishing())
    };
    let (conversation, context_summary) = messages.write(store, source, &cancelled)?;
    let transcript = match rows {
        RowsRef::Full(rows) => write_transcript_iter(store, source, rows.iter(), &cancelled)?,
        RowsRef::Text(rows) => write_transcript_iter(store, source, rows.iter(), &cancelled)?,
        RowsRef::Staged(rows) => pages::write_staged(store, source, rows, &cancelled)?,
    };
    if cancelled() {
        return None;
    }
    let context = write_section(store, source, observations.as_ref())?;
    drop(observations);
    let base = previous.and_then(|(old_source, old_transcript)| {
        Some(AppTranscriptBase {
            revision: old_source.revision()?,
            common_prefix: match rows {
                RowsRef::Full(rows) => {
                    common_prefix(store, &old_transcript, &transcript, rows.len(), |i| {
                        rows.get(i)
                    })?
                }
                RowsRef::Text(rows) => {
                    common_prefix(store, &old_transcript, &transcript, rows.len(), |i| {
                        rows.get(i)
                    })?
                }
                RowsRef::Staged(rows) => {
                    common_prefix(store, &old_transcript, &transcript, rows.len(), |i| {
                        rows.read(i)
                    })?
                }
            },
        })
    });
    let mut tools = BTreeMap::new();
    if let RowsRef::Full(rows) = rows {
        update_tools(store, source, &mut tools, rows)?;
    } else if let RowsRef::Staged(rows) = rows {
        for &index in rows.tools.values() {
            if cancelled() {
                return None;
            }
            update_tools(store, source, &mut tools, &[rows.read(index)?])?;
        }
    }
    // Publish every leaf under the *new* verified source. The old startup
    // cursor stays readable but never becomes HEAD after the journal moves.
    let (transcript, base) = if let Some(PendingAppend {
        original, added, ..
    }) = &append
    {
        if cancelled() {
            return None;
        }
        let base = AppTranscriptBase {
            revision: original.revision.clone(),
            common_prefix: transcript.rows,
        };
        let extended = append_transcript(store, source, transcript, added)?;
        update_tools(store, source, &mut tools, added)?;
        (extended, Some(base))
    } else {
        (transcript, base)
    };
    let header = Header {
        format: FORMAT,
        source: source.clone(),
        summary: metadata.summary.clone(),
        revision: metadata.revision,
        usage: metadata.usage,
        context_summary: context_summary.finish(),
        conversation,
        transcript,
        context,
        cursor: cursor.cloned(),
        base,
        tools,
        prefix: match prefix {
            Some(index) => index.write(store, source)?,
            None => None,
        },
    };
    if append_cancelled() {
        return None;
    }
    publish(store, &header)?;
    Some(header.context_summary)
}

fn common_prefix<T: Serialize>(
    store: &RemoteSessionStore,
    old: &Section,
    new: &Section,
    len: usize,
    row: impl Fn(usize) -> Option<T>,
) -> Option<usize> {
    let mut common = 0;
    for (before, after) in old.pages.iter().zip(&new.pages) {
        if before.hash == after.hash && before.rows == after.rows {
            common += before.rows;
            continue;
        }
        let old_rows: Vec<Value> =
            read_section(store, old, common, common.checked_add(before.rows)?)?;
        // The validated page is private to this comparison. Drop each old payload
        // before converting the next row, especially on a late divergence.
        for old_row in old_rows {
            let Some(new_row) = row(common) else {
                return Some(common);
            };
            let new_row = serde_json::to_value(new_row).ok()?;
            if !same_canonical_json(&old_row, &new_row) && hash(&old_row)? != hash(&new_row)? {
                return Some(common);
            }
            common += 1;
        }
        return Some(common.min(old.rows).min(len));
    }
    Some(common.min(old.rows).min(len))
}

// Prove equality only for values with the same canonical JSON encoding.
// In particular, Number equality alone does not distinguish signed float zero.
fn same_canonical_json(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Array(left), Value::Array(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(a, b)| same_canonical_json(a, b))
        }
        (Value::Object(left), Value::Object(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|((k, a), (l, b))| k == l && same_canonical_json(a, b))
        }
        (Value::Number(left), Value::Number(right)) => {
            left == right
                && (left.is_i64()
                    || left.is_u64()
                    || left
                        .as_f64()
                        .zip(right.as_f64())
                        .is_some_and(|(a, b)| a.to_bits() == b.to_bits()))
        }
        _ => left == right,
    }
}

#[cfg(test)]
#[test]
fn canonical_number_comparison_preserves_signed_zero_and_type() {
    use serde_json::json;

    let identical = json!({"metadata": [0.625, -0.0, 1]});
    let different_sign = json!({"metadata": [0.625, 0.0, 1]});
    let different_type = json!({"metadata": [0.625, -0.0, 1.0]});
    assert!(same_canonical_json(&identical, &identical));
    assert!(!same_canonical_json(&identical, &different_sign));
    assert!(!same_canonical_json(&identical, &different_type));
    assert_ne!(hash(&identical), hash(&different_sign));
    assert_ne!(hash(&identical), hash(&different_type));
}

pub(super) fn update_tools(
    store: &RemoteSessionStore,
    source: &RemoteCacheSource,
    tools: &mut BTreeMap<String, String>,
    rows: &[AppTranscriptMessage],
) -> Option<()> {
    // Only the last accepted call of each tool is reachable from the index.
    let mut latest = BTreeMap::new();
    for tool in rows.iter().filter_map(|row| row.tool.as_ref()) {
        if accepted(&tool.name, &tool.status) {
            latest.insert(tool.name.as_str(), tool);
        }
    }
    for (name, tool) in latest {
        tools.insert(
            name.to_owned(),
            write_content(
                store,
                source,
                &CompactTool {
                    call_id: tool.call_id.as_str(),
                    name,
                    status: tool.status.as_str(),
                    args: &tool.args,
                    effective_args: tool.effective_args.as_ref(),
                },
            )?,
        );
    }
    (tools.len() <= 16_384).then_some(())
}

const PLAN_TOOL: &str = "update_plan";

pub(super) fn accepted(name: &str, status: &str) -> bool {
    if name == PLAN_TOOL {
        // Match the Plan panel's saved view, not its optimistic live preview.
        status == "done"
    } else {
        !matches!(status, "failed" | "denied")
    }
}

pub(super) fn tool_state(store: &RemoteSessionStore, name: &str) -> Option<AppLatestToolState> {
    if let Some(pending) = store.publishing_transcript(None) {
        let tool = match &pending.rows {
            PendingRows::Staged(rows) => match rows.tools.get(name) {
                Some(&i) => Some(AppToolState::from(rows.read(i)?.tool.as_ref()?)),
                None => None,
            },
            PendingRows::Memory(DisplayRows::Text(_)) => None,
            PendingRows::Memory(DisplayRows::Full(rows)) => rows
                .iter()
                .rev()
                .filter_map(|row| row.tool.as_ref())
                .find(|tool| tool.name == name && accepted(&tool.name, &tool.status))
                .map(AppToolState::from),
        };
        // Only the compact result and its revision are needed during the storage read.
        let revision = pending.revision.clone();
        drop(pending);
        if RemoteCacheSource::read(store)?.revision()? == revision {
            return Some(AppLatestToolState { revision, tool });
        }
    }
    let header = fresh_header(store)?;
    let tool = match header.tools.get(name) {
        Some(digest) => match read_content::<AppToolState>(store, digest) {
            Some(tool) if tool.name != name => return None,
            Some(tool) if accepted(name, &tool.status) => Some(tool),
            Some(_) if name != PLAN_TOOL => return None,
            // Old indexes may point to an interrupted update. Recover the last
            // confirmed row from verified pages, not from the session journal.
            _ => return rebuild_tools(store, header, name),
        },
        None => None,
    };
    (header.source.display_is_current(store)).then(|| {
        Some(AppLatestToolState {
            revision: header.source.revision()?,
            tool,
        })
    })?
}

// Ignore full text/output/image fields while rebuilding a disposable compact
// tool index. Each source page is independently verified before decoding it.
#[derive(Deserialize)]
struct CompactRow {
    tool: Option<CompactTool>,
}
// Mirrors the AppToolState wire shape. Borrow for writes; own fields on rebuild.
#[derive(Serialize, Deserialize)]
struct CompactTool<S = String, A = Value> {
    call_id: S,
    name: S,
    status: S,
    args: A,
    effective_args: Option<A>,
}

fn rebuild_tools(
    store: &RemoteSessionStore,
    mut header: Header,
    name: &str,
) -> Option<AppLatestToolState> {
    let mut tools = BTreeMap::new();
    let mut requested = None;
    visit_section(
        store,
        &header.transcript,
        0,
        header.transcript.rows,
        |row: CompactRow| {
            if let Some(tool) = row.tool
                && accepted(&tool.name, &tool.status)
            {
                let state = AppToolState {
                    call_id: tool.call_id,
                    name: tool.name,
                    status: tool.status,
                    args: tool.args,
                    effective_args: tool.effective_args,
                };
                let is_requested = state.name == name;
                if is_requested {
                    // Release the previous match before serializing its replacement.
                    drop(requested.take());
                }
                tools.insert(
                    state.name.clone(),
                    write_content(store, &header.source, &state)?,
                );
                if is_requested {
                    requested = Some(state);
                }
            }
            Some(())
        },
    )?;
    if RemoteCacheSource::read(store).as_ref() != Some(&header.source) {
        return None;
    }
    header.tools = tools;
    let _ = publish(store, &header);
    Some(AppLatestToolState {
        revision: header.source.revision()?,
        tool: requested,
    })
}

pub(super) fn text_rows_preview<'a>(
    rows: impl IntoIterator<Item = (bool, &'a str)>,
) -> Option<String> {
    let mut preview = TextPreview::default();
    preview.observe_rows(rows);
    preview.finish()
}

pub(super) fn plain_preview(messages: &[PlainHistoryMessage]) -> Option<String> {
    text_rows_preview(messages.iter().map(|message| {
        let (role, text) = message.role_and_text();
        (*role == MessageRole::User, text)
    }))
}

pub(super) fn summary(
    store: &RemoteSessionStore,
    messages: &[CanonicalMessage],
) -> Result<AppSessionSummary> {
    summary_with(store, messages.len(), || session_preview(messages))
}

pub(super) fn summary_with(
    store: &RemoteSessionStore,
    message_count: usize,
    make_preview: impl FnOnce() -> Option<String>,
) -> Result<AppSessionSummary> {
    let descriptor = match store.request(Request::Describe {
        session: store.descriptor.session.clone(),
    })? {
        Response::Session { descriptor } => descriptor,
        _ => bail!("storage returned an unexpected descriptor"),
    };
    ensure!(
        descriptor.session == store.descriptor.session,
        "storage summary belongs to another session"
    );
    Ok(super::super::catalog::project_summary(
        descriptor,
        store.session_dir().to_owned(),
        store.parent_session_id(),
        message_count,
        make_preview(),
    ))
}
