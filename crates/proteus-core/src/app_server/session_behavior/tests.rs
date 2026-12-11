use super::*;
use crate::app_server::session_selection::MAX_BYTES;
use crate::{
    app_server::AgentAppServer,
    domain::{BehaviorModeDefinition, ModelRef, ReasoningConfig, ToolCall},
};
use proteus_contracts::app_protocol::{
    http::SetConfigBuilderRequest,
    settings::{SessionSettingControl, SessionSettingUpdate},
};
use serde_json::json;
use std::path::Path;

#[test]
fn behavior_setting_renders_captured_modes_in_id_order() {
    let modes = std::collections::BTreeMap::from([
        (
            "quiet".into(),
            BehaviorModeDefinition {
                title: Some("Тихий 🦀".into()),
                ..Default::default()
            },
        ),
        ("inherit".into(), BehaviorModeDefinition::default()),
    ]);
    for (selected, expected) in [(None, DEFAULT), (Some("quiet".to_owned()), "quiet")] {
        let setting = render_setting(&modes, selected);
        assert_eq!(setting.id, "behavior_mode");
        assert_eq!(setting.name, "Режим поведения");
        assert_eq!(setting.category.as_deref(), Some("behavior"));
        let SessionSettingControl::Select { value, options } = setting.control else {
            panic!("behavior setting must be a select");
        };
        assert_eq!(value, expected);
        let options = options
            .iter()
            .map(|choice| {
                assert!(choice.description.is_none());
                (choice.value.as_str(), choice.name.as_str())
            })
            .collect::<Vec<_>>();
        assert_eq!(
            options,
            [
                (DEFAULT, "Из конфига"),
                ("inherit", "inherit"),
                ("quiet", "Тихий 🦀"),
            ]
        );
    }
}

fn config() -> AppConfig {
    let mut config = crate::test_model::config();
    crate::test_model::add_direct_patch_tool(&mut config);
    config.tools.enabled = vec!["request_user_input".into(), "apply_patch".into()];
    config.modes.insert(
        "quiet".into(),
        BehaviorModeDefinition {
            title: Some("Quiet".into()),
            instructions: Some("First mode instructions".into()),
            tools: Some(vec![]),
            hooks: Some(vec![]),
            permission_mode: Some(PermissionMode::Plan),
        },
    );
    config
        .modes
        .insert("inherit".into(), BehaviorModeDefinition::default());
    config
}

async fn launch(path: &Path, workspace: &Path) -> AppServerHandle {
    AgentAppServer::launch(
        AppConfig::load(Some(path)).await.unwrap(),
        workspace.into(),
        Some(path),
    )
    .await
    .unwrap()
}

async fn setup(root: &Path, extension: &str) -> (std::path::PathBuf, AppServerHandle) {
    let path = root.join(format!("agent.{extension}"));
    let config = config();
    let text = if extension == "json" {
        serde_json::to_string_pretty(&config).unwrap()
    } else {
        format!(
            "# keep source comment\n{}",
            toml::to_string_pretty(&config).unwrap().replace(
                "First mode instructions\"",
                "First mode instructions\" # keep instruction comment"
            )
        )
    };
    std::fs::write(&path, text).unwrap();
    let server = launch(&path, root).await;
    (path, server)
}

async fn select(server: &AppServerHandle, id: &str) -> Result<()> {
    server
        .set_session_setting(SessionSettingUpdate {
            id: "behavior_mode".into(),
            value: json!(id),
        })
        .await
}

async fn selected(server: &AppServerHandle) -> String {
    let setting = server
        .session_settings()
        .await
        .into_iter()
        .find(|setting| setting.id == "behavior_mode")
        .unwrap();
    let SessionSettingControl::Select { value, .. } = setting.control else {
        panic!()
    };
    value
}

