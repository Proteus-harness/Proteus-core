use super::*;

#[tokio::test]
async fn session_settings_are_validated_and_return_the_complete_updated_config() {
    let directory = tempfile::tempdir().unwrap();
    let mut config = crate::test_model::config();
    for provider in config.providers.values_mut() {
        provider.reasoning_efforts = vec!["low".into(), "high".into()];
    }
    config.modes = serde_json::from_value(json!({
        "review": {"title":"Review"},
        "quiet": {"title":"Quiet", "tools":[], "hooks":[], "permission_mode":"plan"},
    }))
    .unwrap();
    let config_path = directory.path().join("config.toml");
    let source = toml::to_string_pretty(&config).unwrap();
    std::fs::write(&config_path, &source).unwrap();
    let server = AgentAppServer::launch(config, directory.path().to_path_buf(), Some(&config_path))
        .await
        .unwrap();
    let (shutdown, _) = broadcast::channel(1);
    let state = HttpAppState::new(server.clone(), shutdown, test_security()).await;
    let session = server.session_dir_path().unwrap();
    let response = route_request(
        state.clone(),
        authed_json_request("/new-session", json!({"source_session_dir":session})),
    )
    .await
    .unwrap();
    let other = match response_output(response).await {
        StdioOutput::Response {
            ok: true,
            output: Some(output),
            ..
        } => {
            let path = PathBuf::from(output["session_dir"].as_str().unwrap());
            state.server_for_session_dir(&path).await.unwrap()
        }
        other => panic!("new session failed: {other:?}"),
    };
    // Both initial HTTP projections must expose the same choices without
    // requiring a successful setting update to make the picker appear.
    for path in ["/config", "/config/local"] {
        let response = route_request(
            state.clone(),
            authed_get_request(&session_uri(path, &server)),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let config: proteus_contracts::app_protocol::config::ConfigSummary =
            serde_json::from_slice(&response_bytes(response).await).unwrap();
        assert_behavior(&config, "_default");
    }
    let mut selected_behavior = "_default";
    for (setting, ok) in [
        (json!({"id":"mode", "value":"plan"}), true),
        (json!({"id":"mode", "value":"invented"}), false),
        (json!({"id":"mode", "value":true}), false),
        (json!({"id":"org.example/unknown", "value":"normal"}), false),
        (
            json!({"id":"reasoning_effort", "value":"effort:high"}),
            true,
        ),
        (json!({"id":"reasoning_effort", "value":"_default"}), true),
        (json!({"id":"behavior_mode", "value":"quiet"}), true),
        (json!({"id":"behavior_mode", "value":"missing"}), false),
    ] {
        if setting["id"] == "behavior_mode" && ok {
            selected_behavior = "quiet";
        }
        let response = route_request(
            state.clone(),
            authed_json_request(
                "/session/setting",
                json!({
                    "id":"setting-test", "session_dir":session, "setting":setting,
                }),
            ),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response: Value = serde_json::from_slice(&response_bytes(response).await).unwrap();
        assert_eq!(response["id"], "setting-test");
        assert_eq!(response["ok"], ok, "{response}");
        if ok {
            let config: proteus_contracts::app_protocol::config::ConfigSummary =
                serde_json::from_value(response["output"]["config"].clone()).unwrap();
            assert!(!config.session_settings.is_empty());
            assert_eq!(config.permission_mode, "Plan");
            assert_behavior(&config, selected_behavior);
        } else {
            assert!(response["error"].is_string());
        }
    }
    assert_eq!(server.permission_mode().await, PermissionMode::Plan);
    let response = route_request(
        state.clone(),
        authed_get_request(&session_uri("/config", &other)),
    )
    .await
    .unwrap();
    let other_config: proteus_contracts::app_protocol::config::ConfigSummary =
        serde_json::from_slice(&response_bytes(response).await).unwrap();
    assert_behavior(&other_config, "_default");
    assert_eq!(other_config.permission_mode, "Normal");
    assert_eq!(
        std::fs::read_to_string(&config_path).unwrap(),
        source,
        "a session setting never rewrites the agent config"
    );
    shutdown_test_servers(&state).await;
}

fn assert_behavior(
    config: &proteus_contracts::app_protocol::config::ConfigSummary,
    selected: &str,
) {
    use proteus_contracts::app_protocol::settings::SessionSettingControl;
    let behavior = config
        .session_settings
        .iter()
        .find(|setting| setting.id == "behavior_mode")
        .expect("HTTP config exposes the behavior picker");
    let SessionSettingControl::Select { value, options } = &behavior.control else {
        panic!("select mode")
    };
    assert_eq!(value, selected);
    assert_eq!(
        options
            .iter()
            .map(|option| option.value.as_str())
            .collect::<Vec<_>>(),
        ["_default", "quiet", "review"]
    );
}

#[tokio::test]
async fn request_dispatch_sets_permission_mode() {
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

    let output = execute_app_request(
        &state,
        StdioRequest::SetPermissionMode {
            id: Some("mode-1".to_owned()),
            mode: PermissionMode::Auto,
        },
        Some(&session_query(&server)),
    )
    .await;

    match output {
        StdioOutput::Response {
            id,
            ok,
            output,
            error,
        } => {
            assert_eq!(id.as_deref(), Some("mode-1"));
            assert!(ok);
            assert_eq!(
                output
                    .as_ref()
                    .and_then(|value| value.get("mode"))
                    .and_then(Value::as_str),
                Some("auto")
            );
            assert!(error.is_none());
        }
        StdioOutput::Event { .. } => panic!("expected command response"),
    }
    assert_eq!(server.permission_mode().await, PermissionMode::Auto);
    server.shutdown().await;
}

#[tokio::test]
async fn request_dispatch_sets_reasoning_effort() {
    let cwd = tempfile::tempdir().expect("cwd");
    let config_dir = tempfile::tempdir().expect("config dir");
    let config_path = config_dir.path().join("config.toml");
    let mut config = crate::test_model::config();
    crate::test_model::use_reasoning_fixture(&mut config);
    let server = AgentAppServer::launch(config, cwd.path().to_path_buf(), Some(&config_path))
        .await
        .expect("app server");
    let (shutdown, _) = broadcast::channel(1);
    let state = HttpAppState::new(server.clone(), shutdown, test_security()).await;

    let output = execute_app_request(
        &state,
        StdioRequest::SetReasoningEffort {
            id: Some("effort-1".to_owned()),
            effort: Some("high".to_owned()),
        },
        Some(&session_query(&server)),
    )
    .await;

    match output {
        StdioOutput::Response {
            id,
            ok,
            output,
            error,
        } => {
            assert_eq!(id.as_deref(), Some("effort-1"));
            assert!(ok);
            assert_eq!(
                output
                    .as_ref()
                    .and_then(|value| value.get("effort"))
                    .and_then(Value::as_str),
                Some("high")
            );
            assert!(error.is_none());
        }
        StdioOutput::Event { .. } => panic!("expected command response"),
    }
    let summary = server.config_summary().await;
    assert_eq!(
        summary.pointer("/reasoning/effort").and_then(Value::as_str),
        Some("high")
    );
    server.shutdown().await;
}

#[tokio::test]
async fn reasoning_effort_none_toggles_reasoning() {
    let cwd = tempfile::tempdir().expect("cwd");
    let config_dir = tempfile::tempdir().expect("config dir");
    let config_path = config_dir.path().join("config.toml");
    let mut config = crate::test_model::config();
    crate::test_model::use_reasoning_fixture(&mut config);
    let server = AgentAppServer::launch(config, cwd.path().to_path_buf(), Some(&config_path))
        .await
        .expect("app server");
    let (shutdown, _) = broadcast::channel(1);
    let state = HttpAppState::new(server.clone(), shutdown, test_security()).await;

    // effort «none» выключает рассуждения целиком.
    let output = execute_app_request(
        &state,
        StdioRequest::SetReasoningEffort {
            id: Some("effort-none".to_owned()),
            effort: Some("none".to_owned()),
        },
        Some(&session_query(&server)),
    )
    .await;
    assert!(matches!(output, StdioOutput::Response { ok: true, .. }));
    let summary = server.config_summary().await;
    assert_eq!(
        summary
            .pointer("/reasoning/enabled")
            .and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(
        summary.pointer("/reasoning/effort").and_then(Value::as_str),
        Some("none")
    );

    // Выбор конкретного effort включает рассуждения обратно.
    let output = execute_app_request(
        &state,
        StdioRequest::SetReasoningEffort {
            id: Some("effort-back".to_owned()),
            effort: Some("high".to_owned()),
        },
        Some(&session_query(&server)),
    )
    .await;
    assert!(matches!(output, StdioOutput::Response { ok: true, .. }));
    let summary = server.config_summary().await;
    assert_eq!(
        summary
            .pointer("/reasoning/enabled")
            .and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        summary.pointer("/reasoning/effort").and_then(Value::as_str),
        Some("high")
    );
    server.shutdown().await;
}

#[tokio::test]
async fn request_dispatch_sets_model_and_reasoning_enabled() {
    let cwd = tempfile::tempdir().expect("cwd");
    let config_dir = tempfile::tempdir().expect("config dir");
    let config_path = config_dir.path().join("config.toml");
    let mut config = crate::test_model::config();
    crate::test_model::use_reasoning_fixture(&mut config);
    config.providers.get_mut("fake").unwrap().reasoning_efforts = vec!["high".into(), "max".into()];
    let server = AgentAppServer::launch(config, cwd.path().to_path_buf(), Some(&config_path))
        .await
        .expect("app server");
    let (shutdown, _) = broadcast::channel(1);
    let state = HttpAppState::new(server.clone(), shutdown, test_security()).await;

    let model_output = execute_app_request(
        &state,
        StdioRequest::SetModel {
            id: Some("model-1".to_owned()),
            model: "deepseek-v4-pro".to_owned(),
        },
        Some(&session_query(&server)),
    )
    .await;
    assert!(matches!(
        model_output,
        StdioOutput::Response { ok: true, .. }
    ));

    let reasoning_output = execute_app_request(
        &state,
        StdioRequest::SetReasoningEnabled {
            id: Some("reasoning-1".to_owned()),
            enabled: false,
        },
        Some(&session_query(&server)),
    )
    .await;
    assert!(matches!(
        reasoning_output,
        StdioOutput::Response { ok: true, .. }
    ));

    let summary = server.config_summary().await;
    assert_eq!(
        summary.pointer("/model/name").and_then(Value::as_str),
        Some("deepseek-v4-pro")
    );
    assert_eq!(
        summary
            .pointer("/reasoning/effort_options")
            .and_then(Value::as_array)
            .map(|values| values.iter().filter_map(Value::as_str).collect::<Vec<_>>()),
        Some(vec!["none", "high", "max"])
    );
    assert_eq!(
        summary
            .pointer("/reasoning/enabled")
            .and_then(Value::as_bool),
        Some(false)
    );
    server.shutdown().await;
}

#[tokio::test]
async fn route_approval_resolves_pending_request_with_auth_and_cors() {
    let (state, server, _config_dir) = test_state().await;
    let (approval_tx, approval_rx) = tokio::sync::oneshot::channel();
    let approval_id = "approval-route".to_owned();
    register_pending_approval(&server, &approval_id, approval_tx).await;
    let request = Request::builder()
        .method(Method::POST)
        .uri(session_uri("/approval", &server))
        .header(ORIGIN, "http://127.0.0.1:1430")
        .header(AUTHORIZATION, "Bearer session-secret")
        .header(CONTENT_TYPE, "application/json")
        .body(json_body(json!({
            "id": "approval-1",
            "approval_id": approval_id,
            "approved": true,
            "note": "route approval",
            "cache": "exact_call",
        })))
        .expect("request");

    let response = route_request(state, request).await.expect("response");

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("access-control-allow-origin")
            .and_then(|value| value.to_str().ok()),
        Some("http://127.0.0.1:1430")
    );
    match response_output(response).await {
        StdioOutput::Response { id, ok, error, .. } => {
            assert_eq!(id.as_deref(), Some("approval-1"));
            assert!(ok, "approval response should succeed: {error:?}");
        }
        other => panic!("expected response output, got {other:?}"),
    }

    let approval = approval_rx.await.expect("approval should resolve");
    assert!(approval.approved);
    assert_eq!(approval.note.as_deref(), Some("route approval"));
    assert_eq!(approval.cache, ApprovalCacheScope::ExactCall);
    assert!(server.pending_approvals.lock().await.is_empty());
    server.shutdown().await;
}

#[tokio::test]
async fn route_user_input_resolves_pending_request_with_auth_and_cors() {
    let (state, server, _config_dir) = test_state().await;
    let (input_tx, input_rx) = tokio::sync::oneshot::channel();
    let request_id = "input-route".to_owned();
    register_pending_user_input(&server, &request_id, input_tx).await;
    let request = Request::builder()
        .method(Method::POST)
        .uri(session_uri("/user-input", &server))
        .header(ORIGIN, "http://127.0.0.1:1430")
        .header(AUTHORIZATION, "Bearer session-secret")
        .header(CONTENT_TYPE, "application/json")
        .body(json_body(json!({
            "id": "input-1",
            "request_id": request_id,
            "response": {
                "answers": {
                    "scope": {
                        "answers": ["small"]
                    }
                }
            }
        })))
        .expect("request");

    let response = route_request(state, request).await.expect("response");

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("access-control-allow-origin")
            .and_then(|value| value.to_str().ok()),
        Some("http://127.0.0.1:1430")
    );
    match response_output(response).await {
        StdioOutput::Response { id, ok, error, .. } => {
            assert_eq!(id.as_deref(), Some("input-1"));
            assert!(ok, "user-input response should succeed: {error:?}");
        }
        other => panic!("expected response output, got {other:?}"),
    }

    let response = input_rx.await.expect("user input should resolve");
    assert_eq!(
        response.answers,
        HashMap::from([(
            "scope".to_owned(),
            UserInputAnswer::new(vec!["small".to_owned()])
        )])
    );
    assert!(server.pending_user_inputs.lock().await.is_empty());
    server.shutdown().await;
}

#[tokio::test]
async fn route_pending_returns_current_pending_requests_with_auth_and_cors() {
    let (state, server, _config_dir) = test_state().await;
    let (approval_tx, _approval_rx) = tokio::sync::oneshot::channel();
    let approval_id = "approval-pending".to_owned();
    register_pending_approval(&server, &approval_id, approval_tx).await;
    let (input_tx, _input_rx) = tokio::sync::oneshot::channel();
    let request_id = "input-pending".to_owned();
    register_pending_user_input(&server, &request_id, input_tx).await;

    let response = route_request(state, authed_get_request(&session_uri("/pending", &server)))
        .await
        .expect("response");

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("access-control-allow-origin")
            .and_then(|value| value.to_str().ok()),
        Some("http://127.0.0.1:1430")
    );
    let bytes = response_bytes(response).await;
    let pending: crate::app_server::AppPendingRequests =
        serde_json::from_slice(&bytes).expect("pending JSON");
    assert_eq!(pending.approvals.len(), 1);
    assert_eq!(pending.approvals[0].approval_id, approval_id);
    assert_eq!(pending.user_inputs.len(), 1);
    assert_eq!(pending.user_inputs[0].request_id, request_id);
    server.shutdown().await;
}

