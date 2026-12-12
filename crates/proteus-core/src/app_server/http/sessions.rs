use std::{borrow::Cow, collections::HashSet, path::PathBuf};

use anyhow::{Result, anyhow};
use hyper::StatusCode;
use serde::{Serializer, ser::SerializeSeq};

use crate::core::{
    SessionStore, canonicalize_session_dir_path, config_store_root, list_display_session_summaries,
};

use super::{
    HttpAppState, HttpResponse,
    query::{query_params, required_session_query},
    responses::{encoded_json_response, json_response},
    state::session_key_ref as canonical_session_key,
};
use crate::app_server::{
    AppContextUsageSnapshot, AppServerHandle, AppSessionActivity, AppSessionSummary, FullTranscript,
};
use proteus_contracts::{
    app_protocol::{AppTranscriptPage, AppTranscriptTurns},
    contracts::ModelCallOrigin,
    domain::{ModelRef, ModelRequestUsage, ModelUsageStatus},
};

pub(super) async fn session_summaries_response(
    state: &HttpAppState,
    workspace: Option<PathBuf>,
) -> Result<HttpResponse> {
    let summaries = session_summaries(state, workspace).await?;
    Ok(encoded_json_response(
        StatusCode::OK,
        encode_rows(summaries),
    ))
}

pub(super) async fn session_summaries(
    state: &HttpAppState,
    workspace: Option<PathBuf>,
) -> Result<Vec<AppSessionSummary>> {
    let config_root = state.launch.config_path.as_deref().map(config_store_root);
    let stored_workspace = workspace.clone();
    let storage = state.storage.clone();
    let display_only = storage
        .as_ref()
        .is_some_and(|service| service.supports_display_tail());
    let stored_summaries = tokio::task::spawn_blocking(move || match (config_root, storage) {
        (Some(root), Some(storage)) => {
            list_display_session_summaries(storage, &root, stored_workspace.as_deref())
        }
        _ => Ok(Vec::new()),
    })
    .await??;
    // Merge against one roster, without holding the directory mutex while
    // reading activity or history from a session.
    let live = state.session_servers.lock().await.clone();
    let mut matched_live = HashSet::new();
    let mut summaries = stored_summaries;

    if !live.is_empty() {
        for summary in &mut summaries {
            let session_key = canonical_session_key(&summary.session_dir);
            if let Some((key, server)) = live.get_key_value(session_key.as_ref()) {
                matched_live.insert(key);
                summary.activity = Some(state.activity_for_server(server).await);
                if display_only && summary.message_count == 0 {
                    let (count, preview) = resident_session_summary(server);
                    summary.message_count = count;
                    summary.preview = preview;
                }
            }
        }
    }

    // All matched keys came from this fixed roster. Once its unmatched
    // entries have been visited, the rest can only be stored rows.
    let unmatched = live.len() - matched_live.len();
    for server in live
        .iter()
        .filter_map(|(key, server)| (!matched_live.contains(key)).then_some(server))
        .take(unmatched)
    {
        if workspace
            .as_deref()
            .is_some_and(|cwd| !super::super::paths_equal(server.cwd_path(), cwd))
        {
            continue;
        }
        let Some(store) = server.runtime.session_store() else {
            continue;
        };
        if server.fresh_http_session && !server.events.has_resident_transcript_rows() {
            continue;
        }
        let activity = state.activity_for_server(server).await;
        summaries.push(known_session_summary(server, store, activity, display_only).await?);
    }
    summaries.sort_by(|left, right| {
        right
            .updated_at_ms
            .cmp(&left.updated_at_ms)
            .then_with(|| right.session_dir.cmp(&left.session_dir))
    });
    Ok(summaries)
}

fn resident_session_summary(server: &AppServerHandle) -> (usize, Option<String>) {
    server.events.resident_catalog_summary().unwrap_or_default()
}

async fn known_session_summary(
    server: &AppServerHandle,
    store: &SessionStore,
    activity: AppSessionActivity,
    display_only: bool,
) -> Result<AppSessionSummary> {
    let (message_count, preview) = if display_only {
        resident_session_summary(server)
    } else {
        server.transcript_summary().await?
    };
    let mut summary = AppSessionSummary::new(
        store.session_dir().to_path_buf(),
        server.session_id(),
        server.cwd_path().to_path_buf(),
        message_count,
        store.descriptor_updated_at_ms(),
        preview,
    )
    .with_activity(activity);
    summary.parent_session_id = store.parent_session_id();
    Ok(summary)
}

