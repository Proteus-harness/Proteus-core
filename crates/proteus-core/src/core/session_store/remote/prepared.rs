//! Startup uses source-checked display pages without opening a writer.
use std::path::{Path, PathBuf};

use anyhow::Result;
use proteus_contracts::{
    app_protocol::AppTranscriptMessage,
    contracts::SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES,
    domain::ModelRequestUsage,
    model_standard::ContentPart,
    storage::journal::{HistoryMutationKind, JournalEntry, JournalRecord},
};

use super::{
    RemoteSessionStore, StorageService, catalog,
    snapshot::{RemoteJournalSnapshot, RemoteValidatedRead},
    view::{CompactTextRow, PendingRows, RemoteCacheSource, SessionReadView, StartupTail},
};

pub(crate) struct PreparedSession {
    store: RemoteSessionStore,
    history: PreparedHistory,
}

enum PreparedHistory {
    Validated(RemoteValidatedRead),
    Cached(RemoteCacheSource, SessionReadView),
    // The storage module checked the source after reading the saved page.
    Confirmed(SessionReadView),
    Rebuilding(SessionReadView),
    Preview(
        Vec<JournalRecord>,
        Option<Box<(RemoteCacheSource, SessionReadView)>>,
    ),
}

pub(crate) enum DisplayRestore {
    CheckCached(RemoteCacheSource),
    // Only a full source comparison can promote this already decoded page.
    CheckPreview(Box<(RemoteCacheSource, SessionReadView)>),
    ExtendPreview(Box<(RemoteCacheSource, SessionReadView)>),
    RebuildPreview { prefer_records: bool },
}

pub(crate) enum RefreshedDisplay {
    ConfirmedPreview(RemoteCacheSource, SessionReadView),
    Project(RemoteValidatedRead),
}

impl DisplayRestore {
    fn from_tail(
        records: &[JournalRecord],
        candidate: Option<Box<(RemoteCacheSource, SessionReadView)>>,
    ) -> Self {
        // A newer row rules out an exact hit, but the published page can
        // still be the start of an independently verifiable extension.
        match candidate {
            Some(candidate)
                if !tail_has_advanced(records, candidate.0.snapshot.revision.session_seq) =>
            {
                Self::CheckPreview(candidate)
            }
            Some(candidate) if candidate.1.cursor.is_some() && !prefer_record_pages(records) => {
                Self::ExtendPreview(candidate)
            }
            _ => Self::RebuildPreview {
                prefer_records: prefer_record_pages(records),
            },
        }
    }

    pub(crate) fn is_preview(&self) -> bool {
        !matches!(self, Self::CheckCached(_))
    }

    pub(crate) fn reconcile(
        self,
        store: RemoteSessionStore,
        extend: impl FnOnce(
            &RemoteSessionStore,
            RemoteCacheSource,
            SessionReadView,
        ) -> Option<(RemoteCacheSource, SessionReadView)>,
    ) -> Result<Option<RefreshedDisplay>> {
        let (source, candidate) = match self {
            Self::CheckCached(source) => (source, None),
            Self::CheckPreview(candidate) => {
                let (source, view) = *candidate;
                (source, Some(view))
            }
            Self::ExtendPreview(candidate) => {
                let (base, page) = *candidate;
                if let Some((source, view)) = extend(&store, base, page) {
                    return Ok(Some(RefreshedDisplay::ConfirmedPreview(source, view)));
                }
                return Ok(Some(RefreshedDisplay::Project(
                    RemoteValidatedRead::open_for_display(store)?,
                )));
            }
            Self::RebuildPreview { prefer_records } => {
                let read = if prefer_records {
                    RemoteValidatedRead::open_display_records(store)?
                } else {
                    RemoteValidatedRead::open_for_display(store)?
                };
                return Ok(Some(RefreshedDisplay::Project(read)));
            }
        };
        Ok(
            match RemoteValidatedRead::open_for_display_if_changed(store, &source)? {
                Some(read) => Some(RefreshedDisplay::Project(read)),
                None => candidate.map(|view| RefreshedDisplay::ConfirmedPreview(source, view)),
            },
        )
    }
}

