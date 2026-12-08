use super::*;

#[cfg(unix)]
#[tokio::test]
async fn streamed_resume_sends_cold_history_before_admitting_the_session() {
    assert_streamed_resume_history(false).await;
}

#[cfg(unix)]
#[tokio::test]
async fn streamed_resume_replaces_stale_cache_before_showing_history() {
    assert_streamed_resume_history(true).await;
}

#[cfg(unix)]
async fn assert_streamed_resume_history(stale_cache: bool) {
    use proteus_contracts::app_protocol::http::ResumeUpdate;

    let (state, server, root) = test_state().await;
    let store = crate::core::SessionStore::new(
        server.storage.clone().unwrap(),
        root.path(),
        root.path(),
        crate::domain::new_session_id(),
    )
    .unwrap();
    if stale_cache {
        store
            .append_history(
                crate::domain::new_thread_id(),
                None,
                &[crate::model_standard::CanonicalMessage::text(
                    crate::model_standard::MessageRole::User,
                    "old cached history",
                )],
            )
            .await
            .unwrap();
        let response = route_request(
            state.clone(),
            authed_get_request(&format!(
                "/history/page?session_dir={}",
                store.session_dir().display()
            )),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(store.saved_display_page().unwrap().total, 1);
    }
    store
        .append_history(
            crate::domain::new_thread_id(),
            None,
            &[crate::model_standard::CanonicalMessage::text(
                crate::model_standard::MessageRole::User,
                "cold streamed history",
            )],
        )
        .await
        .unwrap();
    assert_eq!(store.saved_display_page().is_some(), stale_cache);
    let before = std::fs::read(store.journal_path()).unwrap();
    let request = Request::post("/resume/stream")
        .header(AUTHORIZATION, "Bearer session-secret")
        .body(Full::new(Bytes::from(
            serde_json::to_vec(&json!({
                "id": "streamed-open", "session_dir": store.session_dir()
            }))
            .unwrap(),
        )))
        .unwrap();
    let mut body = route_request(state.clone(), request)
        .await
        .unwrap()
        .into_body();
    let history = body.frame().await.unwrap().unwrap().into_data().unwrap();
    let ResumeUpdate::History { session_dir, page } = serde_json::from_slice(&history).unwrap()
    else {
        panic!("expected an initial history page");
    };
    assert_eq!(session_dir, store.session_dir());
    assert_eq!(page.messages.last().unwrap().text, "cold streamed history");
    assert_eq!((page.start, page.total), (0, 1 + usize::from(stale_cache)));
    assert!(state.server_for_session_dir(&session_dir).await.is_none());
    let done = body.frame().await.unwrap().unwrap().into_data().unwrap();
    assert!(
        matches!(serde_json::from_slice::<ResumeUpdate>(&done).unwrap(),
        ResumeUpdate::Finished {
            response: StdioOutput::Response { ok: true, id: Some(id), .. }
        } if id == "streamed-open")
    );
    assert!(body.frame().await.is_none());
    let live = state.server_for_session_dir(&session_dir).await.unwrap();
    let mut events = live.subscribe_session();
    let snapshot = loop {
        if let AppServerEvent::SessionSnapshot { snapshot } = events.recv().await.unwrap() {
            break snapshot;
        }
    };
    assert_eq!(
        serde_json::to_vec(&snapshot.transcript).unwrap(),
        serde_json::to_vec(&page.messages).unwrap(),
    );
    assert_eq!(std::fs::read(store.journal_path()).unwrap(), before);
    shutdown_test_servers(&state).await;
}

#[cfg(unix)]
#[tokio::test]
async fn paged_snapshot_full_history_and_revision_checked_pages_agree() {
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let config = root.path().join("config.toml");
    let store = crate::core::SessionStore::new(
        crate::test_support::storage(std::path::Path::new(".")),
        root.path(),
        cwd.path(),
        crate::domain::new_session_id(),
    )
    .unwrap();
    let messages: Vec<_> = (0..121)
        .map(|i| {
            crate::model_standard::CanonicalMessage::text(
                crate::model_standard::MessageRole::User,
                format!("row {i}"),
            )
        })
        .collect();
    store
        .append_history(crate::domain::new_thread_id(), None, &messages)
        .await
        .unwrap();
    let faults = crate::app_server::read_model::faults::CacheFaults::default();
    let store = faults.store(store);
    let before = std::fs::read(store.journal_path()).unwrap();
    let server = AgentAppServer::launch_resumed_with_storage(
        crate::test_model::config().into(),
        cwd.path().into(),
        Some(&config),
        store.session_dir().into(),
        store.service.clone(),
    )
    .await
    .unwrap();
    let (shutdown, _) = broadcast::channel(1);
    let state = HttpAppState::new(server.clone(), shutdown, test_security()).await;
    let mut events = server.subscribe_session();
    let snapshot = loop {
        if let AppServerEvent::SessionSnapshot { snapshot } = events.recv().await.unwrap() {
            break snapshot;
        }
    };
    assert_eq!(snapshot.transcript.len(), 50);
    assert_eq!(snapshot.transcript[0].text, "row 71");
    let cursor = snapshot.history.unwrap();
    assert_eq!(cursor.before, 71);
    let full = server.transcript().await.unwrap();
    assert_eq!(full.len(), 121);
    assert_eq!(full[0].text, "row 0");
    assert_eq!(
        server.transcript_summary().await.unwrap(),
        (121, Some("row 0".into()))
    );
    assert!(full.iter().all(|row| row.timestamp_ms.is_some()));
    let query = format!(
        "session_dir={}&before=71&revision={}",
        store.session_dir().display(),
        cursor.revision
    );
    let page = super::super::sessions::history_page_json(&state, Some(&query))
        .await
        .unwrap();
    assert_eq!((page.start, page.messages.len()), (21, 50));
    // Full active-session reads and revision-bound pages must both survive a
    // disposable-index failure. Exercise each path independently: the first
    // recovery must not mask the second by repairing its cache beforehand.
    for damage in ["missing", "malformed", "checksum", "unwritable"] {
        for read in ["full", "page", "summary"] {
            faults.set("none");
            store
                .project_read_model(|source| {
                    crate::app_server::journal_transcript_from_source(source, None)
                })
                .unwrap();
            faults.set(damage);
            if read == "full" {
                assert_eq!(
                    serde_json::to_value(server.transcript().await.unwrap()).unwrap(),
                    serde_json::to_value(&full).unwrap(),
                    "{damage}: active full history"
                );
            } else if read == "summary" {
                assert_eq!(
                    server.transcript_summary().await.unwrap(),
                    (121, Some("row 0".into())),
                    "{damage}: active history summary"
                );
            } else {
                let recovered = super::super::sessions::history_page_json(&state, Some(&query))
                    .await
                    .unwrap();
                assert_eq!(recovered.revision, cursor.revision, "{damage}");
                assert_eq!((recovered.start, recovered.total), (21, 121), "{damage}");
                assert_eq!(
                    serde_json::to_value(&recovered.messages).unwrap(),
                    serde_json::to_value(&full[21..71]).unwrap(),
                    "{damage}: older page"
                );
            }
            assert_eq!(
                std::fs::read(store.journal_path()).unwrap(),
                before,
                "{damage}"
            );
        }
    }
    let query = format!(
        "session_dir={}&before=71&revision=wrong",
        store.session_dir().display()
    );
    assert!(
        super::super::sessions::history_page_json(&state, Some(&query))
            .await
            .is_err()
    );
    let query = format!("session_dir={}&before=abc", store.session_dir().display());
    assert!(
        super::super::sessions::history_page_json(&state, Some(&query))
            .await
            .is_err()
    );
    assert_eq!(std::fs::read(store.journal_path()).unwrap(), before);
    let _ = server.events.send(AppServerEvent::UserMessageSubmitted {
        text: "pending live row".into(),
        images: Vec::new(),
    });
    let live = server.transcript().await.unwrap();
    assert_eq!(live.len(), full.len() + 1);
    assert_eq!(live.last().unwrap().text, "pending live row");
    assert_eq!(
        server.transcript_summary().await.unwrap(),
        (122, Some("row 0".into()))
    );
    assert_eq!(
        serde_json::to_value(&live[..full.len()]).unwrap(),
        serde_json::to_value(&full).unwrap()
    );
    assert_eq!(std::fs::read(store.journal_path()).unwrap(), before);
    server.shutdown().await;
    let query = format!(
        "session_dir={}&before=71&revision={}",
        store.session_dir().display(),
        cursor.revision
    );
    let reopened = super::super::sessions::history_page_json(&state, Some(&query))
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(&reopened.messages).unwrap(),
        serde_json::to_value(&full[21..71]).unwrap()
    );
    assert_eq!(std::fs::read(store.journal_path()).unwrap(), before);
}