pub(super) async fn history_response(
    state: &HttpAppState,
    query: Option<&str>,
) -> Result<HttpResponse> {
    let session_dir = required_session_query(query)?;
    let session_dir = state
        .resolve_session_dir(canonicalize_session_dir_path(session_dir)?)
        .await?;
    if let Some(server) = state.server_for_session_dir(&session_dir).await {
        return Ok(encoded_json_response(
            StatusCode::OK,
            server.read_transcript().await?.into_json(),
        ));
    }

    let storage = state.storage_service()?;
    tokio::task::spawn_blocking(move || {
        let store = SessionStore::open(storage, session_dir)?;
        let body = match cached_history_body(&store) {
            Some(body) => body,
            None => {
                let rows = crate::app_server::read_model::rebuild_current_transcript(&store)?;
                encode_rows(rows)
            }
        };
        Ok(encoded_json_response(StatusCode::OK, body))
    })
    .await
    .map_err(|error| anyhow!("cold history task failed: {error}"))?
}

fn cached_history_body(store: &SessionStore) -> Option<serde_json::Result<Vec<u8>>> {
    let mut body = Vec::with_capacity(128);
    let mut serializer = serde_json::Serializer::new(&mut body);
    let mut seq = serializer.serialize_seq(None).ok()?;
    let mut error = None;
    // Encode as pages are decoded, but make no bytes observable until all
    // pages and the final source identity check have succeeded.
    store.visit_fresh_transcript(|row| {
        if error.is_none() {
            error = seq.serialize_element(row).err();
        }
    })?;
    Some(match error {
        Some(error) => Err(error),
        None => seq.end().map(|()| body),
    })
}

impl FullTranscript {
    fn into_json(self) -> serde_json::Result<Vec<u8>> {
        match self {
            // A resident view is shared; archived and rebuilt rows belong to this read.
            Self::Resident(parts) => encode_rows(parts.rows()),
            Self::Owned(rows) => encode_rows(rows),
            #[cfg(unix)]
            Self::Archived { rows, tail } => encode_rows(rows.into_iter().chain(tail)),
        }
    }
}

fn encode_rows(
    rows: impl IntoIterator<Item = impl serde::Serialize>,
) -> serde_json::Result<Vec<u8>> {
    let mut body = Vec::with_capacity(128);
    // Drop each owned row once written; only a complete JSON response is observable.
    serde_json::Serializer::new(&mut body).collect_seq(rows)?;
    Ok(body)
}

pub(super) async fn context_response(
    state: &HttpAppState,
    query: Option<&str>,
) -> Result<HttpResponse> {
    let usage_only = query
        .unwrap_or_default()
        .split('&')
        .any(|pair| pair == "view=usage");
    let session_dir = required_session_query(query)?;
    let session_dir = state
        .resolve_session_dir(canonicalize_session_dir_path(session_dir)?)
        .await?;
    if let Some(server) = state.server_for_session_dir(&session_dir).await {
        if usage_only {
            return Ok(context_usage_response(
                server.context_usage_snapshot().await?,
            ));
        }
        let activity = state.activity_for_server(&server).await;
        return Ok(json_response(
            StatusCode::OK,
            &server.context_map_snapshot(Some(activity)).await?,
        ));
    }

    let event_log_config_path = state.launch.config.event_log.path.clone();
    let config_path = state.launch.config_path.clone();
    let storage = state.storage_service()?;
    if usage_only {
        let usage = tokio::task::spawn_blocking(move || {
            crate::app_server::context_map::stored_latest_usage(
                storage,
                session_dir,
                &event_log_config_path,
                config_path.as_deref(),
            )
        })
        .await
        .map_err(|error| anyhow!("cold context usage task failed: {error}"))??;
        return Ok(context_usage_response(usage));
    }
    let snapshot = tokio::task::spawn_blocking(move || {
        crate::app_server::context_map::stored_snapshot(
            storage,
            session_dir,
            &event_log_config_path,
            config_path.as_deref(),
            None,
        )
    })
    .await
    .map_err(|error| anyhow!("cold context task failed: {error}"))??;
    Ok(json_response(StatusCode::OK, &snapshot))
}

