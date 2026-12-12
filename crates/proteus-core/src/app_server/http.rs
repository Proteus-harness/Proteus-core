use std::{convert::Infallible, path::PathBuf};

use anyhow::{Result, anyhow};
use bytes::Bytes;
use http_body_util::{BodyExt, Limited, combinators::UnsyncBoxBody};
use hyper::{
    Method, Request, Response, StatusCode, body::Body, server::conn::http1, service::service_fn,
};
use hyper_util::rt::TokioIo;
use proteus_contracts::app_protocol::execution::SubmitAggregateExecution;
use proteus_contracts::app_protocol::http::{
    ApprovalRequest, CancelRequest, DeleteQueuedMessageRequest, DeleteSessionRequest,
    EditQueuedMessageRequest, NewSessionRequest, ResendRetainedMessageRequest,
    ResumeSessionRequest, SendRequest, SetConfigBuilderRequest, SetModelRequest,
    SetPermissionModeRequest, SetReasoningEffortRequest, SetReasoningEnabledRequest,
    SetSessionSettingRequest, SetStorageLaunchRequest, UserInputRequest,
};
use serde::de::DeserializeOwned;
#[cfg(test)]
use serde_json::json;
use tokio::{net::TcpListener, sync::broadcast};

use crate::core::AppConfig;

#[cfg(test)]
use super::AgentAppServer;
use super::{AppServerEvent, AppServerHandle, AppSessionActivity, StdioRequest, command_response};

mod analysis;
mod commands;
mod config;
mod executions;
mod lifecycle;
mod query;
mod queued_messages;
mod reads;
#[cfg(unix)]
mod reports;
mod responses;
mod security;
mod sessions;
mod sse;
mod state;
mod terminals;
mod workspace;

#[cfg(test)]
use super::runs::SendDispatch;
#[cfg(test)]
use commands::spawn_send_run;
use commands::{
    execute_addressed_request, execute_app_request, execute_send, execute_send_async,
    execute_set_session_setting,
};
pub use config::HttpServerConfig;
use lifecycle::{execute_delete_session, execute_new_session, execute_resume};
use responses::{add_cors_headers, error_response, json_response, options_response};
use security::{
    HttpSecurity, request_has_valid_token, request_requires_session_token, validate_origin,
};
use state::HttpAppState;

#[cfg(test)]
use super::StdioOutput;
#[cfg(test)]
use http_body_util::Full;
#[cfg(test)]
use hyper::header::CONTENT_TYPE;
#[cfg(test)]
use sse::encode_sse_output;

type HttpBody = UnsyncBoxBody<Bytes, Infallible>;
type HttpResponse = Response<HttpBody>;

// 5 MiB of image bytes expand to ~6.7 MiB in Base64, plus text and metadata.
const MAX_JSON_BODY_BYTES: usize = 8 * 1024 * 1024;