impl PreparedSession {
    pub(crate) fn from_dir(service: StorageService, session_dir: PathBuf) -> Result<Self> {
        Self::open(service, session_dir, false)
    }

    pub(crate) fn from_dir_for_http(service: StorageService, session_dir: PathBuf) -> Result<Self> {
        Self::open(service, session_dir, true)
    }

    fn open(service: StorageService, session_dir: PathBuf, preview: bool) -> Result<Self> {
        let store = RemoteSessionStore::open(service, session_dir)?;
        Self::from_store_for_resume(store, preview)
    }

    pub(crate) fn from_store_for_http(store: RemoteSessionStore) -> Result<Self> {
        Self::from_store_for_resume(store, true)
    }

    fn from_store_for_resume(store: RemoteSessionStore, preview: bool) -> Result<Self> {
        if preview && store.service.supports_display_tail() {
            let cached = store.saved_startup_candidate();
            let (records, source_matches) = store
                .read_display_tail(cached.as_ref().map(|(source, _)| source.snapshot.clone()))?;
            let history = match cached {
                Some((_, StartupTail::Current(view))) if source_matches => {
                    PreparedHistory::Confirmed(view)
                }
                Some((_, StartupTail::Preview(view))) if source_matches => {
                    PreparedHistory::Rebuilding(view)
                }
                Some((source, StartupTail::Current(view))) => {
                    PreparedHistory::Preview(records, Some(Box::new((source, view))))
                }
                _ => PreparedHistory::Preview(records, None),
            };
            return Ok(Self { store, history });
        }
        if let Some((source, view)) = store.cached_startup_view() {
            return Ok(Self {
                store,
                history: PreparedHistory::Cached(source, view),
            });
        }
        Self::validate_display(store)
    }

    fn validate_display(store: RemoteSessionStore) -> Result<Self> {
        let read = RemoteValidatedRead::open_for_display(store.clone())?;
        Ok(Self {
            store,
            history: PreparedHistory::Validated(read),
        })
    }

    pub(crate) fn session_dir(&self) -> &Path {
        self.store.session_dir()
    }

    pub(crate) fn workspace_path(&self) -> Result<PathBuf> {
        self.store.workspace_path()
    }
    pub(crate) fn message_count(&self) -> usize {
        match &self.history {
            PreparedHistory::Validated(read) => read.history().len(),
            PreparedHistory::Cached(_, view)
            | PreparedHistory::Confirmed(view)
            | PreparedHistory::Rebuilding(view) => view.summary.message_count,
            PreparedHistory::Preview(records, _) => preview_history_hint(records).0,
        }
    }

    fn into_nonempty(self) -> Result<Option<Self>> {
        if self.message_count() > 0 {
            return Ok(Some(self));
        }
        if !matches!(self.history, PreparedHistory::Preview(..)) {
            return Ok(None);
        }
        // A bounded tail may omit even the newest mutation. Confirm emptiness
        // before skipping this candidate and keep the validated read for startup.
        drop(self.history);
        let store = self.store;
        Ok(
            RemoteValidatedRead::open_for_latest_candidate(store.clone())?.map(|read| Self {
                store,
                history: PreparedHistory::Validated(read),
            }),
        )
    }

    #[cfg(test)]
    pub(crate) fn into_display_view(
        self,
        render: impl FnOnce(
            &mut RemoteJournalSnapshot,
            &[ModelRequestUsage],
        ) -> Result<Vec<AppTranscriptMessage>>,
    ) -> Result<(RemoteSessionStore, SessionReadView, Option<DisplayRestore>)> {
        self.into_startup_view(
            |snapshot, requests, _, _| {
                render(snapshot, requests)
                    .map(super::view::DisplayRows::Full)
                    .map(PendingRows::Memory)
            },
            |_| unreachable!("strict preparation uses no preview"),
        )
    }

