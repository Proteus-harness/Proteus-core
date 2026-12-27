use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, Result, anyhow};
use proteus_contracts::app_protocol::{
    AppBootstrap, AppTranscriptPage, config::ConfigSummary, http::SessionOpened,
};
use serde_json::{Value, json};

use super::responses::{ndjson_line, ndjson_response};
use super::state::HttpAppState;
use crate::{
    app_server::{
        AgentAppServer, AppServerHandle, ResumePreview, ResumeSource, StdioOutput, command_response,
    },
    core::{canonicalize_session_dir_path, config_store_root, delete_stored_session},
    json_wire::{JsonWireBuffer, MIN_DOMINANT_WRITE_BYTES},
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
    use hyper::body::Frame;
    use proteus_contracts::app_protocol::http::ResumeUpdate;

    ndjson_response(async_stream::stream! {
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
        let line = ndjson_line(&ResumeUpdate::Finished {
            response: command_response(command.id, result.map(Some)),
        }).unwrap_or_else(|_| bytes::Bytes::from_static(
            b"{\"type\":\"finished\",\"response\":{\"type\":\"response\",\"ok\":false,\"error\":\"failed to serialize resume response\"}}\n",
        ));
        yield Ok(Frame::data(line));
    })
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
    if let Ok(line) = resume_history_line(&update) {
        let _ = sender.send(line);
    }
    let ResumeUpdate::History { page, .. } = update else {
        unreachable!("only a history envelope was built");
    };
    page
}

fn resume_history_line(
    update: &proteus_contracts::app_protocol::http::ResumeUpdate,
) -> serde_json::Result<bytes::Bytes> {
    use proteus_contracts::app_protocol::http::ResumeUpdate;

    if let ResumeUpdate::History { page, .. } = update
        && resume_preview_has_dominant_text(page)
    {
        let mut wire = JsonWireBuffer::new();
        serde_json::to_writer(&mut wire, update)?;
        let mut line = wire.into_line();
        // Only encoded bytes wait for HTTP. Discard the writer's temporary
        // suffix reserve before publishing the frame.
        line.shrink_to_fit();
        return Ok(line.into());
    }
    ndjson_line(update)
}

fn resume_preview_has_dominant_text(page: &AppTranscriptPage) -> bool {
    let mut dominant = false;
    for row in &page.messages {
        // An unbounded suffix (such as a large JSON result metadata value)
        // defeats the small reserve. Keep the ordinary writer for rich rows.
        if !row.images.is_empty()
            || row.subagent.is_some()
            || row.turn_metrics.as_ref().is_some_and(|metrics| {
                metrics.models.len() > 4
                    || metrics
                        .models
                        .iter()
                        .any(|model| model.provider.len() > 128 || model.model.len() > 128)
            })
            || row.tool.as_ref().is_some_and(|tool| {
                tool.terminal.is_some()
                    || !compact_preview_value(&tool.args)
                    || !tool
                        .effective_args
                        .as_ref()
                        .is_none_or(compact_preview_value)
                    || !compact_preview_value(&tool.metadata)
            })
        {
            return false;
        }
        for body in [
            Some(row.text.as_str()),
            row.tool.as_ref().and_then(|tool| tool.result.as_deref()),
        ]
        .into_iter()
        .flatten()
        {
            if body.len() < MIN_DOMINANT_WRITE_BYTES {
                continue;
            }
            // Sample later in the string as well, to avoid choosing this
            // writer for a plain prefix with an escape-heavy tail.
            if !JsonWireBuffer::may_help_with_text(body)
                || (body.len() >= 2 * MIN_DOMINANT_WRITE_BYTES
                    && !JsonWireBuffer::may_help_with_text(
                        &body[body.floor_char_boundary(body.len() / 2)..],
                    ))
            {
                return false;
            }
            dominant = true;
        }
    }
    dominant
}

fn compact_preview_value(value: &Value) -> bool {
    value.is_null()
        || value.as_object().is_some_and(|fields| {
            fields.len() <= 4
                && fields.iter().all(|(key, value)| {
                    key.len() <= 128
                        && match value {
                            Value::Null | Value::Bool(_) | Value::Number(_) => true,
                            Value::String(text) => text.len() <= 128,
                            _ => false,
                        }
                })
        })
}

