use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, anyhow};

use crate::app_server::context_map::ContextMapInput;
use crate::core::{
    SessionStore, canonicalize_session_dir_path, config_store_root, event_log_path,
    list_session_summaries, list_workspace_session_summaries,
};

use super::{HttpAppState, state::session_key as canonical_session_key};
use crate::app_server::{
    AppContextMapSnapshot, AppServerHandle, AppSessionActivity, AppSessionSummary,
    AppTranscriptMessage,
};
use proteus_contracts::app_protocol::AppTranscriptPage;

pub(super) async fn session_summaries(
    state: &HttpAppState,
    workspace: Option<PathBuf>,
) -> Result<Vec<AppSessionSummary>> {
    let config_root = state.launch.config_path.as_deref().map(config_store_root);
    let stored_workspace = workspace.clone();
    let storage = state.storage.clone();
    let stored_summaries = tokio::task::spawn_blocking(move || match (config_root, storage) {
        (Some(root), Some(storage)) => match stored_workspace.as_deref() {
            Some(cwd) => list_workspace_session_summaries(storage, &root, cwd),
            None => list_session_summaries(storage, &root),
        },
        _ => Ok(Vec::new()),
    })
    .await??;
    let activity_by_dir = state.activity_by_session_dir().await;
    let mut seen = HashSet::new();
    let mut summaries = Vec::new();

    for mut summary in stored_summaries {
        let session_key = canonical_session_key(summary.session_dir.clone());
        seen.insert(session_key.clone());
        if let Some(activity) = activity_by_dir.get(&session_key) {
            summary = summary.with_activity(activity.clone());
        }
        summaries.push(summary);
    }

    for server in state.all_servers().await {
        let Some(session_dir) = server.session_dir_path() else {
            continue;
        };
        let session_key = canonical_session_key(session_dir.clone());
        if seen.contains(&session_key) {
            continue;
        }
        if workspace
            .as_deref()
            .is_some_and(|cwd| !super::super::paths_equal(server.cwd_path(), cwd))
        {
            continue;
        }
        let activity = state.activity_for_server(&server).await;
        if let Some(summary) = known_session_summary(&server, &session_dir, activity).await? {
            seen.insert(session_key);
            summaries.push(summary);
        }
    }

    // Canonical keys are only needed while merging live sessions.
    drop(seen);
    summaries.sort_by(|left, right| {
        right
            .updated_at_ms
            .cmp(&left.updated_at_ms)
            .then_with(|| right.session_dir.cmp(&left.session_dir))
    });
    Ok(summaries)
}

async fn known_session_summary(
    server: &AppServerHandle,
    session_dir: &Path,
    activity: AppSessionActivity,
) -> Result<Option<AppSessionSummary>> {
    let transcript = server.transcript().await?;
    let message_count = transcript.len();
    let mut summary = AppSessionSummary::new(
        session_dir.to_path_buf(),
        server.session_id(),
        server.cwd_path().to_path_buf(),
        message_count,
        Some(current_time_ms()),
        transcript_preview(&transcript),
    )
    .with_activity(activity);
    summary.parent_session_id = server
        .runtime
        .session_store()
        .and_then(|store| store.parent_session_id());
    Ok(Some(summary))
}

fn transcript_preview(transcript: &[AppTranscriptMessage]) -> Option<String> {
    transcript
        .iter()
        .find(|message| message.role == "user" && !message.text.trim().is_empty())
        .or_else(|| {
            transcript
                .iter()
                .find(|message| !message.text.trim().is_empty())
        })
        .map(|message| truncate_session_preview(message.text.trim()))
}

fn truncate_session_preview(text: &str) -> String {
    let limit = 160;
    if text.chars().count() <= limit {
        text.to_owned()
    } else {
        format!("{}...", text.chars().take(limit).collect::<String>())
    }
}

fn current_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().try_into().unwrap_or(u64::MAX))
        .unwrap_or(0)
}