pub async fn run_http_app_server(
    config: AppConfig,
    cwd: PathBuf,
    config_path: Option<PathBuf>,
    resume_session_dir: Option<PathBuf>,
    fresh_session: bool,
    http_config: HttpServerConfig,
) -> Result<()> {
    http_config.validate()?;
    let (shutdown, mut shutdown_rx) = broadcast::channel(1);
    let security = HttpSecurity::from_config(&http_config);
    #[cfg(feature = "memory-diagnostics")]
    crate::memory_diagnostics::point("startup.http.launch.begin", &[]);
    let state = if config.modules.session_storage.is_none()
        && config.app_server.standalone_operations.is_some()
    {
        anyhow::ensure!(
            resume_session_dir.is_none() && !fresh_session,
            "an explicit chat selection requires a session storage module"
        );
        HttpAppState::standalone(config, cwd, config_path, shutdown, security)?
    } else {
        anyhow::ensure!(
            config_path.is_some() || resume_session_dir.is_some(),
            "HTTP app-server requires a config path for session storage"
        );
        anyhow::ensure!(
            config.modules.session_storage.is_some(),
            "HTTP app-server requires a session storage module; select modules.session_storage and configure its component export in the profile"
        );
        let preferred = if http_config.ready_stdout {
            std::env::var_os("PROTEUS_HTTP_PREFERRED_SESSION").map(PathBuf::from)
        } else {
            None
        };
        let (server, default_workspace, launch) = super::startup::launch_http_selected(
            config,
            cwd,
            config_path.as_deref(),
            resume_session_dir,
            fresh_session,
            preferred,
        )
        .await?;
        anyhow::ensure!(
            server.session_dir_path().is_some(),
            "HTTP app-server could not create a persistent session with the configured storage module"
        );
        HttpAppState::new_for_workspace(server, default_workspace, launch, shutdown, security)
            .await?
    };
    let listener = TcpListener::bind(http_config.bind).await?;
    #[cfg(feature = "memory-diagnostics")]
    crate::memory_diagnostics::point("startup.http.launch.ready", &[]);
    if http_config.ready_stdout {
        use std::io::Write;
        println!(
            "{}",
            serde_json::json!({
                "type": "http_ready",
                "origin": format!("http://{}", listener.local_addr()?),
            })
        );
        std::io::stdout().flush()?;
    }
    println!(
        "Proteus app-server HTTP listening on http://{}",
        listener.local_addr()?
    );
    if http_config.require_session_token {
        println!("HTTP session token auth: enabled");
    } else {
        println!("HTTP session token auth: disabled for local dogfood");
    }
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                let state = state.clone();
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let service = service_fn(move |request| route_request(state.clone(), request));
                    if let Err(error) = http1::Builder::new().serve_connection(io, service).await
                        && should_log_http_connection_error(&error)
                    {
                        eprintln!("app-server HTTP connection error: {error}");
                    }
                });
            }
            _ = shutdown_rx.recv() => break,
        }
    }
    Ok(())
}

async fn storage_launch_settings(
    state: &HttpAppState,
    query: Option<&str>,
    command: Option<SetStorageLaunchRequest>,
) -> HttpResponse {
    let result = async {
        let _server = sessions::server_for_query(state, query).await?;
        let launch = &state.launch;
        let (Some(settings), Some(path)) = (
            launch.storage_launch.as_ref(),
            launch.config_path.as_deref(),
        ) else {
            anyhow::bail!("storage launch settings require a saved profile");
        };
        settings.settings(path, &launch.cwd, command).await
    }
    .await;
    match result {
        Ok(Some(snapshot)) => json_response(StatusCode::OK, &snapshot),
        Ok(None) => error_response(
            StatusCode::CONFLICT,
            "storage preference changed; refresh before saving",
        ),
        Err(error) => error_response(StatusCode::BAD_REQUEST, &format!("{error:#}")),
    }
}

fn should_log_http_connection_error(error: &hyper::Error) -> bool {
    !(error.is_closed() || error.is_incomplete_message())
}

