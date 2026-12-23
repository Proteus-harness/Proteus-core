use super::*;
use proteus_contracts::{
    app_protocol::config::ConfigSummary, contracts::ProcessModelDescriptor,
    model_standard::ModelCapabilities,
};

fn catalog_fixture(marker: &std::path::Path, release: &std::path::Path) -> Value {
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/process_model.py");
    json!({
        "active_provider": "fixture",
        "modes": {"review": {"title":"Review"}},
        "providers": {"fixture": {
            "provider": "external", "model": "selected", "reasoning": {"effort": "high"}
        }},
        "components": {"independent": {
            "command": "python3", "args": ["-B", fixture],
            "exports": {"model": {"external": {"timeout_ms": 10_000}}}
        }},
        "module_config": {"model": {"external": {
            "descriptor": ProcessModelDescriptor {
                adapter_id: "independent-model".into(),
                capabilities: ModelCapabilities::basic_text_and_tools().with_reasoning_config(true),
                hosted_tools: vec![], session_options: vec![],
            },
            "catalog_wait": true, "catalog_marker": marker, "catalog_release": release,
            "catalog": {"models": [{
                "id": "selected", "display_name": "Discovered model", "description": null,
                "hidden": false, "reasoning_efforts": ["high", "future"],
                "default_reasoning_effort": "future"
            }]}
        }}}
    })
}

#[tokio::test]
async fn warm_active_config_does_not_keep_retirable_workers_alive() {
    let directory = tempfile::tempdir().unwrap();
    let marker = directory.path().join("catalog-started");
    let release = directory.path().join("catalog-release");
    std::fs::write(&release, "ready").unwrap();
    let mut fixture = catalog_fixture(&marker, &release);
    fixture["components"]["independent"]["release_when_idle"] = json!(true);
    let mut config: AppConfig = serde_json::from_value(fixture).unwrap();
    crate::test_support::storage_config(&mut config);
    let server = AgentAppServer::launch(
        config,
        directory.path().to_owned(),
        Some(&directory.path().join("config.toml")),
    )
    .await
    .unwrap();
    let (shutdown, _) = broadcast::channel(1);
    let state = HttpAppState::new(server.clone(), shutdown, test_security()).await;
    let uri = session_uri("/config?catalog=active", &server);
    let mut idle = server.watch_worker_idle().await;
    idle.borrow_and_update();

    let cold = read_local_config(&state, &uri).await;
    assert!(
        marker.exists(),
        "the first active lookup really invoked the worker"
    );
    assert!(
        idle.has_changed().unwrap(),
        "real discovery must rearm retirement"
    );
    let deadline = idle.borrow_and_update().unwrap();
    std::fs::remove_file(&marker).unwrap();
    std::fs::remove_file(&release).unwrap();

    for _ in 0..4 {
        let warm = tokio::time::timeout(Duration::from_secs(2), read_local_config(&state, &uri))
            .await
            .expect("a cached catalog must not wait for the process");
        assert_eq!(
            warm, cold,
            "HTTP config output does not change on cache hit"
        );
    }
    assert!(!marker.exists(), "no second catalog invocation started");
    assert_eq!(
        server
            .release_idle_component_workers_since(Some(deadline))
            .await
            .unwrap(),
        (1, None),
        "cached requests must leave the real discovery deadline eligible for reclamation"
    );
    assert!(
        !idle.has_changed().unwrap(),
        "cache hits must not move the idle deadline"
    );
    let warm_after_retirement = read_local_config(&state, &uri).await;
    assert_eq!(warm_after_retirement, cold);
    assert!(
        !marker.exists(),
        "the cached result does not restart a reaped worker"
    );
    shutdown_test_servers(&state).await;
}

#[tokio::test]
async fn resetting_effort_does_not_start_catalog_discovery() {
    let workspace = tempfile::tempdir().unwrap();
    let marker = workspace.path().join("catalog-started");
    let release = workspace.path().join("catalog-release");
    let mut config = serde_json::from_value(catalog_fixture(&marker, &release)).unwrap();
    crate::test_support::storage_config(&mut config);
    let server = AgentAppServer::launch(
        config,
        workspace.path().into(),
        Some(&workspace.path().join("config.toml")),
    )
    .await
    .unwrap();
    assert_eq!(
        server.runtime.reasoning().await.effort.as_deref(),
        Some("high")
    );
    tokio::time::timeout(
        Duration::from_secs(3),
        server.set_session_setting(
            proteus_contracts::app_protocol::settings::SessionSettingUpdate {
                id: "reasoning_effort".into(),
                value: json!("_default"),
            },
        ),
    )
    .await
    .expect("reset does not wait for the catalog")
    .unwrap();
    assert!(!marker.exists());
    assert!(server.runtime.reasoning().await.effort.is_none());
    server.shutdown().await;
}

