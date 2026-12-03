use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::{domain::SessionId, model_standard::CanonicalMessage};

use super::{AppContextHistorySummary, AppContextMapSnapshot, AppSessionActivity};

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
    let history = match summary {
        Some(summary) => HistorySource::Summary(summary),
        None => HistorySource::Messages(super::read_model::current_conversation(&store)?.messages),
    };
    let log = event_log_path(event_log_config_path, config_path, &workspace_path);
    build_context_map_snapshot(ContextMapInput {
        session_dir: Some(session_dir),
        session_id: Some(store.session_id()),
        workspace_path: Some(workspace_path),
        activity,
        history,
        event_log_path: log,
        diagnostics: Vec::new(),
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
        diagnostics
            .push("token usage telemetry unavailable; showing history-only fallback".to_owned());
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