#[tokio::test]
async fn route_history_can_read_requested_cold_session_without_changing_live_registry() {
    let cwd = tempfile::tempdir().expect("cwd");
    let config_dir = tempfile::tempdir().expect("config dir");
    let config_path = config_dir.path().join("config.toml");
    let saved_session_id = crate::domain::new_session_id();
    let saved_store = crate::core::SessionStore::new(
        crate::test_support::storage(std::path::Path::new(".")),
        config_dir.path(),
        cwd.path(),
        saved_session_id,
    )
    .expect("session store");
    saved_store
        .append_history(
            crate::domain::new_thread_id(),
            None,
            &[crate::model_standard::CanonicalMessage::text(
                crate::model_standard::MessageRole::User,
                "saved cold history",
            )],
        )
        .await
        .expect("append saved history");
    let faults = crate::app_server::read_model::faults::CacheFaults::default();
    let server = AgentAppServer::launch_http_draft(
        crate::test_model::config().into(),
        cwd.path().to_path_buf(),
        Some(&config_path),
        Some(faults.wrap(saved_store.service.clone())),
        None,
    )
    .await
    .expect("app server");
    let (shutdown, _) = broadcast::channel(1);
    let state = HttpAppState::new(server.clone(), shutdown, test_security()).await;

    let preview = format!(
        "/history/cached-tail?session_dir={}",
        saved_store.session_dir().display()
    );
    let reads = faults.journal_reads();
    let response = route_request(state.clone(), authed_get_request(&preview))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response_bytes(response).await.as_ref(), b"null");
    assert_eq!(faults.journal_reads(), reads);

    let response = route_request(
        state.clone(),
        authed_get_request(&format!(
            "/history?session_dir={}",
            saved_store.session_dir().display()
        )),
    )
    .await
    .expect("history response");

    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response_bytes(response).await;
    let transcript: Vec<Value> = serde_json::from_slice(&bytes).expect("history JSON");
    assert_eq!(transcript.len(), 1);
    assert_eq!(
        transcript[0].get("role").and_then(Value::as_str),
        Some("user")
    );
    assert_eq!(
        transcript[0].get("text").and_then(Value::as_str),
        Some("saved cold history")
    );
    let reads_after_rebuild = faults.journal_reads();
    assert!(reads_after_rebuild > reads);
    let response = route_request(state.clone(), authed_get_request(&preview))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let page: proteus_contracts::app_protocol::AppTranscriptPage =
        serde_json::from_slice(&response_bytes(response).await).unwrap();
    assert_eq!((page.start, page.total), (0, 1));
    assert_eq!(
        serde_json::to_value(page.messages).unwrap(),
        Value::Array(transcript)
    );
    assert_eq!(faults.journal_reads(), reads_after_rebuild);
    let turns_route = format!(
        "/history/turns?session_dir={}&revision={}",
        saved_store.session_dir().display(),
        page.revision
    );
    let response = route_request(state.clone(), authed_get_request(&turns_route))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let turns: proteus_contracts::app_protocol::AppTranscriptTurns =
        serde_json::from_slice(&response_bytes(response).await).unwrap();
    assert_eq!(turns.revision, page.revision);
    assert_eq!(turns.total, 1);
    assert_eq!(turns.user_rows, [0]);
    assert_eq!(faults.journal_reads(), reads_after_rebuild);
    faults.set("checksum");
    let response = route_request(state.clone(), authed_get_request(&preview))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response_bytes(response).await.as_ref(), b"null");
    assert_eq!(faults.journal_reads(), reads_after_rebuild);
    faults.set("none");

    let analysis = route_request(
        state.clone(),
        authed_get_request(&format!(
            "/analysis?session_dir={}",
            saved_store.session_dir().display()
        )),
    )
    .await
    .unwrap();
    assert_eq!(analysis.status(), StatusCode::OK);
    let analysis: proteus_contracts::app_protocol::analysis::AppSessionAnalysis =
        serde_json::from_slice(&response_bytes(analysis).await).unwrap();
    assert_eq!(analysis.session_id, saved_session_id);
    assert!(analysis.turns.is_empty());
    assert!(analysis.selected.is_none());
    let live_dir = server.session_dir_path().expect("live session dir");
    assert!(!live_dir.exists());
    let analysis = route_request(
        state.clone(),
        authed_get_request(&format!("/analysis?session_dir={}", live_dir.display())),
    )
    .await
    .unwrap();
    assert_eq!(analysis.status(), StatusCode::OK);
    let analysis: proteus_contracts::app_protocol::analysis::AppSessionAnalysis =
        serde_json::from_slice(&response_bytes(analysis).await).unwrap();
    assert_eq!(analysis.session_id, server.session_id());
    assert!(analysis.turns.is_empty() && analysis.selected.is_none());
    assert!(!live_dir.exists());
    assert!(
        state
            .server_for_session_dir(saved_store.session_dir())
            .await
            .is_none()
    );
    assert!(
        state
            .server_for_session_dir(
                server
                    .session_dir_path()
                    .expect("live session dir")
                    .as_path(),
            )
            .await
            .is_some()
    );

    server.shutdown().await;
}