fn context_usage_response(latest_usage: Option<AppContextUsageSnapshot>) -> HttpResponse {
    #[derive(serde::Serialize)]
    struct Usage {
        latest_usage: Option<AppContextUsageSnapshot>,
    }
    json_response(StatusCode::OK, &Usage { latest_usage })
}

// Distinct views share only the right to attempt a cold repair, never a result.
enum DisplayLookup<T> {
    Ready(T),
    #[cfg(unix)]
    Cold(SessionStore),
}

#[cfg(unix)]
async fn repair_current_display<T: Send + 'static>(
    store: SessionStore,
    read: impl FnOnce(&SessionStore) -> Result<T> + Send + 'static,
) -> std::result::Result<Result<T>, tokio::task::JoinError> {
    let guard = store.lock_display_repair().await;
    tokio::task::spawn_blocking(move || {
        // A disconnected request can leave blocking work running. Keep ownership
        // here. Each reader must recheck its own cache before attempting a rebuild.
        let _guard = guard;
        read(&store)
    })
    .await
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
    const TASK: &str = "cold conversation task failed";
    let lookup = tokio::task::spawn_blocking(move || -> Result<_> {
        let store = SessionStore::open(storage, session_dir)?;
        #[cfg(unix)]
        {
            Ok(match store.fresh_read_conversation() {
                Some(snapshot) => DisplayLookup::Ready(
                    crate::app_server::conversation::project_view(store.session_id(), snapshot),
                ),
                None => DisplayLookup::Cold(store),
            })
        }
        #[cfg(not(unix))]
        {
            Ok(DisplayLookup::Ready(
                crate::app_server::conversation::project_view(
                    store.session_id(),
                    crate::app_server::read_model::current_conversation(&store)?,
                ),
            ))
        }
    })
    .await
    .map_err(|error| anyhow!("{TASK}: {error}"))??;
    match lookup {
        DisplayLookup::Ready(view) => Ok(view),
        #[cfg(unix)]
        DisplayLookup::Cold(store) => repair_current_display(store, |store| {
            Ok(crate::app_server::conversation::project_view(
                store.session_id(),
                crate::app_server::read_model::current_conversation(store)?,
            ))
        })
        .await
        .map_err(|error| anyhow!("{TASK}: {error}"))?,
    }
}

pub(super) async fn usage_response(
    state: &HttpAppState,
    query: Option<&str>,
) -> Result<HttpResponse> {
    let [source] = query_params(query, ["source"])?;
    project_usage_json(
        state,
        query,
        usage_cache_only(source.as_deref())?,
        |usage| json_response(StatusCode::OK, &usage.as_deref()),
    )
    .await
}

fn usage_cache_only(source: Option<&str>) -> Result<bool> {
    match source {
        None => Ok(false),
        Some("cache") => Ok(true),
        Some(_) => anyhow::bail!("unsupported usage source"),
    }
}

async fn project_usage_json<T: Send + 'static>(
    state: &HttpAppState,
    query: Option<&str>,
    cache_only: bool,
    project: impl FnOnce(Option<Cow<'_, crate::domain::SessionUsageSnapshot>>) -> T + Send + 'static,
) -> Result<T> {
    let session_dir = required_session_query(query)?;
    let session_dir = state
        .resolve_session_dir(canonicalize_session_dir_path(session_dir)?)
        .await?;
    // After admission, storage can answer without retaining a live session owner.
    let (store, live) = match state.server_for_session_dir(&session_dir).await {
        Some(server) => {
            if cache_only && server.usage_publication_pending().await {
                return Ok(project(None));
            }
            if !cache_only
                && server
                    .display_refresh
                    .as_ref()
                    .is_some_and(|refresh| refresh.borrow().is_none())
            {
                // Recovery already projects usage. Wait before acquiring any
                // writer lock or asking storage for another strict replay.
                server.wait_for_display_refresh().await?;
            }
            (server.runtime.session_store().cloned(), true)
        }
        None => {
            let storage = state.storage_service()?;
            let opened =
                tokio::task::spawn_blocking(move || SessionStore::open(storage, session_dir))
                    .await
                    .map_err(|error| anyhow!("cold usage task failed: {error}"))??;
            (Some(opened), false)
        }
    };
    match store {
        Some(store) if cache_only => store.project_cached_usage(live, project).await,
        Some(store) => store.project_usage(move |usage| project(Some(usage))).await,
        None => Ok(project(None)),
    }
}

