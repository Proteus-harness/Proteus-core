use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, Result, anyhow};
use proteus_contracts::app_protocol::{
    AppBootstrap, AppTranscriptPage, config::ConfigSummary, http::SessionOpened,
};
use serde_json::{Value, json};

use super::state::HttpAppState;
use crate::{
    app_server::{AgentAppServer, AppServerHandle, ResumePreview, StdioOutput, command_response},
    core::{canonicalize_session_dir_path, config_store_root, delete_workspace_session},
};

pub(super) async fn bootstrap(state: &HttpAppState) -> AppBootstrap {
    let session_dir = match &state.launch.initial_session_dir {
        Some(path) if state.server_for_session_dir(path).await.is_some() => Some(path.clone()),
        _ => None,
    };
    AppBootstrap {
        session_dir,
        cwd: state.launch.cwd.clone(),
    }
}

pub(super) async fn execute_resume(
    state: &HttpAppState,
    id: Option<String>,
    session_dir: PathBuf,
) -> StdioOutput {
    command_response(id, resume_session(state, session_dir, None).await.map(Some))
}

pub(super) fn stream_resume(
    state: HttpAppState,
    command: proteus_contracts::app_protocol::http::ResumeSessionRequest,
) -> super::HttpResponse {
    use http_body_util::{BodyExt, StreamBody};
    use hyper::body::Frame;
    use proteus_contracts::app_protocol::http::ResumeUpdate;

    let body = StreamBody::new(async_stream::stream! {
        let (preview, mut page) = tokio::sync::oneshot::channel();
        let deliver: ResumePreview =
            Box::new(move |dir, page| send_resume_history(preview, dir, page));
        let resume = resume_session(&state, command.session_dir, Some(deliver));
        tokio::pin!(resume);
        // The same preparation supplies the preview and the live session.
        // If both are ready, keep the preview before the acknowledgement.
        let result = tokio::select! {
            biased;
            page = &mut page => {
                if let Ok(line) = page {
                    yield Ok(Frame::data(line));
                }
                resume.await
            }
            result = &mut resume => {
                if let Ok(line) = page.try_recv() {
                    yield Ok(Frame::data(line));
                }
                result
            }
        };
        let line = resume_line(&ResumeUpdate::Finished {
            response: command_response(command.id, result.map(Some)),
        }).unwrap_or_else(|_| bytes::Bytes::from_static(
            b"{\"type\":\"finished\",\"response\":{\"type\":\"response\",\"ok\":false,\"error\":\"failed to serialize resume response\"}}\n",
        ));
        yield Ok(Frame::data(line));
    })
    .boxed_unsync();

    hyper::Response::builder()
        .header(hyper::header::CONTENT_TYPE, "application/x-ndjson")
        .header(hyper::header::CACHE_CONTROL, "no-store")
        .body(body)
        .expect("valid streamed resume headers")
}

fn send_resume_history(
    sender: tokio::sync::oneshot::Sender<bytes::Bytes>,
    dir: &Path,
    page: AppTranscriptPage,
) -> AppTranscriptPage {
    use proteus_contracts::app_protocol::http::ResumeUpdate;

    if sender.is_closed() {
        return page;
    }
    // The HTTP frame owns encoded bytes only. The live transcript keeps
    // the same message allocations after the temporary wire envelope.
    let update = ResumeUpdate::History {
        session_dir: dir.to_owned(),
        page,
    };
    if let Ok(line) = resume_line(&update) {
        let _ = sender.send(line);
    }
    let ResumeUpdate::History { page, .. } = update else {
        unreachable!("only a history envelope was built");
    };
    page
}

fn resume_line(
    update: &proteus_contracts::app_protocol::http::ResumeUpdate,
) -> serde_json::Result<bytes::Bytes> {
    let mut payload = serde_json::to_vec(update)?;
    payload.push(b'\n');
    Ok(payload.into())
}

pub(super) async fn execute_new_session(
    state: &HttpAppState,
    id: Option<String>,
    source_session_dir: Option<PathBuf>,
    workspace: Option<PathBuf>,
) -> StdioOutput {
    let result = async {
        let workspace = workspace
            .map(|path| {
                let path = std::fs::canonicalize(&path)
                    .with_context(|| format!("workspace {} is unavailable", path.display()))?;
                anyhow::ensure!(
                    path.is_dir(),
                    "workspace {} is not a directory",
                    path.display()
                );
                Ok(path)
            })
            .transpose()?;
        let (config, cwd, config_path, permission_mode) = match source_session_dir {
            Some(path) => {
                let source = super::sessions::server_for_session(state, path).await?;
                let config = source.config.read().await.clone();
                (
                    config,
                    source.cwd.clone(),
                    source.config_path.clone(),
                    Some(source.permission_mode().await),
                )
            }
            None => (
                current_launch_config(state).await?,
                state.launch.cwd.clone(),
                state.launch.config_path.clone(),
                None,
            ),
        };
        ensure_storage_binding(state, &config)?;
        let cwd = workspace.unwrap_or(cwd);
        let next = AgentAppServer::launch_http_draft(
            config,
            cwd,
            config_path.as_deref(),
            state.storage.clone(),
        )
        .await?;
        // Inherit the source session override without changing the published
        // profile that config saves and unrelated reloads use as their baseline.
        if let Some(mode) = permission_mode
            && mode != next.permission_mode().await
        {
            next.set_permission_mode(mode).await?;
        }
        state.remember_server(next.clone()).await;
        session_opened(state, &next).await
    }
    .await;
    command_response(id, result.map(Some))
}

