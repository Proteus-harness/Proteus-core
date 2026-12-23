mod inline_roles;
mod model_editor;
mod model_names;
mod validation;

use super::super::AgentAppServer;
use super::*;

#[cfg(unix)]
#[test]
fn config_builder_uses_the_original_profile_directory_for_target_metadata() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    let root = tempfile::tempdir().unwrap();
    for name in [b"profile".as_slice(), b"profile-\xff".as_slice()] {
        let path = root.path().join(OsStr::from_bytes(name));
        std::fs::create_dir(&path).unwrap();
        let plan = AssemblyPlan::resolve(
            AppConfig::default(),
            Some(&path),
            root.path().to_owned(),
            &crate::core::ModuleCatalog::new(),
        )
        .unwrap();

        let snapshot =
            config_builder_snapshot_from_plan(&plan, plan.config(), &Default::default(), None);
        assert_eq!(snapshot.config_path, Some(path.display().to_string()));
        assert_eq!(
            snapshot.target_path,
            Some(
                path.join(crate::core::CONFIG_BUILDER_OVERLAY)
                    .display()
                    .to_string()
            )
        );
        assert!(snapshot.writable);
        assert!(!path.join(crate::core::CONFIG_BUILDER_OVERLAY).exists());
    }
}

#[tokio::test]
async fn profile_schema_version_blocks_saving_over_a_newer_file() {
    let dir = tempfile::tempdir().unwrap();
    for (name, source) in [
        ("profile.toml", "schema_version = 2\n[future]\nvalue = 42\n"),
        (
            "profile.json",
            r#"{"schema_version":2,"future":{"value":42}}"#,
        ),
        ("config-builder.toml", "schema_version = '1'\n"),
    ] {
        let path = dir.path().join(name);
        std::fs::write(&path, source).unwrap();
        let error = persist_config_builder(&path, &AppConfig::default())
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("schema_version"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
    }
}

#[tokio::test]
async fn directory_save_has_explicit_precedence_over_late_fragments() {
    let dir = tempfile::tempdir().unwrap();
    tokio::fs::write(dir.path().join("z-settings.toml"), "[permissions]\nmode='normal'\n[modules]\nworkflow='old'\n[module_config.workflow.old]\nvalue=1\n[tools]\nenabled=['old']\n").await.unwrap();
    let mut config = AppConfig::load(Some(dir.path())).await.unwrap();
    config.modules.workflow = None;
    config.module_config.clear();
    config.permissions.mode = PermissionMode::Plan;
    config.tools.enabled = vec!["new".into()];
    let target = config_builder_target_path(Some(dir.path())).unwrap();
    persist_config_builder(&target, &config).await.unwrap();
    let overlay: toml::Value = toml::from_str(&std::fs::read_to_string(&target).unwrap()).unwrap();
    assert_eq!(overlay["schema_version"].as_integer(), Some(1));
    let loaded = AppConfig::load(Some(dir.path())).await.unwrap();
    assert_eq!(loaded.permissions.mode, PermissionMode::Plan);
    assert_eq!(loaded.tools.enabled, config.tools.enabled);
    assert_eq!(loaded.modules.workflow, None);
    assert!(loaded.module_config.is_empty());
}

#[tokio::test]
async fn config_builder_preserves_authored_hook_filters() {
    for directory in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let input = home.path().join("base.toml");
        let wrapper = home.path().join("profile.toml");
        std::fs::write(&input, "[modules.hook_events]\nbase=['before_context']\n").unwrap();
        let path = if directory {
            home.path()
        } else {
            std::fs::write(
                &wrapper,
                "# profile\nmodules = { hook_events = { 'local.id' = [] } }\ninclude='base.toml'\n",
            )
            .unwrap();
            wrapper.as_path()
        };
        let target = config_builder_target_path(Some(path)).unwrap();
        let original = AppConfig::load(Some(path)).await.unwrap();
        for _ in 0..2 {
            persist_config_builder(&target, &original).await.unwrap();
            let loaded = AppConfig::load(Some(path)).await.unwrap();
            assert_eq!(
                serde_json::to_value(loaded.modules.hook_events).unwrap(),
                serde_json::to_value(&original.modules.hook_events).unwrap()
            );
        }
        if !directory {
            std::fs::write(input, "[modules.hook_events]\nbase=['before_model']\n").unwrap();
            let loaded = AppConfig::load(Some(path)).await.unwrap();
            assert_eq!(
                serde_json::to_value(loaded.modules.hook_events).unwrap(),
                serde_json::json!({"base": ["before_model"], "local.id": []})
            );
        }
    }
}