pub(super) async fn history_json(
    state: &HttpAppState,
    query: Option<&str>,
) -> Result<Vec<AppTranscriptMessage>> {
    let session_dir = required_session_query(query)?;
    let session_dir = state
        .resolve_session_dir(canonicalize_session_dir_path(session_dir)?)
        .await?;
    if let Some(server) = state.server_for_session_dir(&session_dir).await {
        return server.transcript().await;
    }

    let storage = state.storage_service()?;
    tokio::task::spawn_blocking(move || {
        let store = SessionStore::open(storage, session_dir)?;
        crate::app_server::read_model::current_transcript(&store)
    })
    .await
    .map_err(|error| anyhow!("cold history task failed: {error}"))?
}

pub(super) async fn context_map_json(
    state: &HttpAppState,
    query: Option<&str>,
) -> Result<AppContextMapSnapshot> {
    let session_dir = required_session_query(query)?;
    let session_dir = state
        .resolve_session_dir(canonicalize_session_dir_path(session_dir)?)
        .await?;
    if let Some(server) = state.server_for_session_dir(&session_dir).await {
        let activity = state.activity_for_server(&server).await;
        return server.context_map_snapshot(Some(activity)).await;
    }

    let event_log_config_path = state.launch.config.event_log.path.clone();
    let config_path = state.launch.config_path.clone();
    let storage = state.storage_service()?;
    tokio::task::spawn_blocking(move || {
        let store = SessionStore::open(storage, session_dir.clone())?;
        let workspace_path = store.workspace_path()?;
        #[cfg(unix)]
        let summary = store.fresh_context_summary();
        #[cfg(not(unix))]
        let summary = None;
        let history = if summary.is_some() {
            Vec::new()
        } else {
            crate::app_server::read_model::current_read_model(&store)?
                .conversation
                .messages
        };
        crate::app_server::context_map::build_context_map_snapshot_with_summary(
            ContextMapInput {
                session_dir: Some(session_dir),
                session_id: Some(store.session_id()),
                event_log_path: event_log_path(
                    &event_log_config_path,
                    config_path.as_deref(),
                    &workspace_path,
                ),
                workspace_path: Some(workspace_path),
                activity: None,
                history,
                diagnostics: Vec::new(),
            },
            summary,
        )
    })
    .await
    .map_err(|error| anyhow!("cold context task failed: {error}"))?
}

pub(super) async fn conversation_json(
    state: &HttpAppState,
    query: Option<&str>,
) -> Result<crate::contracts::ConversationView> {
    let session_dir = state
        .resolve_session_dir(canonicalize_session_dir_path(required_session_query(
            query,
        )?)?)
        .await?;
    if let Some(server) = state.server_for_session_dir(&session_dir).await {
        return server.conversation_view().await;
    }

    let storage = state.storage_service()?;
    tokio::task::spawn_blocking(move || {
        let store = SessionStore::open(storage, session_dir)?;
        Ok(crate::contracts::ConversationView::new(
            store.session_id(),
            env!("CARGO_PKG_VERSION"),
            crate::app_server::read_model::current_read_model(&store)?.conversation,
        ))
    })
    .await
    .map_err(|error| anyhow!("cold conversation task failed: {error}"))?
}

pub(super) async fn usage_json(
    state: &HttpAppState,
    query: Option<&str>,
) -> Result<Option<crate::domain::SessionUsageSnapshot>> {
    let session_dir = required_session_query(query)?;
    let session_dir = state
        .resolve_session_dir(canonicalize_session_dir_path(session_dir)?)
        .await?;
    if let Some(server) = state.server_for_session_dir(&session_dir).await {
        return server.usage_snapshot().await;
    }
    let storage = state.storage_service()?;
    let store = tokio::task::spawn_blocking(move || SessionStore::open(storage, session_dir))
        .await
        .map_err(|error| anyhow!("cold usage task failed: {error}"))??;
    store.usage_snapshot().await.map(Some)
}

pub(super) async fn latest_usage_json(
    state: &HttpAppState,
    query: Option<&str>,
) -> Result<serde_json::Value> {
    let [provider, model] = super::workspace::query_params(query, ["provider", "model"])?;
    anyhow::ensure!(
        provider.is_some() == model.is_some(),
        "provider and model must be supplied together"
    );
    let usage = usage_json(state, query).await?;
    Ok(project_latest_usage(
        usage.as_ref(),
        provider.as_deref().zip(model.as_deref()),
    ))
}

