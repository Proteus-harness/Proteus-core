use crate::app_server::config_summary::CatalogScope;
use anyhow::Result;
use hyper::StatusCode;

use super::{
    HttpResponse,
    lifecycle::{bootstrap, config_summary_with_activity},
    responses::{error_response, json_response, text_response},
    sessions::{
        context_response, conversation_response, history_response, latest_usage_response,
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
            read(state, path, query, headers).await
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

async fn read(
    state: &HttpAppState,
    path: &str,
    query: Option<&str>,
    headers: &hyper::HeaderMap,
) -> Result<HttpResponse> {
    let response = match path {
        "/terminals/read" => {
            json_response(StatusCode::OK, &super::terminals::read(state, query).await?)
        }
        "/health" => super::responses::health_response(),
        "/config/model-connections" => {
            let server = server_for_query(state, query).await?;
            json_response(StatusCode::OK, &server.model_switches().await)
        }
        "/config/components" => {
            let server = server_for_query(state, query).await?;
            json_response(StatusCode::OK, &server.component_switches().await)
        }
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
        "/sessions" if super::query::has_query_flag(query, "order=created") => {
            super::sessions::creation_catalog_response(state).await?
        }
        "/sessions" => session_summaries_response(state, None).await?,
        "/history" => history_response(state, query).await?,
        "/history/page" => super::sessions::history_page_response(
            super::sessions::history_page_view(
                state,
                query,
                headers
                    .get("x-proteus-history-view")
                    .map(|value| value.as_bytes()),
            )
            .await?,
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
        "/conversation" => conversation_response(state, query).await?,
        "/context" => context_response(state, query).await?,
        "/usage" => usage_response(state, query).await?,
        "/usage/summary" => super::sessions::summary_response(state, query).await?,
        "/usage/latest" => latest_usage_response(state, query).await?,
        "/analysis" => super::analysis::response(super::analysis::read(state, query).await?),
        path if path.starts_with("/workspace/") => {
            super::workspace::routes::get(state, path, query).await?
        }
        _ => {
            enum View {
                Events,
                Config { local: bool },
                Builder,
                Pending,
                Quota,
                Current,
                Plan,
                Topology,
                Text(fn(&crate::core::TopologySnapshot) -> String),
            }
            let view = match path {
                "/events" => View::Events,
                "/config" => View::Config { local: false },
                "/config/local" => View::Config { local: true },
                "/config/builder" => View::Builder,
                "/pending" => View::Pending,
                "/model/quota" => View::Quota,
                "/sessions/current" => View::Current,
                "/inspect/plan" => View::Plan,
                "/inspect/topology" => View::Topology,
                "/inspect/topology.mmd" => View::Text(render_topology_mermaid),
                "/inspect/topology.map" => View::Text(render_topology_map),
                "/inspect/topology.runtime" => View::Text(render_topology_runtime_path),
                "/inspect/topology.runtime.mmd" => View::Text(render_topology_runtime_mermaid),
                _ => {
                    return Ok(error_response(
                        StatusCode::NOT_FOUND,
                        "unknown app-server HTTP endpoint",
                    ));
                }
            };
            let server = server_for_query(state, query).await?;
            match view {
                View::Events => sse_response(state.clone(), server).await,
                View::Config { local } => {
                    let scope = if local {
                        CatalogScope::Local
                    } else if super::query::has_query_flag(query, "catalog=active") {
                        CatalogScope::Active
                    } else {
                        CatalogScope::All
                    };
                    let summary = config_summary_with_activity(&server, scope).await;
                    json_response(StatusCode::OK, &summary)
                }
                View::Builder => {
                    json_response(StatusCode::OK, &server.config_builder_snapshot().await)
                }
                View::Pending => server
                    .events
                    .with_pending_snapshot(|snapshot| json_response(StatusCode::OK, snapshot)),
                View::Quota => match server.model_quota().await {
                    Ok(quota) => json_response(StatusCode::OK, &quota),
                    Err(error) => error_response(StatusCode::BAD_GATEWAY, &format!("{error:#}")),
                },
                View::Current => {
                    session_summaries_response(state, Some(server.cwd_path().to_path_buf())).await?
                }
                View::Plan => {
                    let snapshot = server.runtime.snapshot().await;
                    json_response(StatusCode::OK, &snapshot.assembly_plan)
                }
                View::Topology => json_response(StatusCode::OK, &server.topology_snapshot().await),
                View::Text(render) => {
                    text_response(StatusCode::OK, render(&server.topology_snapshot().await))
                }
            }
        }
    };
    Ok(response)
}