#[tokio::test]
async fn client_fallback_only_applies_to_the_current_automatic_effort() {
    use proteus_contracts::app_protocol::settings::SessionSettingUpdate;

    let workspace = tempfile::tempdir().unwrap();
    let marker = workspace.path().join("started");
    let release = workspace.path().join("release");
    std::fs::write(&release, "").unwrap();
    let mut fixture = catalog_fixture(&marker, &release);
    fixture["module_config"]["model"]["external"]["catalog"]["models"][0]["default_reasoning_effort"] =
        Value::Null;
    let mut config: AppConfig = serde_json::from_value(fixture).unwrap();
    crate::test_support::storage_config(&mut config);
    let profile = workspace.path().join("test-profile.toml");
    let server = AgentAppServer::launch(config.clone(), workspace.path().into(), Some(&profile))
        .await
        .unwrap();
    server.config_summary().await;
    let update = |model: &str| SessionSettingUpdate {
        id: "reasoning_effort".into(),
        value: json!({
            "model": {"provider":"external", "model": model},
            "if_unset": "effort:future",
        }),
    };
    server
        .set_session_setting(update("selected"))
        .await
        .unwrap();
    assert_eq!(
        server.runtime.reasoning().await.effort.as_deref(),
        Some("high")
    );
    server.set_reasoning_effort(None).await.unwrap();
    server.set_session_setting(update("another")).await.unwrap();
    assert!(server.runtime.reasoning().await.effort.is_none());
    server
        .set_session_setting(update("selected"))
        .await
        .unwrap();
    assert_eq!(
        server.runtime.reasoning().await.effort.as_deref(),
        Some("future")
    );
    let new_chat = AgentAppServer::launch(config, workspace.path().into(), Some(&profile))
        .await
        .unwrap();
    assert_ne!(
        new_chat.runtime.reasoning().await.effort.as_deref(),
        Some("future")
    );
    new_chat.shutdown().await;
    server.shutdown().await;
}

