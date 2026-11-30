use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::{domain::SessionId, model_standard::CanonicalMessage};

use super::{AppContextHistorySummary, AppContextMapSnapshot, AppSessionActivity};

use crate::core::{SessionStore, StorageService, event_log_path, summarize_context_history};

mod telemetry;
#[cfg(test)]
mod tests;

pub(super) struct ContextMapInput {
    pub session_dir: Option<PathBuf>,
    pub session_id: Option<SessionId>,
    pub workspace_path: Option<PathBuf>,
    pub activity: Option<AppSessionActivity>,
    pub history: Vec<CanonicalMessage>,
    pub event_log_path: PathBuf,
    pub diagnostics: Vec<String>,
}

#[cfg(test)]
fn build_context_map_snapshot(input: ContextMapInput) -> Result<AppContextMapSnapshot> {
    build_context_map_snapshot_with_summary(input, None)
}

/// The caller keeps its own session path resolution and access policy.
pub(super) fn stored_snapshot(
    storage: StorageService,
    session_dir: PathBuf,
    event_log_config_path: &Path,
    config_path: Option<&Path>,
    activity: Option<AppSessionActivity>,
) -> Result<AppContextMapSnapshot> {
    let store = SessionStore::open(storage, session_dir.clone())?;
    let workspace_path = store.workspace_path()?;
    #[cfg(unix)]
    let summary = store.fresh_context_summary();
    #[cfg(not(unix))]
    let summary = None;
    let history = if summary.is_some() {
        Vec::new()
    } else {
        super::read_model::current_read_model(&store)?
            .conversation
            .messages
    };
    let log = event_log_path(event_log_config_path, config_path, &workspace_path);
    build_context_map_snapshot_with_summary(
        ContextMapInput {
            session_dir: Some(session_dir),
            session_id: Some(store.session_id()),
            workspace_path: Some(workspace_path),
            activity,
            history,
            event_log_path: log,
            diagnostics: Vec::new(),
        },
        summary,
    )
}

pub(super) fn build_context_map_snapshot_with_summary(
    input: ContextMapInput,
    summary: Option<AppContextHistorySummary>,
) -> Result<AppContextMapSnapshot> {
    let mut diagnostics = input.diagnostics;
    let history = summary.unwrap_or_else(|| summarize_context_history(&input.history));
    // Only the counts survive in the response. Do not hold the canonical messages
    // while the telemetry reader is decoding potentially large event payloads.
    drop(input.history);
    let telemetry = telemetry::read(
        &input.event_log_path,
        input.session_id,
        input.session_dir.as_deref(),
    )?;
    diagnostics.extend(telemetry.diagnostics.iter().cloned());
    let mut snapshot = AppContextMapSnapshot::new(
        input.session_dir,
        input.session_id,
        input.workspace_path,
        history,
        telemetry.tools.clone(),
    );
    snapshot.activity = input.activity;
    snapshot.latest_context = telemetry.latest_context.clone();
    snapshot.latest_usage = telemetry.latest_usage.clone();
    snapshot.latest_compaction = telemetry.latest_compaction.clone();
    if snapshot.latest_usage.is_none() {
        diagnostics
            .push("token usage telemetry unavailable; showing history-only fallback".to_owned());
    }
    snapshot.diagnostics = diagnostics;
    Ok(snapshot)
}