#[cfg(test)]
#[test]
fn large_resume_preview_matches_exact_ndjson_and_returns_original_page() {
    use proteus_contracts::app_protocol::{AppTranscriptMessage, http::ResumeUpdate};

    let path = Path::new("/fixture/long history");
    for text in [
        "x".repeat(2 * 1024 * 1024),
        "α\n\"".repeat(32 * 1024),
        String::from("short"),
    ] {
        let page = AppTranscriptPage {
            revision: "revision".to_owned(),
            start: 5,
            total: 6,
            messages: vec![AppTranscriptMessage {
                role: "assistant".to_owned(),
                text,
                message_id: None,
                timestamp_ms: Some(1),
                phase: None,
                images: vec![],
                tool: None,
                subagent: None,
                streaming: false,
                turn_metrics: None,
            }],
            base: None,
        };
        let ptr = page.messages[0].text.as_ptr();
        let mut expected = serde_json::to_vec(&ResumeUpdate::History {
            session_dir: path.to_owned(),
            page: page.clone(),
        })
        .unwrap();
        expected.push(b'\n');
        let (sender, mut receiver) = tokio::sync::oneshot::channel();
        let page = send_resume_history(sender, path, page);
        let actual = receiver.try_recv().unwrap();
        assert_eq!(actual.as_ref(), expected);
        assert_eq!(page.messages[0].text.as_ptr(), ptr);

        let (sender, receiver) = tokio::sync::oneshot::channel();
        drop(receiver);
        let page = send_resume_history(sender, path, page);
        assert_eq!(page.messages[0].text.as_ptr(), ptr);
    }
}

pub(super) async fn execute_new_session(
    state: &HttpAppState,
    id: Option<String>,
    source_session_dir: Option<PathBuf>,
    workspace: Option<PathBuf>,
) -> StdioOutput {
    let result = async {
        state.ensure_session_admission().await?;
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
                let config = source.authored_profile().await;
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
            permission_mode,
        )
        .await?;
        state.remember_server(next.clone()).await?;
        session_opened(&next).await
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
        let root = config_store_root(config_path);
        let deleted = if let Some(server) = live_server {
            let store = server
                .runtime
                .session_store()
                .cloned()
                .ok_or_else(|| anyhow!("session has no storage"))?;
            let cwd = server.cwd.clone();
            tokio::task::spawn_blocking(move || store.validate_owned_delete_scope(&root, &cwd))
                .await??;
            // Keep the owner's lease throughout terminal settlement. Removing a
            // cache entry is not ownership release: other handles remain valid
            // references to the generation that owned deletion will retire.
            server.shutdown().await;
            state.remove_session_server(&session_dir).await;
            server.delete_closed_session().await?
        } else {
            delete_stored_session(state.storage_service()?, &root, None, session_dir).await?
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
    state.ensure_session_admission().await?;
    let requested_key = canonicalize_session_dir_path(session_dir)?;
    let requested_gate = state.lock_session_lifecycle(&requested_key).await;
    let (session_dir, opened) = state.resolve_session_read(requested_key.clone()).await?;
    let (_lifecycle, opened) = if session_dir == requested_key {
        // This successful Open was already protected by the same gate used
        // by delete. Keep its locator through preparation and registration.
        (requested_gate, opened)
    } else {
        // A storage/journal alias may resolve to a different key. Its reader
        // was not protected by the canonical gate; never reuse it there.
        drop(opened);
        drop(requested_gate);
        (state.lock_session_lifecycle(&session_dir).await, None)
    };
    if let Some(existing) = state.server_for_session_dir(&session_dir).await {
        crate::app_server::read_model::retry_failed_preview(&existing);
        return session_opened(&existing).await;
    }
    let launch = &state.launch;
    let config = current_launch_config(state).await?;
    ensure_storage_binding(state, &config)?;
    let source = match opened {
        Some(store) => ResumeSource::GatedHttpStore(store),
        None => ResumeSource::Path {
            dir: session_dir,
            provisional_tail: true,
        },
    };
    let next = AgentAppServer::launch_resume_source(
        config,
        launch.cwd.clone(),
        launch.config_path.as_deref(),
        state.storage_service()?,
        preview,
        source,
    )
    .await?;
    // A cold resume needs the discovered bindings, not a warm execution pool
    // for every chat visited. The path gate still owns this new server: no
    // admission can race retirement. Never do this on the live fast path.
    if let Err(error) = next.release_idle_component_workers().await {
        eprintln!("warning: could not park workers after HTTP resume: {error:#}");
    }
    state.remember_server(next.clone()).await?;
    session_opened(&next).await
}

async fn session_opened(server: &AppServerHandle) -> Result<Value> {
    let session_dir = server
        .session_dir_path()
        .ok_or_else(|| anyhow!("live session has no session directory"))?;
    Ok(serde_json::to_value(SessionOpened {
        session_dir,
        workspace_path: server.cwd_path().to_path_buf(),
        activity: server.current_session_activity().await,
    })?)
}

pub(super) async fn config_summary_with_activity(
    server: &AppServerHandle,
    catalog: crate::app_server::config_summary::CatalogScope,
) -> ConfigSummary {
    let (mut summary, _) = server.project_config_summary(catalog).await;
    summary.activity = Some(server.current_session_activity().await);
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