fn project_latest_usage(
    snapshot: Option<&crate::domain::SessionUsageSnapshot>,
    model: Option<(&str, &str)>,
) -> serde_json::Value {
    use crate::{contracts::ModelCallOrigin, domain::ModelUsageStatus};
    use serde_json::json;

    let Some(snapshot) = snapshot else {
        return serde_json::Value::Null;
    };
    let latest = snapshot
        .requests
        .iter()
        .filter(|row| {
            row.origin == ModelCallOrigin::Direct
                && row.status == ModelUsageStatus::Completed
                && model.is_none_or(|key| {
                    key == (row.model.provider.as_str(), row.model.model.as_str())
                })
        })
        .filter_map(|row| Some((row, row.finished_at_ms?)))
        // Same latest-finish and last-row tie rules as legacy clients.
        .max_by_key(|&(_, finish)| finish);

    match latest {
        Some((row, finish)) => json!({"requests":[{
            "model": &row.model, "origin": row.origin, "status": row.status,
            "started_at_ms": row.started_at_ms, "finished_at_ms": finish,
            "usage": row.usage.as_ref().map(|usage| json!({"output_tokens": usage.output_tokens})),
        }]}),
        None => json!({"requests":[]}),
    }
}

pub(super) async fn history_page_json(
    state: &HttpAppState,
    query: Option<&str>,
) -> Result<AppTranscriptPage> {
    let dir = state
        .resolve_session_dir(canonicalize_session_dir_path(required_session_query(
            query,
        )?)?)
        .await?;
    let [before, revision] = super::workspace::query_params(query, ["before", "revision"])?;
    let before = before.map(|value| value.parse::<usize>()).transpose()?;
    let storage = state.storage_service()?;
    tokio::task::spawn_blocking(move || {
        let store = SessionStore::open(storage, dir)?;
        #[cfg(unix)]
        {
            crate::app_server::read_model::transcript_page(&store, before, revision.as_deref())
        }
        #[cfg(not(unix))]
        {
            let _ = (store, before, revision);
            anyhow::bail!("paged history requires a source fingerprint on this platform")
        }
    })
    .await
    .map_err(|error| anyhow!("history page task failed: {error}"))?
}

/// Read the same provisional tail as resume, without opening the journal.
pub(super) async fn cached_history_tail_json(
    state: &HttpAppState,
    query: Option<&str>,
) -> Result<Option<AppTranscriptPage>> {
    let dir = canonicalize_session_dir_path(required_session_query(query)?)?;
    let storage = state.storage_service()?;
    tokio::task::spawn_blocking(move || SessionStore::open(storage, dir).ok()?.saved_display_page())
        .await
        .map_err(|error| anyhow!("saved history preview task failed: {error}"))
}

pub(super) async fn server_for_session(
    state: &HttpAppState,
    session_dir: PathBuf,
) -> Result<AppServerHandle> {
    if !session_dir.is_absolute() {
        return Err(anyhow!("session_dir must be an absolute path"));
    }
    let session_dir = state
        .resolve_session_dir(canonicalize_session_dir_path(session_dir)?)
        .await?;
    state
        .server_for_session_dir(&session_dir)
        .await
        .ok_or_else(|| {
            anyhow!(
                "session is not active; resume it first: {}",
                session_dir.display()
            )
        })
}

pub(super) fn required_session_query(query: Option<&str>) -> Result<PathBuf> {
    let mut session_dir = None;
    for pair in query
        .unwrap_or_default()
        .split('&')
        .filter(|part| !part.is_empty())
    {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if key == "session_dir" {
            if session_dir.is_some() {
                return Err(anyhow!("duplicate session_dir query parameter"));
            }
            let path = PathBuf::from(percent_decode_query_value(value)?);
            if !path.is_absolute() {
                return Err(anyhow!("session_dir must be an absolute path"));
            }
            session_dir = Some(path);
        }
    }
    session_dir.ok_or_else(|| anyhow!("missing required session_dir query parameter"))
}

pub(super) async fn server_for_query(
    state: &HttpAppState,
    query: Option<&str>,
) -> Result<AppServerHandle> {
    server_for_session(state, required_session_query(query)?).await
}

