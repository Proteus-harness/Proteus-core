use std::{borrow::Cow, collections::HashSet, path::PathBuf};

use anyhow::{Result, anyhow};
use hyper::StatusCode;
use serde::{Serializer, ser::SerializeSeq};

use crate::core::{
    SessionStore, TranscriptRowRef, canonicalize_session_dir_path, config_store_root,
    list_display_session_summaries,
};

use super::{
    HttpAppState, HttpResponse,
    query::{query_params, required_session_query},
    responses::{encoded_json_response, json_response},
    state::session_key_ref as canonical_session_key,
};
use crate::app_server::{
    AppContextUsageSnapshot, AppServerHandle, AppSessionActivity, AppSessionSummary,
    AppTranscriptMessage,
};
use crate::json_wire::JsonWireBuffer;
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

pub(super) async fn creation_catalog_response(state: &HttpAppState) -> Result<HttpResponse> {
    let mut rows = catalog_rows(state, None).await?;
    // Even simultaneous creations must not inherit storage enumeration,
    // live roster iteration or last-write order as their tiebreaker.
    rows.sort_unstable_by(|(a, left), (b, right)| {
        a.map(std::cmp::Reverse)
            .cmp(&b.map(std::cmp::Reverse))
            .then_with(|| right.session_id.cmp(&left.session_id))
            .then_with(|| right.session_dir.cmp(&left.session_dir))
    });
    Ok(encoded_json_response(
        StatusCode::OK,
        encode_rows(rows.into_iter().map(|(_, summary)| summary)),
    ))
}

pub(super) async fn session_summaries(
    state: &HttpAppState,
    workspace: Option<PathBuf>,
) -> Result<Vec<AppSessionSummary>> {
    let rows = catalog_rows(state, workspace).await?;
    let mut summaries: Vec<_> = rows.into_iter().map(|(_, summary)| summary).collect();
    sort_session_summaries(&mut summaries);
    Ok(summaries)
}

