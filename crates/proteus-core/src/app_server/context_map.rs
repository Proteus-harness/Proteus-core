use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::{domain::SessionId, model_standard::CanonicalMessage};

use super::{
    AppContextHistorySummary, AppContextMapSnapshot, AppContextUsageSnapshot, AppSessionActivity,
};

use crate::core::{SessionStore, StorageService, event_log_path, summarize_context_history};

mod telemetry;
#[cfg(test)]
mod tests;

pub(super) enum HistorySource {
    Summary(AppContextHistorySummary),
    Messages(Vec<CanonicalMessage>),
}

pub(super) struct ContextMapInput {
    pub session_dir: Option<PathBuf>,
    pub session_id: Option<SessionId>,
    pub workspace_path: Option<PathBuf>,
    pub activity: Option<AppSessionActivity>,
    pub history: HistorySource,
    pub event_log_path: PathBuf,
    pub diagnostics: Vec<String>,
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
    let summary = match summary {
        Some(summary) => summary,
        None => super::read_model::current_context_summary(&store)?,
    };
    let log = event_log_path(event_log_config_path, config_path, &workspace_path);
    build_context_map_snapshot(ContextMapInput {
        session_dir: Some(session_dir),
        session_id: Some(store.session_id()),
        workspace_path: Some(workspace_path),
        activity,
        history: HistorySource::Summary(summary),
        event_log_path: log,
        diagnostics: Vec::new(),
    })
}

pub(super) fn stored_latest_usage(
    storage: StorageService,
    session_dir: PathBuf,
    event_log_config_path: &Path,
    config_path: Option<&Path>,
) -> Result<Option<AppContextUsageSnapshot>> {
    let store = SessionStore::open(storage, session_dir.clone())?;
    let log = event_log_path(event_log_config_path, config_path, &store.workspace_path()?);
    latest_usage(&log, Some(store.session_id()), Some(&session_dir))
}

/// The context indicator only needs telemetry. Share the same cache as the full
/// report without opening the conversation or computing its history summary.
pub(super) fn latest_usage(
    event_log_path: &Path,
    session_id: Option<SessionId>,
    session_dir: Option<&Path>,
) -> Result<Option<AppContextUsageSnapshot>> {
    let telemetry = telemetry::read(event_log_path, session_id, session_dir)?;
    Ok(match std::sync::Arc::try_unwrap(telemetry) {
        Ok(telemetry) => telemetry.latest_usage,
        Err(telemetry) => telemetry.latest_usage.clone(),
    })
}

pub(super) fn build_context_map_snapshot(input: ContextMapInput) -> Result<AppContextMapSnapshot> {
    // Drop canonical messages before decoding potentially large telemetry events.
    let history = match input.history {
        HistorySource::Summary(summary) => summary,
        HistorySource::Messages(messages) => summarize_context_history(&messages),
    };
    // Cache hits keep their immutable snapshot. Uncached reads can transfer
    // their freshly built buffers directly into the response.
    let telemetry::Telemetry {
        tools,
        latest_context,
        latest_usage,
        latest_compaction,
        diagnostics: log_diagnostics,
    } = std::sync::Arc::unwrap_or_clone(telemetry::read(
        &input.event_log_path,
        input.session_id,
        input.session_dir.as_deref(),
    )?);
    let mut diagnostics = if input.diagnostics.is_empty() {
        log_diagnostics
    } else {
        let mut diagnostics = input.diagnostics;
        diagnostics.extend(log_diagnostics);
        diagnostics
    };
    if latest_usage.is_none() {
        // Other context diagnostics may still be available without a usage sample.
        diagnostics.push("token usage telemetry unavailable".to_owned());
    }
    Ok(AppContextMapSnapshot {
        session_dir: input.session_dir,
        session_id: input.session_id,
        workspace_path: input.workspace_path,
        activity: input.activity,
        history,
        tools,
        latest_context,
        latest_usage,
        latest_compaction,
        diagnostics,
    })
}