#[tokio::test]
async fn route_context_can_read_requested_cold_session_without_changing_live_registry() {
    use std::io::Write;

    let cwd = tempfile::tempdir().expect("cwd");
    let config_dir = tempfile::tempdir().expect("config dir");
    let config_path = config_dir.path().join("config.toml");
    let saved_session_id = crate::domain::new_session_id();
    let saved_store = crate::core::SessionStore::new(
        crate::test_support::storage(std::path::Path::new(".")),
        config_dir.path(),
        cwd.path(),
        saved_session_id,
    )
    .expect("session store");
    saved_store
        .append_history(
            crate::domain::new_thread_id(),
            None,
            &[crate::model_standard::CanonicalMessage::text(
                crate::model_standard::MessageRole::User,
                "saved cold context",
            )],
        )
        .await
        .expect("append saved history");
    let server = AgentAppServer::launch(
        crate::test_model::config(),
        cwd.path().to_path_buf(),
        Some(&config_path),
    )
    .await
    .expect("app server");
    let (shutdown, _) = broadcast::channel(1);
    let state = HttpAppState::new(server.clone(), shutdown, test_security()).await;

    let log = server.context_event_log_path(cwd.path()).await;
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .unwrap();
    let token_usage = crate::domain::TokenUsageSnapshot::new(
        crate::domain::ModelRef::new("fixture", "context-model"),
        42,
        Vec::new(),
    )
    .with_max_input_tokens(Some(1000));
    let envelope = crate::domain::EventEnvelope::new(
        crate::domain::EventContext::new(saved_session_id, crate::domain::new_thread_id(), None),
        1,
        crate::domain::Event::TokenUsageUpdated { usage: token_usage },
    );
    serde_json::to_writer(&mut file, &envelope).unwrap();
    writeln!(file).unwrap();

    #[cfg(unix)]
    assert!(saved_store.fresh_context_summary().is_none());
    let usage = route_request(
        state.clone(),
        authed_get_request(&format!(
            "/context?session_dir={}&view=usage",
            saved_store.session_dir().display()
        )),
    )
    .await
    .expect("compact context response");
    assert_eq!(usage.status(), StatusCode::OK);
    let usage: Value = serde_json::from_slice(&response_bytes(usage).await).unwrap();
    assert_eq!(usage["latest_usage"]["estimated_input_tokens"], 42);
    assert_eq!(usage["latest_usage"]["max_input_tokens"], 1000);
    #[cfg(unix)]
    assert!(saved_store.fresh_context_summary().is_none());

    let response = route_request(
        state.clone(),
        authed_get_request(&format!(
            "/context?session_dir={}",
            saved_store.session_dir().display()
        )),
    )
    .await
    .expect("context response");

    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response_bytes(response).await;
    let snapshot: Value = serde_json::from_slice(&bytes).expect("context JSON");
    assert_eq!(usage, json!({"latest_usage": snapshot["latest_usage"]}));
    assert_eq!(
        snapshot
            .pointer("/history/messages")
            .and_then(Value::as_u64),
        Some(1)
    );
    // The first HTTP read materializes the projection. A later handle read
    // can use its summary without loading conversation or transcript rows.
    #[cfg(unix)]
    assert!(saved_store.fresh_context_summary().is_some());
    let journal = std::fs::read(saved_store.journal_path()).unwrap();
    let via_handle = server
        .context_map_snapshot_for_session_dir(saved_store.session_dir().to_owned(), None)
        .await
        .expect("stored context via handle");
    assert_eq!(snapshot, serde_json::to_value(via_handle).unwrap());

    let activity = crate::app_server::AppSessionActivity::from_counts(1, 2, 0);
    let via_handle = server
        .context_map_snapshot_for_session_dir(
            saved_store.session_dir().to_owned(),
            Some(activity.clone()),
        )
        .await
        .expect("stored context with independent caller activity");
    let mut expected = snapshot.clone();
    expected["activity"] = serde_json::to_value(activity).unwrap();
    assert_eq!(expected, serde_json::to_value(via_handle).unwrap());
    assert_eq!(journal, std::fs::read(saved_store.journal_path()).unwrap());

    let expected_session_id = saved_session_id.to_string();
    assert_eq!(
        snapshot.get("session_id").and_then(Value::as_str),
        Some(expected_session_id.as_str())
    );
    assert!(
        snapshot
            .get("diagnostics")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
    );
    assert!(
        state
            .server_for_session_dir(saved_store.session_dir())
            .await
            .is_none()
    );
    assert!(
        state
            .server_for_session_dir(
                server
                    .session_dir_path()
                    .expect("live session dir")
                    .as_path(),
            )
            .await
            .is_some()
    );

    server.shutdown().await;
}

