use crate::app_server::config_summary::CatalogScope;
use anyhow::Result;
use hyper::StatusCode;

use super::{
    HttpResponse,
    lifecycle::{bootstrap, config_summary_with_activity},
    responses::{error_response, json_response, text_response},
    sessions::{
        context_response, conversation_json, history_response, latest_usage_response,
        server_for_query, session_summaries_response, usage_response,
    },
    sse::sse_response,
    state::HttpAppState,
};
use crate::core::{
    render_topology_map, render_topology_mermaid, render_topology_runtime_mermaid,
    render_topology_runtime_path,
};

pub(super) async fn route_get(
    state: &HttpAppState,
    path: &str,
    query: Option<&str>,
    headers: &hyper::HeaderMap,
) -> HttpResponse {
    let result =
        if path == "/workspace/commit" && super::workspace::routes::wants_inspector(headers) {
            super::workspace::routes::commit_inspector(state, query).await
        } else {
            read(state, path, query).await
        };
    match result {
        Ok(response) => response,
        Err(error) => error_response(
            if error.is::<crate::app_server::read_model::ToolStateNotReady>() {
                StatusCode::CONFLICT
            } else {
                StatusCode::BAD_REQUEST
            },
            &format!("{error:#}"),
        ),
    }
}

async fn read(state: &HttpAppState, path: &str, query: Option<&str>) -> Result<HttpResponse> {
    let response = match path {
        "/terminals/read" => {
            json_response(StatusCode::OK, &super::terminals::read(state, query).await?)
        }
        "/health" => super::responses::health_response(),
        "/addons" => {
            let server = server_for_query(state, query).await?;
            json_response(StatusCode::OK, &server.addons_snapshot().await)
        }
        "/image" => {
            let server = server_for_query(state, query).await?;
            let id = super::query::query_path(query)?;
            let runtime = server.runtime.clone();
            let (bytes, mime) =
                tokio::task::spawn_blocking(move || runtime.image_bytes(&id)).await??;
            super::responses::response_with_body(StatusCode::OK, mime, bytes::Bytes::from(bytes))
        }
        "/bootstrap" => json_response(StatusCode::OK, &bootstrap(state).await),
        "/sessions" => session_summaries_response(state, None).await?,
        "/history" => history_response(state, query).await?,
        "/history/page" => json_response(
            StatusCode::OK,
            &super::sessions::history_page_json(state, query).await?,
        ),
        "/history/turns" => json_response(
            StatusCode::OK,
            &super::sessions::history_turns_json(state, query).await?,
        ),
        "/history/cached-tail" => json_response(
            StatusCode::OK,
            &super::sessions::cached_history_tail_json(state, query).await?,
        ),
        "/history/tool-state" => json_response(
            StatusCode::OK,
            &super::sessions::tool_state_json(state, query).await?,
        ),
        "/conversation" => json_response(StatusCode::OK, &conversation_json(state, query).await?),
        "/context" => context_response(state, query).await?,
        "/usage" => usage_response(state, query).await?,
        "/usage/latest" => latest_usage_response(state, query).await?,
        "/analysis" => json_response(StatusCode::OK, &super::analysis::read(state, query).await?),
        path if path.starts_with("/workspace/") => {
            super::workspace::routes::get(state, path, query).await?
        }
        "/config/storage-launch" => super::storage_launch_settings(state, query, None).await,
        "/events"
        | "/config"
        | "/config/local"
        | "/config/builder"
        | "/model/quota"
        | "/pending"
        | "/sessions/current"
        | "/inspect/topology"
        | "/inspect/plan"
        | "/inspect/topology.mmd"
        | "/inspect/topology.map"
        | "/inspect/topology.runtime"
        | "/inspect/topology.runtime.mmd" => {
            let server = server_for_query(state, query).await?;
            match path {
                "/events" => sse_response(state.clone(), server).await,
                "/config" | "/config/local" => {
                    let catalog = if path == "/config/local" {
                        CatalogScope::Local
                    } else if query
                        .unwrap_or_default()
                        .split('&')
                        .any(|part| part == "catalog=active")
                    {
                        CatalogScope::Active
                    } else {
                        CatalogScope::All
                    };
                    json_response(
                        StatusCode::OK,
                        &config_summary_with_activity(state, &server, catalog).await,
                    )
                }
                "/config/builder" => {
                    json_response(StatusCode::OK, &server.config_builder_snapshot().await)
                }
                "/pending" => server
                    .events
                    .with_pending_snapshot(|snapshot| json_response(StatusCode::OK, snapshot)),
                "/model/quota" => match server.model_quota().await {
                    Ok(quota) => json_response(StatusCode::OK, &quota),
                    Err(error) => error_response(StatusCode::BAD_GATEWAY, &format!("{error:#}")),
                },
                "/sessions/current" => {
                    session_summaries_response(state, Some(server.cwd_path().to_path_buf())).await?
                }
                "/inspect/plan" => {
                    let snapshot = server.runtime.snapshot().await;
                    json_response(StatusCode::OK, &snapshot.assembly_plan)
                }
                path => {
                    let snapshot = server.topology_snapshot().await;
                    match path {
                        "/inspect/topology" => json_response(StatusCode::OK, &snapshot),
                        "/inspect/topology.mmd" => {
                            text_response(StatusCode::OK, render_topology_mermaid(&snapshot))
                        }
                        "/inspect/topology.map" => {
                            text_response(StatusCode::OK, render_topology_map(&snapshot))
                        }
                        "/inspect/topology.runtime" => {
                            text_response(StatusCode::OK, render_topology_runtime_path(&snapshot))
                        }
                        "/inspect/topology.runtime.mmd" => text_response(
                            StatusCode::OK,
                            render_topology_runtime_mermaid(&snapshot),
                        ),
                        _ => unreachable!("validated session read route"),
                    }
                }
            }
        }
        _ => error_response(StatusCode::NOT_FOUND, "unknown app-server HTTP endpoint"),
    };
    Ok(response)
}
