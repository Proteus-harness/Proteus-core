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
        CompactTextRow, DisplayRows, PendingRows, PrefixIdentities, SealedDisplayCapture,
        SessionReadView, SessionTranscriptAppend, TranscriptRowRef, transcript_role,
    },
};
pub use workspace_dir::{decode_workspace_path, encode_workspace_path};
pub(crate) mod read_cache {
    use proteus_contracts::app_protocol::{
        AppTranscriptMessage, HISTORY_PAGE_ROWS, MAX_HISTORY_PAGE_ROWS,
    };

    use proteus_contracts::model_standard::MessagePhase;

    pub(crate) trait TranscriptRowSize: serde::Serialize {
        // These text bodies are always emitted with their full UTF-8 bytes
        // or a longer JSON escape, in addition to the row object itself.
        fn raw_body_bytes(&self) -> usize;
        fn bytes_within(&self, budget: usize) -> Option<usize>;
        // A plain row has only the role and body beyond the bounded shell.
        fn plain_string_bytes(&self) -> Option<usize>;
    }

    impl TranscriptRowSize for AppTranscriptMessage {
        fn raw_body_bytes(&self) -> usize {
            self.text.len().saturating_add(
                self.tool
                    .as_ref()
                    .and_then(|tool| tool.result.as_ref())
                    .map_or(0, String::len),
            )
        }

        fn bytes_within(&self, budget: usize) -> Option<usize> {
            super::remote::view::full_transcript_row_bytes(self, budget)
        }

        fn plain_string_bytes(&self) -> Option<usize> {
            let Self {
                message_id: _,
                timestamp_ms: _,
                phase: None | Some(MessagePhase::Commentary | MessagePhase::FinalAnswer),
                role,
                text,
                images,
                tool: None,
                subagent: None,
                streaming: _,
                turn_metrics: None,
            } = self
            else {
                return None;
            };
            images
                .is_empty()
                .then(|| role.len().saturating_add(text.len()))
        }
    }

    impl TranscriptRowSize for super::CompactTextRow {
        fn raw_body_bytes(&self) -> usize {
            self.text.as_str().len()
        }

        fn bytes_within(&self, budget: usize) -> Option<usize> {
            self.bytes_within(budget)
        }

        fn plain_string_bytes(&self) -> Option<usize> {
            match self.phase {
                None | Some(MessagePhase::Commentary | MessagePhase::FinalAnswer) => Some(
                    super::remote::view::transcript_role(&self.role)
                        .len()
                        .saturating_add(self.text.as_str().len()),
                ),
            }
        }
    }

    fn plain_row_shell_upper_bound() -> Option<usize> {
        static BOUND: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
        *BOUND.get_or_init(|| {
            // Present UUIDs have fixed-width wire text; i64::MIN is the
            // longest timestamp, and false is the longer Boolean.
            let mut row = AppTranscriptMessage {
                message_id: Some(proteus_contracts::domain::MessageId::nil()),
                timestamp_ms: Some(i64::MIN),
                phase: None,
                role: String::new(),
                text: String::new(),
                images: Vec::new(),
                tool: None,
                subagent: None,
                streaming: false,
                turn_metrics: None,
            };
            [
                None,
                Some(MessagePhase::Commentary),
                Some(MessagePhase::FinalAnswer),
            ]
            .into_iter()
            .try_fold(0usize, |max, phase| {
                row.phase = phase;
                Some(max.max(crate::json_size::encoded_len(&row, usize::MAX)?))
            })
        })
    }

    fn plain_rows_fit<T: TranscriptRowSize>(rows: &[T], budget: usize) -> bool {
        let Some(shell) = plain_row_shell_upper_bound() else {
            return false;
        };
        // A JSON string adds at most six bytes per UTF-8 byte; its quotes
        // are already in the shell. This proof only returns "all fit".
        rows.iter()
            .rev()
            .try_fold(budget, |remaining, row| {
                let body = row.plain_string_bytes()?.saturating_mul(6);
                remaining.checked_sub(shell.saturating_add(body))
            })
            .is_some()
    }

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