pub(super) async fn latest_usage_response(
    state: &HttpAppState,
    query: Option<&str>,
) -> Result<HttpResponse> {
    let [provider, model, source] = query_params(query, ["provider", "model", "source"])?;
    anyhow::ensure!(
        provider.is_some() == model.is_some(),
        "provider and model must be supplied together"
    );
    project_usage_json(
        state,
        query,
        usage_cache_only(source.as_deref())?,
        move |usage| {
            let model = provider.as_deref().zip(model.as_deref());
            let latest = usage
                .as_deref()
                .map(|usage| latest_usage(&usage.requests, model));
            json_response(StatusCode::OK, &latest)
        },
    )
    .await
}

#[derive(serde::Serialize)]
struct LatestUsage<'a> {
    // The wire contract is an empty or singleton array, never null here.
    #[serde(serialize_with = "serialize_latest_requests")]
    requests: Option<LatestUsageRow<'a>>,
}

fn serialize_latest_requests<S: Serializer>(
    row: &Option<LatestUsageRow<'_>>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    serde::Serialize::serialize(row.as_slice(), serializer)
}

// Match the original insertion order (serde_json/preserve_order is enabled
// by the pinned ACP dependency). Only the public subset is exposed.
#[derive(serde::Serialize)]
struct LatestUsageRow<'a> {
    model: &'a ModelRef,
    origin: ModelCallOrigin,
    status: ModelUsageStatus,
    started_at_ms: i64,
    finished_at_ms: i64,
    usage: Option<LatestOutputUsage>,
}

#[derive(serde::Serialize)]
struct LatestOutputUsage {
    output_tokens: u32,
}

fn latest_usage<'a>(
    requests: &'a [ModelRequestUsage],
    model: Option<(&str, &str)>,
) -> LatestUsage<'a> {
    // Walk from the end so the last row wins ties. Earlier rows can still
    // finish later; only check their model when their timestamp can win.
    let mut rows = requests.iter().rev().filter(|row| {
        row.origin == ModelCallOrigin::Direct && row.status == ModelUsageStatus::Completed
    });
    let matches_model = |row: &ModelRequestUsage| {
        model.is_none_or(|key| key == (row.model.provider.as_str(), row.model.model.as_str()))
    };
    let newest = rows
        .find_map(|row| {
            let finish = row.finished_at_ms?;
            matches_model(row).then_some((row, finish))
        })
        .map(|first| {
            rows.fold(first, |best, row| match row.finished_at_ms {
                Some(finish) if finish > best.1 && matches_model(row) => (row, finish),
                _ => best,
            })
        });
    let row = newest.map(|(row, finish)| LatestUsageRow {
        model: &row.model,
        origin: row.origin,
        status: row.status,
        started_at_ms: row.started_at_ms,
        finished_at_ms: finish,
        usage: row.usage.as_ref().map(|usage| LatestOutputUsage {
            output_tokens: usage.output_tokens,
        }),
    });

    LatestUsage { requests: row }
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
    let [before, revision, limit] = query_params(query, ["before", "revision", "limit"])?;
    let before = before.map(|value| value.parse::<usize>()).transpose()?;
    let rows = limit
        .map(|value| value.parse::<usize>())
        .transpose()?
        .unwrap_or(proteus_contracts::app_protocol::HISTORY_PAGE_ROWS);
    let window = crate::core::session_read_cache::TranscriptWindow::new(before, rows)?;
    let storage = state.storage_service()?;
    let join_error = |error| anyhow!("history page task failed: {error}");
    let lookup = tokio::task::spawn_blocking(move || -> Result<_> {
        let store = SessionStore::open(storage, dir)?;
        #[cfg(unix)]
        {
            if let Some(revision) = revision.as_deref() {
                // Retained named revisions need not match the current journal.
                return crate::app_server::read_model::transcript_page(
                    &store,
                    window,
                    Some(revision),
                )
                .map(DisplayLookup::Ready);
            }
            Ok(match store.read_saved_transcript_page(window, None)? {
                Some(page) => DisplayLookup::Ready(page),
                None => DisplayLookup::Cold(store),
            })
        }
        #[cfg(not(unix))]
        {
            let _ = (store, window, revision);
            anyhow::bail!("paged history requires a source fingerprint on this platform")
        }
    })
    .await
    .map_err(join_error)??;
    match lookup {
        DisplayLookup::Ready(page) => Ok(page),
        #[cfg(unix)]
        DisplayLookup::Cold(store) => repair_current_display(store, move |store| {
            crate::app_server::read_model::transcript_page(store, window, None)
        })
        .await
        .map_err(join_error)?,
    }
}

