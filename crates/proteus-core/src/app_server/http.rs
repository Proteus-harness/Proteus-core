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
    ApprovalRequest, CancelRequest, DeleteSessionRequest, NewSessionRequest, ResumeSessionRequest,
    SendRequest, SetConfigBuilderRequest, SetModelRequest, SetPermissionModeRequest,
    SetReasoningEffortRequest, SetReasoningEnabledRequest, UserInputRequest,
};
use serde::de::DeserializeOwned;
#[cfg(test)]
use serde_json::json;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{broadcast, watch},
    task::JoinSet,
};

use crate::core::AppConfig;

#[cfg(test)]
use super::AgentAppServer;
use super::{AppServerEvent, AppServerHandle, StdioRequest, command_response};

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
const CONNECTION_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

pub async fn run_http_app_server(
    config: AppConfig,
    cwd: PathBuf,
    config_path: Option<PathBuf>,
    resume_session_dir: Option<PathBuf>,
    fresh_session: bool,
    http_config: HttpServerConfig,
) -> Result<()> {
    run_http_with_protocol(
        config,
        cwd,
        config_path,
        resume_session_dir,
        fresh_session,
        http_config,
        false,
    )
    .await
}

// Only the CLI's managed child launches this private extension of /request.
#[doc(hidden)]
pub async fn run_managed_tui_http_app_server(
    config: AppConfig,
    cwd: PathBuf,
    config_path: Option<PathBuf>,
    resume_session_dir: Option<PathBuf>,
    fresh_session: bool,
    http_config: HttpServerConfig,
) -> Result<()> {
    run_http_with_protocol(
        config,
        cwd,
        config_path,
        resume_session_dir,
        fresh_session,
        http_config,
        true,
    )
    .await
}

async fn run_http_with_protocol(
    config: AppConfig,
    cwd: PathBuf,
    config_path: Option<PathBuf>,
    resume_session_dir: Option<PathBuf>,
    fresh_session: bool,
    http_config: HttpServerConfig,
    managed_tui: bool,
) -> Result<()> {
    http_config.validate()?;
    let (shutdown, mut shutdown_rx) = broadcast::channel(1);
    let security = HttpSecurity::from_config(&http_config);
    #[cfg(feature = "memory-diagnostics")]
    crate::memory_diagnostics::point("startup.http.launch.begin", &[]);
    let mut state = if config.modules.session_storage.is_none()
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
        let (server, default_workspace) = super::startup::launch_http_selected(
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
        HttpAppState::new_for_workspace(server, default_workspace, shutdown, security).await?
    };
    state.managed_tui = managed_tui;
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
    serve_connections(listener, state, &mut shutdown_rx).await
}

/// Accept connections until shutdown, then let the open ones finish. The reply
/// to /shutdown itself is still unwritten when the signal arrives, and
/// returning drops the runtime together with every connection task.
async fn serve_connections(
    listener: TcpListener,
    state: HttpAppState,
    shutdown: &mut broadcast::Receiver<()>,
) -> Result<()> {
    let (closing, _) = watch::channel(false);
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                connections.spawn(serve_connection(stream, state.clone(), closing.subscribe()));
            }
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
            _ = shutdown.recv() => break,
        }
    }
    drop(listener);
    closing.send_replace(true);
    // A client that stopped reading must not keep the process alive.
    let _ = tokio::time::timeout(CONNECTION_DRAIN_TIMEOUT, async {
        while connections.join_next().await.is_some() {}
    })
    .await;
    Ok(())
}