#[tokio::test]
async fn live_history_matches_cold_journal_after_turn_settlement() {
    let (state, server, _config_dir) = dogfood_loop_state().await;
    server
        .send_user_message("hello".to_owned())
        .await
        .expect("settled turn");
    let session_dir = server.session_dir_path().expect("session directory");
    let uri = format!("/history?session_dir={}", session_dir.display());
    let live_response = route_request(state.clone(), authed_get_request(&uri))
        .await
        .unwrap();
    assert_eq!(live_response.status(), StatusCode::OK);
    let live_bytes = response_bytes(live_response).await;
    let live: Vec<crate::app_server::AppTranscriptMessage> =
        serde_json::from_slice(&live_bytes).expect("live history");
    assert!(live.iter().any(|message| message.role == "assistant"));
    assert!(live.iter().all(|message| message.timestamp_ms.is_some()));
    let journal_path = session_dir.join("journal.jsonl");
    let journal = std::fs::read(&journal_path).unwrap();

    server.shutdown().await;
    state.remove_session_server(&session_dir).await;
    let cold = route_request(state.clone(), authed_get_request(&uri))
        .await
        .unwrap();
    assert_eq!(cold.status(), StatusCode::OK);
    assert_eq!(live_bytes, response_bytes(cold).await);
    assert_eq!(std::fs::read(journal_path).unwrap(), journal);
}