#[tokio::test]
async fn concurrent_saves_publish_the_same_profile_as_disk() {
    let home = tempfile::tempdir().unwrap();
    let source = home.path().join("config.toml");
    let initial_config = crate::test_model::config();
    let server = AgentAppServer::launch(initial_config.clone(), home.path().into(), Some(&source))
        .await
        .unwrap();
    let snapshot = server.config_builder_snapshot().await;
    assert_eq!(snapshot.permission_modes, ["plan", "normal", "full_access"]);
    let model = &snapshot.model_modules[0];
    let schema = model
        .config_schema
        .as_ref()
        .expect("real process model schema");
    let export = snapshot
        .plugins
        .iter()
        .flat_map(|plugin| &plugin.exports)
        .find(|export| export.slot == model.slot && export.id == model.id)
        .expect("configured model component export");
    assert_eq!(export.config_schema.as_ref(), Some(schema));
    assert!(
        schema
            .fields
            .iter()
            .any(|field| field.key == "implementation")
    );
    assert_eq!(
        snapshot.module_config, initial_config.module_config,
        "describing defaults must not materialize configuration"
    );
    let mut tasks = Vec::new();
    for mode in [
        PermissionMode::Plan,
        PermissionMode::Auto,
        PermissionMode::FullAccess,
        PermissionMode::Normal,
        PermissionMode::Plan,
    ] {
        let server = server.clone();
        tasks.push(tokio::spawn(async move {
            server
                .set_config_builder(
                    BTreeMap::new(),
                    None,
                    BTreeMap::new(),
                    None,
                    None,
                    Some(mode),
                )
                .await
        }));
    }
    for task in tasks {
        task.await.unwrap().unwrap();
    }
    let persisted = AppConfig::load(Some(&source)).await.unwrap();
    assert_eq!(server.permission_mode().await, persisted.permissions.mode);
    assert_eq!(
        server.authored_profile().await.permissions.mode,
        persisted.permissions.mode
    );
    server.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn atomic_save_preserves_the_profile_symlink() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source.toml");
    let alias = dir.path().join("alias.toml");
    tokio::fs::write(&source, "[permissions]\nmode='normal'\n")
        .await
        .unwrap();
    std::os::unix::fs::symlink(&source, &alias).unwrap();
    let mut config = AppConfig::load(Some(&alias)).await.unwrap();
    config.permissions.mode = PermissionMode::Plan;
    let target = config_builder_target_path(Some(&alias)).unwrap();
    persist_config_builder(&target, &config).await.unwrap();
    assert!(
        std::fs::symlink_metadata(&alias)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        AppConfig::load(Some(&source))
            .await
            .unwrap()
            .permissions
            .mode,
        PermissionMode::Plan
    );
}

#[tokio::test]
async fn first_profile_save_does_not_persist_a_session_mode_override() {
    let home = tempfile::tempdir().unwrap();
    let source = home.path().join("config.toml");
    let mut config = crate::test_model::config();
    config.permissions.mode = PermissionMode::Normal;
    let server = AgentAppServer::launch(config, home.path().into(), Some(&source))
        .await
        .unwrap();
    server
        .set_permission_mode(PermissionMode::Plan)
        .await
        .unwrap();
    assert!(!source.exists());
    assert_eq!(
        server.local_config_summary().await["permission_mode"],
        "Plan"
    );
    assert_eq!(
        server.config_builder_snapshot().await.permission_mode,
        "normal"
    );

    server
        .set_config_builder(BTreeMap::new(), None, BTreeMap::new(), None, None, None)
        .await
        .unwrap();

    assert_eq!(
        AppConfig::load(Some(&source))
            .await
            .unwrap()
            .permissions
            .mode,
        PermissionMode::Normal
    );
    assert_eq!(
        server.authored_profile().await.permissions.mode,
        PermissionMode::Normal
    );
    assert_eq!(server.permission_mode().await, PermissionMode::Plan);
    server.shutdown().await;
}