pub(super) fn percent_decode_query_value(value: &str) -> Result<String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                decoded.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                if let (Some(high), Some(low)) =
                    (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
                {
                    decoded.push((high << 4) | low);
                    index += 3;
                } else {
                    decoded.push(bytes[index]);
                    index += 1;
                }
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(decoded).map_err(anyhow::Error::from)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Compact read never activates a runtime or rebuilds the canonical projection.
pub(super) async fn tool_state_json(
    state: &HttpAppState,
    query: Option<&str>,
) -> Result<proteus_contracts::app_protocol::AppLatestToolState> {
    let dir = state
        .resolve_session_dir(canonicalize_session_dir_path(required_session_query(
            query,
        )?)?)
        .await?;
    let [name] = super::workspace::query_params(query, ["name"])?;
    let name = name.ok_or_else(|| anyhow!("name query parameter is required"))?;
    anyhow::ensure!(
        !name.is_empty() && !name.chars().any(char::is_control),
        "name must be nonempty and contain no control characters"
    );
    let storage = state.storage_service()?;
    tokio::task::spawn_blocking(move || {
        let store = SessionStore::open(storage, dir)?;
        #[cfg(unix)]
        {
            crate::app_server::read_model::latest_tool_state(&store, &name)
        }
        #[cfg(not(unix))]
        {
            let _ = (store, name);
            anyhow::bail!("tool state requires a source fingerprint on this platform")
        }
    })
    .await
    .map_err(|error| anyhow!("tool state task failed: {error}"))?
}

#[cfg(test)]
mod latest_usage_tests {
    use super::*;
    use crate::{
        contracts::ModelCallOrigin,
        domain::{
            ModelRef, ModelRequestUsage, ModelUsageStatus, SessionUsageSnapshot, new_exchange_id,
            new_session_id,
        },
        model_standard::TokenUsage,
    };

    fn row(provider: &str, model: &str, finish: i64, output: Option<u32>) -> ModelRequestUsage {
        ModelRequestUsage {
            exchange_id: new_exchange_id(),
            turn_id: None,
            model: ModelRef::new(provider, model),
            origin: ModelCallOrigin::Direct,
            started_at_ms: 1,
            finished_at_ms: Some(finish),
            status: ModelUsageStatus::Completed,
            finish_reason: None,
            usage: output.map(|tokens| TokenUsage::new(7, tokens)),
            message_count: 1,
            tool_count: 0,
            reasoning_effort: None,
            max_output_tokens: None,
        }
    }

    #[test]
    fn usage_projection_keeps_last_tie_and_unknown_usage_without_resending_history() {
        let previous = row("fixture", "model", 4, Some(500));
        let mut chosen = row("fixture", "model", 4, None);
        chosen.started_at_ms = 4;
        let other = row("fixture", "other", 5, Some(0));
        let foreign_provider = row("different", "model", 6, Some(3));
        let mut helper = row("fixture", "model", 10, Some(99));
        helper.origin = ModelCallOrigin::Auxiliary;
        let mut running = row("fixture", "model", 10, Some(99));
        running.status = ModelUsageStatus::Unfinished;
        let mut no_finish = row("fixture", "model", 11, Some(10));
        no_finish.finished_at_ms = None;
        let snapshot = SessionUsageSnapshot {
            session_id: new_session_id(),
            revision: 1,
            latest_turn_id: None,
            requests: vec![
                previous,
                chosen,
                other,
                foreign_provider,
                helper,
                running,
                no_finish,
            ],
        };
        let sample = project_latest_usage(Some(&snapshot), Some(("fixture", "model")));
        assert_eq!(
            sample,
            serde_json::json!({"requests":[{
                "model":{"provider":"fixture","model":"model"},"origin":"direct","status":"completed",
                "started_at_ms":4,"finished_at_ms":4,"usage":null
            }]})
        );
        let selected = project_latest_usage(Some(&snapshot), Some(("fixture", "other")));
        assert_eq!(selected["requests"][0]["usage"]["output_tokens"], 0);
        let all = project_latest_usage(Some(&snapshot), None);
        assert_eq!(all["requests"][0]["model"]["provider"], "different");
        assert_eq!(
            project_latest_usage(Some(&snapshot), Some(("absent", "model"))),
            serde_json::json!({"requests":[]})
        );
        assert!(project_latest_usage(None, None).is_null());
    }
}