#[tokio::test]
async fn behavior_is_per_chat_and_empty_tools_removes_callable_and_nested_surface() {
    let root = tempfile::tempdir().unwrap();
    let (path, server) = setup(root.path(), "json").await;
    let other = launch(&path, root.path()).await;
    let source = std::fs::read(&path).unwrap();
    assert!(!server.runtime.tool_entries().await.is_empty());
    select(&server, "quiet").await.unwrap();
    assert_eq!(selected(&server).await, "quiet");
    assert_eq!(selected(&other).await, DEFAULT);
    assert_eq!(server.permission_mode().await, PermissionMode::Plan);
    assert_eq!(other.permission_mode().await, PermissionMode::Normal);
    assert!(server.runtime.tool_entries().await.is_empty());
    assert!(!other.runtime.tool_entries().await.is_empty());
    let (snapshot, _, _, _) = server.runtime.configuration_view().await;
    assert!(
        snapshot
            .registry
            .tools_for_model(
                snapshot
                    .registry
                    .model_config
                    .as_ref()
                    .map(|m| m.model_ref())
                    .as_ref()
            )
            .unwrap()
            .specs()
            .is_empty()
    );
    let result = server
        .run_tool_call(
            None,
            ToolCall::new("denied", "request_user_input", json!({})),
        )
        .await
        .unwrap();
    assert!(!result.ok);
    assert!(
        snapshot
            .registry
            .instructions
            .iter()
            .any(|block| block.text == "First mode instructions")
    );
    assert!(snapshot.registry.hooks.is_empty());
    assert_eq!(std::fs::read(&path).unwrap(), source);
    let editor = server.config_builder_snapshot().await;
    assert_eq!(editor.tools_enabled, ["request_user_input", "apply_patch"]);
    for name in ["request_user_input", "apply_patch"] {
        let tool = editor.tools.iter().find(|tool| tool.name == name).unwrap();
        assert!(
            tool.enabled && tool.registered,
            "saved baseline {name} remains available in editor"
        );
    }
    select(&server, DEFAULT).await.unwrap();
    assert!(!server.runtime.tool_entries().await.is_empty());
    assert_eq!(server.permission_mode().await, PermissionMode::Normal);
    server.shutdown().await;
    other.shutdown().await;
}

#[tokio::test]
async fn ordinary_profile_permission_survives_resume_until_default_changes() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("agent.json");
    let mut config = crate::test_model::config();
    config.permissions.mode = PermissionMode::Normal;
    crate::test_model::add_direct_patch_tool(&mut config);
    crate::test_model::add_allow_all_policy(&mut config);
    config.tools.enabled = vec!["apply_patch".into()];
    let source = serde_json::to_vec(&config).unwrap();
    std::fs::write(&path, &source).unwrap();
    let server = launch(&path, root.path()).await;
    let session = server.session_dir_path().unwrap();
    server
        .set_permission_mode(PermissionMode::Normal)
        .await
        .unwrap();
    assert!(
        !session.exists(),
        "choosing the baseline leaves a silent draft"
    );
    server
        .set_session_setting(SessionSettingUpdate {
            id: "mode".into(),
            value: json!("plan"),
        })
        .await
        .unwrap();
    assert_eq!(server.permission_mode().await, PermissionMode::Plan);
    assert_eq!(std::fs::read(&path).unwrap(), source);
    let fresh = launch(&path, root.path()).await;
    assert_eq!(fresh.permission_mode().await, PermissionMode::Normal);
    fresh.shutdown().await;
    server.shutdown().await;
    drop(server);

    let resume = || async {
        AgentAppServer::launch_resumed(
            AppConfig::load(Some(&path)).await.unwrap(),
            root.path().into(),
            Some(&path),
            session.clone(),
        )
        .await
        .unwrap()
    };
    let resumed = resume().await;
    assert_eq!(resumed.permission_mode().await, PermissionMode::Plan);
    let call = ToolCall::new(
        "write-probe",
        "apply_patch",
        json!({"patch": "*** Begin Patch\n*** Add File: permission-probe.txt\n+probe\n*** End Patch"}),
    );
    let write_probe = resumed.run_tool_call(None, call).await.unwrap();
    assert!(!write_probe.ok);
    assert!(
        write_probe
            .text_or_status()
            .contains("plan allows only read-only"),
        "{write_probe:?}"
    );
    resumed.shutdown().await;
    drop(resumed);

    config.permissions.mode = PermissionMode::Auto;
    std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    let resumed = resume().await;
    assert_eq!(resumed.permission_mode().await, PermissionMode::Auto);
    resumed.shutdown().await;
    drop(resumed);

    std::fs::write(&path, source).unwrap();
    let resumed = resume().await;
    assert_eq!(
        resumed.permission_mode().await,
        PermissionMode::Normal,
        "restoring the old profile default does not revive the invalidated selection"
    );
    resumed.shutdown().await;
}