        pub(crate) fn bound_live_tail<T: TranscriptRowSize>(
            self,
            rows: &[T],
            range: &mut std::ops::Range<usize>,
        ) {
            // Keep at least the last row even when it exceeds the budget.
            // A one-row (or empty) window has nothing to trim.
            if range.len() <= 1 || !self.has_byte_limit() {
                return;
            }
            let mut budget = 4 * 1024 * 1024;
            // The typical short-text page fits even at the worst possible
            // escaping rate. Leave short and unproved windows on the exact
            // old path, including every row with tool or other rich fields.
            if range.len() >= 8 && plain_rows_fit(&rows[range.clone()], budget) {
                return;
            }
            for i in range.clone().rev() {
                let row = &rows[i];
                // The mandatory bodies alone exhaust the budget. Do not
                // walk a huge string in the serializer merely to reject it.
                let raw = row.raw_body_bytes();
                let bytes = if raw >= budget {
                    None
                } else if raw >= super::remote::view::WIDE_TEXT_BYTES {
                    // If the newest two mandatory bodies already exhaust
                    // the budget, their JSON cannot fit together. Only the
                    // last row can survive, regardless of its exact size.
                    if i == range.end - 1 && rows[i - 1].raw_body_bytes() >= budget - raw {
                        range.start = i;
                        return;
                    }
                    row.bytes_within(budget)
                } else {
                    crate::json_size::encoded_len(row, budget)
                };
                if let Some(bytes) = bytes {
                    budget -= bytes;
                } else {
                    range.start = (i + 1).min(range.end - 1);
                    return;
                }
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

    #[cfg(test)]
    mod budget_tests {
        use super::*;
        use proteus_contracts::app_protocol::AppTranscriptTool;

        fn text_row(text: String) -> AppTranscriptMessage {
            AppTranscriptMessage {
                message_id: None,
                timestamp_ms: None,
                phase: None,
                role: "assistant".into(),
                text,
                images: Vec::new(),
                tool: None,
                subagent: None,
                streaming: false,
                turn_metrics: None,
            }
        }

        #[test]
        fn plain_size_bound_keeps_all_rows_or_uses_exact_typed_fallback() {
            const LIMIT: usize = 4 * 1024 * 1024;
            let mut rows = vec![text_row("é🦀\t\0\n".repeat(79)); 12];
            rows[3].timestamp_ms = Some(i64::MIN);
            rows[3].role = "\nquoted\"".into();
            rows[7].phase = Some(MessagePhase::FinalAnswer);
            rows[7].message_id = Some(proteus_contracts::domain::MessageId::from_u128(u128::MAX));
            rows[11].timestamp_ms = None;
            rows[11].streaming = true;
            let total: usize = rows
                .iter()
                .map(|row| serde_json::to_vec(row).unwrap().len())
                .sum();
            assert!(plain_rows_fit(&rows, LIMIT));
            assert!(!plain_rows_fit(&rows, total - 1));

            rows[0].text = "\0".repeat(2 * 1024 * 1024);
            assert!(!plain_rows_fit(&rows, LIMIT));
            let window = TranscriptWindow::startup(rows.len());
            let mut range = window.range(rows.len()).unwrap();
            window.bound_live_tail(&rows, &mut range);
            assert_eq!(range, 1..rows.len());
        }

        #[test]
        fn a_mandatory_last_row_is_kept_without_trimming_its_body() {
            const LIMIT: usize = 4 * 1024 * 1024;
            let rows = [text_row("older".into()), text_row("\0".repeat(LIMIT))];
            for (window, total, expected) in [
                (TranscriptWindow::startup(0), 0, 0..0),
                (TranscriptWindow::startup(1), 1, 0..1),
                (TranscriptWindow::new(None, 1).unwrap(), 2, 1..2),
                (
                    TranscriptWindow::new(Some(1), 1).unwrap().bounded(),
                    2,
                    0..1,
                ),
            ] {
                let mut range = window.range(total).unwrap();
                window.bound_live_tail(&rows[..total], &mut range);
                assert_eq!(range, expected);
            }
        }

        #[test]
        fn two_wide_mandatory_bodies_prune_only_when_the_encoded_suffix_requires_it() {
            const LIMIT: usize = 4 * 1024 * 1024;
            let newest = LIMIT / 2;
            for (older, escaped, expected) in [
                (newest - 1024, false, 0..2),
                (newest, false, 1..2),
                (newest + 1, false, 1..2),
                (newest - 1024, true, 1..2),
            ] {
                let rows = [
                    text_row("x".repeat(older)),
                    text_row(if escaped {
                        "\n".repeat(newest)
                    } else {
                        "y".repeat(newest)
                    }),
                ];
                let window = TranscriptWindow::startup(rows.len());
                let mut range = window.range(rows.len()).unwrap();
                window.bound_live_tail(&rows, &mut range);
                assert_eq!(range, expected);
            }
        }

        #[test]
        fn oversized_mandatory_bodies_preserve_exact_history_window_and_last_row() {
            const LIMIT: usize = 4 * 1024 * 1024;
            let tail = || text_row("last".into());
            let remaining = LIMIT - serde_json::to_vec(&tail()).unwrap().len();
            for len in [remaining - 512, remaining - 1, remaining, remaining + 1] {
                for placement in 0..3 {
                    let body = "x".repeat(len);
                    let (mut row, tail_row) = if placement == 0 {
                        (text_row(body), tail())
                    } else {
                        let mut tool_row = text_row("x".repeat(len / 2));
                        tool_row.tool = Some(AppTranscriptTool {
                            parent_call_id: None,
                            terminal: None,
                            call_id: "tool-fixture".into(),
                            name: "read_file".into(),
                            args: serde_json::json!({"path":"fixture.txt"}),
                            effective_args: None,
                            status: "done".into(),
                            result: Some(body[len / 2..].to_owned()),
                            metadata: serde_json::Value::Null,
                        });
                        (tool_row, tail())
                    };
                    if placement == 2 {
                        // Escaping can still exhaust the budget even if the
                        // sum of the raw bodies does not.
                        row.text.replace_range(..2048, &"\0".repeat(2048));
                    }
                    let rows = [row, tail_row];
                    let window = TranscriptWindow::startup(rows.len());
                    let mut range = window.range(rows.len()).unwrap();
                    window.bound_live_tail(&rows, &mut range);
                    let fits = serde_json::to_vec(&rows[0]).unwrap().len() <= remaining;
                    assert_eq!(range, (usize::from(!fits))..2);
                }
            }

            let rows = [tail(), text_row("🦀".repeat(LIMIT / 4))];
            let window = TranscriptWindow::startup(rows.len());
            let mut range = window.range(rows.len()).unwrap();
            window.bound_live_tail(&rows, &mut range);
            assert_eq!(range, 1..2);

            let unbounded = TranscriptWindow::new(Some(2), 2).unwrap();
            let mut range = unbounded.range(rows.len()).unwrap();
            unbounded.bound_live_tail(&rows, &mut range);
            assert_eq!(range, 0..2);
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
