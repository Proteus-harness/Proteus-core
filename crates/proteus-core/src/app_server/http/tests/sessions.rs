use super::*;

#[tokio::test]
async fn route_new_session_registers_an_independently_addressable_session() {
    let cwd = tempfile::tempdir().expect("cwd");
    let config_dir = tempfile::tempdir().expect("config dir");
    let config_path = config_dir.path().join("config.toml");
    let server = AgentAppServer::launch(
        crate::test_model::config(),
        cwd.path().to_path_buf(),
        Some(&config_path),
    )
    .await
    .expect("app server");
    server
        .set_model_name("inherited-choice".into())
        .await
        .unwrap();
    let original_session_dir = server
        .config_summary()
        .await
        .get("session_dir")
        .and_then(Value::as_str)
        .expect("original session dir")
        .to_owned();
    let (shutdown, _) = broadcast::channel(1);
    let state = HttpAppState::new(server.clone(), shutdown, test_security()).await;

    let response = route_request(
        state.clone(),
        authed_json_request("/new-session", json!({ "id": "new-session" })),
    )
    .await
    .expect("new session response");

    assert_eq!(response.status(), StatusCode::OK);
    let output = response_output(response).await;
    let StdioOutput::Response {
        ok: true,
        output: Some(summary),
        ..
    } = output
    else {
        panic!("expected successful new-session response");
    };
    let opened: proteus_contracts::app_protocol::http::SessionOpened =
        serde_json::from_value(summary.clone()).expect("lifecycle acknowledgement");
    assert_eq!(opened.workspace_path, cwd.path());
    let next_session_dir = summary
        .get("session_dir")
        .and_then(Value::as_str)
        .expect("new session dir");
    assert_ne!(next_session_dir, original_session_dir);
    let next_dir = PathBuf::from(next_session_dir);
    let next = state.server_for_session_dir(&next_dir).await.unwrap();
    assert_eq!(
        next.runtime.model_ref().await.unwrap().model,
        "inherited-choice"
    );
    next.set_model_name("draft-choice".into()).await.unwrap();
    next.set_reasoning_effort(Some("high".into()))
        .await
        .unwrap();

    let response = route_request(
        state.clone(),
        authed_get_request(&format!("/sessions/current?session_dir={next_session_dir}")),
    )
    .await
    .expect("sessions response");
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response_bytes(response).await;
    let sessions: Vec<Value> = serde_json::from_slice(&bytes).expect("sessions JSON");
    assert!(!PathBuf::from(next_session_dir).exists());
    assert!(
        sessions.iter().all(|session| {
            session.get("session_dir").and_then(Value::as_str) != Some(next_session_dir)
        }),
        "drafts stay out of the catalog before the first message"
    );

    let response = route_request(
        state.clone(),
        authed_json_request(
            "/resume",
            json!({
                "id": "resume-original",
                "session_dir": original_session_dir,
            }),
        ),
    )
    .await
    .expect("resume response");
    assert_eq!(response.status(), StatusCode::OK);

    let response = route_request(
        state.clone(),
        authed_get_request(&format!(
            "/sessions/current?session_dir={original_session_dir}"
        )),
    )
    .await
    .expect("sessions response after resume");
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response_bytes(response).await;
    let sessions: Vec<Value> = serde_json::from_slice(&bytes).expect("sessions JSON");
    assert!(
        sessions.iter().all(|session| {
            session.get("session_dir").and_then(Value::as_str) != Some(next_session_dir)
        }),
        "changing the active session does not publish a draft"
    );

    let response = route_request(
        state.clone(),
        authed_json_request(
            "/send",
            json!({
                "text": "first input in draft",
                "session_dir": next_dir,
            }),
        ),
    )
    .await
    .unwrap();
    assert!(matches!(
        response_output(response).await,
        StdioOutput::Response { ok: true, .. }
    ));
    assert!(next_dir.join("journal.jsonl").is_file());
    next.shutdown().await;

    let resumed = AgentAppServer::launch_resumed_with_storage(
        crate::test_model::config().into(),
        cwd.path().to_owned(),
        Some(&config_path),
        next_dir,
        state.storage_service().unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(
        resumed.runtime.model_ref().await.unwrap().model,
        "draft-choice"
    );
    assert_eq!(
        resumed.runtime.reasoning().await.effort.as_deref(),
        Some("high")
    );
    resumed.shutdown().await;

    shutdown_test_servers(&state).await;
}

#[tokio::test]
async fn session_summaries_join_durable_activity_and_scope_drafts() {
    use crate::{
        core::SessionStore,
        domain::{new_session_id, new_thread_id},
        model_standard::{CanonicalMessage, MessageRole},
    };

    let (state, stored_live, root) = test_state().await;
    let config_path = root.path().join("config.toml");
    let foreign_cwd = tempfile::tempdir().unwrap();
    let storage = state.storage_service().unwrap();

    let store = stored_live.runtime.session_store().unwrap();
    store
        .append_history(
            new_thread_id(),
            None,
            &[CanonicalMessage::text(MessageRole::User, "durable preview")],
        )
        .await
        .unwrap();
    store
        .project_read_model(crate::app_server::journal_transcript_from_source)
        .unwrap();
    let run = CancellationToken::new();
    stored_live.register_test_run("live-run", run.clone()).await;

    let prefix = "a界🙂е\u{301}".repeat(32);
    let input = format!("\u{2003}{prefix}尾 ");
    let preview = format!("{prefix}...");
    let cold = SessionStore::new(storage, root.path(), root.path(), new_session_id()).unwrap();
    cold.append_history(
        new_thread_id(),
        None,
        &[CanonicalMessage::text(MessageRole::User, input.clone())],
    )
    .await
    .unwrap();
    cold.project_read_model(crate::app_server::journal_transcript_from_source)
        .unwrap();

    let draft = AgentAppServer::launch(
        crate::test_model::config(),
        root.path().to_path_buf(),
        Some(&config_path),
    )
    .await
    .unwrap();
    let foreign = AgentAppServer::launch(
        crate::test_model::config(),
        foreign_cwd.path().to_path_buf(),
        Some(&config_path),
    )
    .await
    .unwrap();
    state.remember_server(draft.clone()).await.unwrap();
    state.remember_server(foreign.clone()).await.unwrap();
    assert!(!draft.session_dir_path().unwrap().exists());
    let _ = draft.events.send(AppServerEvent::UserMessageSubmitted {
        text: input,
        images: Vec::new(),
    });

    let scoped = super::super::sessions::session_summaries(&state, Some(root.path().to_owned()))
        .await
        .unwrap();
    assert_eq!(scoped.len(), 3);
    let stored = scoped
        .iter()
        .find(|row| row.session_id == stored_live.session_id())
        .unwrap();
    assert_eq!(stored.message_count, 1);
    assert_eq!(stored.preview.as_deref(), Some("durable preview"));
    assert_eq!(
        stored.activity.as_ref().unwrap().running_run_ids,
        ["live-run"]
    );
    let cold = scoped
        .iter()
        .find(|row| row.session_id == cold.session_id())
        .unwrap();
    assert_eq!(cold.preview.as_deref(), Some(preview.as_str()));
    assert!(cold.activity.is_none());
    let row = scoped
        .iter()
        .find(|row| row.session_id == draft.session_id())
        .unwrap();
    let draft_store = draft.runtime.session_store().unwrap();
    assert_eq!(row.session_dir, draft_store.session_dir());
    assert_eq!(row.workspace_path, draft.cwd_path());
    assert_eq!(row.parent_session_id, draft_store.parent_session_id());
    assert_eq!(row.updated_at_ms, draft_store.descriptor_updated_at_ms());
    assert_eq!(row.message_count, 1);
    assert_eq!(row.preview, cold.preview);
    assert!(!draft.session_dir_path().unwrap().exists());
    assert_eq!(row.activity.as_ref().unwrap().status.as_str(), "idle");

    let all = super::super::sessions::session_summaries(&state, None)
        .await
        .unwrap();
    assert_eq!(all.len(), 4);
    assert!(all.iter().any(|row| row.session_id == foreign.session_id()));
    run.cancel();
    shutdown_test_servers(&state).await;
}

#[tokio::test]
async fn creation_catalog_is_opt_in_and_does_not_relabel_update_times() {
    use crate::app_server::AppSessionSummary;
    use proteus_contracts::contracts::{
        SessionStorage, SessionStorageRequest as Request, SessionStorageResponse as Response,
        StorageSessionSummary,
    };

    struct Fixture {
        rows: Vec<StorageSessionSummary>,
        display: bool,
    }
    #[async_trait::async_trait]
    impl SessionStorage for Fixture {
        fn supports_display_tail(&self) -> bool {
            self.display
        }

        async fn execute(&self, request: Request) -> anyhow::Result<Response> {
            self.execute_blocking(request)
        }

        fn execute_blocking(&self, request: Request) -> anyhow::Result<Response> {
            match request {
                Request::List { .. } if !self.display => Ok(Response::Sessions {
                    sessions: self.rows.clone(),
                }),
                Request::ListCandidates { .. } if self.display => Ok(Response::Candidates {
                    sessions: self.rows.iter().map(|row| row.descriptor.clone()).collect(),
                }),
                Request::ReadCache { .. } => Ok(Response::Metadata { document: None }),
                _ => panic!("catalog must not open sessions or replay history"),
            }
        }
    }

    async fn read(state: &HttpAppState, path: &str) -> Vec<AppSessionSummary> {
        let response = route_request(state.clone(), authed_get_request(path))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        serde_json::from_slice(&response_bytes(response).await).unwrap()
    }

    let (mut state, server, _root) = test_state().await;
    let base = server.runtime.session_store().unwrap().descriptor.clone();
    let row = |id, created, updated| {
        let mut descriptor = base.clone();
        if id != 0 {
            descriptor.session.session_id = uuid::Uuid::from_u128(id);
            descriptor.local_path = Some(format!("/synthetic/{id}").into());
        }
        descriptor.created_at_ms = created;
        descriptor.updated_at_ms = updated;
        StorageSessionSummary {
            descriptor,
            message_count: 0,
            preview: None,
        }
    };
    for display in [false, true] {
        // The oldest chat is live and was written last. The two newer
        // ones were created simultaneously but have different activity.
        let (a, b) = if display { (40, 80) } else { (80, 40) };
        let mut rows = vec![row(1, 30, a), row(0, 10, 90), row(2, 30, b)];
        if display {
            rows.reverse();
        }
        state.storage = Some(Arc::new(Fixture { rows, display }));
        let legacy = read(&state, "/sessions").await;
        assert_eq!(legacy.len(), 3);
        assert!(legacy[0].activity.is_some());
        assert_eq!(legacy[0].updated_at_ms, Some(90));
        assert_eq!(legacy[1].updated_at_ms, Some(80));
        assert_eq!(legacy[2].updated_at_ms, Some(40));
        let mut ordered = read(&state, "/sessions?order=created").await;
        assert_eq!(ordered[0].session_id, uuid::Uuid::from_u128(2));
        assert_eq!(ordered[1].session_id, uuid::Uuid::from_u128(1));
        assert_eq!(ordered[2], legacy[0]);
        ordered.sort_by_key(|row| std::cmp::Reverse(row.updated_at_ms));
        assert_eq!(ordered, legacy);
    }
    server.shutdown().await;
}

#[tokio::test]
async fn sessions_route_lists_uncached_and_stale_candidates_without_replay() {
    use crate::{
        core::{SessionStore, StorageService},
        domain::{new_session_id, new_thread_id},
        model_standard::{CanonicalMessage, MessageRole},
    };
    use proteus_contracts::contracts::{
        SessionStorage, SessionStorageRequest as Request, SessionStorageResponse as Response,
    };

    struct CatalogStorage(StorageService);

    #[async_trait::async_trait]
    impl SessionStorage for CatalogStorage {
        fn supports_display_tail(&self) -> bool {
            true
        }

        async fn execute(&self, request: Request) -> anyhow::Result<Response> {
            self.execute_blocking(request)
        }

        fn execute_blocking(&self, request: Request) -> anyhow::Result<Response> {
            assert!(matches!(
                request,
                Request::ListCandidates { .. } | Request::ReadCache { source: None, .. }
            ));
            self.0.execute_blocking(request)
        }
    }

    let (mut state, server, root) = test_state().await;
    let storage = state.storage_service().unwrap();
    let new_store =
        || SessionStore::new(storage.clone(), root.path(), root.path(), new_session_id()).unwrap();
    let cached = new_store();
    let missing = new_store();
    let thread_id = new_thread_id();
    let message = |text| CanonicalMessage::text(MessageRole::User, text);
    cached
        .append_history(thread_id, None, &[message("cached title")])
        .await
        .unwrap();
    cached
        .project_read_model(crate::app_server::journal_transcript_from_source)
        .unwrap();
    cached
        .append_history(thread_id, None, &[message("newest append")])
        .await
        .unwrap();
    missing
        .append_history(thread_id, None, &[message("uncached")])
        .await
        .unwrap();
    state.storage = Some(Arc::new(CatalogStorage(storage)));

    let response = route_request(state, authed_get_request("/sessions"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let rows: Vec<crate::app_server::AppSessionSummary> =
        serde_json::from_slice(&response_bytes(response).await).unwrap();
    let cached = rows
        .iter()
        .find(|row| row.session_id == cached.session_id())
        .unwrap();
    assert_eq!(cached.preview.as_deref(), Some("cached title"));
    assert_eq!(cached.message_count, 1);
    let missing = rows
        .iter()
        .find(|row| row.session_id == missing.session_id())
        .unwrap();
    assert!(missing.preview.is_none());
    assert_eq!(missing.message_count, 0);
    server.shutdown().await;
}

#[tokio::test]
async fn route_new_session_keeps_background_turn_registered() {
    let cwd = tempfile::tempdir().expect("cwd");
    let config_dir = tempfile::tempdir().expect("config dir");
    let config_path = config_dir.path().join("config.toml");
    let server = AgentAppServer::launch(
        crate::test_model::config(),
        cwd.path().to_path_buf(),
        Some(&config_path),
    )
    .await
    .expect("app server");
    let original_session_dir = server
        .config_summary()
        .await
        .get("session_dir")
        .and_then(Value::as_str)
        .expect("original session dir")
        .to_owned();
    let (shutdown, _) = broadcast::channel(1);
    let state = HttpAppState::new(server.clone(), shutdown, test_security()).await;
    let cancellation = CancellationToken::new();
    server
        .register_test_run("run-background", cancellation.clone())
        .await;

    let response = route_request(
        state.clone(),
        authed_json_request("/new-session", json!({ "id": "new-session" })),
    )
    .await
    .expect("new session response");

    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        server
            .running_run_ids()
            .await
            .contains(&"run-background".to_owned())
    );
    let original_session_path = PathBuf::from(&original_session_dir);
    assert!(
        state
            .server_for_session_dir(&original_session_path)
            .await
            .is_some()
    );

    let response = route_request(
        state.clone(),
        authed_get_request(&format!(
            "/sessions/current?session_dir={original_session_dir}"
        )),
    )
    .await
    .expect("sessions response");
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response_bytes(response).await;
    let sessions: Vec<Value> = serde_json::from_slice(&bytes).expect("sessions JSON");
    let background = sessions
        .iter()
        .find(|session| {
            session.get("session_dir").and_then(Value::as_str) == Some(&original_session_dir)
        })
        .expect("running background session should be listed");
    assert_eq!(
        background
            .pointer("/activity/status")
            .and_then(Value::as_str),
        Some("running")
    );
    assert_eq!(
        background
            .pointer("/activity/running_run_ids")
            .and_then(Value::as_array)
            .and_then(|ids| ids.first())
            .and_then(Value::as_str),
        Some("run-background")
    );

    cancellation.cancel();
    shutdown_test_servers(&state).await;
}

#[tokio::test]
async fn route_send_async_targets_requested_session_after_another_is_created() {
    let cwd = tempfile::tempdir().expect("cwd");
    let config_dir = tempfile::tempdir().expect("config dir");
    let config_path = config_dir.path().join("config.toml");
    let server = AgentAppServer::launch(
        crate::test_model::config(),
        cwd.path().to_path_buf(),
        Some(&config_path),
    )
    .await
    .expect("app server");
    let original_session_dir = server
        .config_summary()
        .await
        .get("session_dir")
        .and_then(Value::as_str)
        .expect("original session dir")
        .to_owned();
    let (shutdown, _) = broadcast::channel(1);
    let state = HttpAppState::new(server.clone(), shutdown, test_security()).await;

    let response = route_request(
        state.clone(),
        authed_json_request("/new-session", json!({ "id": "new-session" })),
    )
    .await
    .expect("new session response");
    assert_eq!(response.status(), StatusCode::OK);
    let output = response_output(response).await;
    let StdioOutput::Response {
        ok: true,
        output: Some(summary),
        ..
    } = output
    else {
        panic!("expected successful new-session response");
    };
    let next_session_dir = summary
        .get("session_dir")
        .and_then(Value::as_str)
        .expect("new session dir")
        .to_owned();
    let next_server = state
        .server_for_session_dir(PathBuf::from(&next_session_dir).as_path())
        .await
        .expect("new session server");

    let response = route_request(
        state.clone(),
        authed_json_request(
            "/send-async",
            json!({
                "id": "send-old-session",
                "text": "sent to original session",
                "session_dir": original_session_dir,
            }),
        ),
    )
    .await
    .expect("send response");
    assert_eq!(response.status(), StatusCode::OK);
    match response_output(response).await {
        StdioOutput::Response { ok: true, .. } => {}
        other => panic!("expected successful send response, got {other:?}"),
    }

    let original_transcript = wait_for_transcript_text(&server, "sent to original session").await;
    assert!(
        original_transcript
            .iter()
            .any(|message| message.role == "user" && message.text == "sent to original session")
    );
    assert!(
        !next_server
            .transcript()
            .await
            .expect("transcript")
            .iter()
            .any(|message| message.text == "sent to original session")
    );

    shutdown_test_servers(&state).await;
}

#[tokio::test]
async fn resolve_session_dir_keeps_live_journal_alias_and_missing_path() {
    let (state, server, root) = test_state().await;
    let store = server.runtime.session_store().expect("session store");
    let directory = store.session_dir().to_owned();
    let journal = store.journal_path();
    assert_ne!(journal, directory);
    assert!(!directory.exists(), "session should be unmaterialized");

    for path in [directory.clone(), journal] {
        assert_eq!(state.resolve_session_dir(path).await.unwrap(), directory);
    }

    let missing = root.path().canonicalize().unwrap().join("missing-session");
    assert_eq!(
        state.resolve_session_dir(missing.clone()).await.unwrap(),
        missing
    );
    assert!(!directory.exists(), "lookup must not create the session");
    shutdown_test_servers(&state).await;
}

#[tokio::test]
async fn route_resume_reuses_live_session_without_persisted_directory() {
    let cwd = tempfile::tempdir().expect("cwd");
    let config_dir = tempfile::tempdir().expect("config dir");
    let config_path = config_dir.path().join("config.toml");
    let server = AgentAppServer::launch(
        crate::test_model::config(),
        cwd.path().to_path_buf(),
        Some(&config_path),
    )
    .await
    .expect("app server");
    let original_session_dir = server
        .config_summary()
        .await
        .get("session_dir")
        .and_then(Value::as_str)
        .expect("original session dir")
        .to_owned();
    assert!(!PathBuf::from(&original_session_dir).exists());
    let (shutdown, _) = broadcast::channel(1);
    let state = HttpAppState::new(server.clone(), shutdown, test_security()).await;

    let response = route_request(
        state.clone(),
        authed_json_request("/new-session", json!({ "id": "new-session" })),
    )
    .await
    .expect("new session response");
    assert_eq!(response.status(), StatusCode::OK);
    let original_cancellation = CancellationToken::new();
    server
        .register_test_run("run-original", original_cancellation.clone())
        .await;

    let response = route_request(
        state.clone(),
        authed_json_request(
            "/resume",
            json!({
                "id": "resume-original",
                "session_dir": original_session_dir.clone(),
            }),
        ),
    )
    .await
    .expect("resume response");

    assert_eq!(response.status(), StatusCode::OK);
    let output = response_output(response).await;
    let StdioOutput::Response {
        ok: true,
        output: Some(summary),
        ..
    } = output
    else {
        panic!("expected successful resume response");
    };
    let opened: proteus_contracts::app_protocol::http::SessionOpened =
        serde_json::from_value(summary.clone()).expect("lifecycle acknowledgement");
    assert_eq!(opened.workspace_path, cwd.path());
    assert_eq!(
        summary.get("session_dir").and_then(Value::as_str),
        Some(original_session_dir.as_str())
    );
    assert_eq!(
        summary.pointer("/activity/status").and_then(Value::as_str),
        Some("running")
    );
    assert_eq!(
        summary
            .pointer("/activity/running_run_ids")
            .and_then(Value::as_array)
            .and_then(|ids| ids.first())
            .and_then(Value::as_str),
        Some("run-original")
    );
    assert!(
        state
            .server_for_session_dir(PathBuf::from(&original_session_dir).as_path())
            .await
            .is_some()
    );

    original_cancellation.cancel();
    shutdown_test_servers(&state).await;
}

#[tokio::test]
async fn route_approval_resolves_background_session_request() {
    let cwd = tempfile::tempdir().expect("cwd");
    let config_dir = tempfile::tempdir().expect("config dir");
    let config_path = config_dir.path().join("config.toml");
    let server = AgentAppServer::launch(
        crate::test_model::config(),
        cwd.path().to_path_buf(),
        Some(&config_path),
    )
    .await
    .expect("app server");
    let (shutdown, _) = broadcast::channel(1);
    let state = HttpAppState::new(server.clone(), shutdown, test_security()).await;
    let (responder, response_rx) = tokio::sync::oneshot::channel();
    let approval_id = "approval-background".to_owned();
    register_pending_approval(&server, &approval_id, responder).await;

    let response = route_request(
        state.clone(),
        authed_json_request("/new-session", json!({ "id": "new-session" })),
    )
    .await
    .expect("new session response");
    assert_eq!(response.status(), StatusCode::OK);

    let response = route_request(
        state.clone(),
        authed_json_request(
            &session_uri("/approval", &server),
            json!({
                "id": "approval-response",
                "approval_id": approval_id,
                "approved": true,
                "note": "approved in background",
                "cache": "none",
            }),
        ),
    )
    .await
    .expect("approval response");

    assert_eq!(response.status(), StatusCode::OK);
    match response_output(response).await {
        StdioOutput::Response { ok, error, .. } => {
            assert!(ok, "approval response should succeed: {error:?}");
        }
        other => panic!("expected response output, got {other:?}"),
    }
    let approval = response_rx.await.expect("approval should resolve");
    assert!(approval.approved);
    assert_eq!(approval.note.as_deref(), Some("approved in background"));

    shutdown_test_servers(&state).await;
}

#[tokio::test]
async fn route_delete_unsaved_live_session_removes_it_without_replacement() {
    let cwd = tempfile::tempdir().expect("cwd");
    let config_dir = tempfile::tempdir().expect("config dir");
    let config_path = config_dir.path().join("config.toml");
    let server = AgentAppServer::launch(
        crate::test_model::config(),
        cwd.path().to_path_buf(),
        Some(&config_path),
    )
    .await
    .expect("app server");
    let original_session_dir = server
        .config_summary()
        .await
        .get("session_dir")
        .and_then(Value::as_str)
        .expect("original session dir")
        .to_owned();
    server.start_session().await.expect("start session");
    assert!(!PathBuf::from(&original_session_dir).exists());
    let (shutdown, _) = broadcast::channel(1);
    let state = HttpAppState::new(server.clone(), shutdown, test_security()).await;

    let response = route_request(
        state.clone(),
        authed_json_request(
            "/delete-session",
            json!({
                "id": "delete-session",
                "session_dir": original_session_dir,
            }),
        ),
    )
    .await
    .expect("delete session response");

    assert_eq!(response.status(), StatusCode::OK);
    let output = response_output(response).await;
    let StdioOutput::Response {
        ok: true,
        output: Some(summary),
        ..
    } = output
    else {
        panic!("expected successful delete-session response");
    };
    assert_eq!(summary.get("deleted").and_then(Value::as_bool), Some(true));
    assert!(summary.get("active_replaced").is_none());
    assert!(!PathBuf::from(&original_session_dir).exists());
    assert!(
        state
            .server_for_session_dir(PathBuf::from(&original_session_dir).as_path())
            .await
            .is_none()
    );
    assert!(state.all_servers().await.is_empty());
}

#[tokio::test]
async fn fresh_desktop_chats_use_the_last_permission_choice_for_their_profile() {
    use crate::domain::PermissionMode;

    async fn select_mode(state: &HttpAppState, server: &AppServerHandle, mode: PermissionMode) {
        let response = route_request(
            state.clone(),
            authed_json_request(
                "/session/setting?catalog=local",
                json!({
                    "session_dir": server.session_dir_path().unwrap(),
                    "setting": {"id": "mode", "value": mode.as_str()}
                }),
            ),
        )
        .await
        .unwrap();
        assert!(matches!(
            response_output(response).await,
            StdioOutput::Response { ok: true, .. }
        ));
    }

    async fn new_chat(state: &HttpAppState, source: Option<&AppServerHandle>) -> AppServerHandle {
        let response = execute_new_session(
            state,
            None,
            source.and_then(AppServerHandle::session_dir_path),
            None,
        )
        .await;
        let StdioOutput::Response {
            ok: true,
            output: Some(value),
            ..
        } = response
        else {
            panic!("{response:?}")
        };
        let opened: proteus_contracts::app_protocol::http::SessionOpened =
            serde_json::from_value(value).unwrap();
        assert!(
            !opened.session_dir.exists(),
            "inheriting a setting must leave an empty chat as a draft"
        );
        state
            .server_for_session_dir(&opened.session_dir)
            .await
            .unwrap()
    }

    let (state, first, config_dir) = test_state().await;
    select_mode(&state, &first, PermissionMode::FullAccess).await;
    let second = new_chat(&state, None).await;
    assert_eq!(second.permission_mode().await, PermissionMode::FullAccess);
    select_mode(&state, &second, PermissionMode::Normal).await;
    let third = new_chat(&state, Some(&first)).await;
    assert_eq!(third.permission_mode().await, PermissionMode::Normal);
    assert_eq!(first.permission_mode().await, PermissionMode::FullAccess);

    select_mode(&state, &third, PermissionMode::Plan).await;
    for server in [first, second, third] {
        server.shutdown().await;
    }
    drop(state);
    let config_path = config_dir.path().join("config.toml");
    let (restarted, _) = crate::app_server::startup::launch_http_selected(
        crate::test_model::config(),
        config_dir.path().to_path_buf(),
        Some(&config_path),
        None,
        true,
        None,
    )
    .await
    .unwrap();
    assert_eq!(restarted.permission_mode().await, PermissionMode::Plan);
    assert!(!restarted.session_dir_path().unwrap().exists());
    restarted.shutdown().await;
}

#[tokio::test]
async fn new_session_loads_published_profile_before_starting_components() {
    let (state, server, config_dir) = test_state().await;
    server
        .set_session_setting(
            proteus_contracts::app_protocol::settings::SessionSettingUpdate {
                id: "mode".into(),
                value: json!("full_access"),
            },
        )
        .await
        .unwrap();
    let mut config = crate::test_model::config();
    config.permissions.mode = crate::domain::PermissionMode::Plan;
    tokio::fs::write(
        config_dir.path().join("config.toml"),
        toml::to_string(&config).unwrap(),
    )
    .await
    .unwrap();
    let response = execute_new_session(&state, None, None, None).await;
    let StdioOutput::Response {
        ok: true,
        output: Some(opened),
        ..
    } = response
    else {
        panic!("{response:?}");
    };
    let opened: proteus_contracts::app_protocol::http::SessionOpened =
        serde_json::from_value(opened).unwrap();
    let next = state
        .server_for_session_dir(&opened.session_dir)
        .await
        .unwrap();
    assert_eq!(
        next.authored_profile().await.permissions.mode,
        crate::domain::PermissionMode::Plan
    );
    assert_eq!(
        next.permission_mode().await,
        crate::domain::PermissionMode::Plan
    );
    next.shutdown().await;
    server.shutdown().await;
}

#[tokio::test]
async fn cold_http_resume_parks_opted_in_workers_but_live_resume_keeps_them_warm() {
    let root = tempfile::tempdir().unwrap();
    let profile = root.path().join("config.toml");
    let mut config = crate::test_model::config();
    config.modules.workflow = Some("finalization_probe".into());
    config.components.insert(
        "workflow".into(),
        serde_json::from_value(json!({
            "command": "python3",
            "args": [std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/finalization_workflow.py")],
            "release_when_idle": true,
            "exports": {"workflow": {"finalization_probe": {}}}
        }))
        .unwrap(),
    );
    let launch = || AgentAppServer::launch(config.clone(), root.path().into(), Some(&profile));
    let seed = launch().await.unwrap();
    seed.send_user_message("first".into()).await.unwrap();
    let dir = seed.session_dir_path().unwrap();
    seed.shutdown().await;
    drop(seed);

    let (shutdown, _) = broadcast::channel(1);
    let state = HttpAppState::new(launch().await.unwrap(), shutdown, test_security()).await;
    let resume = || execute_resume(&state, None, dir.clone());
    assert!(matches!(
        resume().await,
        StdioOutput::Response { ok: true, .. }
    ));
    let chat = state.server_for_session_dir(&dir).await.unwrap();
    let runtime = chat.runtime.snapshot().await;
    assert_eq!(
        runtime
            .registry
            .release_idle_component_workers()
            .await
            .unwrap(),
        0
    );
    // Reading the archived rows needs no execution workers. A real request
    // must still start the workflow, and a second resume must not stop it.
    assert!(
        chat.transcript()
            .await
            .unwrap()
            .iter()
            .any(|m| m.text == "first")
    );
    assert_eq!(
        chat.send_user_message("second".into()).await.unwrap().text,
        "completed"
    );
    assert!(matches!(
        resume().await,
        StdioOutput::Response { ok: true, .. }
    ));
    assert_eq!(
        runtime
            .registry
            .release_idle_component_workers()
            .await
            .unwrap(),
        1
    );
    shutdown_test_servers(&state).await;
}

#[tokio::test]
async fn reloading_an_idle_http_profile_reuses_storage_and_rearms_retirement() {
    let (_state, server, _root) = test_state().await;
    let mut idle = server.watch_worker_idle().await;
    let mut replacement = server.authored_profile().await.as_ref().clone();
    replacement.runtime.context_timeout_ms += 1;
    let assembly = server
        .prepare_assembly(replacement.clone().into())
        .await
        .unwrap();
    assert!(Arc::ptr_eq(
        server.storage.as_ref().expect("bound service"),
        assembly
            .registry()
            .session_storage
            .as_ref()
            .expect("staged service")
    ));
    // A publication must restart retirement even when no user turn follows.
    idle.borrow_and_update();
    server
        .publish_profile(assembly, None, || async { Ok(()) })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), idle.changed())
        .await
        .expect("reload rearmed the idle watcher")
        .unwrap();
    assert!(idle.borrow_and_update().is_some());

    replacement.modules.session_storage = None;
    let rejected = server.prepare_assembly(replacement.into()).await;
    assert!(matches!(rejected, Err(e) if e.to_string().contains("changing session storage")));
    server.shutdown().await;
}