#[tokio::test]
async fn json_save_preserves_unmanaged_fields_and_updates_managed_profile() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("profile.json");
    let mut initial = serde_json::to_value(AppConfig::default()).unwrap();
    initial["runtime"]["model_timeout_ms"] = serde_json::json!(98765);
    initial["agent_control"]["max_depth"] = serde_json::json!(3);
    tokio::fs::write(&path, serde_json::to_vec_pretty(&initial).unwrap())
        .await
        .unwrap();
    let mut config = AppConfig::load(Some(&path)).await.unwrap();
    config.permissions.mode = PermissionMode::Plan;
    config.tools.enabled = vec!["new-tool".into()];
    persist_config_builder(&path, &config).await.unwrap();
    let loaded = AppConfig::load(Some(&path)).await.unwrap();
    assert_eq!(loaded.permissions.mode, PermissionMode::Plan);
    assert_eq!(loaded.tools.enabled, config.tools.enabled);
    let saved: Value = serde_json::from_slice(&tokio::fs::read(&path).await.unwrap()).unwrap();
    assert_eq!(saved["runtime"]["model_timeout_ms"], 98765);
    assert_eq!(saved["agent_control"]["max_depth"], 3);
}

mod instruction_bootstrap;

#[tokio::test]
async fn json_profile_save_does_not_apply_toml_value_restrictions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("profile.json");
    let mut config = crate::test_model::config();
    config
        .module_config
        .entry("model".into())
        .or_default()
        .insert("unselected-model".into(), Value::Null);
    tokio::fs::write(&path, serde_json::to_vec_pretty(&config).unwrap())
        .await
        .unwrap();
    let server = AgentAppServer::launch(config, dir.path().into(), Some(&path))
        .await
        .unwrap();
    server
        .set_config_builder(
            BTreeMap::new(),
            None,
            BTreeMap::new(),
            None,
            None,
            Some(PermissionMode::Plan),
        )
        .await
        .unwrap();
    let loaded = AppConfig::load(Some(&path)).await.unwrap();
    assert_eq!(loaded.permissions.mode, PermissionMode::Plan);
    assert_eq!(
        loaded.module_config["model"]["unselected-model"],
        Value::Null
    );
    server.shutdown().await;
}

mod provider_inheritance;

#[test]
fn only_live_and_initial_names_satisfy_assembled_mode_diagnostics() {
    use crate::{
        contracts::{ProcessToolOwner, ToolSource},
        core::{ModuleCatalog, ToolInventory, ToolListing},
        domain::{ToolSafety, ToolSpec},
    };

    let from = |component_id: &str, name: &str| {
        (
            ToolSource::Process {
                owner: ProcessToolOwner {
                    component_id: component_id.into(),
                    module_id: "pack".into(),
                },
            },
            ToolListing::from(ToolSpec::new(
                name,
                "inert metadata",
                serde_json::json!({}),
                ToolSafety::ReadOnly,
            )),
        )
    };
    let inventory = ToolInventory::new(
        vec![from("original", "live")],
        vec![from("original", "disabled")],
    );
    let refresh = [from("other", "live"), from("other", "late")];
    let mut assembled = AppConfig::default();
    assembled.active_provider = None;
    assembled.tools.enabled = vec![
        "late".into(),
        "absent".into(),
        "disabled".into(),
        "late".into(),
    ];
    let plan = AssemblyPlan::resolve(
        assembled.clone(),
        None,
        ".".into(),
        &ModuleCatalog::default(),
    )
    .unwrap();
    let mut editable = assembled;
    editable.tools.enabled = vec!["live".into(), "late".into(), "only-editable".into()];

    let result = config_builder_snapshot_from_plan(&plan, &editable, &inventory, Some(&refresh));
    assert_eq!(
        result
            .warnings
            .iter()
            .skip(plan.checks.len())
            .map(|row| row.message.as_str())
            .collect::<Vec<_>>(),
        [
            "tools.enabled contains absent, but no registered tool provides it",
            "tools.enabled contains late, but no registered tool provides it",
            "Tool live from process:other/pack conflicts with registered source process:original/pack; its pack cannot enable it.",
        ]
    );
    assert_eq!(
        result
            .tools
            .iter()
            .map(|row| (row.name.as_str(), row.enabled, row.registered))
            .collect::<Vec<_>>(),
        [
            ("AskUserQuestion", false, false),
            ("disabled", false, false),
            ("late", false, false),
            ("live", true, true),
            ("request_user_input", false, false)
        ]
    );
}