#[tokio::test]
async fn dedicated_setters_match_addressed_request_responses() {
    let (state, server, _workspace) = test_state().await;
    let session_dir = server.session_dir_path().unwrap();
    let addressed_request = session_uri("/request", &server);
    for (route, field, command, value, accepted) in [
        ("/mode", "mode", "set_permission_mode", json!("plan"), true),
        (
            "/model",
            "model",
            "set_model",
            json!("deepseek-v4-pro"),
            true,
        ),
        (
            "/effort",
            "effort",
            "set_reasoning_effort",
            json!("high"),
            true,
        ),
        (
            "/reasoning",
            "enabled",
            "set_reasoning_enabled",
            json!(false),
            true,
        ),
        (
            "/effort",
            "effort",
            "set_reasoning_effort",
            Value::Null,
            true,
        ),
        ("/model", "model", "set_model", json!(" "), false),
    ] {
        let mut body = json!({"id":"parity-fixture"});
        body[field] = value;
        let mut alias = body.clone();
        alias["session_dir"] = json!(&session_dir);
        let alias = route_request(state.clone(), authed_json_request(route, alias))
            .await
            .unwrap();
        assert_eq!(alias.status(), StatusCode::OK, "{route}");

        body["type"] = json!(command);
        let canonical = route_request(state.clone(), authed_json_request(&addressed_request, body))
            .await
            .unwrap();
        assert_eq!(canonical.status(), StatusCode::OK, "{command}");
        let alias = response_bytes(alias).await;
        assert_eq!(alias, response_bytes(canonical).await, "{route}");
        let output: Value = serde_json::from_slice(&alias).unwrap();
        assert_eq!(output["id"], "parity-fixture");
        assert_eq!(output["ok"], accepted);
    }

    // A valid query address may not overwrite the dedicated setter's body.
    let wrong = route_request(
        state.clone(),
        authed_json_request(
            &session_uri("/mode", &server),
            json!({"id":"wrong-address","mode":"normal","session_dir":"relative"}),
        ),
    )
    .await
    .unwrap();
    assert_eq!(wrong.status(), StatusCode::OK);
    assert!(matches!(
        response_output(wrong).await,
        StdioOutput::Response { id: Some(id), ok: false, .. } if id == "wrong-address"
    ));
    assert_eq!(server.permission_mode().await, PermissionMode::Plan);
    server.shutdown().await;
}