    pub(crate) fn into_startup_view(
        self,
        render: impl FnOnce(
            &mut RemoteJournalSnapshot,
            &[ModelRequestUsage],
            &mut dyn FnMut(usize, &mut CompactTextRow),
            &[super::CanonicalMessage],
        ) -> Result<PendingRows>,
        render_preview: impl FnOnce(Vec<JournalRecord>) -> Vec<AppTranscriptMessage>,
    ) -> Result<(RemoteSessionStore, SessionReadView, Option<DisplayRestore>)> {
        let (view, cached_source) = match self.history {
            PreparedHistory::Validated(read) => (
                self.store.project_startup_view(read, true, true, render)?,
                None,
            ),
            // The runtime still validates canonical history under its writer
            // lease before executing the next turn.
            PreparedHistory::Confirmed(view) => (view, None),
            PreparedHistory::Rebuilding(view) => (
                view,
                Some(DisplayRestore::RebuildPreview {
                    prefer_records: false,
                }),
            ),
            PreparedHistory::Cached(source, view) => {
                (view, Some(DisplayRestore::CheckCached(source)))
            }
            PreparedHistory::Preview(records, candidate) => {
                let (count, revision) = preview_history_hint(&records);
                let restore = DisplayRestore::from_tail(&records, candidate);
                let transcript = render_preview(records);
                let view = self.store.preview_view(count, revision, transcript)?;
                (view, Some(restore))
            }
        };
        Ok((self.store, view, cached_source))
    }
}

fn tail_has_advanced(records: &[JournalRecord], cached_seq: u64) -> bool {
    records
        .last()
        .is_some_and(|record| record.session_seq > cached_seq)
}

// Bulk imports often finish with a short batch. Charge the last batch at
// its actual size (up to one share), not as a sample of the whole import.
// This only selects a read strategy: even an incomplete or outdated tail
// gets a full, independently pinned replay.
fn prefer_record_pages(records: &[JournalRecord]) -> bool {
    fn text_bytes(record: &JournalRecord) -> Option<usize> {
        let JournalEntry::HistoryMutated(change) = &record.entry else {
            return None;
        };
        if change.mutation != HistoryMutationKind::Append
            || change.new_revision != record.session_seq
        {
            return None;
        }
        change.messages.iter().try_fold(0usize, |bytes, message| {
            // Stored singleton text and plain tool output share a body format.
            // The binding metadata distinguishes them without loading either.
            let text_len = if let Some(bytes) = message.parts.stored_plain_body_bytes() {
                let mut is_text = true;
                message
                    .parts
                    .for_each_binding(|_, _, result| is_text &= result.is_none());
                is_text.then_some(bytes)
            } else {
                message.parts.with_parts(|parts| match parts {
                    [part] => match &part.payload {
                        ContentPart::Text { text } => Some(text.len()),
                        _ => None,
                    },
                    _ => None,
                })
            };
            Some(bytes.saturating_add(text_len?))
        })
    }

    let Some((last, earlier)) = records.split_last() else {
        return false;
    };
    let (Ok(count), Some(bytes)) = (usize::try_from(last.session_seq), text_bytes(last)) else {
        return false;
    };
    if count == 0 {
        return false;
    }
    let limit = SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES;
    let mut threshold = limit.div_ceil(count);
    if bytes < threshold {
        if earlier.is_empty() || count == 1 {
            return false;
        }
        threshold = (limit - bytes).div_ceil(count - 1);
    }
    earlier
        .iter()
        .all(|record| text_bytes(record).is_some_and(|size| size >= threshold))
}