pub(super) async fn execute_delete_session(
    state: &HttpAppState,
    id: Option<String>,
    session_dir: PathBuf,
) -> StdioOutput {
    // The admitted operation owns settlement/removal. Dropping its HTTP waiter
    // must not leave a closed runtime registered or release the path gate while
    // a blocking filesystem worker is still removing storage.
    let state = state.clone();
    let result = tokio::spawn(async move {
        let session_dir = state
            .resolve_session_dir(canonicalize_session_dir_path(session_dir)?)
            .await?;
        let lifecycle = state.lock_session_lifecycle(&session_dir).await;
        let config_path = state
            .launch
            .config_path
            .as_deref()
            .ok_or_else(|| anyhow!("HTTP sessions require a config path for storage"))?;
        let live_server = state.server_for_session_dir(&session_dir).await;
        let was_live = live_server.is_some();
        let storage = state.storage_service()?;
        let workspace = match &live_server {
            Some(server) => {
                let store = server
                    .runtime
                    .session_store()
                    .cloned()
                    .ok_or_else(|| anyhow!("session has no storage"))?;
                let root = config_store_root(config_path);
                let cwd = server.cwd.clone();
                tokio::task::spawn_blocking(move || store.validate_owned_delete_scope(&root, &cwd))
                    .await??;
                server.cwd.clone()
            }
            None => {
                let root = config_store_root(config_path);
                let selected = storage.clone();
                let path = session_dir.clone();
                let summaries = tokio::task::spawn_blocking(move || {
                    crate::core::list_session_summaries(selected, &root)
                })
                .await??;
                let Some(summary) = summaries
                    .into_iter()
                    .find(|summary| super::super::paths_equal(&summary.session_dir, &path))
                else {
                    return Ok(Some(json!({"deleted": false})));
                };
                summary.workspace_path
            }
        };
        let deleted = if let Some(server) = live_server {
            // Keep the owner's lease throughout terminal settlement. Removing a
            // cache entry is not ownership release: other handles remain valid
            // references to the generation that owned deletion will retire.
            server.shutdown().await;
            state.remove_session_server(&session_dir).await;
            server.delete_closed_session().await?
        } else {
            delete_workspace_session(
                storage,
                &config_store_root(config_path),
                &workspace,
                session_dir,
            )
            .await?
        };
        drop(lifecycle);
        // Our handle has been dropped and its registry entry removed. Return
        // unused pages on the blocking pool after releasing the path gate.
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        if deleted && was_live {
            let _ = tokio::task::spawn_blocking(crate::release_unused_allocator_pages).await;
        }
        Ok(Some(json!({ "deleted": deleted || was_live })))
    })
    .await
    .context("session deletion task failed")
    .and_then(|result| result);
    command_response(id, result)
}

async fn resume_session(
    state: &HttpAppState,
    session_dir: PathBuf,
    preview: Option<ResumePreview>,
) -> Result<Value> {
    let session_dir = state
        .resolve_session_dir(canonicalize_session_dir_path(session_dir)?)
        .await?;
    let _lifecycle = state.lock_session_lifecycle(&session_dir).await;
    if let Some(existing) = state.server_for_session_dir(&session_dir).await {
        return session_opened(state, &existing).await;
    }
    let launch = &state.launch;
    let config = current_launch_config(state).await?;
    ensure_storage_binding(state, &config)?;
    let next = AgentAppServer::launch_resumed_with_preview(
        config,
        launch.cwd.clone(),
        launch.config_path.as_deref(),
        session_dir,
        state.storage_service()?,
        preview,
        true,
    )
    .await?;
    state.remember_server(next.clone()).await;
    session_opened(state, &next).await
}

async fn session_opened(state: &HttpAppState, server: &AppServerHandle) -> Result<Value> {
    let session_dir = server
        .session_dir_path()
        .ok_or_else(|| anyhow!("live session has no session directory"))?;
    Ok(serde_json::to_value(SessionOpened {
        session_dir,
        workspace_path: server.cwd_path().to_path_buf(),
        activity: state.activity_for_server(server).await,
    })?)
}

pub(super) async fn config_summary_with_activity(
    state: &HttpAppState,
    server: &AppServerHandle,
    catalog: crate::app_server::config_summary::CatalogScope,
) -> ConfigSummary {
    let mut summary = server.config_summary_with_catalog(catalog).await;
    if !matches!(
        catalog,
        crate::app_server::config_summary::CatalogScope::Local
    ) {
        server.rearm_idle_worker_retirement().await;
    }
    summary.activity = Some(state.activity_for_server(server).await);
    summary
}

fn ensure_storage_binding(state: &HttpAppState, config: &crate::core::AppConfig) -> Result<()> {
    anyhow::ensure!(
        crate::core::session_storage_binding(&state.launch.config)?
            == crate::core::session_storage_binding(config)?,
        "session storage configuration changed; restart the HTTP server before opening another session"
    );
    Ok(())
}

/// New admissions reload the published profile before constructing components;
/// existing sessions retain their immutable execution/configuration snapshot.
async fn current_launch_config(state: &HttpAppState) -> Result<Arc<crate::core::AppConfig>> {
    match state.launch.config_path.as_deref() {
        Some(path) if state.launch.profile_was_present || path.try_exists()? => {
            crate::core::AppConfig::load(Some(path)).await.map(Arc::new)
        }
        Some(_) => Ok(state.launch.config.clone()),
        None => Ok(state.launch.config.clone()),
    }
}
