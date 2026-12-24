//! HTTP endpoints `/workspace/*` of an explicitly addressed live session.
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use bytes::Bytes;
use hyper::{Request, StatusCode, body::Body};
use serde::{Serialize, de::DeserializeOwned};

use super::{
    super::{
        HttpResponse,
        query::{query_param, query_params, query_path},
        read_json,
        responses::{error_response, response_with_body},
        sessions::{server_for_query, server_for_session},
        state::HttpAppState,
    },
    files, git,
    requests::{
        Addressed, CheckoutRequest, CommitRequest, CreateRequest, DeleteRequest, IgnoreRequest,
        PathsRequest, PullRequest, PushRequest, RenameRequest, SessionRequest, StashRequest,
    },
    search,
};

pub(crate) async fn get(
    state: &HttpAppState,
    path: &str,
    query: Option<&str>,
) -> Result<HttpResponse> {
    let body = match path {
        "/workspace/list" => {
            let relative = query_path(query)?;
            in_workspace_root(workspace_root_for_query(state, query).await?, move |root| {
                super::list(root, relative)
            })
            .await?
        }
        "/workspace/file" => {
            let relative = query_path(query)?;
            in_workspace_root(workspace_root_for_query(state, query).await?, move |root| {
                super::read(root, relative)
            })
            .await?
        }
        "/workspace/search" => {
            let text = search::query_text(query)?;
            in_workspace_search(workspace_root_for_query(state, query).await?, text).await?
        }
        "/workspace/diff" => {
            let relative = query_path(query)?;
            in_workspace_root(workspace_root_for_query(state, query).await?, move |root| {
                git::diff(root, relative)
            })
            .await?
        }
        "/workspace/changes" => {
            let view = query_param(query, Some("view"))?;
            let root = workspace_root_for_query(state, query).await?;
            match view.as_deref() {
                None => in_workspace_root(root, git::changes).await?,
                Some("summary") => in_workspace_root(root, git::changes_summary).await?,
                Some(_) => anyhow::bail!("unknown changes view"),
            }
        }
        "/workspace/changes/paths" => {
            query_param(query, None)?;
            in_workspace_root(
                workspace_root_for_query(state, query).await?,
                git::changes_paths,
            )
            .await?
        }
        "/workspace/changes/refs" => {
            query_param(query, None)?;
            in_workspace_root(
                workspace_root_for_query(state, query).await?,
                git::changes_refs,
            )
            .await?
        }
        "/workspace/branches" => {
            query_param(query, None)?;
            in_workspace_root_body(
                workspace_root_for_query(state, query).await?,
                git::branches_json,
            )
            .await?
        }
        "/workspace/log" => {
            let log = log_query(query)?;
            in_workspace_root_body(workspace_root_for_query(state, query).await?, move |root| {
                git::log_json(root, log)
            })
            .await?
        }
        "/workspace/commit" => with_commit(state, query, git::commit_details).await?,
        "/workspace/commit/diff" => {
            let [hash, path] = query_params(query, ["hash", "path"])?;
            let hash = hash.context("hash is required")?;
            let path = path.context("path is required")?;
            in_workspace_root(workspace_root_for_query(state, query).await?, move |root| {
                git::commit_diff(root, &hash, path)
            })
            .await?
        }
        _ => {
            return Ok(error_response(
                StatusCode::NOT_FOUND,
                "unknown app-server HTTP endpoint",
            ));
        }
    };
    Ok(response_with_body(StatusCode::OK, "application/json", body))
}

pub(in crate::app_server::http) fn wants_inspector(headers: &hyper::HeaderMap) -> bool {
    let mut values = headers.get_all("x-proteus-commit-view").iter();
    values
        .next()
        .is_some_and(|v| v.as_bytes() == b"inspector-v1")
        && values.next().is_none()
}

pub(in crate::app_server::http) async fn commit_inspector(
    state: &HttpAppState,
    query: Option<&str>,
) -> Result<HttpResponse> {
    let body = with_commit(state, query, git::commit_inspector).await?;
    Ok(response_with_body(StatusCode::OK, "application/json", body))
}

async fn with_commit<T: Serialize, F>(
    state: &HttpAppState,
    query: Option<&str>,
    project: F,
) -> Result<Bytes>
where
    F: FnOnce(&Path, &str) -> Result<T> + Send + 'static,
{
    let [hash] = query_params(query, ["hash"])?;
    let hash = hash.context("hash is required")?;
    in_workspace_root(workspace_root_for_query(state, query).await?, move |root| {
        project(root, &hash)
    })
    .await
}

fn log_query(query: Option<&str>) -> Result<git::LogQuery> {
    let [limit, skip, all] = query_params(query, ["limit", "skip", "all"])?;
    Ok(git::LogQuery {
        limit: match limit {
            Some(limit) => limit.parse().context("log limit must be an integer")?,
            None => git::DEFAULT_LOG_ENTRIES,
        },
        skip: match skip {
            Some(skip) => skip.parse().context("log skip must be an integer")?,
            None => 0,
        },
        all: match all.as_deref() {
            None | Some("false") => false,
            Some("true") => true,
            Some(_) => anyhow::bail!("log all must be true or false"),
        },
    })
}