fn preview_history_hint(records: &[JournalRecord]) -> (usize, u64) {
    let mut count = 0;
    let mut revision = 0;
    for record in records {
        if let JournalEntry::HistoryMutated(mutation) = &record.entry {
            if mutation.mutation != HistoryMutationKind::Append {
                count = 0;
            }
            count += mutation.messages.len();
            revision = mutation.new_revision;
        }
    }
    (count, revision)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proteus_contracts::{
        domain::{new_record_id, new_session_id},
        model_standard::{CanonicalMessage, MessageRole},
        storage::journal::{HistoryMutated, JOURNAL_SCHEMA_VERSION},
    };

    fn batch(seq: u64, bytes: usize) -> JournalRecord {
        JournalRecord {
            schema_version: JOURNAL_SCHEMA_VERSION,
            record_id: new_record_id(),
            session_seq: seq,
            timestamp_ms: 1,
            session_id: new_session_id(),
            execution_id: None,
            thread_id: None,
            turn_id: None,
            entry: JournalEntry::HistoryMutated(HistoryMutated {
                previous_revision: seq.saturating_sub(1),
                new_revision: seq,
                mutation: HistoryMutationKind::Append,
                messages: vec![CanonicalMessage::text(MessageRole::User, "x".repeat(bytes))],
                compaction: None,
                tool_results: vec![],
            }),
        }
    }

    #[test]
    fn only_a_newer_tail_rules_out_the_saved_projection_before_validation() {
        let tail = [batch(42, 32)];
        assert!(tail_has_advanced(&tail, 41));
        assert!(!tail_has_advanced(&tail, 42));
        assert!(!tail_has_advanced(&tail, 43));
        assert!(!tail_has_advanced(&[], 41));
    }

    #[test]
    fn a_retired_preview_cannot_block_the_canonical_strategy() {
        use proteus_contracts::contracts::{SessionLocator, StorageRevision, StorageSnapshot};
        let n = 8_192;
        let min = SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES.div_ceil(n as usize);
        let candidate = |seq| {
            let session_id = new_session_id();
            Box::new((
                RemoteCacheSource {
                    snapshot: StorageSnapshot {
                        session: SessionLocator {
                            session_id,
                            key: "fixture".into(),
                        },
                        snapshot_id: "fixture".into(),
                        revision: StorageRevision {
                            session_seq: seq,
                            history_revision: seq,
                        },
                        content_sha256: "fixture".into(),
                    },
                },
                SessionReadView {
                    summary: proteus_contracts::app_protocol::AppSessionSummary::new(
                        "session".into(),
                        session_id,
                        "workspace".into(),
                        0,
                        None,
                        None,
                    ),
                    revision: seq,
                    transcript: vec![],
                    cursor: None,
                    archived_rows: 0,
                },
            ))
        };
        let records = [batch(n - 1, min), batch(n, min)];
        for input in [None, Some(candidate(n - 1))] {
            assert!(matches!(
                DisplayRestore::from_tail(&records, input),
                DisplayRestore::RebuildPreview {
                    prefer_records: true
                }
            ));
        }
        for seq in [n, n + 1] {
            assert!(matches!(
                DisplayRestore::from_tail(&records, Some(candidate(seq))),
                DisplayRestore::CheckPreview(_)
            ));
        }
        for records in [&[batch(n, min - 1)][..], &[]] {
            assert!(matches!(
                DisplayRestore::from_tail(records, None),
                DisplayRestore::RebuildPreview {
                    prefer_records: false
                }
            ));
        }
    }

    #[test]
    fn a_short_final_append_does_not_hide_an_oversized_import() {
        let n = 8192;
        let min = (SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES - 24).div_ceil(n as usize - 1);
        assert!(prefer_record_pages(&[batch(n - 1, min), batch(n, 24)]));
        assert!(!prefer_record_pages(&[batch(n - 1, min - 1), batch(n, 24)]));
        assert!(!prefer_record_pages(&[batch(n, 24)]));
        assert!(!prefer_record_pages(&[batch(1, 24)]));
        assert!(!prefer_record_pages(&[
            batch(n - 2, min),
            batch(n - 1, 24),
            batch(n, 24),
        ]));
        let mut last = batch(n, 24);
        let JournalEntry::HistoryMutated(change) = &mut last.entry else {
            unreachable!()
        };
        change.mutation = HistoryMutationKind::Replace;
        assert!(!prefer_record_pages(&[batch(n - 1, min), last]));
    }

    #[test]
    fn record_page_hint_keeps_plain_text_and_tool_result_bodies_cold() {
        use proteus_contracts::{domain::ToolResult, model_standard::HistoryPages};

        for is_text in [true, false] {
            let bytes = 3 * 1024 * 1024;
            let mut entry = batch(8192, if is_text { bytes } else { 0 });
            let JournalEntry::HistoryMutated(mutation) = &mut entry.entry else {
                unreachable!()
            };
            if !is_text {
                mutation.messages[0] = CanonicalMessage::new(
                    MessageRole::Tool,
                    vec![ContentPart::ToolResult {
                        result: ToolResult::ok("result".into(), "x".repeat(bytes)),
                    }],
                );
            }
            HistoryPages::default()
                .evict(&mut mutation.messages)
                .unwrap();
            let parts = mutation.messages[0].parts.clone();
            assert!(parts.is_cold());
            assert_eq!(prefer_record_pages(std::slice::from_ref(&entry)), is_text);
            assert!(parts.is_cold(), "a display strategy hint pinned a body");
        }
    }

    #[test]
    fn only_consistently_large_append_tails_choose_record_pages() {
        let n = 8192;
        let min = SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES.div_ceil(n as usize);
        assert!(prefer_record_pages(&[batch(n - 1, min), batch(n, min)]));
        assert!(!prefer_record_pages(&[]));
        assert!(!prefer_record_pages(&[batch(0, min)]));
        assert!(!prefer_record_pages(&[batch(n, min - 1)]));
        assert!(!prefer_record_pages(&[batch(n - 1, 12), batch(n, min * 3)]));
        let mut item = batch(n, min);
        item.session_seq += 1;
        assert!(!prefer_record_pages(std::slice::from_ref(&item)));
        item.session_seq = n;
        let JournalEntry::HistoryMutated(m) = &mut item.entry else {
            unreachable!()
        };
        m.mutation = HistoryMutationKind::Replace;
        assert!(!prefer_record_pages(&[item]));
    }
}

