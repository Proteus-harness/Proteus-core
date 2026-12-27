use std::path::PathBuf;

use crate::app_server::runs::SendDispatch;
use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use crate::{
    app_server::{AppServerHandle, StdioOutput, StdioRequest, queued_messages::queued_response},
    contracts::CancellationToken,
};

use super::super::{command_response, to_payload};
use super::{config::new_request_id, sessions::server_for_session, state::HttpAppState};

pub(super) async fn app_request_response(
    state: &HttpAppState,
    request: StdioRequest,
    query: Option<&str>,
) -> super::HttpResponse {
    use super::responses::json_response;
    use crate::app_server::commands::CommandReply;
    use hyper::StatusCode;

    // A generic authenticated /request caller keeps exactly the old response.
    // Only the managed child and an explicit client opt-in may use this form.
    if state.managed_tui
        && query.is_some_and(|query| query.split('&').any(|part| part == "tui_config=1"))
        && let StdioRequest::ExecuteCommand { id, text } = request
    {
        let result = async {
            super::sessions::server_for_query(state, query)
                .await?
                .execute_command_reply(id.clone(), &text, true)
                .await
        }
        .await;
        let result = match result {
            Ok(CommandReply::Config(config)) => {
                #[derive(serde::Serialize)]
                struct ConfigOutput {
                    kind: &'static str,
                    config: Box<proteus_contracts::app_protocol::config::ConfigSummary>,
                }
                #[derive(serde::Serialize)]
                struct ConfigResponse {
                    #[serde(rename = "type")]
                    kind: &'static str,
                    id: Option<String>,
                    ok: bool,
                    output: ConfigOutput,
                    error: Option<String>,
                }
                return json_response(
                    StatusCode::OK,
                    &ConfigResponse {
                        kind: "response",
                        id,
                        ok: true,
                        output: ConfigOutput {
                            kind: "config",
                            config,
                        },
                        error: None,
                    },
                );
            }
            Ok(CommandReply::Legacy(output)) => to_payload(output),
            Err(error) => Err(error),
        };
        return json_response(StatusCode::OK, &command_response(id, result));
    }
    json_response(
        StatusCode::OK,
        &execute_app_request(state, request, query).await,
    )
}

pub(super) async fn execute_app_request(
    state: &HttpAppState,
    request: StdioRequest,
    query: Option<&str>,
) -> StdioOutput {
    if matches!(request, StdioRequest::Shutdown { .. }) {
        let owner = state.clone();
        // Once admitted, the service owns the shutdown, not its HTTP waiter.
        let result = tokio::spawn(async move {
            shutdown_all_servers(&owner).await;
            let _ = owner.shutdown.send(());
        })
        .await
        .map(|()| None)
        .map_err(|error| anyhow!("HTTP shutdown task failed: {error}"));
        return command_response(request.id(), result);
    }
    match super::sessions::server_for_query(state, query).await {
        Ok(server) => execute_session_request(state, &server, request).await,
        Err(error) => command_response(request.id(), Err(error)),
    }
}

async fn execute_session_request(
    state: &HttpAppState,
    server: &AppServerHandle,
    request: StdioRequest,
) -> StdioOutput {
    let id = request.id();
    let result = match request {
        StdioRequest::CommandCatalog { .. }
        | StdioRequest::ExecuteCommand { .. }
        | StdioRequest::Remember { .. }
        | StdioRequest::EditQueuedMessage { .. }
        | StdioRequest::ClearHistory { .. }
        | StdioRequest::UsageSummary { .. }
        | StdioRequest::HistorySummary { .. }
        | StdioRequest::SetModel { .. }
        | StdioRequest::SetReasoningEffort { .. }
        | StdioRequest::SetReasoningEnabled { .. }
        | StdioRequest::ConfigSummary { .. } => server.dispatch_command(request).await,
        StdioRequest::Send {
            id,
            text,
            images,
            options,
        } => execute_send(
            state,
            id,
            crate::domain::UserMessageInput { text, images },
            options,
            server.session_dir_path().expect("addressed session"),
        )
        .await
        .map(Some),
        StdioRequest::DeleteQueuedMessage { .. }
        | StdioRequest::Approval { .. }
        | StdioRequest::UserInput { .. }
        | StdioRequest::Cancel { .. } => {
            // Failed cancellation never refreshes activity. The other three
            // controls reconcile even when the request is already settled.
            let cancel = matches!(request, StdioRequest::Cancel { .. });
            let result = server.dispatch_command(request).await;
            if !cancel || result.is_ok() {
                state.emit_session_activity_for_server(server).await;
            }
            result
        }
        StdioRequest::NewSession { .. } => Err(anyhow::anyhow!(
            "new_session is a stdio connection control; use the HTTP session API"
        )),
        StdioRequest::SetPermissionMode { mode, .. } => server
            .set_behavior_permission(
                crate::app_server::session_behavior::PermissionUpdate::Remember(mode),
            )
            .await
            .map(|()| Some(json!({ "mode": mode }))),
        StdioRequest::ReloadTools { .. } => server.reload_tools().await.and_then(to_payload),
        _ => Err(anyhow!("unsupported StdioRequest variant")),
    };
    command_response(id, result)
}

