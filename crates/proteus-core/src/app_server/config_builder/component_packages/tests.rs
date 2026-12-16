use super::*;
use crate::app_server::AgentAppServer;
use proteus_contracts::app_protocol::http::{ComponentReplacement, SetConfigBuilderRequest};
use serde_json::json;

fn package(command: &str) -> ComponentPackageInstall {
    ComponentPackageInstall {
        id: "installed-package".into(),
        command: vec![command.into(), "package-argument".into()],
        icon: None,
        env_allowlist: Vec::new(),
        initial_config: BTreeMap::new(),
        exports: BTreeMap::from([
            ("model".into(), vec!["fake".into()]),
            ("tool".into(), vec!["direct_patch".into()]),
        ]),
        replace: Vec::new(),
    }
}

fn replacement(id: &str, command: &str) -> ComponentReplacement {
    ComponentReplacement {
        id: id.into(),
        command: command.into(),
        expected_executable: None,
    }
}

#[test]
fn component_packages_preserve_alias_descriptors_and_only_replace_explicit_commands() {
    let descriptor = json!({
        "command": "/old/worker", "args": ["--custom"], "cwd": "workspace",
        "env_allowlist": ["LANG"], "env": {"FIXTURE": "yes"},
        "sandbox": {"mode": "restricted", "read_only": ["."], "read_write": [], "network": false},
        "handshake_timeout_ms": 4321, "description": "custom launch", "icon":"assets/original.svg",
        "exports": {"tool": {"direct_patch": {"timeout_ms": 1234, "description": "custom export"}}}
    });
    let mut config = AppConfig::default();
    config
        .components
        .insert("custom".into(), serde_json::from_value(descriptor).unwrap());
    config.components.insert(
        "untouched".into(),
        serde_json::from_value(json!({
            "command": "/old/worker", "exports": {"model": {"fake": {}}},
        }))
        .unwrap(),
    );
    let mut before = serde_json::to_value(&config).unwrap();
    let mut install = package("/installed/worker");
    install.replace.push(replacement("custom", "/old/worker"));
    apply(&mut config, vec![install], Path::new("/")).unwrap();
    before["components"]["custom"]["command"] = json!("/installed/worker");
    assert_eq!(serde_json::to_value(&config).unwrap(), before);
    assert!(!config.components.contains_key("installed-package"));
}

#[test]
fn component_packages_reject_stale_alias_mismatched_binary_exports_and_collisions() {
    let mut original = AppConfig::default();
    original.components.insert(
        "custom".into(),
        serde_json::from_value(json!({
            "command": "/old/worker", "exports": {"model": {"fake": {}}},
        }))
        .unwrap(),
    );
    for mut install in [package("/new/worker"), package("/new/different")] {
        install.replace.push(replacement("custom", "/stale/worker"));
        assert!(apply(&mut original.clone(), vec![install.clone()], Path::new("/")).is_err());
        install.replace[0].command = "/old/worker".into();
        install.exports.remove("model");
        assert!(apply(&mut original.clone(), vec![install], Path::new("/")).is_err());
    }
    let mut collision = package("/new/worker");
    collision.id = "custom".into();
    assert!(apply(&mut original.clone(), vec![collision], Path::new("/")).is_err());
    for command in [
        vec![],
        vec!["relative-worker".into()],
        vec!["/tmp/worker\0".into()],
    ] {
        let mut install = package("/new/worker");
        install.command = command;
        assert!(apply(&mut original.clone(), vec![install], Path::new("/")).is_err());
    }
    let mut duplicate = package("/new/worker");
    duplicate
        .exports
        .insert("model".into(), vec!["fake".into(), "fake".into()]);
    assert!(apply(&mut original, vec![duplicate], Path::new("/")).is_err());
}