#[tokio::test]
async fn local_config_remains_available_while_external_catalog_is_loading() {
    let config_dir = tempfile::tempdir().unwrap();
    let marker = config_dir.path().join("catalog-started");
    let release = config_dir.path().join("catalog-release");
    let mut config: AppConfig = serde_json::from_value(catalog_fixture(&marker, &release)).unwrap();
    crate::test_support::storage_config(&mut config);
    let server = AgentAppServer::launch(
        config,
        config_dir.path().to_owned(),
        Some(&config_dir.path().join("config.toml")),
    )
    .await
    .unwrap();
    server
        .set_permission_mode(PermissionMode::Plan)
        .await
        .unwrap();
    let (shutdown, _) = broadcast::channel(1);
    let state = HttpAppState::new(server.clone(), shutdown, test_security()).await;
    let local_uri = session_uri("/config/local", &server);

    let local = read_local_config(&state, &local_uri).await;
    let mut expected_local = server.local_config_summary().await;
    expected_local["activity"] =
        serde_json::to_value(server.current_session_activity().await).unwrap();
    assert_eq!(serde_json::to_value(&local).unwrap(), expected_local);
    assert_eq!(local.model.as_ref().unwrap().name, "selected");
    assert_eq!(local.model_options[0].name, "selected");
    assert_eq!(local.permission_mode, "Plan");
    assert_eq!(local.reasoning.effort.as_deref(), Some("high"));
    assert!(local.model_catalog_error.is_none());
    let behavior = local
        .session_settings
        .iter()
        .find(|setting| setting.id == "behavior_mode")
        .expect("local settings include configured behavior modes");
    assert_eq!(
        serde_json::to_value(&behavior.control).unwrap()["value"],
        "_default"
    );
    assert!(
        !marker.exists(),
        "local configuration never starts discovery"
    );

    let full_state = state.clone();
    let full_uri = session_uri("/config", &server);
    let full =
        tokio::spawn(async move { route_request(full_state, authed_get_request(&full_uri)).await });
    tokio::time::timeout(Duration::from_secs(3), async {
        while !marker.exists() {
            assert!(!full.is_finished(), "full config must wait for discovery");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("external catalog invocation starts");

    // Discovery must not hold the local configuration or settings behind its lock.
    let during_discovery = read_local_config(&state, &local_uri).await;
    assert_eq!(during_discovery, local);
    tokio::time::sleep(Duration::from_millis(5_200)).await;
    assert!(
        !full.is_finished(),
        "remote catalog can exceed the descriptor deadline"
    );
    std::fs::write(&release, "ready").unwrap();
    let response = tokio::time::timeout(Duration::from_secs(3), full)
        .await
        .expect("catalog completes after release")
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response_bytes(response).await;
    let mut expected_discovered = server.config_summary().await;
    expected_discovered["activity"] =
        serde_json::to_value(server.current_session_activity().await).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        expected_discovered
    );
    let discovered: ConfigSummary = serde_json::from_slice(&body).unwrap();
    assert_eq!(discovered.model, local.model);
    assert_eq!(discovered.permission_mode, local.permission_mode);
    assert_eq!(discovered.model_options[0].label, "Discovered model");
    assert_eq!(discovered.reasoning.effort_options, ["high", "future"]);
    assert!(discovered.model_catalog_error.is_none());
    server.shutdown().await;
}

#[tokio::test]
async fn local_permission_and_behavior_settings_do_not_query_model_catalog() {
    for with_modes in [true, false] {
        let config_dir = tempfile::tempdir().unwrap();
        let marker = config_dir.path().join("catalog-started");
        let release = config_dir.path().join("catalog-release");
        // Discovery leaves a marker even when released immediately; no timing
        // threshold or hung worker is needed for this assertion.
        std::fs::write(&release, "ready").unwrap();
        let mut fixture = catalog_fixture(&marker, &release);
        if !with_modes {
            fixture.as_object_mut().unwrap().remove("modes");
        }
        let mut config: AppConfig = serde_json::from_value(fixture).unwrap();
        crate::test_support::storage_config(&mut config);
        let server = AgentAppServer::launch(
            config,
            config_dir.path().to_owned(),
            Some(&config_dir.path().join("config.toml")),
        )
        .await
        .unwrap();
        let (shutdown, _) = broadcast::channel(1);
        let state = HttpAppState::new(server.clone(), shutdown, test_security()).await;
        let mut changes = vec![
            ("mode", json!("plan"), None),
            (
                "mode",
                json!(false),
                Some("select settings require a string value"),
            ),
            (
                "mode",
                json!(" Plan "),
                Some("value is absent from session setting"),
            ),
        ];
        if with_modes {
            changes.extend([
                ("behavior_mode", json!("review"), None),
                ("behavior_mode", json!("_default"), None),
                (
                    "behavior_mode",
                    json!("missing"),
                    Some("value is absent from session setting"),
                ),
            ]);
        } else {
            changes.push((
                "behavior_mode",
                json!(false),
                Some("unknown or unavailable session setting"),
            ));
        }
        for (id, value, expected_error) in changes {
            let response = route_request(
                state.clone(),
                authed_json_request(
                    "/session/setting?catalog=local",
                    json!({
                        "session_dir": server.session_dir_path().unwrap(),
                        "setting": {"id": id, "value": value},
                    }),
                ),
            )
            .await
            .unwrap();
            let reply: Value = serde_json::from_slice(&response_bytes(response).await).unwrap();
            if let Some(error) = expected_error {
                assert_eq!(reply["ok"], false, "{reply}");
                assert!(reply.to_string().contains(error), "{reply}");
            } else {
                assert_eq!(reply["ok"], true, "{reply}");
                let output = &reply["output"];
                assert_eq!(output["catalog_pending"], true);
                if id == "mode" {
                    assert_eq!(output["config"]["permission_mode"], "Plan");
                } else {
                    let config: ConfigSummary =
                        serde_json::from_value(output["config"].clone()).unwrap();
                    let behavior = config
                        .session_settings
                        .iter()
                        .find(|setting| setting.id == id)
                        .unwrap();
                    assert_eq!(
                        serde_json::to_value(&behavior.control).unwrap()["value"],
                        value
                    );
                }
            }
            assert!(
                !marker.exists(),
                "{id} must not start model discovery: {value}"
            );
        }
        server.shutdown().await;
    }
}

#[tokio::test]
async fn configured_provider_can_be_selected_during_first_catalog_refresh() {
    let workspace = tempfile::tempdir().unwrap();
    let marker = workspace.path().join("catalog-started");
    let release = workspace.path().join("catalog-release");
    let mut fixture = catalog_fixture(&marker, &release);
    fixture["active_provider"] = json!("fast");
    fixture["providers"]["fast"] = json!({"provider":"fast", "model":"initial"});
    fixture["providers"]["fixture"]["reasoning"] = json!({});
    fixture["components"]["independent"]["exports"]["model"]["fast"] = json!({});
    let mut fast = fixture["module_config"]["model"]["external"].clone();
    fast["catalog_wait"] = json!(false);
    fast["catalog"]["models"][0]["id"] = json!("initial");
    fixture["module_config"]["model"]["fast"] = fast;
    let mut config = serde_json::from_value(fixture).unwrap();
    crate::test_support::storage_config(&mut config);
    let server = AgentAppServer::launch(
        config,
        workspace.path().into(),
        Some(&workspace.path().join("config.toml")),
    )
    .await
    .unwrap();
    let (shutdown, _) = broadcast::channel(1);
    let state = HttpAppState::new(server.clone(), shutdown, test_security()).await;
    let config_uri = session_uri("/config", &server);
    let background = tokio::spawn(route_request(
        state.clone(),
        authed_get_request(&config_uri),
    ));
    tokio::time::timeout(Duration::from_secs(3), async {
        while !marker.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("background discovery reaches the target provider");

    let response = tokio::time::timeout(
        Duration::from_secs(3),
        route_request(
            state.clone(),
            authed_json_request(
                "/session/setting?catalog=local",
                json!({
                    "session_dir": server.session_dir_path().unwrap(),
                    "setting": {"id":"model", "value":{"provider":"external", "model":"selected"}}
                }),
            ),
        ),
    )
    .await
    .expect("configured model can be selected before discovery completes")
    .unwrap();
    let response: Value = serde_json::from_slice(&response_bytes(response).await).unwrap();
    assert_eq!(response["ok"], true, "{response}");
    assert_eq!(response["output"]["config"]["model"]["name"], "selected");
    assert_eq!(response["output"]["catalog_pending"], true);
    assert!(!background.is_finished());
    std::fs::write(&release, "ready").unwrap();
    background.await.unwrap().unwrap();
    shutdown_test_servers(&state).await;
}

#[tokio::test]
async fn model_setting_can_acknowledge_before_the_inactive_catalog() {
    let config_dir = tempfile::tempdir().unwrap();
    let marker = config_dir.path().join("catalog-started");
    let release = config_dir.path().join("catalog-release");
    let active_marker = config_dir.path().join("active-started");
    let active_release = config_dir.path().join("active-release");
    std::fs::write(&active_release, "ready").unwrap();
    let mut fixture = catalog_fixture(&marker, &release);
    fixture["active_provider"] = json!("fast");
    fixture["providers"]["fast"] = json!({"provider":"fast", "model":"initial"});
    fixture["providers"]["fixture"]["reasoning"] = json!({});
    fixture["components"]["independent"]["exports"]["model"]["fast"] = json!({});
    let mut fast = fixture["module_config"]["model"]["external"].clone();
    fast["catalog_wait"] = json!(true);
    fast["catalog_marker"] = json!(active_marker);
    fast["catalog_release"] = json!(active_release);
    fast["catalog"]["models"][0]["id"] = json!("initial");
    let mut selected = fast["catalog"]["models"][0].clone();
    selected["id"] = json!("next");
    selected["reasoning_efforts"] = json!(["low", "medium"]);
    selected["default_reasoning_effort"] = json!("medium");
    fast["catalog"]["models"]
        .as_array_mut()
        .unwrap()
        .push(selected);
    fixture["module_config"]["model"]["fast"] = fast;
    let mut config: AppConfig = serde_json::from_value(fixture).unwrap();
    crate::test_support::storage_config(&mut config);
    let server = AgentAppServer::launch(
        config,
        config_dir.path().to_owned(),
        Some(&config_dir.path().join("config.toml")),
    )
    .await
    .unwrap();
    let (shutdown, _) = broadcast::channel(1);
    let state = HttpAppState::new(server.clone(), shutdown, test_security()).await;
    let uri = session_uri("/config?catalog=active", &server);
    let initial = read_local_config(&state, &uri).await;
    assert_eq!(initial.model.unwrap().name, "initial");
    std::fs::remove_file(&active_marker).unwrap();
    std::fs::remove_file(&active_release).unwrap();

    // The catalog belongs to the connection, including newly opened chats.
    let response = route_request(
        state.clone(),
        authed_json_request("/new-session", json!({})),
    )
    .await
    .unwrap();
    let opened: Value = serde_json::from_slice(&response_bytes(response).await).unwrap();
    assert_eq!(opened["ok"], true, "{opened}");
    let setting = json!({
        "session_dir": opened["output"]["session_dir"],
        "setting": {"id":"model", "value":{"provider":"fast", "model":"next"}}
    });
    let response = tokio::time::timeout(
        Duration::from_secs(3),
        route_request(
            state.clone(),
            authed_json_request("/session/setting?catalog=local", setting.clone()),
        ),
    )
    .await
    .expect("model acknowledgement should reuse the warm catalog from another chat")
    .unwrap();
    let response: Value = serde_json::from_slice(&response_bytes(response).await).unwrap();
    assert_eq!(response["ok"], true, "{response}");
    assert_eq!(response["output"]["catalog_pending"], false);
    assert_eq!(response["output"]["config"]["model"]["name"], "next");
    assert_eq!(
        response["output"]["config"]["reasoning"]["effort_options"],
        json!(["low", "medium"])
    );
    assert!(!active_marker.exists());
    assert!(!marker.exists());

    let uri = format!(
        "/config?catalog=active&session_dir={}",
        opened["output"]["session_dir"].as_str().unwrap()
    );
    let active = read_local_config(&state, &uri).await;
    assert_eq!(active.model.unwrap().name, "next");
    assert_eq!(active.reasoning.effort_options, ["low", "medium"]);
    assert!(
        !marker.exists(),
        "active config never queries the other provider"
    );

    std::fs::write(&release, "ready").unwrap();
    let response = route_request(
        state.clone(),
        authed_json_request("/session/setting", setting),
    )
    .await
    .unwrap();
    let response: Value = serde_json::from_slice(&response_bytes(response).await).unwrap();
    assert_eq!(response["ok"], true, "{response}");
    assert_eq!(response["output"]["config"]["model"]["name"], "next");
    assert!(response["output"].get("catalog_pending").is_none());
    assert!(marker.exists(), "legacy acknowledgement includes discovery");
    assert!(
        !active_marker.exists(),
        "full config reuses the active catalog"
    );

    std::fs::remove_file(&marker).unwrap();
    let active = read_local_config(&state, &uri).await;
    let inactive = active
        .model_options
        .iter()
        .find(|model| model.provider == "external" && model.name == "selected")
        .unwrap();
    assert_eq!(inactive.reasoning_efforts, ["high", "future"]);
    assert_eq!(active.reasoning.effort_options, ["low", "medium"]);
    assert!(
        !marker.exists(),
        "active config reuses the inactive snapshot"
    );

    let response = route_request(
        state.clone(),
        authed_json_request(
            "/session/setting?catalog=local",
            json!({
                "session_dir": opened["output"]["session_dir"],
                "setting": {"id":"model", "value":{"provider":"external", "model":"selected"}}
            }),
        ),
    )
    .await
    .unwrap();
    let response: Value = serde_json::from_slice(&response_bytes(response).await).unwrap();
    assert_eq!(response["ok"], true, "{response}");
    let output = &response["output"];
    assert_eq!(output["config"]["model"]["provider"], "external");
    assert_eq!(output["catalog_pending"], false);
    assert_eq!(
        output["config"]["reasoning"]["effort_options"],
        json!(["high", "future"])
    );
    assert!(
        !marker.exists(),
        "the switch uses the previously advertised catalog"
    );
    shutdown_test_servers(&state).await;
}

async fn read_local_config(state: &HttpAppState, uri: &str) -> ConfigSummary {
    let response = tokio::time::timeout(
        Duration::from_secs(1),
        route_request(state.clone(), authed_get_request(uri)),
    )
    .await
    .expect("local config must return without external discovery")
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    serde_json::from_slice(&response_bytes(response).await).unwrap()
}