async fn catalog_rows(
    state: &HttpAppState,
    workspace: Option<PathBuf>,
) -> Result<Vec<(Option<i64>, AppSessionSummary)>> {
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
    let live = state.session_servers.lock().await.by_dir.clone();
    let mut matched_live = HashSet::new();
    let mut summaries = stored_summaries;

    if !live.is_empty() {
        for (_, summary) in &mut summaries {
            let session_key = canonical_session_key(&summary.session_dir);
            if let Some((key, server)) = live.get_key_value(session_key.as_ref()) {
                matched_live.insert(key);
                summary.activity = Some(server.current_session_activity().await);
                if display_only && summary.message_count == 0 {
                    let (count, preview) = server.events.resident_catalog_summary();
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
        let activity = server.current_session_activity().await;
        let summary = known_session_summary(server, store, activity, display_only).await?;
        // A just-submitted HTTP draft can precede its first durable listing.
        // Its reservation has no timestamp yet. Keep it ahead of dated rows
        // instead of pinning it to the bottom as a 1970 conversation.
        let created = store.descriptor.created_at_ms;
        let pending = server.fresh_http_session && created == 0;
        summaries.push(((!pending).then_some(created), summary));
    }
    Ok(summaries)
}

#[cfg(unix)]
fn compare_catalog_siblings(
    left: &std::path::Path,
    right: &std::path::Path,
    parent_len: usize,
) -> Option<std::cmp::Ordering> {
    use std::os::unix::ffi::OsStrExt;
    let (left_parent, left) = left.as_os_str().as_bytes().split_at_checked(parent_len)?;
    let (right_parent, right) = right.as_os_str().as_bytes().split_at_checked(parent_len)?;
    // Identical parents (including the separator) contribute the same path
    // components. Longer single-component leaves cannot be `.` or `..`.
    if left.len() < 3
        || right.len() < 3
        || left_parent.last() != Some(&b'/')
        || left_parent != right_parent
        || left.contains(&b'/')
        || right.contains(&b'/')
    {
        return None;
    }
    Some(left.cmp(right))
}

#[cfg(unix)]
fn sibling_catalog_prefix(rows: &[AppSessionSummary]) -> Option<usize> {
    use std::os::unix::ffi::OsStrExt;
    const WINDOW: usize = 8;
    if rows.len() < 128 {
        return None;
    }
    let tied = |sample: &[AppSessionSummary]| {
        sample
            .windows(2)
            .filter(|pair| pair[0].updated_at_ms == pair[1].updated_at_ms)
            .take(2)
            .count()
            == 2
    };
    let head = &rows[..WINDOW];
    // Cheap rejection for distinct dates. Only sibling-heavy, tied
    // catalogs need the alternate comparator; each pair is still checked.
    if !tied(head) {
        return None;
    }
    let first = rows[0].session_dir.as_os_str().as_bytes();
    let end = first.iter().rposition(|&byte| byte == b'/')? + 1;
    let siblings = |sample: &[AppSessionSummary]| {
        sample.iter().all(|row| {
            row.session_dir
                .as_os_str()
                .as_bytes()
                .starts_with(&first[..end])
        })
    };
    (siblings(head)
        && [rows.len() / 2, rows.len() - WINDOW]
            .into_iter()
            .map(|start| &rows[start..start + WINDOW])
            .any(|sample| tied(sample) && siblings(sample)))
    .then_some(end)
}

fn sort_session_summaries(rows: &mut [AppSessionSummary]) {
    #[cfg(unix)]
    if let Some(parent_len) = sibling_catalog_prefix(rows) {
        rows.sort_by(|left, right| {
            right.updated_at_ms.cmp(&left.updated_at_ms).then_with(|| {
                compare_catalog_siblings(&right.session_dir, &left.session_dir, parent_len)
                    .unwrap_or_else(|| right.session_dir.cmp(&left.session_dir))
            })
        });
        return;
    }
    rows.sort_by(|left, right| {
        right
            .updated_at_ms
            .cmp(&left.updated_at_ms)
            .then_with(|| right.session_dir.cmp(&left.session_dir))
    });
}

#[cfg(all(test, unix))]
#[test]
fn catalog_sibling_order_matches_path_order_for_every_accepted_shape() {
    use std::os::unix::ffi::OsStringExt;
    let mut samples = Vec::new();
    for parent in [
        b"/paths/a/".as_slice(),
        b"///paths//./a/",
        b"../a/",
        b"a/",
        b"/",
    ] {
        for leaf in [
            b"".as_slice(),
            b".",
            b"..",
            b"alpha",
            b"Alpha",
            b".alpha",
            b"..alpha",
            b"aaZ",
            b"only/leaf",
            b"../leaf",
            b"leaf/",
            b"short/./",
            b"a",
            b"ab",
            b"!\xff\n",
            b"bb\x80",
            "пример".as_bytes(),
        ] {
            let bytes = [parent, leaf].concat();
            samples.push((
                PathBuf::from(std::ffi::OsString::from_vec(bytes)),
                parent.len(),
            ));
        }
    }
    for (left, prefix_len) in &samples {
        for (right, _) in &samples {
            if let Some(order) = compare_catalog_siblings(left, right, *prefix_len) {
                assert_eq!(order, left.cmp(right), "{left:?} {right:?}");
            }
        }
    }
    for count in [127, 128, 1_027] {
        let mut summaries: Vec<_> = (0..count)
            .rev()
            .map(|i| {
                let mut path = &samples[(i >> 1) % samples.len()].0;
                if path.to_str().is_none() {
                    path = &samples[3].0;
                }
                let path = if i >= count - 8 {
                    PathBuf::from(format!("/paths/a/s-{}", i >> 1))
                } else {
                    path.clone()
                };
                AppSessionSummary::new(
                    path,
                    proteus_contracts::domain::SessionId::from_u128(i as u128 + 1),
                    PathBuf::from("/fixture"),
                    i,
                    (i % 14 >= 2).then_some((i / 12) as u64),
                    None,
                )
            })
            .collect();
        let mut expected = summaries.clone();
        expected.sort_by(|a, b| {
            b.updated_at_ms
                .cmp(&a.updated_at_ms)
                .then_with(|| b.session_dir.cmp(&a.session_dir))
        });
        sort_session_summaries(&mut summaries);
        assert_eq!(
            serde_json::to_vec(&summaries).unwrap(),
            serde_json::to_vec(&expected).unwrap()
        );
        assert_eq!(summaries, expected);
    }
}

#[cfg(all(test, unix))]
#[test]
fn catalog_sibling_probe_skips_distinct_or_mixed_catalogs() {
    let mut rows: Vec<_> = (0..512)
        .map(|i| {
            AppSessionSummary::new(
                PathBuf::from(format!("/fixtures/sessions/s-{i:03}")),
                proteus_contracts::domain::SessionId::from_u128(i as u128 + 1),
                PathBuf::from("/fixtures"),
                i,
                Some((i / 4) as u64),
                None,
            )
        })
        .collect();
    assert_eq!(
        sibling_catalog_prefix(&rows),
        Some(b"/fixtures/sessions/".len())
    );
    assert_eq!(sibling_catalog_prefix(&rows[..127]), None);
    for (i, row) in rows.iter_mut().enumerate() {
        row.updated_at_ms = Some(i as u64);
    }
    assert_eq!(sibling_catalog_prefix(&rows), None);
    for (i, row) in rows.iter_mut().enumerate() {
        row.updated_at_ms = Some((i / 4) as u64);
        if i >= 24 {
            row.session_dir = PathBuf::from(format!("/different-{}/session/s-{i:03}", i % 2));
        }
    }
    assert_eq!(sibling_catalog_prefix(&rows), None);
}

async fn known_session_summary(
    server: &AppServerHandle,
    store: &SessionStore,
    activity: AppSessionActivity,
    display_only: bool,
) -> Result<AppSessionSummary> {
    let (message_count, preview) = if display_only {
        server.events.resident_catalog_summary()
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

/// Keep the first successful cold Open with the canonical locator. Live
/// selection, failed resolution and the provisional tail still use their own policy.
async fn resolve_read(
    state: &HttpAppState,
    query: Option<&str>,
) -> Result<(PathBuf, Option<SessionStore>)> {
    let path = canonicalize_session_dir_path(required_session_query(query)?)?;
    state.resolve_session_read(path).await
}

pub(super) fn read_store(
    storage: crate::core::StorageService,
    dir: PathBuf,
    opened: Option<SessionStore>,
) -> Result<SessionStore> {
    // Subsequent cache and snapshot operations check the selected generation.
    // Never retry with another generation after those operations start.
    opened.map_or_else(|| SessionStore::open(storage, dir), Ok)
}

/// Full projections validate the selected source. If that validation fails,
/// preserve Open's error for a disappeared session without ever projecting
/// data from a replacement at the same path.
async fn checked_projection<T>(
    state: &HttpAppState,
    resolved: Option<PathBuf>,
    result: Result<T>,
) -> Result<T> {
    if result.is_err()
        && let Some(dir) = resolved
    {
        let storage = state.storage_service()?;
        tokio::task::spawn_blocking(move || SessionStore::location(storage, dir)).await??;
    }
    result
}

pub(super) async fn history_response(
    state: &HttpAppState,
    query: Option<&str>,
) -> Result<HttpResponse> {
    let (session_dir, opened) = resolve_read(state, query).await?;
    if let Some(server) = state.server_for_session_dir(&session_dir).await {
        return Ok(encoded_json_response(
            StatusCode::OK,
            server
                .project_transcript(|parts| encode_rows(parts.rows()), history_body)
                .await?,
        ));
    }

    let storage = state.storage_service()?;
    let body = read_display(
        move || read_store(storage, session_dir, opened),
        |error| anyhow!("cold history task failed: {error}"),
        #[cfg(unix)]
        |store| Ok(cached_history_body(store, None, &[])),
        |store| history_body(store, None, Vec::new()),
    )
    .await?;
    Ok(encoded_json_response(StatusCode::OK, body))
}

fn history_body(
    store: &SessionStore,
    revision: Option<&str>,
    tail: Vec<AppTranscriptMessage>,
) -> Result<serde_json::Result<Vec<u8>>> {
    if let Some(body) = cached_history_body(store, revision, &tail) {
        return Ok(body);
    }
    // A late miss discards the entire partial buffer before rebuilding.
    let rows = crate::app_server::read_model::rebuild_full_transcript(store, revision)?;
    Ok(encode_rows(rows.into_iter().chain(tail)))
}

fn cached_history_body(
    store: &SessionStore,
    revision: Option<&str>,
    tail: &[AppTranscriptMessage],
) -> Option<serde_json::Result<Vec<u8>>> {
    let mut body = JsonWireBuffer::new();
    let mut serializer = serde_json::Serializer::new(&mut body);
    let mut seq = serializer.serialize_seq(None).ok()?;
    let mut error = None;
    // Encode as pages are decoded, but make no bytes observable until all
    // pages and the final source identity check have succeeded.
    let mut encode = |row: TranscriptRowRef<'_>| {
        if error.is_none() {
            error = seq.serialize_element(&row).err();
        }
    };
    store.visit_cached_transcript(revision, &mut encode)?;
    tail.iter()
        .for_each(|row| encode(TranscriptRowRef::Full(row)));
    Some(match error {
        Some(error) => Err(error),
        None => seq.end().map(|()| body.into_vec()),
    })
}

fn encode_rows(
    rows: impl IntoIterator<Item = impl serde::Serialize>,
) -> serde_json::Result<Vec<u8>> {
    let mut body = JsonWireBuffer::new();
    // Drop each owned row once written; only a complete JSON response is observable.
    serde_json::Serializer::new(&mut body).collect_seq(rows)?;
    Ok(body.into_vec())
}

pub(super) async fn context_response(
    state: &HttpAppState,
    query: Option<&str>,
) -> Result<HttpResponse> {
    let usage_only = super::query::has_query_flag(query, "view=usage");
    let projection_only = super::query::has_query_flag(query, "view=projection");
    let (session_dir, opened) = resolve_read(state, query).await?;
    if let Some(server) = state.server_for_session_dir(&session_dir).await {
        if projection_only {
            let known = super::query::addressed_param(query, "since", |id| {
                Ok(uuid::Uuid::parse_str(&id)?)
            })?;
            let snapshot = server.runtime.excluded_context();
            return Ok(json_response(
                StatusCode::OK,
                &(known != Some(snapshot.revision)).then_some(&*snapshot),
            ));
        }
        if usage_only {
            return Ok(context_usage_response(
                server.context_usage_snapshot().await?,
                Some(server.runtime.excluded_context().revision),
            ));
        }
        let activity = server.current_session_activity().await;
        return Ok(json_response(
            StatusCode::OK,
            &server.context_map_snapshot(Some(activity)).await?,
        ));
    }

    if projection_only {
        // Absence is not a request to reconstruct the model input from a log.
        return Ok(json_response(StatusCode::OK, &serde_json::Value::Null));
    }
    let event_log_config_path = state.launch.config.event_log.path.clone();
    let config_path = state.launch.config_path.clone();
    let storage = state.storage_service()?;
    if usage_only {
        // Telemetry does not verify the storage generation again. Preserve its
        // independent location lookup instead of accepting a stale event log.
        drop(opened);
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
        return Ok(context_usage_response(usage, None));
    }
    let resolved = opened.as_ref().map(|_| session_dir.clone());
    let snapshot = tokio::task::spawn_blocking(move || {
        crate::app_server::context_map::stored_snapshot(
            read_store(storage, session_dir.clone(), opened)?,
            session_dir,
            &event_log_config_path,
            config_path.as_deref(),
            None,
        )
    })
    .await
    .map_err(|error| anyhow!("cold context task failed: {error}"))?;
    let snapshot = checked_projection(state, resolved, snapshot).await?;
    Ok(json_response(StatusCode::OK, &snapshot))
}

fn context_usage_response(
    latest_usage: Option<AppContextUsageSnapshot>,
    projection_revision: Option<uuid::Uuid>,
) -> HttpResponse {
    #[derive(serde::Serialize)]
    struct Usage {
        latest_usage: Option<AppContextUsageSnapshot>,
        #[serde(skip_serializing_if = "Option::is_none")]
        projection_revision: Option<uuid::Uuid>,
    }
    json_response(
        StatusCode::OK,
        &Usage {
            latest_usage,
            projection_revision,
        },
    )
}

/// Probe without a lock. Only misses queue for repair, and each caller must
/// check its own view again after acquiring the shared per-session guard.
async fn read_display<T: Send + 'static>(
    open: impl FnOnce() -> Result<SessionStore> + Send + 'static,
    join_error: impl Fn(tokio::task::JoinError) -> anyhow::Error,
    #[cfg(unix)] probe: impl FnOnce(&SessionStore) -> Result<Option<T>> + Send + 'static,
    read: impl FnOnce(&SessionStore) -> Result<T> + Send + 'static,
) -> Result<T> {
    #[cfg(not(unix))]
    return tokio::task::spawn_blocking(move || read(&open()?))
        .await
        .map_err(join_error)?;

    #[cfg(unix)]
    {
        enum Lookup<T> {
            Ready(T),
            Cold(SessionStore),
        }
        let lookup = tokio::task::spawn_blocking(move || -> Result<_> {
            let store = open()?;
            Ok(match probe(&store)? {
                Some(value) => Lookup::Ready(value),
                None => Lookup::Cold(store),
            })
        })
        .await
        .map_err(&join_error)??;
        let store = match lookup {
            Lookup::Ready(value) => return Ok(value),
            Lookup::Cold(store) => store,
        };
        let guard = store.lock_display_repair().await;
        tokio::task::spawn_blocking(move || {
            // Disconnecting does not stop blocking work. Keep the guard until it ends.
            let _guard = guard;
            read(&store)
        })
        .await
        .map_err(join_error)?
    }
}

pub(super) async fn conversation_response(
    state: &HttpAppState,
    query: Option<&str>,
) -> Result<HttpResponse> {
    let (session_dir, opened) = resolve_read(state, query).await?;
    if let Some(server) = state.server_for_session_dir(&session_dir).await {
        return Ok(json_response(
            StatusCode::OK,
            &server.conversation_view().await?,
        ));
    }

    use super::responses::OwnedRows;
    use crate::app_server::conversation::{cached_view_body, project_view, rebuilt_view_body};
    let storage = state.storage_service()?;
    let resolved = opened.as_ref().map(|_| session_dir.clone());
    let projection = read_display(
        move || read_store(storage, session_dir, opened),
        |error| anyhow!("cold conversation task failed: {error}"),
        #[cfg(unix)]
        |store| Ok(cached_view_body(store)),
        |store| {
            if let Some(body) = cached_view_body(store) {
                return Ok(body);
            }
            let view = project_view(
                store.session_id(),
                crate::app_server::read_model::rebuild_conversation(store)?,
            );
            Ok(rebuilt_view_body(view, OwnedRows::new))
        },
    )
    .await;
    let body = checked_projection(state, resolved, projection).await?;
    Ok(encoded_json_response(StatusCode::OK, body))
}

#[cfg(test)]
#[test]
fn rebuilt_conversation_body_keeps_the_canonical_wire() {
    use super::responses::OwnedRows;
    use crate::app_server::conversation::{project_view, rebuilt_view_body};
    use crate::contracts::{ConversationSnapshot, ModelContextObservation};
    use crate::domain::new_session_id;
    use crate::model_standard::{CanonicalMessage, MessageRole};

    let session = new_session_id();
    for count in [0, 1, 96, 511, 512, 513] {
        let messages = (0..count)
            .map(|i| {
                CanonicalMessage::text(
                    MessageRole::Assistant,
                    format!("{i} \" Escaped 🦀\n").repeat(128),
                )
            })
            .collect();
        let snapshot = ConversationSnapshot {
            revision: 7,
            messages,
            model_context: vec![ModelContextObservation::HistoryCompacted],
        };
        let view = project_view(session, snapshot);
        let expected = serde_json::to_vec(&view).unwrap();
        assert_eq!(rebuilt_view_body(view, OwnedRows::new).unwrap(), expected);
    }
}

pub(super) async fn usage_response(
    state: &HttpAppState,
    query: Option<&str>,
) -> Result<HttpResponse> {
    let [source] = query_params(query, ["source"])?;
    let projection = if usage_cache_only(source.as_deref())? {
        UsageRead::Published
    } else {
        UsageRead::Current
    };
    project_usage_json(state, query, projection, |usage| {
        json_response(StatusCode::OK, &usage.as_deref())
    })
    .await
}

enum UsageRead {
    Current,
    Published,
    PublishedLatest(Option<(String, String)>),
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
    projection: UsageRead,
    project: impl FnOnce(Option<Cow<'_, crate::domain::SessionUsageSnapshot>>) -> T + Send + 'static,
) -> Result<T> {
    let (store, live, resolved) =
        usage_store(state, query, !matches!(projection, UsageRead::Current)).await?;
    let Some(store) = store else {
        return Ok(project(None));
    };
    match projection {
        UsageRead::Published => store.project_cached_usage(live, project).await,
        UsageRead::PublishedLatest(model) => {
            store
                .project_cached_latest_usage(live, model, project)
                .await
        }
        UsageRead::Current => {
            let result = store.project_usage(move |usage| project(Some(usage))).await;
            checked_projection(state, resolved, result).await
        }
    }
}

mod usage_summary;
pub(super) use usage_summary::SummaryReads;

pub(super) async fn summary_response(
    state: &HttpAppState,
    query: Option<&str>,
) -> Result<HttpResponse> {
    let (options, previous) = usage_summary::Options::parse(query)?;
    let (store, _, resolved) = usage_store(state, query, false).await?;
    let Some(store) = store else {
        return Ok(json_response(StatusCode::OK, &serde_json::Value::Null));
    };
    let result = state.usage_summaries.read(store, options, previous).await;
    checked_projection(state, resolved, result).await
}

async fn usage_store(
    state: &HttpAppState,
    query: Option<&str>,
    cache_only: bool,
) -> Result<(Option<SessionStore>, bool, Option<PathBuf>)> {
    let (session_dir, opened) = resolve_read(state, query).await?;
    // A cache-only miss can be a successful null even for a lost locator.
    // Keep its independent Open instead of treating it as a verified read.
    let opened = if cache_only { None } else { opened };
    let mut resolved = None;
    // After admission, storage can answer without retaining a live session owner.
    let (store, live) = match state.server_for_session_dir(&session_dir).await {
        Some(server) => {
            if cache_only && server.usage_publication_pending().await {
                return Ok((None, true, None));
            }
            if !cache_only
                && !server
                    .runtime
                    .session_store()
                    .is_some_and(|s| s.has_live_display_writer())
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
            resolved = opened.as_ref().map(|_| session_dir.clone());
            let opened =
                tokio::task::spawn_blocking(move || read_store(storage, session_dir, opened))
                    .await
                    .map_err(|error| anyhow!("cold usage task failed: {error}"))??;
            (Some(opened), false)
        }
    };
    Ok((store, live, resolved))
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
    let projection = if usage_cache_only(source.as_deref())? {
        UsageRead::PublishedLatest(provider.clone().zip(model.clone()))
    } else {
        UsageRead::Current
    };
    project_usage_json(state, query, projection, move |usage| {
        let model = provider.as_deref().zip(model.as_deref());
        let latest = usage
            .as_deref()
            .map(|usage| latest_usage(&usage.requests, model));
        json_response(StatusCode::OK, &latest)
    })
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

#[cfg(test)]
pub(super) async fn history_page_json(
    state: &HttpAppState,
    query: Option<&str>,
    mobile_archive: bool,
) -> Result<AppTranscriptPage> {
    history_page_view(
        state,
        query,
        mobile_archive.then_some(b"mobile_archive".as_slice()),
    )
    .await
}

// The source and byte budget are already settled. Serialize the exact page
// in one pass, but release each decoded body instead of overlapping the
// complete input page with its complete encoded response.
pub(super) fn history_page_response(page: AppTranscriptPage) -> HttpResponse {
    if page.messages.len() <= 1 {
        return json_response(StatusCode::OK, &page);
    }

    use super::responses::OwnedRows;

    #[derive(serde::Serialize)]
    struct Page {
        revision: String,
        start: usize,
        total: usize,
        messages: OwnedRows<AppTranscriptMessage>,
        base: Option<proteus_contracts::app_protocol::AppTranscriptBase>,
    }

    // Exhaustive destructuring keeps any future DTO field visible here.
    let AppTranscriptPage {
        revision,
        start,
        total,
        messages,
        base,
    } = page;
    json_response(
        StatusCode::OK,
        &Page {
            revision,
            start,
            total,
            messages: OwnedRows::new(messages),
            base,
        },
    )
}

#[cfg(test)]
#[tokio::test]
async fn owned_history_page_matches_the_protocol_dto_bytes() {
    use http_body_util::BodyExt;
    use proteus_contracts::app_protocol::AppTranscriptBase;

    for base in [
        None,
        Some(AppTranscriptBase {
            revision: "previous".into(),
            common_prefix: 123,
        }),
    ] {
        let page = AppTranscriptPage {
            revision: "current 🧪".into(),
            start: 123,
            total: 125,
            messages: ["first\nline", r#"終わり ""#]
                .map(|text| AppTranscriptMessage {
                    role: "assistant".into(),
                    text: text.into(),
                    message_id: None,
                    timestamp_ms: Some(12),
                    phase: None,
                    images: Vec::new(),
                    tool: None,
                    subagent: None,
                    streaming: false,
                    turn_metrics: None,
                })
                .into(),
            base,
        };
        let expected = serde_json::to_vec(&page).unwrap();
        let response = history_page_response(page);
        assert_eq!(response.status(), StatusCode::OK);
        let data = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(data.as_ref(), expected.as_slice());
    }
}

pub(super) async fn history_page_view(
    state: &HttpAppState,
    query: Option<&str>,
    view: Option<&[u8]>,
) -> Result<AppTranscriptPage> {
    let (dir, opened) = resolve_read(state, query).await?;
    let [before, revision, limit] = query_params(query, ["before", "revision", "limit"])?;
    let mobile_archive =
        view == Some(b"mobile_archive") && revision.as_deref().is_some_and(|name| !name.is_empty());
    let before = before.map(|value| value.parse::<usize>()).transpose()?;
    let rows = limit
        .map(|value| value.parse::<usize>())
        .transpose()?
        .unwrap_or(proteus_contracts::app_protocol::HISTORY_PAGE_ROWS);
    let mut window = crate::core::session_read_cache::TranscriptWindow::new(before, rows)?;
    if view == Some(b"bounded_older") {
        window = window.bounded();
    }
    let storage = state.storage_service()?;
    #[cfg(unix)]
    let expected = revision.clone();
    let mut page = read_display(
        move || read_store(storage, dir, opened),
        |error| anyhow!("history page task failed: {error}"),
        #[cfg(unix)]
        move |store| store.read_saved_transcript_page(window, revision.as_deref()),
        #[cfg(unix)]
        // Hits on a retained revision do not take the lock or consult today's
        // source. A miss can repair only that requested revision.
        move |store| {
            crate::app_server::read_model::transcript_page(store, window, expected.as_deref())
        },
        #[cfg(not(unix))]
        move |store| {
            let _ = (store, window, revision);
            anyhow::bail!("paged history requires a source fingerprint on this platform")
        },
    )
    .await?;
    if mobile_archive {
        omit_large_archive_results(&mut page);
    }
    Ok(page)
}

fn omit_large_archive_results(page: &mut AppTranscriptPage) {
    const MAX_INLINE_TOOL_RESULT_BYTES: usize = 64 * 1024;
    for row in &mut page.messages {
        if let Some(tool) = &mut row.tool
            && tool
                .result
                .as_ref()
                .is_some_and(|result| result.len() > MAX_INLINE_TOOL_RESULT_BYTES)
        {
            tool.result = None;
        }
    }
}

/// Read the prompt positions in a named projection without opening a runtime.
pub(super) async fn history_turns_json(
    state: &HttpAppState,
    query: Option<&str>,
) -> Result<AppTranscriptTurns> {
    let (dir, opened) = resolve_read(state, query).await?;
    let [revision] = query_params(query, ["revision"])?;
    let revision = revision.ok_or_else(|| anyhow!("missing required revision query parameter"))?;
    let storage = state.storage_service()?;
    tokio::task::spawn_blocking(move || {
        read_store(storage, dir, opened)?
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
    // An absent tool index is not evidence of a live session.
    let (dir, opened) = resolve_read(state, query).await?;
    let [name] = query_params(query, ["name"])?;
    let name = name.ok_or_else(|| anyhow!("name query parameter is required"))?;
    anyhow::ensure!(
        !name.is_empty() && !name.chars().any(char::is_control),
        "name must be nonempty and contain no control characters"
    );
    let storage = state.storage_service()?;
    tokio::task::spawn_blocking(move || {
        let store = read_store(storage, dir, opened)?;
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