/// Read the prompt positions in a named projection without opening a runtime.
pub(super) async fn history_turns_json(
    state: &HttpAppState,
    query: Option<&str>,
) -> Result<AppTranscriptTurns> {
    let dir = state
        .resolve_session_dir(canonicalize_session_dir_path(required_session_query(
            query,
        )?)?)
        .await?;
    let [revision] = query_params(query, ["revision"])?;
    let revision = revision.ok_or_else(|| anyhow!("missing required revision query parameter"))?;
    let storage = state.storage_service()?;
    tokio::task::spawn_blocking(move || {
        SessionStore::open(storage, dir)?
            .saved_transcript_turns(&revision)
            .ok_or_else(|| anyhow!("history revision unavailable; refresh the session snapshot"))
    })
    .await
    .map_err(|error| anyhow!("history turns task failed: {error}"))?
}

/// Read a provisional tail without checking the current journal source.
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

pub(super) async fn server_for_query(
    state: &HttpAppState,
    query: Option<&str>,
) -> Result<AppServerHandle> {
    server_for_session(state, required_session_query(query)?).await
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
    let [name] = query_params(query, ["name"])?;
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

    fn project_json(
        snapshot: Option<&SessionUsageSnapshot>,
        model: Option<(&str, &str)>,
    ) -> serde_json::Value {
        serde_json::to_value(snapshot.map(|s| latest_usage(&s.requests, model))).unwrap()
    }

    #[test]
    fn an_earlier_request_can_finish_after_the_last_matching_row() {
        let snapshot = SessionUsageSnapshot {
            session_id: new_session_id(),
            revision: 1,
            latest_turn_id: None,
            requests: vec![
                row("fixture", "model", 9, Some(42)),
                row("fixture", "other", 10, Some(100)),
                row("fixture", "model", 2, Some(7)),
            ],
        };
        let result = project_json(Some(&snapshot), Some(("fixture", "model")));
        assert_eq!(result["requests"][0]["usage"]["output_tokens"], 42);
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
        let sample = project_json(Some(&snapshot), Some(("fixture", "model")));
        assert_eq!(
            sample,
            serde_json::json!({"requests":[{
                "model":{"provider":"fixture","model":"model"},"origin":"direct","status":"completed",
                "started_at_ms":4,"finished_at_ms":4,"usage":null
            }]})
        );
        let body = serde_json::to_string(&latest_usage(
            &snapshot.requests,
            Some(("fixture", "model")),
        ))
        .unwrap();
        assert_eq!(
            body,
            r#"{"requests":[{"model":{"provider":"fixture","model":"model"},"origin":"direct","status":"completed","started_at_ms":4,"finished_at_ms":4,"usage":null}]}"#
        );
        let selected = project_json(Some(&snapshot), Some(("fixture", "other")));
        assert_eq!(selected["requests"][0]["usage"]["output_tokens"], 0);
        let all = project_json(Some(&snapshot), None);
        assert_eq!(all["requests"][0]["model"]["provider"], "different");
        assert_eq!(
            project_json(Some(&snapshot), Some(("absent", "model"))),
            serde_json::json!({"requests":[]})
        );
        assert!(project_json(None, None).is_null());

        for source in [Cow::Borrowed(&snapshot), Cow::Owned(snapshot.clone())] {
            let chosen = &source.requests[1].model;
            let latest = latest_usage(&source.requests, Some(("fixture", "model")));
            assert!(std::ptr::eq(
                latest.requests.as_ref().unwrap().model,
                chosen
            ));
            assert_eq!(serde_json::to_string(&latest).unwrap(), body);
        }
    }
}