async fn route_request<B>(
    state: HttpAppState,
    request: Request<B>,
) -> Result<HttpResponse, Infallible>
where
    B: Body<Data = Bytes> + Send + 'static,
    B::Error: std::error::Error + Send + Sync + 'static,
{
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let query = request.uri().query().map(str::to_owned);
    let cors_origin = match validate_origin(&request, &state.security) {
        Ok(origin) => origin,
        Err(response) => return Ok(*response),
    };

    if method == Method::OPTIONS {
        return Ok(options_response(&request, cors_origin));
    }

    if request_requires_session_token(&method, &path, &state.security)
        && !request_has_valid_token(&request, &state.security)
    {
        let mut response = error_response(
            StatusCode::UNAUTHORIZED,
            "missing or invalid app-server session token",
        );
        add_cors_headers(&mut response, cors_origin.as_ref());
        return Ok(response);
    }

    // A profile without chat storage exposes the operation service and
    // lifecycle only. Never route an accidental chat command into a draft.
    if state.operations_only
        && !((method == Method::GET
            && (path == "/health" || path == "/sessions" || path.starts_with("/executions/")))
            || (method == Method::POST
                && matches!(
                    path.as_str(),
                    "/shutdown" | "/executions/aggregate" | "/executions/reports"
                )))
    {
        let mut response =
            error_response(StatusCode::NOT_FOUND, "chat is disabled in this profile");
        add_cors_headers(&mut response, cors_origin.as_ref());
        return Ok(response);
    }

    if method == Method::GET {
        let mut response = if let Some(id) = path.strip_prefix("/executions/") {
            executions::get(&state, id).await
        } else {
            reads::route_get(&state, &path, query.as_deref(), request.headers()).await
        };
        add_cors_headers(&mut response, cors_origin.as_ref());
        if path == "/workspace/commit" {
            // Both forms vary; append after CORS has installed Vary: Origin.
            response.headers_mut().append(
                hyper::header::VARY,
                hyper::header::HeaderValue::from_static("x-proteus-commit-view"),
            );
        }
        return Ok(response);
    }

    let response = match (method, path.as_str()) {
        #[cfg(unix)]
        (Method::POST, "/executions/reports") => {
            match read_json_limited(request, reports::MAX_REQUEST_BYTES).await {
                Ok(input) => reports::create(&state, input),
                Err(_) => {
                    error_response(StatusCode::BAD_REQUEST, "invalid execution report request")
                }
            }
        }
        (Method::POST, "/executions/aggregate") => {
            match read_json::<SubmitAggregateExecution, _>(request).await {
                Ok(input) => executions::submit(&state, input).await,
                Err(error) => error_response(StatusCode::BAD_REQUEST, &format!("{error:#}")),
            }
        }
        (Method::POST, "/terminals/input" | "/terminals/resize" | "/terminals/stop") => {
            match read_json::<terminals::TerminalControlRequest, _>(request).await {
                Ok(command) => match terminals::control(&state, &path, command).await {
                    Ok(response) => json_response(StatusCode::OK, &response),
                    Err(_) => error_response(
                        StatusCode::BAD_REQUEST,
                        "terminal operation failed or terminal unavailable",
                    ),
                },
                Err(_) => error_response(StatusCode::BAD_REQUEST, "invalid terminal operation"),
            }
        }
        (Method::POST, "/request") => match read_json::<StdioRequest, _>(request).await {
            Ok(command) => json_response(
                StatusCode::OK,
                &execute_app_request(&state, command, query.as_deref()).await,
            ),
            Err(error) => error_response(StatusCode::BAD_REQUEST, &format!("{error:#}")),
        },
        (Method::POST, "/send") => match read_json::<SendRequest, _>(request).await {
            Ok(command) => {
                let id = command.id;
                let output = command_response(
                    id.clone(),
                    execute_send(
                        &state,
                        id,
                        crate::domain::UserMessageInput {
                            text: command.text,
                            images: command.images,
                        },
                        command.options,
                        command.session_dir,
                    )
                    .await
                    .map(Some),
                );
                json_response(StatusCode::OK, &output)
            }
            Err(error) => error_response(StatusCode::BAD_REQUEST, &format!("{error:#}")),
        },
        (Method::POST, "/send-async") => match read_json::<SendRequest, _>(request).await {
            Ok(command) => {
                let output = execute_send_async(
                    &state,
                    command.id,
                    crate::domain::UserMessageInput {
                        text: command.text,
                        images: command.images,
                    },
                    command.options,
                    command.session_dir,
                )
                .await;
                json_response(StatusCode::OK, &output)
            }
            Err(error) => error_response(StatusCode::BAD_REQUEST, &format!("{error:#}")),
        },
        (Method::POST, "/queue/edit") => {
            match read_json::<EditQueuedMessageRequest, _>(request).await {
                Ok(command) => json_response(
                    StatusCode::OK,
                    &queued_messages::edit(&state, command).await,
                ),
                Err(error) => error_response(StatusCode::BAD_REQUEST, &format!("{error:#}")),
            }
        }
        (Method::POST, "/queue/delete") => {
            match read_json::<DeleteQueuedMessageRequest, _>(request).await {
                Ok(command) => json_response(
                    StatusCode::OK,
                    &queued_messages::delete(&state, command).await,
                ),
                Err(error) => error_response(StatusCode::BAD_REQUEST, &format!("{error:#}")),
            }
        }
        (Method::POST, "/queue/resend") => {
            match read_json::<ResendRetainedMessageRequest, _>(request).await {
                Ok(command) => json_response(
                    StatusCode::OK,
                    &queued_messages::resend(&state, command).await,
                ),
                Err(error) => error_response(StatusCode::BAD_REQUEST, &format!("{error:#}")),
            }
        }
        (Method::POST, "/approval") => match read_json::<ApprovalRequest, _>(request).await {
            Ok(command) => {
                let output = execute_app_request(
                    &state,
                    StdioRequest::Approval {
                        id: command.id,
                        approval_id: command.approval_id,
                        approved: command.approved,
                        note: command.note,
                        cache: command.cache,
                    },
                    query.as_deref(),
                )
                .await;
                json_response(StatusCode::OK, &output)
            }
            Err(error) => error_response(StatusCode::BAD_REQUEST, &format!("{error:#}")),
        },
        (Method::POST, "/user-input") => match read_json::<UserInputRequest, _>(request).await {
            Ok(command) => {
                let output = execute_app_request(
                    &state,
                    StdioRequest::UserInput {
                        id: command.id,
                        request_id: command.request_id,
                        response: command.response,
                    },
                    query.as_deref(),
                )
                .await;
                json_response(StatusCode::OK, &output)
            }
            Err(error) => error_response(StatusCode::BAD_REQUEST, &format!("{error:#}")),
        },
        (Method::POST, "/cancel") => match read_json::<CancelRequest, _>(request).await {
            Ok(command) => {
                let output = execute_app_request(
                    &state,
                    StdioRequest::Cancel {
                        id: command.id,
                        target_id: command.target_id,
                    },
                    query.as_deref(),
                )
                .await;
                json_response(StatusCode::OK, &output)
            }
            Err(error) => error_response(StatusCode::BAD_REQUEST, &format!("{error:#}")),
        },
        (Method::POST, "/session/setting") => {
            match read_json::<SetSessionSettingRequest, _>(request).await {
                Ok(command) => {
                    let local_catalog = query
                        .as_deref()
                        .is_some_and(|query| query.split('&').any(|pair| pair == "catalog=local"));
                    let output = execute_set_session_setting(&state, command, local_catalog).await;
                    json_response(StatusCode::OK, &output)
                }
                Err(error) => error_response(StatusCode::BAD_REQUEST, &format!("{error:#}")),
            }
        }
        (Method::POST, "/mode") => match read_json::<SetPermissionModeRequest, _>(request).await {
            Ok(command) => {
                let output = execute_addressed_request(
                    &state,
                    StdioRequest::SetPermissionMode {
                        id: command.id,
                        mode: command.mode,
                    },
                    command.session_dir,
                )
                .await;
                json_response(StatusCode::OK, &output)
            }
            Err(error) => error_response(StatusCode::BAD_REQUEST, &format!("{error:#}")),
        },
        (Method::POST, "/model") => match read_json::<SetModelRequest, _>(request).await {
            Ok(command) => {
                let output = execute_addressed_request(
                    &state,
                    StdioRequest::SetModel {
                        id: command.id,
                        model: command.model,
                    },
                    command.session_dir,
                )
                .await;
                json_response(StatusCode::OK, &output)
            }
            Err(error) => error_response(StatusCode::BAD_REQUEST, &format!("{error:#}")),
        },
        (Method::POST, "/effort") => match read_json::<SetReasoningEffortRequest, _>(request).await
        {
            Ok(command) => {
                let output = execute_addressed_request(
                    &state,
                    StdioRequest::SetReasoningEffort {
                        id: command.id,
                        effort: command.effort,
                    },
                    command.session_dir,
                )
                .await;
                json_response(StatusCode::OK, &output)
            }
            Err(error) => error_response(StatusCode::BAD_REQUEST, &format!("{error:#}")),
        },
        (Method::POST, "/reasoning") => {
            match read_json::<SetReasoningEnabledRequest, _>(request).await {
                Ok(command) => {
                    let output = execute_addressed_request(
                        &state,
                        StdioRequest::SetReasoningEnabled {
                            id: command.id,
                            enabled: command.enabled,
                        },
                        command.session_dir,
                    )
                    .await;
                    json_response(StatusCode::OK, &output)
                }
                Err(error) => error_response(StatusCode::BAD_REQUEST, &format!("{error:#}")),
            }
        }
        (Method::POST, "/addons") => {
            let result = async {
                let server = sessions::server_for_query(&state, query.as_deref()).await?;
                let update =
                    read_json::<proteus_contracts::app_protocol::addons::AppAddonsUpdate, _>(
                        request,
                    )
                    .await?;
                server.set_addons(update).await
            }
            .await;
            match result {
                Ok(snapshot) => json_response(StatusCode::OK, &snapshot),
                Err(error) => error_response(StatusCode::BAD_REQUEST, &format!("{error:#}")),
            }
        }
        (Method::POST, "/config/storage-launch") => {
            match read_json::<SetStorageLaunchRequest, _>(request).await {
                Ok(command) => {
                    storage_launch_settings(&state, query.as_deref(), Some(command)).await
                }
                Err(error) => error_response(StatusCode::BAD_REQUEST, &format!("{error:#}")),
            }
        }
        (Method::POST, "/config/builder") => {
            let result = async {
                let server = sessions::server_for_query(&state, query.as_deref()).await?;
                let command = read_json::<SetConfigBuilderRequest, _>(request).await?;
                server.set_profile_config(command).await
            }
            .await;
            match result {
                Ok(snapshot) => json_response(StatusCode::OK, &snapshot),
                Err(error) => error_response(StatusCode::BAD_REQUEST, &format!("{error:#}")),
            }
        }
        (Method::POST, "/resume/stream") => {
            match read_json::<ResumeSessionRequest, _>(request).await {
                Ok(command) => lifecycle::stream_resume(state, command),
                Err(error) => error_response(StatusCode::BAD_REQUEST, &format!("{error:#}")),
            }
        }
        (Method::POST, "/resume") => match read_json::<ResumeSessionRequest, _>(request).await {
            Ok(command) => {
                let output = execute_resume(&state, command.id, command.session_dir).await;
                json_response(StatusCode::OK, &output)
            }
            Err(error) => error_response(StatusCode::BAD_REQUEST, &format!("{error:#}")),
        },
        (Method::POST, "/new-session") => match read_json::<NewSessionRequest, _>(request).await {
            Ok(command) => {
                let output = execute_new_session(
                    &state,
                    command.id,
                    command.source_session_dir,
                    command.workspace,
                )
                .await;
                json_response(StatusCode::OK, &output)
            }
            Err(error) => error_response(StatusCode::BAD_REQUEST, &format!("{error:#}")),
        },
        (Method::POST, "/delete-session") => {
            match read_json::<DeleteSessionRequest, _>(request).await {
                Ok(command) => {
                    let output =
                        execute_delete_session(&state, command.id, command.session_dir).await;
                    json_response(StatusCode::OK, &output)
                }
                Err(error) => error_response(StatusCode::BAD_REQUEST, &format!("{error:#}")),
            }
        }
        (Method::POST, "/clear") => {
            let output = execute_app_request(
                &state,
                StdioRequest::ClearHistory { id: None },
                query.as_deref(),
            )
            .await;
            json_response(StatusCode::OK, &output)
        }
        (Method::POST, "/reload-tools") => {
            let output = execute_app_request(
                &state,
                StdioRequest::ReloadTools { id: None },
                query.as_deref(),
            )
            .await;
            json_response(StatusCode::OK, &output)
        }
        (Method::POST, path) if path.starts_with("/workspace/") => {
            workspace::routes::post(&state, path, request).await
        }
        (Method::POST, "/shutdown") => {
            let output =
                execute_app_request(&state, StdioRequest::Shutdown { id: None }, None).await;
            json_response(StatusCode::OK, &output)
        }
        _ => error_response(StatusCode::NOT_FOUND, "unknown app-server HTTP endpoint"),
    };

    let mut response = response;
    add_cors_headers(&mut response, cors_origin.as_ref());
    Ok(response)
}

async fn read_json<T, B>(request: Request<B>) -> Result<T>
where
    T: DeserializeOwned,
    B: Body<Data = Bytes> + Send + 'static,
    B::Error: std::error::Error + Send + Sync + 'static,
{
    read_json_limited(request, MAX_JSON_BODY_BYTES).await
}

async fn read_json_limited<T, B>(request: Request<B>, limit: usize) -> Result<T>
where
    T: DeserializeOwned,
    B: Body<Data = Bytes> + Send + 'static,
    B::Error: std::error::Error + Send + Sync + 'static,
{
    let bytes = Limited::new(request.into_body(), limit)
        .collect()
        .await
        .map_err(|error| anyhow!("could not read request body within {limit} bytes: {error}"))?
        .to_bytes();
    serde_json::from_slice(&bytes).map_err(anyhow::Error::from)
}

#[cfg(test)]
mod tests;