pub(crate) async fn post<B>(state: &HttpAppState, path: &str, request: Request<B>) -> HttpResponse
where
    B: Body<Data = Bytes> + Send + 'static,
    B::Error: std::error::Error + Send + Sync + 'static,
{
    let result = match path {
        "/workspace/stage" | "/workspace/unstage" | "/workspace/discard" => {
            let action = match path {
                "/workspace/stage" => git::stage,
                "/workspace/unstage" => git::unstage,
                _ => git::discard,
            };
            act(state, request, move |root, body: PathsRequest| {
                action(root, git::Selection::new(body.paths, body.all)?)
            })
            .await
        }
        "/workspace/commit" => {
            act(state, request, |root, body: CommitRequest| {
                let options = git::CommitOptions {
                    amend: body.amend,
                    signoff: body.signoff,
                    no_verify: body.no_verify,
                    all_tracked: body.all_tracked,
                };
                git::commit(root, &body.message, options)
            })
            .await
        }
        "/workspace/checkout" => {
            act(state, request, |root, body: CheckoutRequest| {
                git::checkout(root, &body.branch, body.create)
            })
            .await
        }
        "/workspace/fetch" => act(state, request, |root, _: SessionRequest| git::fetch(root)).await,
        "/workspace/pull" => {
            act(state, request, |root, body: PullRequest| {
                git::pull(root, body.rebase)
            })
            .await
        }
        "/workspace/push" => {
            act(state, request, |root, body: PushRequest| {
                git::push(root, body.force, body.set_upstream)
            })
            .await
        }
        "/workspace/uncommit" => {
            act(state, request, |root, _: SessionRequest| {
                git::uncommit(root)
            })
            .await
        }
        "/workspace/stash" => {
            act(state, request, |root, body: StashRequest| {
                git::stash(root, body.message.as_deref(), body.staged_only)
            })
            .await
        }
        "/workspace/stash/pop" => {
            act(state, request, |root, _: SessionRequest| {
                git::stash_pop(root)
            })
            .await
        }
        "/workspace/ignore" => {
            act(state, request, |root, body: IgnoreRequest| {
                git::ignore(root, &body.paths, body.target)
            })
            .await
        }
        "/workspace/create" => {
            act(state, request, |root, body: CreateRequest| {
                files::create(root, &body.path, body.kind)
            })
            .await
        }
        "/workspace/rename" => {
            act(state, request, |root, body: RenameRequest| {
                files::rename(root, &body.from, &body.to)
            })
            .await
        }
        "/workspace/delete" => {
            act(state, request, |root, body: DeleteRequest| {
                files::delete(root, &body.paths)
            })
            .await
        }
        _ => return error_response(StatusCode::NOT_FOUND, "unknown app-server HTTP endpoint"),
    };
    match result {
        Ok(body) => response_with_body(StatusCode::OK, "application/json", body),
        Err(error) => error_response(StatusCode::BAD_REQUEST, &format!("{error:#}")),
    }
}

/// Parses a strict body, resolves its live session and runs `work` in its cwd.
async fn act<R, T, B, F>(state: &HttpAppState, request: Request<B>, work: F) -> Result<Bytes>
where
    R: DeserializeOwned + Addressed + Send + 'static,
    T: Serialize,
    B: Body<Data = Bytes> + Send + 'static,
    B::Error: std::error::Error + Send + Sync + 'static,
    F: FnOnce(&Path, R) -> Result<T> + Send + 'static,
{
    let body = read_json::<R, _>(request).await?;
    let server = server_for_session(state, body.session_dir()).await?;
    in_session_root(server, move |root| work(root, body)).await
}

/// Bind an addressed read before handing it off to blocking I/O. The read
/// needs the admitted cwd, not the rest of the live session or its workers.
async fn workspace_root_for_query(state: &HttpAppState, query: Option<&str>) -> Result<PathBuf> {
    let server = server_for_query(state, query).await?;
    Ok(server.cwd_path().to_path_buf())
}

/// Mutation requests keep the live owner until work has settled, as before.
async fn in_session_root<T, F>(server: crate::app_server::AppServerHandle, work: F) -> Result<Bytes>
where
    T: Serialize,
    F: FnOnce(&Path) -> Result<T> + Send + 'static,
{
    let root = server.cwd_path().to_path_buf();
    let result = in_workspace_root(root, work).await;
    drop(server);
    result
}

// A workspace search is read-only. Its blocking scan can retire promptly
// when the request future is dropped instead of waiting out the old query.
async fn in_workspace_search(root: PathBuf, text: String) -> Result<Bytes> {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    struct CancelOnDrop(Arc<AtomicBool>);
    impl Drop for CancelOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }
    let canceled = Arc::new(AtomicBool::new(false));
    let _cancel_on_drop = CancelOnDrop(Arc::clone(&canceled));
    in_workspace_root(root, move |root| {
        search::search_until(root, text, &|| canceled.load(Ordering::Acquire))
    })
    .await
}

async fn in_workspace_root<T, F>(root: PathBuf, work: F) -> Result<Bytes>
where
    T: Serialize,
    F: FnOnce(&Path) -> Result<T> + Send + 'static,
{
    in_workspace_root_body(root, move |root| {
        Ok(serde_json::to_vec(&work(root)?)?.into())
    })
    .await
}

// Both the typed projections and the borrowed log projection finish encoding
// inside the same blocking task before transferring final bytes to HTTP.
async fn in_workspace_root_body<F>(root: PathBuf, body: F) -> Result<Bytes>
where
    F: FnOnce(&Path) -> Result<Bytes> + Send + 'static,
{
    tokio::task::spawn_blocking(move || body(&root)).await?
}