async fn serve_connection(
    stream: TcpStream,
    state: HttpAppState,
    mut closing: watch::Receiver<bool>,
) {
    let service = service_fn(move |request| route_request(state.clone(), request));
    let mut connection =
        std::pin::pin!(http1::Builder::new().serve_connection(TokioIo::new(stream), service));
    let result = tokio::select! {
        result = connection.as_mut() => result,
        // The returned guard is not Send, so do not keep it across the drain.
        _ = async { drop(closing.wait_for(|closing| *closing).await) } => {
            connection.as_mut().graceful_shutdown();
            connection.await
        }
    };
    if let Err(error) = result
        && should_log_http_connection_error(&error)
    {
        eprintln!("app-server HTTP connection error: {error}");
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

    // Bad JSON is a transport error. A decoded command always returns the
    // protocol envelope, including when the command itself failed.
    macro_rules! json_command {
        ($body:pat, $execute:expr $(,)?) => {
            match read_json(request).await {
                Ok(command) => {
                    let $body = command;
                    let output = $execute;
                    json_response(StatusCode::OK, &output)
                }
                Err(error) => error_response(StatusCode::BAD_REQUEST, &format!("{error:#}")),
            }
        };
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
        (Method::POST, "/request") => match read_json(request).await {
            Ok(command) => commands::app_request_response(&state, command, query.as_deref()).await,
            Err(error) => error_response(StatusCode::BAD_REQUEST, &format!("{error:#}")),
        },
        (Method::POST, "/send" | "/send-async") => json_command!(
            SendRequest {
                id,
                text,
                images,
                options,
                session_dir
            },
            {
                let input = crate::domain::UserMessageInput { text, images };
                if path == "/send-async" {
                    execute_send_async(&state, id, input, options, session_dir).await
                } else {
                    command_response(
                        id.clone(),
                        execute_send(&state, id, input, options, session_dir)
                            .await
                            .map(Some),
                    )
                }
            }
        ),
        (Method::POST, "/queue/edit") => {
            json_command!(command, queued_messages::edit(&state, command).await)
        }
        (Method::POST, "/queue/delete") => {
            json_command!(command, queued_messages::delete(&state, command).await)
        }
        (Method::POST, "/queue/resend") => {
            json_command!(command, queued_messages::resend(&state, command).await)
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
        (Method::POST, "/user-input") => json_command!(
            UserInputRequest {
                id,
                request_id,
                response
            },
            execute_app_request(
                &state,
                StdioRequest::UserInput {
                    id,
                    request_id,
                    response
                },
                query.as_deref()
            )
            .await,
        ),
        (Method::POST, "/cancel") => json_command!(
            CancelRequest { id, target_id },
            execute_app_request(
                &state,
                StdioRequest::Cancel { id, target_id },
                query.as_deref()
            )
            .await,
        ),
        (Method::POST, "/session/setting") => json_command!(command, {
            let local_catalog = query
                .as_deref()
                .is_some_and(|query| query.split('&').any(|pair| pair == "catalog=local"));
            execute_set_session_setting(&state, command, local_catalog).await
        }),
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
        (Method::POST, "/model") => json_command!(
            SetModelRequest {
                id,
                model,
                session_dir
            },
            execute_addressed_request(&state, StdioRequest::SetModel { id, model }, session_dir)
                .await,
        ),
        (Method::POST, "/effort") => json_command!(
            SetReasoningEffortRequest {
                id,
                effort,
                session_dir
            },
            execute_addressed_request(
                &state,
                StdioRequest::SetReasoningEffort { id, effort },
                session_dir
            )
            .await,
        ),
        (Method::POST, "/reasoning") => json_command!(
            SetReasoningEnabledRequest {
                id,
                enabled,
                session_dir
            },
            execute_addressed_request(
                &state,
                StdioRequest::SetReasoningEnabled { id, enabled },
                session_dir
            )
            .await,
        ),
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
        (Method::POST, "/config/components" | "/config/model-connections") => {
            let result = async {
                let server = sessions::server_for_query(&state, query.as_deref()).await?;
                use super::config_builder::Switch;
                let command = read_json(request).await?;
                let switch = if path == "/config/model-connections" {
                    Switch::Model(command)
                } else {
                    Switch::Component(command)
                };
                server.set_switch(switch).await
            }
            .await;
            match result {
                Ok(snapshot) => json_response(StatusCode::OK, &snapshot),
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
        (Method::POST, "/resume") => json_command!(
            ResumeSessionRequest { id, session_dir },
            execute_resume(&state, id, session_dir).await,
        ),
        (Method::POST, "/new-session") => json_command!(
            NewSessionRequest {
                id,
                source_session_dir,
                workspace
            },
            execute_new_session(&state, id, source_session_dir, workspace).await,
        ),
        (Method::POST, "/delete-session") => json_command!(
            DeleteSessionRequest { id, session_dir },
            execute_delete_session(&state, id, session_dir).await,
        ),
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