#[tokio::test]
async fn model_and_behavior_overrides_compose_in_both_orders_and_survive_resume() {
    let root = tempfile::tempdir().unwrap();
    let (path, server) = setup(root.path(), "json").await;
    server.set_model_name("ordinary".into()).await.unwrap();
    select(&server, "quiet").await.unwrap();
    assert_eq!(server.runtime.model_ref().await.unwrap().model, "ordinary");
    server
        .apply_model_configuration(
            ModelRef::new("fake", "exact"),
            ReasoningConfig::default(),
            false,
        )
        .await
        .unwrap();
    assert!(server.runtime.tool_entries().await.is_empty());
    assert_eq!(selected(&server).await, "quiet");
    select(&server, "inherit").await.unwrap();
    assert_eq!(server.runtime.model_ref().await.unwrap().model, "exact");
    assert!(!server.runtime.tool_entries().await.is_empty());
    select(&server, "quiet").await.unwrap();
    server
        .apply_model_configuration(
            ModelRef::new("fake", "fast"),
            ReasoningConfig::default(),
            true,
        )
        .await
        .unwrap();
    assert!(server.runtime.tool_entries().await.is_empty());
    server
        .set_permission_mode(PermissionMode::FullAccess)
        .await
        .unwrap();
    let session = server.session_dir_path().unwrap();
    server.shutdown().await;
    drop(server);
    let resumed = AgentAppServer::launch_resumed(
        AppConfig::load(Some(&path)).await.unwrap(),
        root.path().into(),
        Some(&path),
        session.clone(),
    )
    .await
    .unwrap();
    assert_eq!(selected(&resumed).await, "quiet");
    assert_eq!(resumed.runtime.model_ref().await.unwrap().model, "fast");
    assert_eq!(resumed.permission_mode().await, PermissionMode::FullAccess);
    assert!(resumed.runtime.tool_entries().await.is_empty());
    let fresh = launch(&path, root.path()).await;
    assert_eq!(selected(&fresh).await, DEFAULT);
    assert_eq!(fresh.permission_mode().await, PermissionMode::Normal);
    select(&resumed, "quiet").await.unwrap();
    assert_eq!(
        resumed.permission_mode().await,
        PermissionMode::Plan,
        "new behavior selection clears explicit permission override"
    );
    select(&resumed, DEFAULT).await.unwrap();
    resumed.shutdown().await;
    drop(resumed);
    let resumed = AgentAppServer::launch_resumed(
        AppConfig::load(Some(&path)).await.unwrap(),
        root.path().into(),
        Some(&path),
        session,
    )
    .await
    .unwrap();
    assert_eq!(selected(&resumed).await, DEFAULT);
    assert!(!resumed.runtime.tool_entries().await.is_empty());
    resumed.shutdown().await;
    fresh.shutdown().await;
}

