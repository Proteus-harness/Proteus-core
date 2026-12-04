use std::{path::PathBuf, sync::Arc};

use anyhow::Result;
use serde::{Serialize, Serializer};
use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt},
    sync::mpsc,
};

use crate::{contracts::CancellationToken, core::AppConfig};

use super::{AppServerEvent, StdioOutput, StdioRequest, WireEvent};
use super::{queued_messages::queued_response, runs::SendDispatch};

mod session;

const STDIO_RETAINED_LINE_LIMIT: usize = 4 * 1024;

// A session subscriber already owns immutable event data. Keep that owner
// through the bounded queue instead of copying it into an owned wire envelope.
pub(super) enum WriterOutput {
    Owned(StdioOutput),
    SharedEvent(Arc<AppServerEvent>),
}

impl Serialize for WriterOutput {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self::Owned(output) => output.serialize(serializer),
            Self::SharedEvent(event) => WireEvent::Event { event }.serialize(serializer),
        }
    }
}

pub async fn run_stdio_app_server(
    config: AppConfig,
    cwd: PathBuf,
    config_path: Option<PathBuf>,
    resume_session_dir: Option<PathBuf>,
    fresh_session: bool,
    parent_session_id: Option<crate::domain::SessionId>,
) -> Result<()> {
    let original_config = Arc::new(config);
    let original_cwd = cwd.clone();
    let (output_tx, mut output_rx) = mpsc::channel::<WriterOutput>(256);
    let peer_output = (parent_session_id.is_some()
        && std::env::var_os(crate::core::PROCESS_PEER_EVENTS_ENV).as_deref()
            == Some(std::ffi::OsStr::new("1")))
    .then_some(&output_tx);
    let mut server = if let Some(parent_session_id) = parent_session_id {
        anyhow::ensure!(
            fresh_session && resume_session_dir.is_none(),
            "parent session requires a fresh stdio session"
        );
        super::AgentAppServer::launch_child(
            original_config.clone(),
            cwd,
            config_path.as_deref(),
            parent_session_id,
            peer_output,
        )
        .await?
    } else {
        super::startup::launch_selected(
            original_config.clone(),
            cwd,
            config_path.as_deref(),
            resume_session_dir,
            fresh_session,
        )
        .await?
    };
    let (mut bridge, _) = session::start_bridge(&server, &output_tx).await?;

    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::BufWriter::new(tokio::io::stdout());
        let mut line = Vec::new();
        while let Some(output) = output_rx.recv().await {
            line.reserve(128);
            serde_json::to_writer(&mut line, &output)?;
            // Do not retain the original snapshot while stdout is blocked.
            drop(output);
            stdout.write_all(&line).await?;
            stdout.write_all(b"\n").await?;
            stdout.flush().await?;
            if line.capacity() > STDIO_RETAINED_LINE_LIMIT {
                line = Vec::new();
            } else {
                line.clear();
            }
        }
        Ok::<(), anyhow::Error>(())
    });

    let mut stdin = tokio::io::BufReader::new(tokio::io::stdin());
    let mut line = String::new();
    let mut shutdown_requested = false;
    // Command/tool preparation happens before RunRegistry admission. Count the
    // entire request so rotation cannot retire its runtime midway.
    let mut commands = tokio::task::JoinSet::new();

    while stdin.read_line(&mut line).await? != 0 {
        while commands.try_join_next().is_some() {}
        let request = parse_stdio_line(&line);
        if line.capacity() > STDIO_RETAINED_LINE_LIMIT {
            line = String::new();
        } else {
            line.clear();
        }
        let Some(request) = request else {
            continue;
        };

        let request = match request {
            Ok(request) => request,
            Err(error) => {
                send_stdio_response(
                    &output_tx,
                    None,
                    Err(anyhow::anyhow!("invalid JSONL request: {error}")),
                )
                .await;
                continue;
            }
        };
        let id = request.id();

        match request {
            StdioRequest::NewSession { .. } => {
                if !commands.is_empty() {
                    send_stdio_response(
                        &output_tx,
                        id,
                        Err(anyhow::anyhow!(
                            "new session requires an idle command stream"
                        )),
                    )
                    .await;
                    continue;
                }
                if let Err(error) = server.close_idle_runs().await {
                    send_stdio_response(&output_tx, id, Err(error)).await;
                    continue;
                }
                // Do not publish the retired runtime's Shutdown to the next
                // logical task. Release it before launching replacement modules.
                session::stop_bridge(bridge).await;
                server.events.detach_process_peer();
                server.shutdown().await;
                drop(server);
                let replacement = async {
                    let next = match parent_session_id {
                        Some(parent) => {
                            super::AgentAppServer::launch_child(
                                original_config.clone(),
                                original_cwd.clone(),
                                config_path.as_deref(),
                                parent,
                                peer_output,
                            )
                            .await?
                        }
                        None => {
                            super::AgentAppServer::launch_shared(
                                original_config.clone(),
                                original_cwd.clone(),
                                config_path.as_deref(),
                            )
                            .await?
                        }
                    };
                    let (bridge, identity) = session::start_bridge(&next, &output_tx).await?;
                    Ok::<_, anyhow::Error>((next, bridge, identity))
                }
                .await;
                match replacement {
                    Ok((next, next_bridge, identity)) => {
                        server = next;
                        bridge = next_bridge;
                        send_stdio_response(
                            &output_tx,
                            id,
                            Ok(Some(serde_json::to_value(identity)?)),
                        )
                        .await;
                    }
                    Err(error) => {
                        // The old session is closed. No half-open connection is
                        // usable after a failed rotation.
                        send_stdio_response(
                            &output_tx,
                            id,
                            Err(anyhow::anyhow!("new session failed: {error:#}")),
                        )
                        .await;
                        drop(output_tx);
                        writer.await??;
                        return Err(error);
                    }
                }
            }
            StdioRequest::CommandCatalog { .. } => {
                let result = server
                    .command_catalog()
                    .await
                    .and_then(|v| Ok(Some(serde_json::to_value(v)?)));
                send_stdio_response(&output_tx, id, result).await;
            }
            StdioRequest::ExecuteCommand { text, .. } => {
                let server = server.clone();
                let tx = output_tx.clone();
                commands.spawn(async move {
                    let result = server
                        .execute_command(id.clone(), &text)
                        .await
                        .and_then(|v| Ok(Some(serde_json::to_value(v)?)));
                    send_stdio_response(&tx, id, result).await;
                });
            }
            StdioRequest::Send {
                id,
                text,
                images,
                options,
            } => {
                match server
                    .dispatch_user_message(
                        id.clone(),
                        crate::domain::UserMessageInput { text, images },
                        options,
                        CancellationToken::new(),
                    )
                    .await
                {
                    Ok(SendDispatch::Queued(receipt)) => {
                        send_stdio_response(
                            &output_tx,
                            id,
                            Ok(Some(queued_response(&receipt, None))),
                        )
                        .await;
                    }
                    Ok(SendDispatch::Started(result)) => {
                        let tx = output_tx.clone();
                        let pooled_child = parent_session_id.is_some().then(|| server.clone());
                        tokio::spawn(async move {
                            let result = match result.await {
                                Ok(result) => result.and_then(|output| {
                                    serde_json::to_value(output).map(Some).map_err(Into::into)
                                }),
                                Err(error) => Err(error.into()),
                            };
                            send_stdio_response(&tx, id, result).await;
                            // A settled turn can be reported before reclaiming workers.
                            // The session admission lock arbitrates an immediate follow-up.
                            if let Some(child) = pooled_child
                                && let Err(error) = child.release_idle_component_workers().await
                            {
                                eprintln!(
                                    "warning: could not release idle component workers: {error:#}"
                                );
                            }
                        });
                    }
                    Err(error) => send_stdio_response(&output_tx, id, Err(error)).await,
                }
            }
            StdioRequest::EditQueuedMessage {
                message_id, text, ..
            } => {
                send_stdio_response(
                    &output_tx,
                    id,
                    server
                        .edit_queued_user_message(message_id, text)
                        .await
                        .map(|_| None),
                )
                .await;
            }
            StdioRequest::DeleteQueuedMessage { message_id, .. } => {
                send_stdio_response(
                    &output_tx,
                    id,
                    server
                        .delete_queued_user_message(message_id)
                        .await
                        .map(|_| None),
                )
                .await;
            }
            StdioRequest::ClearHistory { .. } => {
                send_stdio_response(&output_tx, id, server.clear_history().await.map(|_| None))
                    .await;
            }
            StdioRequest::UsageSummary { .. } => {
                let result = match server.usage_snapshot().await {
                    Ok(snapshot) => serde_json::to_value(snapshot).map(Some).map_err(Into::into),
                    Err(error) => Err(error),
                };
                send_stdio_response(&output_tx, id, result).await;
            }
            StdioRequest::HistorySummary { .. } => {
                let result = serde_json::to_value(server.history_summary().await)
                    .map(Some)
                    .map_err(anyhow::Error::from);
                send_stdio_response(&output_tx, id, result).await;
            }
            StdioRequest::Remember { kind, content, .. } => {
                let server = server.clone();
                let tx = output_tx.clone();
                commands.spawn(async move {
                    let result = server
                        .remember_with_id(id.clone(), kind, content)
                        .await
                        .and_then(|result| {
                            serde_json::to_value(result)
                                .map(Some)
                                .map_err(anyhow::Error::from)
                        });
                    send_stdio_response(&tx, id, result).await;
                });
            }
            StdioRequest::Approval {
                approval_id,
                approved,
                note,
                cache,
                ..
            } => {
                send_stdio_response(
                    &output_tx,
                    id,
                    server
                        .respond_approval(&approval_id, approved, note, cache)
                        .await
                        .map(|_| None),
                )
                .await;
            }
            StdioRequest::UserInput {
                request_id,
                response,
                ..
            } => {
                send_stdio_response(
                    &output_tx,
                    id,
                    server
                        .respond_user_input(&request_id, response)
                        .await
                        .map(|_| None),
                )
                .await;
            }
            StdioRequest::Cancel { target_id, .. } => {
                let result = server.cancel_run(&target_id).await;
                send_stdio_response(&output_tx, id, result.map(|_| None)).await;
            }
            StdioRequest::SetPermissionMode { mode, .. } => {
                let result = server
                    .set_permission_mode(mode)
                    .await
                    .map(|()| Some(serde_json::json!({ "mode": mode })));
                send_stdio_response(&output_tx, id, result).await;
            }
            StdioRequest::SetModel { model, .. } => {
                let result = server.set_model_name(model.clone()).await;
                send_stdio_response(
                    &output_tx,
                    id,
                    match result {
                        Ok(()) => Ok(Some(serde_json::json!({ "model": model, "config": server.config_summary().await }))),
                        Err(error) => Err(error),
                    },
                )
                .await;
            }
            StdioRequest::SetReasoningEffort { effort, .. } => {
                let result = server.set_reasoning_effort(effort.clone()).await;
                send_stdio_response(
                    &output_tx,
                    id,
                    result.map(|_| Some(serde_json::json!({ "effort": effort }))),
                )
                .await;
            }
            StdioRequest::SetModelConfiguration {
                model,
                reasoning,
                stream,
                ..
            } => {
                let result = if commands.is_empty() {
                    server
                        .apply_model_configuration(model, reasoning, stream)
                        .await
                } else {
                    Err(anyhow::anyhow!(
                        "model configuration requires an idle command stream"
                    ))
                };
                send_stdio_response(&output_tx, id, result.map(|_| None)).await;
            }
            StdioRequest::SetReasoningEnabled { enabled, .. } => {
                let result = server.set_reasoning_enabled(enabled).await;
                send_stdio_response(
                    &output_tx,
                    id,
                    result.map(|_| Some(serde_json::json!({ "enabled": enabled }))),
                )
                .await;
            }
            StdioRequest::ConfigSummary { .. } => {
                send_stdio_response(&output_tx, id, Ok(Some(server.config_summary().await))).await;
            }
            StdioRequest::ReloadTools { .. } => {
                let result = server.reload_tools().await.and_then(|report| {
                    serde_json::to_value(report)
                        .map(Some)
                        .map_err(anyhow::Error::from)
                });
                send_stdio_response(&output_tx, id, result).await;
            }
            StdioRequest::Shutdown { .. } => {
                shutdown_requested = true;
                server.shutdown().await;
                send_stdio_response(&output_tx, id, Ok(None)).await;
                break;
            }
        }
    }

    if !shutdown_requested {
        server.shutdown().await;
    }
    // Keep EOF semantics: service requests admitted before disconnect finish
    // normally; session-owned commands and tools already settled in shutdown.
    while commands.join_next().await.is_some() {}
    if let Some(bridge) = bridge {
        let _ = bridge.await;
    }
    drop(output_tx);
    writer.await??;
    Ok(())
}

fn parse_stdio_line(line: &str) -> Option<serde_json::Result<StdioRequest>> {
    // Match Tokio Lines: strip CR only immediately before a terminal LF.
    let line = if let Some(line) = line.strip_suffix('\n') {
        line.strip_suffix('\r').unwrap_or(line)
    } else {
        line
    };
    (!line.trim().is_empty()).then(|| serde_json::from_str(line))
}

async fn send_stdio_response(
    output_tx: &mpsc::Sender<WriterOutput>,
    id: Option<String>,
    result: Result<Option<Value>>,
) {
    let _ = output_tx
        .send(WriterOutput::Owned(super::command_response(id, result)))
        .await;
}