#[test]
fn component_packages_request_roundtrips_and_empty_registration_is_omitted() {
    let empty = SetConfigBuilderRequest::default();
    assert!(
        serde_json::to_value(empty)
            .unwrap()
            .get("component_packages")
            .is_none()
    );
    let mut install = package("/new/worker");
    let mut alias = replacement("custom", "worker");
    assert!(
        serde_json::to_value(&alias)
            .unwrap()
            .get("expected_executable")
            .is_none()
    );
    alias.expected_executable = Some("/bundle/bin/worker".into());
    install.replace.push(alias);
    let request = SetConfigBuilderRequest {
        component_packages: vec![install.clone()],
        ..Default::default()
    };
    let loaded: SetConfigBuilderRequest =
        serde_json::from_value(serde_json::to_value(request).unwrap()).unwrap();
    assert_eq!(loaded.component_packages, [install]);
}

#[cfg(unix)]
#[test]
fn component_packages_resolve_bare_alias_against_its_child_environment_and_cwd() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let workspace = home.path().join("workspace");
    std::fs::create_dir_all(workspace.join("child")).unwrap();
    for (directory, mode) in [
        ("bundle", 0o755),
        ("fork", 0o755),
        ("not-executable", 0o644),
    ] {
        let bin = home.path().join(directory).join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let worker = bin.join("worker");
        std::fs::write(&worker, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    let bundle = home.path().join("bundle/bin/worker");
    let mut original = AppConfig::default();
    original.components.insert(
        "custom".into(),
        serde_json::from_value(json!({
            "command": "worker", "args": ["--keep"], "cwd": "child",
            "env": {"PATH": "../../fork/bin:../../bundle/bin"},
            "exports": {"model": {"fake": {}}},
        }))
        .unwrap(),
    );
    let mut install = package("/installed/worker");
    install.replace.push(replacement("custom", "worker"));
    assert!(
        apply(&mut original.clone(), vec![install.clone()], &workspace)
            .unwrap_err()
            .to_string()
            .contains("requires expected_executable")
    );
    install.replace[0].expected_executable = Some(bundle.clone());
    let before = serde_json::to_value(&original).unwrap();
    let error = apply(&mut original, vec![install.clone()], &workspace).unwrap_err();
    assert!(format!("{error:#}").contains("executable changed"));
    assert_eq!(serde_json::to_value(&original).unwrap(), before);

    // A non-executable earlier PATH entry is skipped; relative entries are
    // resolved from the configured child cwd, not from the host cwd.
    let mut value = serde_json::to_value(&original.components["custom"]).unwrap();
    value["env"]["PATH"] = json!("../../not-executable/bin:../../bundle/bin");
    original
        .components
        .insert("custom".into(), serde_json::from_value(value).unwrap());
    let alias = home.path().join("bundle-alias");
    std::os::unix::fs::symlink(&bundle, &alias).unwrap();
    install.replace[0].expected_executable = Some(alias);
    let mut before = serde_json::to_value(&original).unwrap();
    apply(&mut original, vec![install], &workspace).unwrap();
    before["components"]["custom"]["command"] = json!("/installed/worker");
    assert_eq!(serde_json::to_value(&original).unwrap(), before);
}

#[tokio::test]
async fn component_packages_ordinary_save_does_not_freeze_inherited_descriptors() {
    let home = tempfile::tempdir().unwrap();
    let fragment = home.path().join("source.toml");
    let source = "[components.inherited]\ncommand='/old/worker'\n[components.inherited.exports.tool.fixture]\n";
    std::fs::write(&fragment, source).unwrap();
    let config = AppConfig::load(Some(home.path())).await.unwrap();
    let overlay = config_builder_target_path(Some(home.path())).unwrap();
    persist_config_builder(&overlay, &config).await.unwrap();
    let saved: toml::Value = toml::from_str(&std::fs::read_to_string(&overlay).unwrap()).unwrap();
    assert!(saved.get("components").is_none());
    std::fs::write(&fragment, source.replace("/old/worker", "/edited/worker")).unwrap();
    let reloaded = AppConfig::load(Some(home.path())).await.unwrap();
    assert_eq!(reloaded.components["inherited"].command(), "/edited/worker");
}

#[tokio::test]
async fn component_packages_transaction_updates_aliases_persists_new_exports_and_cold_reloads() {
    let home = tempfile::tempdir().unwrap();
    let profiles = home.path().join("profiles");
    std::fs::create_dir(&profiles).unwrap();
    let initial = crate::test_model::config();
    std::fs::write(
        profiles.join("z-source.toml"),
        toml::to_string_pretty(&initial).unwrap(),
    )
    .unwrap();
    let old = crate::test_model::reference_module();
    let new_dir = home.path().join("installed");
    std::fs::create_dir(&new_dir).unwrap();
    let executable = new_dir.join(old.file_name().unwrap());
    std::fs::copy(&old, &executable).unwrap();
    let server = AgentAppServer::launch(initial.clone(), home.path().into(), Some(&profiles))
        .await
        .unwrap();
    let mut update = package(executable.to_str().unwrap());
    update
        .replace
        .push(replacement("test-model", old.to_str().unwrap()));
    // A second window selects the original alias before the first publishes.
    // Its own snapshot still points at A when the shared profile contains B.
    let other = AgentAppServer::launch(initial.clone(), home.path().into(), Some(&profiles))
        .await
        .unwrap();
    let selected = other
        .config_builder_snapshot()
        .await
        .plugins
        .into_iter()
        .find(|plugin| plugin.id == "test-model")
        .unwrap();
    assert_eq!(selected.command, old.to_str().unwrap());
    let mut stale = package(old.to_str().unwrap());
    stale
        .replace
        .push(replacement(&selected.id, &selected.command));
    let mut extra = package(old.to_str().unwrap());
    extra.id = "new-tool-package".into();
    extra.icon = Some("/package/assets/logo.svg".into());
    extra.command.truncate(1);
    extra.exports.remove("model");
    let snapshot = server
        .set_profile_config(SetConfigBuilderRequest {
            component_packages: vec![update, extra],
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(snapshot.plugins.iter().any(|plugin| {
        plugin.id == "new-tool-package"
            && plugin
                .exports
                .iter()
                .any(|export| export.slot == "tool" && export.id == "direct_patch")
    }));
    let overlay = config_builder_target_path(Some(&profiles)).unwrap();
    let published = std::fs::read(&overlay).unwrap();
    let error = other
        .set_profile_config(SetConfigBuilderRequest {
            component_packages: vec![stale],
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("component command changed since package selection"));
    assert_eq!(std::fs::read(&overlay).unwrap(), published);
    other.shutdown().await;
    assert!(
        server
            .config_builder_snapshot()
            .await
            .plugins
            .iter()
            .any(|plugin| plugin.id == "test-model"
                && plugin.command == executable.to_str().unwrap())
    );
    let loaded = AppConfig::load(Some(&profiles)).await.unwrap();
    assert_eq!(
        loaded.components["new-tool-package"].icon(),
        Some("/package/assets/logo.svg")
    );
    assert_eq!(
        snapshot
            .plugins
            .iter()
            .find(|plugin| plugin.id == "new-tool-package")
            .unwrap()
            .icon
            .as_deref(),
        Some("/package/assets/logo.svg")
    );
    assert_eq!(
        loaded.components["test-model"].command(),
        executable.to_str().unwrap()
    );
    assert_eq!(
        serde_json::to_value(&loaded.modules).unwrap(),
        serde_json::to_value(&initial.modules).unwrap()
    );
    assert_eq!(loaded.tools.enabled, initial.tools.enabled);
    assert_eq!(loaded.module_config, initial.module_config);
    assert_eq!(loaded.components.len(), initial.components.len() + 1);
    server.shutdown().await;
    let restarted = AgentAppServer::launch(loaded.clone(), home.path().into(), Some(&profiles))
        .await
        .unwrap();
    let snapshot = restarted.config_builder_snapshot().await;
    assert!(
        snapshot
            .plugins
            .iter()
            .any(|plugin| plugin.id == "test-model"
                && plugin.command == executable.to_str().unwrap())
    );
    assert!(
        snapshot
            .plugins
            .iter()
            .any(|plugin| plugin.id == "new-tool-package")
    );
    restarted.shutdown().await;
}

#[tokio::test]
async fn component_package_save_failure_keeps_active_binding_and_allows_retry() {
    let home = tempfile::tempdir().unwrap();
    let profiles = home.path().join("profiles");
    std::fs::create_dir(&profiles).unwrap();
    let source = profiles.join("z-source.toml");
    let source_bytes = toml::to_string_pretty(&crate::test_model::config()).unwrap();
    std::fs::write(&source, &source_bytes).unwrap();
    let overlay = config_builder_target_path(Some(&profiles)).unwrap();

    // The profile loader skips directories, but the real config writer must
    // read this overlay file after preparing the candidate assembly.
    std::fs::create_dir(&overlay).unwrap();
    let initial = AppConfig::load(Some(&profiles)).await.unwrap();
    let old = PathBuf::from(initial.components["test-model"].command());
    let installed = home.path().join("version-b");
    std::fs::create_dir(&installed).unwrap();
    let new = installed.join(old.file_name().unwrap());
    let bytes = std::fs::copy(&old, &new).unwrap();

    let server = AgentAppServer::launch(initial, home.path().into(), Some(&profiles))
        .await
        .unwrap();
    let before = server.runtime.snapshot().await;
    let epoch = before.epoch;
    let mut update = package(new.to_str().unwrap());
    update
        .replace
        .push(replacement("test-model", old.to_str().unwrap()));
    let request = SetConfigBuilderRequest {
        component_packages: vec![update],
        ..Default::default()
    };
    let error = server
        .set_profile_config(request.clone())
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains(&format!("failed to read config {}", overlay.display())));
    let after = server.runtime.snapshot().await;
    assert!(Arc::ptr_eq(&before, &after));
    assert_eq!(
        server.authored_profile().await.components["test-model"].command(),
        old.to_str().unwrap()
    );
    assert_eq!(std::fs::read(&source).unwrap(), source_bytes.as_bytes());
    assert_eq!(std::fs::read_dir(&overlay).unwrap().count(), 0);
    for executable in [&old, &new] {
        assert_eq!(std::fs::metadata(executable).unwrap().len(), bytes);
    }
    drop(before);
    drop(after);

    // Removing only the write obstruction makes the exact same request usable.
    std::fs::remove_dir(&overlay).unwrap();
    server.set_profile_config(request).await.unwrap();
    let active = server.runtime.snapshot().await;
    assert!(active.epoch > epoch);
    assert_eq!(
        active.assembly_plan.config().components["test-model"].command(),
        new.to_str().unwrap()
    );
    assert_eq!(
        AppConfig::load(Some(&profiles)).await.unwrap().components["test-model"].command(),
        new.to_str().unwrap()
    );
    assert_eq!(std::fs::read(&source).unwrap(), source_bytes.as_bytes());
    server.shutdown().await;
}

#[tokio::test]
async fn component_packages_failed_prepare_keeps_runtime_and_profile_unchanged() {
    let home = tempfile::tempdir().unwrap();
    let profile = home.path().join("config.toml");
    let initial = crate::test_model::config();
    std::fs::write(&profile, toml::to_string_pretty(&initial).unwrap()).unwrap();
    let before = std::fs::read(&profile).unwrap();
    let server = AgentAppServer::launch(initial.clone(), home.path().into(), Some(&profile))
        .await
        .unwrap();
    let mut install = package(crate::test_model::reference_module().to_str().unwrap());
    install.exports = BTreeMap::from([("unsupported-slot".into(), vec!["bad".into()])]);
    let error = server
        .set_profile_config(SetConfigBuilderRequest {
            component_packages: vec![install],
            permission_mode: Some(PermissionMode::Auto),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("unsupported"));
    assert_eq!(std::fs::read(&profile).unwrap(), before);
    assert_eq!(
        serde_json::to_value(server.authored_profile().await.as_ref()).unwrap(),
        serde_json::to_value(&initial).unwrap()
    );
    assert_eq!(
        server.config_builder_snapshot().await.plugins.len(),
        initial.components.len()
    );
    assert!(!home.path().join("config-history").exists());
    server.shutdown().await;
}

#[test]
fn new_components_use_only_explicit_environment_and_reject_wildcard_instances() {
    let mut config = AppConfig::default();
    let mut install = package("/installed/worker");
    install.env_allowlist = vec!["HOME".into(), "MY_PROVIDER_KEY".into()];
    install.icon = Some("provider.svg".into());
    apply(&mut config, vec![install], Path::new("/")).unwrap();
    let declared: ProcessComponentConfig = serde_json::from_value(json!({
        "command": "/installed/worker",
        "args": ["package-argument"],
        "icon":"provider.svg",
        "env_allowlist":["HOME", "MY_PROVIDER_KEY"],
        "exports":{"tool":{"direct_patch":{}}, "model":{"fake":{}}},
    }))
    .unwrap();
    assert_eq!(config.components["installed-package"], declared);
    let mut wildcard = package("/installed/worker");
    wildcard.id = "another".into();
    wildcard.exports.insert("model".into(), vec!["*".into()]);
    assert!(
        apply(&mut config, vec![wildcard], Path::new("/"))
            .unwrap_err()
            .to_string()
            .contains("concrete instance")
    );
}

#[test]
fn initial_config_is_additive_owned_and_never_allowed_for_replacements() {
    let mut config = AppConfig::default();
    config.module_config.insert(
        "model".into(),
        BTreeMap::from([("existing".into(), json!({"keep":true}))]),
    );
    let mut install = package("/installed/worker");
    install.initial_config = BTreeMap::from([(
        "model".into(),
        BTreeMap::from([("fake".into(), json!({"implementation":"fake"}))]),
    )]);
    apply(&mut config, vec![install.clone()], Path::new("/")).unwrap();
    assert_eq!(
        config.module_config["model"]["existing"],
        json!({"keep":true})
    );
    install.id = "another".into();
    assert!(
        apply(&mut config.clone(), vec![install.clone()], Path::new("/"))
            .unwrap_err()
            .to_string()
            .contains("configuration already exists")
    );
    install
        .initial_config
        .get_mut("model")
        .unwrap()
        .insert("foreign".into(), json!({}));
    assert!(
        apply(
            &mut AppConfig::default(),
            vec![install.clone()],
            Path::new("/")
        )
        .unwrap_err()
        .to_string()
        .contains("must belong")
    );
    install.replace = vec![replacement("custom", "/old/worker")];
    assert!(
        apply(&mut AppConfig::default(), vec![install], Path::new("/"))
            .unwrap_err()
            .to_string()
            .contains("preserve existing")
    );
}

#[tokio::test]
async fn independent_registrations_from_stale_windows_preserve_both_connection_settings() {
    let home = tempfile::tempdir().unwrap();
    let source = home.path().join("config.json");
    let initial = crate::test_model::config();
    std::fs::write(&source, serde_json::to_vec_pretty(&initial).unwrap()).unwrap();
    let server = AgentAppServer::launch(initial.clone(), home.path().into(), Some(&source))
        .await
        .unwrap();
    let other = AgentAppServer::launch(initial.clone(), home.path().into(), Some(&source))
        .await
        .unwrap();
    let stale = other.config_builder_snapshot().await;
    let command = crate::test_model::reference_module();
    for (window, id) in [(&server, "work-a"), (&other, "work-b")] {
        let install = ComponentPackageInstall {
            id: format!("connection-{id}"),
            command: vec![command.to_string_lossy().into_owned()],
            icon: None,
            env_allowlist: Vec::new(),
            initial_config: BTreeMap::from([(
                "model".into(),
                BTreeMap::from([(
                    id.into(),
                    json!({"implementation":"fake","stream_delay_ms":2}),
                )]),
            )]),
            exports: BTreeMap::from([("model".into(), vec![id.into()])]),
            replace: Vec::new(),
        };
        window
            .set_profile_config(SetConfigBuilderRequest {
                component_packages: vec![install],
                ..Default::default()
            })
            .await
            .unwrap();
    }
    let result = other.config_builder_snapshot().await;
    assert_eq!(result.model, stale.model);
    assert_eq!(result.models, stale.models);
    assert_eq!(
        result.module_config["model"]["fake"],
        stale.module_config["model"]["fake"]
    );
    for id in ["work-a", "work-b"] {
        assert_eq!(
            result.module_config["model"][id],
            json!({"implementation":"fake","stream_delay_ms":2})
        );
    }
    let disk = AppConfig::load(Some(&source)).await.unwrap();
    assert_eq!(disk.module_config, result.module_config);
    other.shutdown().await;
    server.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn component_package_retained_snapshot_restarts_its_original_export_after_replacement() {
    use crate::{
        contracts::{ExecutionAttribution, ToolContext},
        core::RuntimeRegistry,
        domain::{ToolCall, new_call_id, new_execution_id},
    };
    use std::os::unix::fs::PermissionsExt;

    async fn assert_marker(registry: &RuntimeRegistry, cwd: &Path, expected: &str) {
        let call = ToolCall::new(new_call_id(), "search", json!({"query": "needle"}));
        let result = registry
            .tools
            .get("search")
            .expect("selected search export")
            .invoke(
                &call,
                ToolContext::new(
                    cwd.to_path_buf(),
                    ExecutionAttribution::detached(new_execution_id()),
                ),
            )
            .await
            .unwrap();
        assert!(result.ok, "{result:?}");
        assert_eq!(result.call_id, call.id);
        assert_eq!(result.output, expected);
    }

    let home = tempfile::tempdir().unwrap();
    let profile = home.path().join("config.json");
    let script = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/process_swap.sh"),
    )
    .unwrap();
    let worker = |version: &str, marker: &str| {
        let dir = home.path().join(version);
        std::fs::create_dir(&dir).unwrap();
        let executable = dir.join("worker");
        let source = script.replace("hit from $module_id", marker);
        assert_ne!(source, script);
        std::fs::write(&executable, source).unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        executable
    };
    let old = worker("version-a", "search from A");
    let new = worker("version-b", "search from B");
    let mut initial = crate::test_model::config();
    initial.tools.enabled.push("search".into());
    initial.components.insert(
        "package-probe".into(),
        serde_json::from_value(json!({
            "command": old,
            "args": ["search", "static", "package_search", "package-probe"],
            "release_when_idle": true,
            "exports": {"tool": {"package_search": {}}},
        }))
        .unwrap(),
    );
    std::fs::write(&profile, serde_json::to_vec_pretty(&initial).unwrap()).unwrap();
    let server = AgentAppServer::launch(initial, home.path().into(), Some(&profile))
        .await
        .unwrap();
    let retained = server.runtime.snapshot().await;

    let install = ComponentPackageInstall {
        id: "probe-version-b".into(),
        command: vec![new.to_str().unwrap().into()],
        icon: None,
        env_allowlist: Vec::new(),
        initial_config: BTreeMap::new(),
        exports: BTreeMap::from([("tool".into(), vec!["package_search".into()])]),
        replace: vec![replacement("package-probe", old.to_str().unwrap())],
    };
    server
        .set_profile_config(SetConfigBuilderRequest {
            component_packages: vec![install],
            ..Default::default()
        })
        .await
        .unwrap();
    let current = server.runtime.snapshot().await;
    assert!(current.epoch > retained.epoch);
    for (view, file) in [(&retained, &old), (&current, &new)] {
        assert_eq!(
            view.assembly_plan.config().components["package-probe"].command(),
            file.to_str().unwrap(),
        );
    }

    // Discovery parks this opt-in tool. The first use of the old snapshot
    // happens after publication, when it must launch its own old executable.
    assert_eq!(
        retained
            .registry
            .release_idle_component_workers()
            .await
            .unwrap(),
        0
    );
    assert_marker(&retained.registry, home.path(), "search from A").await;
    assert_marker(&current.registry, home.path(), "search from B").await;

    assert_eq!(
        retained
            .registry
            .release_idle_component_workers()
            .await
            .unwrap(),
        1
    );
    assert_marker(&retained.registry, home.path(), "search from A").await;
    drop(retained);
    assert_marker(&current.registry, home.path(), "search from B").await;
    drop(current);
    server.shutdown().await;
}