struct StartupCandidate {
    updated_at_ms: i64,
    path: PathBuf,
}

fn order_startup_candidates(candidates: &mut [StartupCandidate]) {
    use std::cmp::Ordering;

    let order = |left: &StartupCandidate, right: &StartupCandidate| {
        right
            .updated_at_ms
            .cmp(&left.updated_at_ms)
            .then_with(|| right.path.cmp(&left.path))
    };
    // A provider can already emit the required order. Verify that with the
    // Core comparator (including path ties), never trust provider ordering.
    // For small catalogs, keep the original sort without another pass.
    if candidates.len() >= 32
        && candidates.is_sorted_by(|left, right| order(left, right) != Ordering::Greater)
    {
        return;
    }
    candidates.sort_by(order);
}

pub(crate) fn prepare_latest_workspace_session(
    service: StorageService,
    config_root: &Path,
    workspace_path: &Path,
    preview: bool,
) -> Result<Option<PreparedSession>> {
    let mut candidates: Vec<_> =
        catalog::candidates(service.clone(), config_root, Some(workspace_path))?
            .into_iter()
            .filter(|entry| entry.parent_session_id.is_none())
            .filter_map(|entry| {
                Some(StartupCandidate {
                    updated_at_ms: entry.updated_at_ms,
                    path: entry.local_path?,
                })
            })
            .collect();
    // In-place collection can keep the full descriptor buffer's capacity.
    candidates.shrink_to_fit();
    order_startup_candidates(&mut candidates);
    for StartupCandidate { path, .. } in candidates {
        match PreparedSession::open(service.clone(), path.clone(), preview)
            .and_then(PreparedSession::into_nonempty)
        {
            Ok(Some(prepared)) => return Ok(Some(prepared)),
            Ok(None) => {}
            Err(error) => eprintln!(
                "warning: cannot prepare session {}: {error:#}",
                path.display()
            ),
        }
    }
    Ok(None)
}