pub(super) async fn execute_send(
    state: &HttpAppState,
    id: Option<String>,
    input: crate::domain::UserMessageInput,
    options: crate::domain::RunOptions,
    session_dir: PathBuf,
) -> Result<Value> {
    let cancellation = CancellationToken::new();
    let server = server_for_session(state, session_dir).await?;
    match spawn_send_run(state, server, id, input, options, cancellation).await? {
        SendDispatch::Started(receiver) => {
            let output = receiver
                .await
                .map_err(|_| anyhow!("send run task dropped before completion"))??;
            owned_send_output(output).map_err(anyhow::Error::from)
        }
        SendDispatch::Queued(receipt) => Ok(queued_response(&receipt, None)),
    }
}

fn owned_send_output(mut output: crate::domain::AgentOutput) -> serde_json::Result<Value> {
    if output.text.len() < 64 * 1024 {
        return serde_json::to_value(output);
    }
    // The acknowledged send owns this answer. Use its allocation in the
    // command payload rather than cloning it before HTTP serialization.
    // The normal serializer still chooses the field order and metadata shape.
    let text = std::mem::take(&mut output.text);
    let mut payload = serde_json::to_value(output)?;
    payload["text"] = Value::String(text.into_boxed_str().into_string());
    Ok(payload)
}

#[cfg(test)]
#[test]
fn synchronous_send_output_moves_large_text_without_changing_reply_bytes() {
    use crate::domain::AgentOutput;

    let text = "строка 🦀\n\t\""
        .repeat(8_000)
        .into_boxed_str()
        .into_string();
    let ptr = text.as_ptr();
    let output = AgentOutput::new(text, json!({"nested": [4, "α", null]}));
    let expected = command_response(
        Some("request-7".to_owned()),
        Ok(Some(serde_json::to_value(&output).unwrap())),
    );
    let payload = owned_send_output(output).unwrap();
    assert_eq!(payload["text"].as_str().unwrap().as_ptr(), ptr);
    let actual = command_response(Some("request-7".to_owned()), Ok(Some(payload)));
    assert_eq!(
        serde_json::to_vec(&actual).unwrap(),
        serde_json::to_vec(&expected).unwrap()
    );

    let mut oversized = String::with_capacity(512 * 1024);
    oversized.push_str(&"x".repeat(64 * 1024));
    let value = owned_send_output(AgentOutput::text(oversized)).unwrap();
    let Value::String(text) = &value["text"] else {
        panic!("text output expected")
    };
    assert_eq!(text.capacity(), text.len());
}

pub(super) async fn spawn_send_run(
    state: &HttpAppState,
    server: AppServerHandle,
    run_id: Option<String>,
    input: crate::domain::UserMessageInput,
    options: crate::domain::RunOptions,
    cancellation: CancellationToken,
) -> Result<SendDispatch> {
    let result = server
        .dispatch_user_message(run_id, input, options, cancellation)
        .await;
    if result.is_ok() {
        state.emit_session_activity_for_server(&server).await;
    }
    result
}

pub(super) async fn execute_send_async(
    state: &HttpAppState,
    id: Option<String>,
    input: crate::domain::UserMessageInput,
    options: crate::domain::RunOptions,
    session_dir: PathBuf,
) -> StdioOutput {
    let run_id = id.unwrap_or_else(new_request_id);
    let cancellation = CancellationToken::new();
    let server = match server_for_session(state, session_dir).await {
        Ok(server) => server,
        Err(error) => return command_response(Some(run_id), Err(error)),
    };
    match spawn_send_run(
        state,
        server,
        Some(run_id.clone()),
        input,
        options,
        cancellation,
    )
    .await
    {
        Ok(SendDispatch::Started(_)) => command_response(
            Some(run_id.clone()),
            Ok(Some(json!({
                "run_id": run_id,
                "accepted": true,
                "queued": false,
            }))),
        ),
        Ok(SendDispatch::Queued(receipt)) => command_response(
            Some(run_id.clone()),
            Ok(Some(queued_response(&receipt, Some(&run_id)))),
        ),
        Err(error) => command_response(Some(run_id), Err(error)),
    }
}

/// The dedicated HTTP setters get session identity from their typed body.
pub(super) async fn execute_addressed_request(
    state: &HttpAppState,
    request: StdioRequest,
    session_dir: PathBuf,
) -> StdioOutput {
    match server_for_session(state, session_dir).await {
        Ok(server) => execute_session_request(state, &server, request).await,
        Err(error) => command_response(request.id(), Err(error)),
    }
}

pub(super) async fn execute_set_session_setting(
    state: &HttpAppState,
    command: proteus_contracts::app_protocol::http::SetSessionSettingRequest,
    local_catalog: bool,
) -> StdioOutput {
    let result = async {
        let server = server_for_session(state, command.session_dir).await?;
        server.set_session_setting(command.setting).await?;
        let output = if local_catalog {
            let (config, catalog_pending) = server
                .project_config_summary(crate::app_server::config_summary::CatalogScope::Cached)
                .await;
            json!({
                "config": config,
                "catalog_pending": catalog_pending,
            })
        } else {
            json!({ "config": server.config_summary().await })
        };
        Ok(Some(output))
    }
    .await;
    command_response(command.id, result)
}

pub(super) async fn shutdown_all_servers(state: &HttpAppState) {
    // Each session closes its own admission and drains its own settlement.
    // A slow session must not postpone cancellation in another session.
    let servers = state.close_session_admission().await;
    futures_util::future::join_all(servers.into_iter().map(|server| async move {
        server.shutdown().await;
        state.emit_session_activity_for_server(&server).await;
    }))
    .await;
}