#[tokio::test]
async fn edited_selected_definitions_reapply_atomically_and_deletion_restores_baseline() {
    for extension in ["toml", "json"] {
        let root = tempfile::tempdir().unwrap();
        let (path, server) = setup(root.path(), extension).await;
        select(&server, "quiet").await.unwrap();
        let old = server.config_builder_snapshot().await;
        assert!(old.modes_writable);
        let mut modes = old.modes.clone();
        modes.get_mut("quiet").unwrap().instructions = Some("New instructions".into());
        server
            .set_profile_config(SetConfigBuilderRequest {
                modes: Some(modes.clone()),
                expected_modes: Some(old.modes.clone()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(selected(&server).await, "quiet");
        let (runtime, _, _, _) = server.runtime.configuration_view().await;
        assert!(
            runtime
                .registry
                .instructions
                .iter()
                .any(|block| block.text == "New instructions")
        );
        assert!(
            !runtime
                .registry
                .instructions
                .iter()
                .any(|block| block.text == "First mode instructions")
        );
        let source = std::fs::read(&path).unwrap();
        if extension == "toml" {
            let text = String::from_utf8(source.clone()).unwrap();
            assert!(text.contains("# keep source comment"));
            assert!(text.contains("# keep instruction comment"));
        }
        let mut bad = modes.clone();
        bad.get_mut("quiet").unwrap().hooks = Some(vec!["missing-hook".into()]);
        let epoch = server.runtime.module_epoch().await;
        assert!(
            server
                .set_profile_config(SetConfigBuilderRequest {
                    modes: Some(bad),
                    ..Default::default()
                })
                .await
                .is_err()
        );
        assert_eq!(server.runtime.module_epoch().await, epoch);
        assert_eq!(std::fs::read(&path).unwrap(), source);
        assert_eq!(server.config_builder_snapshot().await.modes, modes);
        assert!(
            server
                .set_profile_config(SetConfigBuilderRequest {
                    modes: Some(modes.clone()),
                    expected_modes: Some(old.modes.clone()),
                    ..Default::default()
                })
                .await
                .is_err()
        );
        server
            .set_profile_config(SetConfigBuilderRequest {
                modes: Some(old.modes.clone()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(selected(&server).await, "quiet");
        assert_eq!(server.config_builder_snapshot().await.modes, old.modes);
        modes.remove("quiet");
        server
            .set_profile_config(SetConfigBuilderRequest {
                modes: Some(modes),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(selected(&server).await, DEFAULT);
        assert!(!server.runtime.tool_entries().await.is_empty());
        assert_eq!(server.permission_mode().await, PermissionMode::Normal);
        server
            .set_profile_config(SetConfigBuilderRequest {
                modes: Some(old.modes.clone()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            selected(&server).await,
            DEFAULT,
            "restoring a deleted definition does not select it"
        );
        let session = server.session_dir_path().unwrap();
        server.shutdown().await;
        drop(server);
        let resumed = AgentAppServer::launch_resumed(
            AppConfig::load(Some(&path)).await.unwrap(),
            root.path().into(),
            Some(&path),
            session,
        )
        .await
        .unwrap();
        assert_eq!(selected(&resumed).await, DEFAULT);
        resumed.shutdown().await;
    }
}

#[tokio::test]
async fn inherited_modes_are_readonly_and_failed_metadata_commit_keeps_effective_state() {
    let root = tempfile::tempdir().unwrap();
    let (base, server) = setup(root.path(), "json").await;
    let wrapper = root.path().join("wrapper.json");
    std::fs::write(
        &wrapper,
        serde_json::to_vec(&json!({"include":base})).unwrap(),
    )
    .unwrap();
    let inherited = launch(&wrapper, root.path()).await;
    let snapshot = inherited.config_builder_snapshot().await;
    assert!(!snapshot.modes_writable);
    let mut modes = snapshot.modes.clone();
    modes.remove("quiet");
    assert!(
        inherited
            .set_profile_config(SetConfigBuilderRequest {
                modes: Some(modes),
                ..Default::default()
            })
            .await
            .is_err()
    );
    let before = server.runtime.module_epoch().await;
    let selection = server.session_dir_path().unwrap().join(FILE);
    std::fs::create_dir_all(&selection).unwrap();
    assert!(select(&server, "quiet").await.is_err());
    assert_eq!(server.runtime.module_epoch().await, before);
    assert_eq!(selected(&server).await, DEFAULT);
    assert_eq!(server.permission_mode().await, PermissionMode::Normal);
    assert!(
        server
            .set_permission_mode(PermissionMode::Auto)
            .await
            .is_err()
    );
    assert_eq!(server.permission_mode().await, PermissionMode::Normal);
    server.shutdown().await;
    inherited.shutdown().await;
}

#[tokio::test]
async fn behavior_switch_rejects_active_runs_and_malformed_definitions_without_writes() {
    let root = tempfile::tempdir().unwrap();
    let (path, server) = setup(root.path(), "json").await;
    server
        .register_test_run("pending-run", crate::contracts::CancellationToken::new())
        .await;
    let source = std::fs::read(&path).unwrap();
    let epoch = server.runtime.module_epoch().await;
    let error = select(&server, "quiet").await.unwrap_err();
    assert!(error.to_string().contains("idle"));
    assert_eq!(server.runtime.module_epoch().await, epoch);
    assert_eq!(std::fs::read(&path).unwrap(), source);
    let mut modes = server.config_builder_snapshot().await.modes;
    modes.insert("_default".into(), BehaviorModeDefinition::default());
    assert!(
        server
            .set_profile_config(SetConfigBuilderRequest {
                modes: Some(modes),
                ..Default::default()
            })
            .await
            .is_err()
    );
    assert_eq!(std::fs::read(&path).unwrap(), source);
    server.shutdown().await;
}

#[tokio::test]
async fn deleted_selection_metadata_rolls_back_on_source_failure_and_blocks_save_on_metadata_failure()
 {
    let root = tempfile::tempdir().unwrap();
    let (path, server) = setup(root.path(), "json").await;
    select(&server, "quiet").await.unwrap();
    let store = server.runtime.session_store().unwrap();
    let before = store
        .read_metadata_document(FILE)
        .await
        .unwrap()
        .unwrap()
        .value;
    let metadata = store.session_dir().join(".storage-metadata.json");
    let source = std::fs::read(&path).unwrap();
    let epoch = server.runtime.module_epoch().await;
    let mut config = server.config.read().await.as_ref().clone();
    config.modes.remove("quiet");
    let assembly = prepare_assembly(config.clone().into(), root.path(), Some(&path))
        .await
        .unwrap();
    let error = server
        .publish_profile(assembly, None, || async {
            anyhow::bail!("synthetic source failure")
        })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("synthetic source failure"));
    assert_eq!(
        store
            .read_metadata_document(FILE)
            .await
            .unwrap()
            .unwrap()
            .value,
        before
    );
    assert_eq!(std::fs::read(&path).unwrap(), source);
    assert_eq!(selected(&server).await, "quiet");
    assert_eq!(server.runtime.module_epoch().await, epoch);
    std::fs::remove_file(&metadata).unwrap();
    std::fs::create_dir(&metadata).unwrap();
    assert!(
        server
            .set_profile_config(SetConfigBuilderRequest {
                modes: Some(config.modes),
                ..Default::default()
            })
            .await
            .is_err()
    );
    assert_eq!(std::fs::read(&path).unwrap(), source);
    assert_eq!(server.runtime.module_epoch().await, epoch);
    assert_eq!(selected(&server).await, "quiet");
    server.shutdown().await;
}

#[tokio::test]
async fn deletion_while_closed_is_durable_before_a_definition_is_restored() {
    let root = tempfile::tempdir().unwrap();
    let (path, server) = setup(root.path(), "json").await;
    let original = server.config.read().await.as_ref().clone();
    select(&server, "quiet").await.unwrap();
    let session = server.session_dir_path().unwrap();
    server.shutdown().await;
    drop(server);
    let mut removed = original.clone();
    removed.modes.remove("quiet");
    std::fs::write(&path, serde_json::to_vec_pretty(&removed).unwrap()).unwrap();
    let resumed = AgentAppServer::launch_resumed(
        AppConfig::load(Some(&path)).await.unwrap(),
        root.path().into(),
        Some(&path),
        session.clone(),
    )
    .await
    .unwrap();
    assert_eq!(selected(&resumed).await, DEFAULT);
    resumed
        .set_profile_config(SetConfigBuilderRequest {
            modes: Some(original.modes),
            ..Default::default()
        })
        .await
        .unwrap();
    resumed.shutdown().await;
    drop(resumed);
    let resumed = AgentAppServer::launch_resumed(
        AppConfig::load(Some(&path)).await.unwrap(),
        root.path().into(),
        Some(&path),
        session,
    )
    .await
    .unwrap();
    assert_eq!(selected(&resumed).await, DEFAULT);
    assert!(!resumed.runtime.tool_entries().await.is_empty());
    resumed.shutdown().await;
}

#[tokio::test]
async fn legacy_client_can_set_auto_without_it_becoming_a_default_choice() {
    let root = tempfile::tempdir().unwrap();
    let server = AgentAppServer::launch(config(), root.path().into(), None)
        .await
        .unwrap();
    server
        .set_session_setting(SessionSettingUpdate {
            id: "mode".into(),
            value: json!("auto"),
        })
        .await
        .unwrap();
    assert_eq!(server.permission_mode().await, PermissionMode::Auto);
    server
        .set_session_setting(SessionSettingUpdate {
            id: "mode".into(),
            value: json!("full_access"),
        })
        .await
        .unwrap();
    assert_eq!(server.permission_mode().await, PermissionMode::FullAccess);
    server.shutdown().await;
}

#[test]
fn metadata_value_matches_old_encoding_at_the_byte_limit() {
    let max_bytes = usize::try_from(MAX_BYTES).unwrap();
    for selection in [
        Selection::default(),
        Selection {
            selected: Some("режим 🦀 \n\t\0\\\"".into()),
            permission_override: Some(PermissionMode::Plan),
            ..Selection::default()
        },
    ] {
        let binding = "путь/\"🦀\n";
        let old = |binding: &str| {
            serde_json::to_vec(&Stored {
                binding: binding.into(),
                selection: &selection,
            })
            .unwrap()
        };
        let binding = format!("{binding}{}", "x".repeat(max_bytes - old(binding).len()));
        let bytes = old(&binding);
        assert_eq!(bytes.len(), max_bytes);
        assert_eq!(
            selection_value(binding.clone(), &selection).unwrap(),
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
        );
        let oversized = format!("{binding}x");
        assert_eq!(old(&oversized).len(), max_bytes + 1);
        assert_eq!(
            selection_value(oversized, &selection)
                .unwrap_err()
                .to_string(),
            "behavior selection exceeds its size limit"
        );
    }
}
