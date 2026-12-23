//! Session persistence is provided by the selected external storage service.
use crate::{
    contracts::SessionStorage,
    core::{AppConfig, ModuleCatalog},
};
use anyhow::{Context, Result, anyhow};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
mod context_summary;
mod path_identity;
pub(crate) use path_identity::canonicalize_unmaterialized_path as canonicalize_session_dir_ref;
pub(crate) mod remote;
mod workspace_dir;
pub(crate) use context_summary::summarize_context_history;
pub use remote::RemoteSessionStore as SessionStore;
pub use remote::StorageService;
pub(crate) use remote::catalog::delete as delete_stored_session;
pub(crate) use remote::catalog::list_display as list_display_session_summaries;
pub use remote::catalog::list_session_locations_for_audit;
pub(crate) use remote::{
    prepared::{
        DisplayRestore, PreparedSession, RefreshedDisplay, prepare_latest_workspace_session,
    },
    snapshot::{DisplayRecords, StagedRenderRecord, StagedTextRow},
    view::{
        CompactTextRow, DisplayRows, PrefixIdentities, SealedDisplayCapture, SessionReadView,
        SessionTranscriptAppend, TranscriptRowRef, transcript_role,
    },
};
pub use workspace_dir::{decode_workspace_path, encode_workspace_path};
pub(crate) mod read_cache {
    use proteus_contracts::app_protocol::{HISTORY_PAGE_ROWS, MAX_HISTORY_PAGE_ROWS};
    /// One validated display window. On-disk leaves and startup snapshots
    /// retain their own sizes regardless of the size requested over HTTP.
    #[derive(Clone, Copy)]
    pub(crate) struct TranscriptWindow {
        before: Option<usize>,
        rows: usize,
        bounded: bool,
    }

    impl TranscriptWindow {
        /// The preview is never a source of verified rows. Keep its width so
        /// the reader does not lose the upper half when verification finishes.
        pub(crate) fn startup(preview_rows: usize) -> Self {
            Self {
                before: None,
                rows: preview_rows.clamp(HISTORY_PAGE_ROWS, MAX_HISTORY_PAGE_ROWS),
                bounded: true,
            }
        }

        pub(crate) fn bounded(mut self) -> Self {
            self.bounded = true;
            self
        }

        pub(crate) fn has_byte_limit(self) -> bool {
            self.bounded || self.before.is_none()
        }

        pub(crate) fn bound_live_tail<T: serde::Serialize>(
            self,
            rows: &[T],
            range: &mut std::ops::Range<usize>,
        ) {
            if !self.has_byte_limit() {
                return;
            }
            let mut budget = 4 * 1024 * 1024;
            for i in range.clone().rev() {
                let Some(bytes) = crate::json_size::encoded_len(&rows[i], budget) else {
                    range.start = (i + 1).min(range.end - 1);
                    return;
                };
                budget -= bytes;
            }
        }

        pub(crate) fn new(before: Option<usize>, rows: usize) -> anyhow::Result<Self> {
            anyhow::ensure!(
                (1..=MAX_HISTORY_PAGE_ROWS).contains(&rows),
                "history page limit must be between 1 and {MAX_HISTORY_PAGE_ROWS}"
            );
            Ok(Self {
                before,
                rows,
                bounded: false,
            })
        }

        // Report the position error only after the caller verifies the source.
        pub(crate) fn range(self, total: usize) -> Result<std::ops::Range<usize>, &'static str> {
            let end = self.before.unwrap_or(total);
            (end <= total)
                .then(|| end.saturating_sub(self.rows)..end)
                .ok_or("history position is outside the requested revision")
        }
    }

    impl From<Option<usize>> for TranscriptWindow {
        fn from(before: Option<usize>) -> Self {
            Self {
                before,
                rows: HISTORY_PAGE_ROWS,
                bounded: false,
            }
        }
    }

    pub(crate) use super::remote::view::RemoteCacheSource as SourceFingerprint;
}
pub fn configured_session_storage(
    config: &AppConfig,
    cwd: &Path,
) -> Result<Arc<dyn SessionStorage>> {
    ModuleCatalog::selected_session_storage(config, cwd)?
        .ok_or_else(|| anyhow!("no session storage module is selected"))
}
pub(crate) fn session_storage_binding(config: &AppConfig) -> Result<Option<serde_json::Value>> {
    use serde_json::{Map, Value};

    let Some(id) = config.modules.session_storage.as_deref() else {
        return Ok(None);
    };
    let slot = "session_storage";
    let components = config
        .export_owners(slot, id)
        .map(|(name, component)| serde_json::to_value((name, component.execution_identity())))
        .collect::<serde_json::Result<Vec<_>>>()?;
    // These values already own their JSON trees. Move them into the binding
    // instead of feeding the complete config and identity list through serde again.
    Ok(Some(Value::Object(Map::from_iter([
        ("id".into(), id.into()),
        ("components".into(), Value::Array(components)),
        ("config".into(), config.process_export_config(slot, id)?),
    ]))))
}
pub(super) fn open_canonical_journal(storage: StorageService, path: &Path) -> Result<SessionStore> {
    SessionStore::open(storage, path.to_path_buf()).with_context(|| {
        format!(
            "failed to open canonical session journal at {}",
            path.display()
        )
    })
}

/// Read-only diagnostics validate the whole journal without projecting state.
pub(super) fn read_canonical_journal(
    storage: StorageService,
    path: &Path,
) -> Result<(SessionStore, Vec<super::JournalRecord>)> {
    let store = open_canonical_journal(storage, path)?;
    let records = store.load_validated_records()?;
    Ok((store, records))
}

pub fn list_session_summaries(
    service: StorageService,
    root: &Path,
) -> Result<Vec<proteus_contracts::app_protocol::AppSessionSummary>> {
    remote::catalog::list(service, root, None, false)
}
pub fn list_workspace_session_summaries(
    service: StorageService,
    root: &Path,
    cwd: &Path,
) -> Result<Vec<proteus_contracts::app_protocol::AppSessionSummary>> {
    remote::catalog::list(service, root, Some(cwd), false)
}
pub fn list_session_summaries_for_audit(
    service: StorageService,
    root: &Path,
    cwd: Option<&Path>,
) -> Result<Vec<proteus_contracts::app_protocol::AppSessionSummary>> {
    remote::catalog::list(service, root, cwd, true)
}
pub async fn delete_workspace_session(
    service: StorageService,
    root: &Path,
    cwd: &Path,
    path: PathBuf,
) -> Result<bool> {
    delete_stored_session(service, root, Some(cwd), path).await
}
pub fn canonicalize_session_dir_path(path: PathBuf) -> Result<PathBuf> {
    canonicalize_session_dir_ref(&path)
}
pub(crate) fn subscribe_catalog_updates() -> tokio::sync::watch::Receiver<u64> {
    remote::catalog::subscribe_updates()
}

#[cfg(test)]
mod checkpoint_tests;
