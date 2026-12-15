//! Startup uses source-checked display pages without opening a writer.
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use proteus_contracts::{
    app_protocol::AppTranscriptMessage,
    contracts::{SessionStorageRequest, SessionStorageResponse},
    domain::ModelRequestUsage,
    storage::journal::{HistoryMutationKind, JournalEntry, JournalRecord},
};

use super::{
    RemoteSessionStore, StorageService, catalog,
    snapshot::{RemoteJournalSnapshot, RemoteValidatedRead},
    view::{DisplayRows, RemoteCacheSource, SessionReadView},
};

pub(crate) struct PreparedSession {
    store: RemoteSessionStore,
    history: PreparedHistory,
}

enum PreparedHistory {
    Validated(RemoteValidatedRead),
    Cached(RemoteCacheSource, SessionReadView),
    Preview(
        Vec<JournalRecord>,
        Option<Box<(RemoteCacheSource, SessionReadView)>>,
    ),
}

pub(crate) enum DisplayRestore {
    Cached(RemoteCacheSource),
    // A bounded tail cannot prove the entire source. Only the background
    // snapshot comparison may promote this already decoded candidate.
    Preview(Option<Box<(RemoteCacheSource, SessionReadView)>>),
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
        if preview && store.service.supports_display_tail() {
            let cached = store.saved_startup_candidate();
            let request = SessionStorageRequest::ReadDisplayTail {
                session: store.descriptor.session.clone(),
                source: cached.as_ref().map(|(source, _)| source.snapshot.clone()),
            };
            let response = store.request(request.clone())?;
            request.validate_response(&response)?;
            let SessionStorageResponse::DisplayTail {
                records,
                source_matches,
            } = response
            else {
                bail!("storage returned an unexpected display tail response");
            };
            let history = match cached {
                Some((source, view)) if source_matches => PreparedHistory::Cached(source, view),
                candidate => PreparedHistory::Preview(records, candidate.map(Box::new)),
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
            PreparedHistory::Cached(_, view) => view.summary.message_count,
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
            |snapshot, requests| render(snapshot, requests).map(DisplayRows::Full),
            |_| unreachable!("strict preparation uses no preview"),
        )
    }

    pub(crate) fn into_startup_view(
        self,
        render: impl FnOnce(&mut RemoteJournalSnapshot, &[ModelRequestUsage]) -> Result<DisplayRows>,
        render_preview: impl FnOnce(Vec<JournalRecord>) -> Vec<AppTranscriptMessage>,
    ) -> Result<(RemoteSessionStore, SessionReadView, Option<DisplayRestore>)> {
        let (view, cached_source) = match self.history {
            PreparedHistory::Validated(read) => (
                self.store.project_startup_view(read, true, true, render)?,
                None,
            ),
            PreparedHistory::Cached(source, view) => (view, Some(DisplayRestore::Cached(source))),
            PreparedHistory::Preview(records, candidate) => {
                let (count, revision) = preview_history_hint(&records);
                let transcript = render_preview(records);
                let view = self.store.preview_view(count, revision, transcript)?;
                (view, Some(DisplayRestore::Preview(candidate)))
            }
        };
        Ok((self.store, view, cached_source))
    }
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
