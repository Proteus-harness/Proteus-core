use super::*;

#[tokio::test]
async fn route_config_builder_returns_editable_module_slots() {
    let config_dir = tempfile::tempdir().unwrap();
    let config_path = config_dir.path().join("config.toml");
    let mut config = crate::test_model::config();
    config.tools.enabled = vec!["git_status".into()];
    config.components.insert(
        "tool-suite".into(),
        serde_json::from_value(json!({
            "command": crate::test_model::reference_module(),
            "description": "Example multi-pack plugin",
            "exports": {"tool": {
                "git_tools": {"description": "Git pack"},
                "file_tools": {}
            }}
        }))
        .unwrap(),
    );
    config.components.insert("probe-component".into(), serde_json::from_value(json!({
        "command": "sh",
        "args": [PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/process_tool.sh"), "probe.pack", "probe-component"],
        "exports": {"tool": {"probe.pack": {}}}
    })).unwrap());
    std::fs::write(&config_path, toml::to_string(&config).unwrap()).unwrap();
    let server = AgentAppServer::launch(config, config_dir.path().into(), Some(&config_path))
        .await
        .unwrap();
    let (shutdown, _) = broadcast::channel(1);
    let state = HttpAppState::new(server.clone(), shutdown, test_security()).await;

    let response = route_request(
        state.clone(),
        authed_get_request(&session_uri("/config/builder", &server)),
    )
    .await
    .expect("config builder response");

    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response_bytes(response).await;
    let snapshot: Value = serde_json::from_slice(&bytes).expect("builder JSON");
    assert_eq!(
        snapshot.get("writable").and_then(Value::as_bool),
        Some(true)
    );
    let slots = snapshot
        .get("slots")
        .and_then(Value::as_array)
        .expect("builder slots");
    let slot_ids = slots
        .iter()
        .filter_map(|slot| slot.get("id").and_then(Value::as_str))
        .collect::<Vec<_>>();
    assert_eq!(
        slot_ids,
        vec!["workflow", "context", "policy", "session_storage"]
    );
    assert!(
        slots
            .iter()
            .all(|slot| { slot.get("modules").and_then(Value::as_array).is_some() })
    );
    assert!(slots.iter().any(|slot| {
        slot.get("id").and_then(Value::as_str) == Some("workflow")
            && slot
                .get("modules")
                .and_then(Value::as_array)
                .is_some_and(Vec::is_empty)
    }));
    assert!(!slots.iter().any(|slot| {
        matches!(
            slot.get("id").and_then(Value::as_str),
            Some("model" | "tool")
        )
    }));
    assert!(snapshot.get("tools_enabled").is_some_and(Value::is_array));
    assert!(snapshot.get("tools").is_some_and(Value::is_array));
    assert!(snapshot.get("models").is_some_and(Value::is_object));
    assert_eq!(
        snapshot.get("permission_mode").and_then(Value::as_str),
        Some("normal")
    );
    assert_eq!(
        snapshot.get("permission_modes"),
        Some(&json!(["plan", "normal", "full_access"]))
    );

    let typed: proteus_contracts::app_protocol::config_builder::ConfigBuilderSnapshot =
        serde_json::from_slice(&bytes).expect("canonical builder DTO");
    let suite = typed
        .plugins
        .iter()
        .find(|plugin| plugin.id == "tool-suite")
        .unwrap();
    assert_eq!(
        suite.tool_packs.len(),
        2,
        "multiple packs share one component"
    );
    assert_eq!(
        suite
            .tool_packs
            .iter()
            .find(|pack| pack.id == "git_tools")
            .unwrap()
            .tools,
        ["git_diff", "git_status"]
    );
    assert_eq!(
        suite
            .exports
            .iter()
            .find(|export| export.id == "git_tools")
            .unwrap()
            .description
            .as_deref(),
        Some("Git pack")
    );
    let git_diff = typed
        .tools
        .iter()
        .find(|tool| tool.name == "git_diff")
        .unwrap();
    assert_eq!(git_diff.owner.as_ref().unwrap().component_id, "tool-suite");
    assert_eq!(git_diff.owner.as_ref().unwrap().module_id, "git_tools");
    assert!(!git_diff.enabled && !git_diff.registered && !git_diff.runtime_managed);
    let probe = typed
        .plugins
        .iter()
        .find(|plugin| plugin.id == "probe-component")
        .unwrap();
    assert!(
        probe.exports[0]
            .config_schema
            .as_ref()
            .unwrap()
            .fields
            .is_empty()
    );
    assert_eq!(probe.tool_packs[0].tools, ["detached_probe"]);
    let runtime = server.runtime.snapshot().await;
    assert!(runtime.registry.tools.get("git_status").is_some());
    assert!(
        runtime.registry.tools.get("git_diff").is_none(),
        "inventory must not register disabled tools"
    );
    assert!(runtime.registry.tools.get("detached_probe").is_none());
    let topology = server.topology_snapshot().await;
    assert!(
        !topology.tools.iter().any(|tool| tool.name == "git_diff"),
        "execution topology must not advertise inventory as registered"
    );

    // Pack switches save the ordinary enabled list; execution and cold config
    // must follow it without altering the component launch/authority surface.
    for enabled in [json!(["git_diff", "git_status"]), json!([])] {
        let response = route_request(
            state.clone(),
            authed_json_request(
                &session_uri("/config/builder", &server),
                json!({"tools_enabled": enabled}),
            ),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let saved: Value = serde_json::from_slice(&response_bytes(response).await).unwrap();
        assert_eq!(saved["tools_enabled"], enabled);
        assert_eq!(
            serde_json::to_value(
                AppConfig::load(Some(&config_path))
                    .await
                    .unwrap()
                    .tools
                    .enabled
            )
            .unwrap(),
            enabled
        );
        let runtime = server.runtime.snapshot().await;
        assert_eq!(
            runtime.registry.tools.get("git_diff").is_some(),
            !enabled.as_array().unwrap().is_empty()
        );
        let suite = saved["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .find(|plugin| plugin["id"] == "tool-suite")
            .unwrap();
        let export = suite["exports"]
            .as_array()
            .unwrap()
            .iter()
            .find(|export| export["id"] == "git_tools")
            .unwrap();
        assert_eq!(export["active"], !enabled.as_array().unwrap().is_empty());
        assert_eq!(
            suite["tool_packs"].as_array().unwrap().len(),
            2,
            "disabled packs stay discoverable"
        );
    }

    server.shutdown().await;
}

#[tokio::test]
async fn route_config_builder_saves_without_recording_settings_history() {
    let (state, server, config_dir) = test_state().await;
    let response = route_request(
        state.clone(),
        authed_json_request(
            &session_uri("/config/builder", &server),
            json!({"permission_mode": "plan"}),
        ),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(server.permission_mode().await, PermissionMode::Plan);
    assert_eq!(
        AppConfig::load(Some(&config_dir.path().join("config.toml")))
            .await
            .unwrap()
            .permissions
            .mode,
        PermissionMode::Plan
    );
    let response = route_request(
        state,
        authed_get_request(&session_uri("/config/history", &server)),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(!config_dir.path().join("config-history").exists());
    server.shutdown().await;
}

#[tokio::test]
async fn route_config_builder_persists_settings_and_reloads_runtime() {
    let cwd = tempfile::tempdir().expect("cwd");
    let config_dir = tempfile::tempdir().expect("config dir");
    let config_path = config_dir.path().join("config.toml");
    std::fs::write(
        &config_path,
        r#"
active_provider = "fast"

[providers.fast]
provider = "fake"
model = "fake-fast"

[providers.smart]
provider = "fake"
model = "fake-smart"

"#
        .to_owned()
            + &crate::test_model::toml_component()
            + &format!(
                "\n[components.test-patch]\ncommand = {}\n[components.test-patch.exports.tool.direct_patch]\n[components.test-patch.exports.tool.rg_search]\n",
                serde_json::to_string(&crate::test_model::reference_module()).unwrap()
            ),
    )
    .expect("write config");
    let mut config = {
        let raw = std::fs::read_to_string(&config_path).expect("read config");
        toml::from_str::<AppConfig>(&raw).expect("parse config")
    };
    crate::test_support::storage_config(&mut config);
    std::fs::write(&config_path, toml::to_string_pretty(&config).unwrap()).unwrap();
    let server = AgentAppServer::launch(config, cwd.path().to_path_buf(), Some(&config_path))
        .await
        .expect("app server");
    let (shutdown, _) = broadcast::channel(1);
    let state = HttpAppState::new(server.clone(), shutdown, test_security()).await;

    let response = route_request(
        state,
        authed_json_request(
            &session_uri("/config/builder", &server),
            json!({
                "modules": {},
                "tools_enabled": ["apply_patch", "search"],
                "model": "smart",
                "permission_mode": "auto"
            }),
        ),
    )
    .await
    .expect("config builder save response");

    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response_bytes(response).await;
    let snapshot: Value = serde_json::from_slice(&bytes).expect("builder JSON");
    assert_eq!(
        snapshot.get("active_modules"),
        Some(&json!([{"slot":"session_storage","id":"jsonl"}]))
    );

    let written = std::fs::read_to_string(&config_path).expect("read config");
    assert!(
        written.contains("enabled = [\"apply_patch\", \"search\"]"),
        "{written}"
    );
    assert!(written.contains("active_provider = \"smart\""), "{written}");
    assert!(written.contains("mode = \"auto\""), "{written}");
    assert_eq!(
        snapshot.get("tools_enabled"),
        Some(&json!(["apply_patch", "search"]))
    );
    assert_eq!(snapshot.get("model").and_then(Value::as_str), Some("smart"));
    assert_eq!(
        snapshot.get("permission_mode").and_then(Value::as_str),
        Some("auto")
    );
    assert_eq!(snapshot["models"]["smart"]["model"], "fake-smart");
    assert_eq!(server.permission_mode().await, PermissionMode::Auto);
    let model_ref = server.runtime.model_ref().await.unwrap();
    assert_eq!(model_ref.model, "fake-smart");

    let summary = server.config_summary().await;
    assert_eq!(
        summary.get("modules"),
        Some(&json!([{"slot":"session_storage","id":"jsonl"}]))
    );
    assert!(
        summary
            .get("module_epoch")
            .and_then(Value::as_u64)
            .is_some_and(|epoch| epoch > 0)
    );

    server.shutdown().await;
}

#[tokio::test]
async fn route_config_builder_creates_complete_provider_config() {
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

    let response = route_request(
        state,
        authed_json_request(
            &session_uri("/config/builder", &server),
            json!({
                "modules": {},
                "module_config": {}
            }),
        ),
    )
    .await
    .expect("config builder save response");

    let status = response.status();
    let body = response_bytes(response).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let persisted = AppConfig::load(Some(&config_path))
        .await
        .expect("persisted config must load");
    assert_eq!(persisted.active_provider.as_deref(), Some("fake"));
    assert!(persisted.providers.contains_key("fake"));

    server.shutdown().await;
}

#[tokio::test]
async fn component_switch_removes_inventory_and_execution_without_erasing_selections() {
    for (format, bound) in [("toml", true), ("json", false)] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(format!("config.{format}"));
        let mut config = crate::test_model::config();
        crate::test_model::add_direct_patch_tool(&mut config);
        config.tools.enabled = vec!["apply_patch".into()];
        if bound {
            config.tools.owners.insert(
                "apply_patch".into(),
                crate::contracts::ProcessToolOwner {
                    component_id: "test-patch".into(),
                    module_id: "direct_patch".into(),
                },
            );
        }
        std::fs::write(
            &path,
            if bound {
                toml::to_string(&config).unwrap()
            } else {
                serde_json::to_string(&config).unwrap()
            },
        )
        .unwrap();
        let server = AgentAppServer::launch(config, root.path().into(), Some(&path))
            .await
            .unwrap();
        let (shutdown, _) = broadcast::channel(1);
        let state = HttpAppState::new(server.clone(), shutdown, test_security()).await;
        let url = session_uri("/config/components", &server);
        let bad = route_request(
            state.clone(),
            authed_json_request(&url, json!({"id":"unknown","enabled":false})),
        )
        .await
        .unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
        for enabled in [false, true] {
            let response = route_request(
                state.clone(),
                authed_json_request(&url, json!({"id":"test-patch","enabled":enabled})),
            )
            .await
            .unwrap();
            let status = response.status();
            let body = response_bytes(response).await;
            assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
            let view: proteus_contracts::app_protocol::config_builder::ConfigBuilderSnapshot =
                serde_json::from_slice(&body).unwrap();
            assert_eq!(
                view.tools.iter().any(|tool| tool.name == "apply_patch"),
                enabled
            );
            assert_eq!(
                view.tools_enabled.iter().any(|n| n == "apply_patch"),
                enabled
            );
            let plugin = view.plugins.iter().find(|p| p.id == "test-patch").unwrap();
            assert_eq!(plugin.tool_packs.is_empty(), !enabled);
            assert_eq!(plugin.exports.is_empty(), !enabled);
            assert!(
                !view
                    .warnings
                    .iter()
                    .any(|w| w.message.contains("apply_patch"))
            );
            let response = route_request(state.clone(), authed_get_request(&url))
                .await
                .unwrap();
            let switches: Value = serde_json::from_slice(&response_bytes(response).await).unwrap();
            assert_eq!(switches["test-patch"], enabled);
            let runtime = server.runtime.snapshot().await;
            assert_eq!(runtime.registry.tools.get("apply_patch").is_some(), enabled);
            assert_eq!(
                runtime
                    .assembly_plan
                    .components
                    .iter()
                    .any(|c| c.id == "test-patch"),
                enabled
            );
            if !enabled {
                server
                    .set_profile_config(SetConfigBuilderRequest {
                        tools_enabled: Some(vec!["request_user_input".into()]),
                        ..Default::default()
                    })
                    .await
                    .unwrap();
            }
            let cold = AppConfig::load(Some(&path)).await.unwrap();
            assert_eq!(cold.component_enabled("test-patch"), enabled);
            assert!(cold.tools.enabled.iter().any(|n| n == "apply_patch"));
            assert!(cold.tools.enabled.iter().any(|n| n == "request_user_input"));
        }
        server.shutdown().await;
    }
}

#[tokio::test]
async fn model_connection_switch_preserves_presets_and_sibling_exports() {
    for format in ["toml", "json"] {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(format!("config.{format}"));
        let mut config = crate::test_model::config();
        config.components.insert(
            "test-model".into(),
            serde_json::from_value(json!({
                "command":crate::test_model::reference_module(),
                "exports":{"model":{"fake":{},"other":{}}}
            }))
            .unwrap(),
        );
        let settings = json!({"implementation":"fake","stream_delay_ms":3});
        config
            .module_config
            .get_mut("model")
            .unwrap()
            .insert("other".into(), settings.clone());
        config.providers.insert(
            "backup".into(),
            crate::core::ProviderProfileConfig {
                provider: "other".into(),
                model: "test-2".into(),
                ..Default::default()
            },
        );
        let source = if format == "toml" {
            toml::to_string(&config).unwrap()
        } else {
            serde_json::to_string(&config).unwrap()
        };
        std::fs::write(&path, &source).unwrap();
        let server = AgentAppServer::launch(config, root.path().into(), Some(&path))
            .await
            .unwrap();
        let (shutdown, _) = broadcast::channel(1);
        let state = HttpAppState::new(server.clone(), shutdown, test_security()).await;
        let url = session_uri("/config/model-connections", &server);
        for id in ["fake", "unknown", "backup"] {
            let response = route_request(
                state.clone(),
                authed_json_request(&url, json!({"id":id,"enabled":false})),
            )
            .await
            .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
        }
        for enabled in [false, true] {
            let response = route_request(
                state.clone(),
                authed_json_request(&url, json!({"id":"other","enabled":enabled})),
            )
            .await
            .unwrap();
            let status = response.status();
            let bytes = response_bytes(response).await;
            assert_eq!(
                status,
                StatusCode::OK,
                "{}",
                String::from_utf8_lossy(&bytes)
            );
            let builder: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(builder["models"]["backup"]["provider"], "other");
            let ids = builder["model_modules"].as_array().unwrap();
            assert!(ids.iter().any(|m| m["id"] == "fake"));
            assert_eq!(ids.iter().any(|m| m["id"] == "other"), enabled);
            let get = route_request(state.clone(), authed_get_request(&url))
                .await
                .unwrap();
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&response_bytes(get).await).unwrap(),
                json!({"fake":true,"other":enabled})
            );
            let cold = crate::core::AppConfig::load(Some(&path)).await.unwrap();
            assert_eq!(cold.model_enabled("other"), enabled);
            assert_eq!(cold.module_config["model"]["other"], settings);
            assert_eq!(cold.providers["backup"].model, "test-2");
            let groups =
                crate::app_server::model_selection::configured_inactive_model_groups(&cold, None);
            assert_eq!(groups.contains_key("other"), enabled);
            assert!(groups.contains_key("fake"));
        }
        server.shutdown().await;
    }
}
