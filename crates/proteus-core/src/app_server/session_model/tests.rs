use super::*;
use crate::{
    app_server::AgentAppServer, contracts::ProcessModelDescriptor, domain::PermissionMode,
    model_standard::ModelCapabilities,
};
use serde_json::json;
use std::path::Path;

fn config() -> AppConfig {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/process_model.py");
    let settings = |provider: &str, limit| {
        json!({
            "descriptor": ProcessModelDescriptor { adapter_id: format!("adapter-{provider}"),
                capabilities: ModelCapabilities::basic_text_and_tools().with_streaming(true)
                    .with_reasoning_config(true).with_max_input_tokens(Some(limit)), hosted_tools: vec![], session_options: vec![], },
            "features": ["model.catalog.v1"],
            "catalog": {"models": (["default", "other"].map(|suffix| json!({
                "id": format!("{provider}-{suffix}"), "display_name": suffix,
                "description": null, "hidden": false, "reasoning_efforts": ["low", "high"],
                "default_reasoning_effort": "low"
            })))}
        })
    };
    let mut config = serde_json::from_value(json!({
        "active_provider": "main", "providers": {
            "main": {"provider": "first", "model": "first-default", "reasoning": {"effort": "low"}},
            "cheap": {"provider": "second", "model": "second-default", "reasoning": {"effort": "high"}}
        },
        "components": {"model-worker": {"command": "python3", "args": ["-B", fixture],
            "exports": {"model": {"first": {}, "second": {}}}}},
        "module_config": {"model": {"first": settings("first", 111), "second": settings("second", 222)}}
    })).unwrap();
    crate::test_support::storage_config(&mut config);
    config
}

fn reasoning() -> ReasoningConfig {
    ReasoningConfig::new(Some("high".into()), true).with_budget_tokens(Some(73))
}

#[tokio::test]
async fn module_session_option_is_validated_scoped_and_restored() {
    use crate::domain::new_thread_id;
    use crate::model_standard::{CanonicalMessage, MessageRole};
    use proteus_contracts::app_protocol::settings::{SessionSettingControl, SessionSettingUpdate};

    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let mut baseline = config();
    let first = baseline
        .module_config
        .get_mut("model")
        .unwrap()
        .get_mut("first")
        .unwrap();
    first["features"] = json!(["model.catalog.v1", "model.session_options.v1"]);
    first["descriptor"]["session_options"] = json!([{
        "id":"style", "name":"Style", "default":"short",
        "choices":[{"value":"short", "name":"Short", "description":null},
                   {"value":"long", "name":"Long", "description":null}]
    }]);
    let server = launch(baseline.clone(), root.path(), cwd.path()).await;
    let update = |id: &str, value: &str| SessionSettingUpdate {
        id: id.into(),
        value: json!(value),
    };
    let value = |summary: Vec<proteus_contracts::app_protocol::settings::SessionSetting>| {
        summary
            .into_iter()
            .find_map(|setting| match setting.control {
                SessionSettingControl::Select { value, .. }
                    if setting.id == "model/first/style" =>
                {
                    Some(value)
                }
                _ => None,
            })
    };
    assert_eq!(
        value(server.session_settings().await).as_deref(),
        Some("short")
    );
    assert!(
        server
            .set_session_setting(update("model/second/style", "long"))
            .await
            .is_err()
    );
    assert!(
        server
            .set_session_setting(update("model/first/style", "unknown"))
            .await
            .is_err()
    );
    server
        .set_session_setting(update("model/first/style", "long"))
        .await
        .unwrap();
    assert_eq!(
        value(server.session_settings().await).as_deref(),
        Some("long")
    );
    let directory = server.session_dir_path().unwrap();
    server
        .runtime
        .session_store()
        .unwrap()
        .append_history(
            new_thread_id(),
            None,
            &[CanonicalMessage::text(
                MessageRole::User,
                "synthetic saved session",
            )],
        )
        .await
        .unwrap();
    server.shutdown().await;
    drop(server);

    let resumed = AgentAppServer::launch_resumed(
        baseline,
        cwd.path().into(),
        Some(&root.path().join("agent.json")),
        directory,
    )
    .await
    .unwrap();
    assert_eq!(
        value(resumed.session_settings().await).as_deref(),
        Some("long")
    );
    let first_provider = resumed.runtime.configuration_view().await;
    select(&resumed, ModelRef::new("second", "second-default"))
        .await
        .unwrap();
    let (earlier, _) = resumed
        .project_config_view(
            crate::app_server::config_summary::CatalogScope::Cached,
            first_provider,
        )
        .await;
    assert_eq!(earlier.model.unwrap().provider, "first");
    assert_eq!(value(earlier.session_settings).as_deref(), Some("long"));
    assert_eq!(value(resumed.session_settings().await), None);
    resumed.shutdown().await;
}

#[tokio::test]
async fn returning_to_a_model_restores_its_effort_after_same_and_cross_provider_switches() {
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let mut baseline = config();
    for provider in ["first", "second"] {
        let catalog = &mut baseline
            .module_config
            .get_mut("model")
            .unwrap()
            .get_mut(provider)
            .unwrap()["catalog"];
        catalog["models"][1]["reasoning_efforts"] = json!([]);
        catalog["models"][1]["default_reasoning_effort"] = serde_json::Value::Null;
    }
    let server = launch(baseline, root.path(), cwd.path()).await;
    server
        .set_reasoning_effort(Some("high".into()))
        .await
        .unwrap();
    for target in [
        ModelRef::new("first", "first-other"),
        ModelRef::new("second", "second-other"),
    ] {
        select(&server, target).await.unwrap();
        assert!(server.runtime.reasoning().await.effort.is_none());
        select(&server, ModelRef::new("first", "first-default"))
            .await
            .unwrap();
        assert_eq!(
            server.runtime.reasoning().await.effort.as_deref(),
            Some("high")
        );
    }
    server.shutdown().await;
}

#[tokio::test]
async fn new_chats_use_last_model_and_restore_each_providers_remembered_effort() {
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let baseline = config();
    let sol = ModelRef::new("first", "first-other");
    let luna = ModelRef::new("second", "second-other");

    let first = launch(baseline.clone(), root.path(), cwd.path()).await;
    select(&first, sol.clone()).await.unwrap();
    first
        .set_reasoning_effort(Some("high".into()))
        .await
        .unwrap();
    select(&first, ModelRef::new("first", "first-default"))
        .await
        .unwrap();
    assert_eq!(
        first.runtime.reasoning().await.effort.as_deref(),
        Some("low")
    );
    select(&first, luna.clone()).await.unwrap();
    first
        .set_reasoning_effort(Some("low".into()))
        .await
        .unwrap();

    let second = launch(baseline.clone(), root.path(), cwd.path()).await;
    assert_eq!(second.runtime.model_ref().await, Some(luna.clone()));
    assert_eq!(
        second.runtime.reasoning().await.effort.as_deref(),
        Some("low")
    );
    select(&second, sol.clone()).await.unwrap();
    assert_eq!(
        second.runtime.reasoning().await.effort.as_deref(),
        Some("high")
    );
    assert_eq!(first.runtime.model_ref().await, Some(luna.clone()));

    let third = launch(baseline, root.path(), cwd.path()).await;
    assert_eq!(third.runtime.model_ref().await, Some(sol.clone()));
    assert_eq!(
        third.runtime.reasoning().await.effort.as_deref(),
        Some("high")
    );
    select(&third, luna.clone()).await.unwrap();
    assert_eq!(
        third.runtime.reasoning().await.effort.as_deref(),
        Some("low")
    );
    third.set_reasoning_effort(None).await.unwrap();
    select(&second, luna).await.unwrap();
    assert!(second.runtime.reasoning().await.effort.is_none());
    for server in [first, second, third] {
        server.shutdown().await;
    }
}

async fn launch(config: AppConfig, root: &Path, cwd: &Path) -> AppServerHandle {
    let path = root.join("agent.json");
    if !path.exists() {
        std::fs::write(&path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    }
    AgentAppServer::launch(config, cwd.into(), Some(&path))
        .await
        .unwrap()
}

fn last_files(root: &Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
    let mut files = std::fs::read_dir(root.join("model-selections"))
        .into_iter()
        .flatten()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_file())
        .map(|path| {
            let bytes = std::fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect::<Vec<_>>();
    files.sort();
    files
}

#[tokio::test]
async fn publishing_an_inherited_mode_prepares_equivalent_model_only_once() {
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let marker = root.path().join("model-pids");
    let mut baseline = config();
    baseline
        .module_config
        .get_mut("model")
        .unwrap()
        .get_mut("first")
        .unwrap()["pid_marker"] = json!(marker);
    baseline.modes.insert("inherit".into(), Default::default());
    baseline.agent_control.model_defaults = baseline.selected_model_config().unwrap();
    let target = baseline.agent_control.model_defaults.clone().unwrap();
    let server = launch(baseline, root.path(), cwd.path()).await;
    // Count the explicit reload only, not a concurrent background file refresh.
    server.profile_stop.cancel();
    server
        .apply_model_configuration(target.model_ref(), target.reasoning.clone(), target.stream)
        .await
        .unwrap();
    server.set_behavior_mode("inherit".into()).await.unwrap();
    let prior = server.runtime.snapshot().await;
    let starts = || std::fs::read_to_string(&marker).unwrap().lines().count();
    let before = starts();
    // This is a real reload, not reuse of the previously running worker.
    let report = server.reload_tools().await.unwrap();
    assert_eq!(starts(), before + 1);
    assert_eq!(report.old_epoch, prior.epoch.as_u64());
    assert_eq!(report.new_epoch, report.old_epoch + 1);
    use proteus_contracts::app_protocol::settings::SessionSettingControl;
    let modes = server.session_settings().await;
    assert!(modes.iter().any(|setting| {
        setting.id == "behavior_mode"
            && matches!(&setting.control, SessionSettingControl::Select { value, .. } if value == "inherit")
    }));
    assert_eq!(server.runtime.model_ref().await, Some(target.model_ref()));
    assert_eq!(server.runtime.reasoning().await, target.reasoning);
    server.shutdown().await;
}

#[tokio::test]
async fn unchanged_exact_selection_keeps_the_live_adapter_and_epoch() {
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let marker = root.path().join("model-pids");
    let mut baseline = config();
    baseline
        .module_config
        .get_mut("model")
        .unwrap()
        .get_mut("first")
        .unwrap()["pid_marker"] = json!(marker);
    let server = launch(baseline, root.path(), cwd.path()).await;
    let epoch = server.runtime.snapshot().await.epoch;
    let pids = std::fs::read_to_string(&marker).unwrap();
    let model = server.runtime.model_ref().await.unwrap();
    let reasoning = server.runtime.reasoning().await;
    server
        .apply_model_configuration(model, reasoning, true)
        .await
        .unwrap();
    assert_eq!(server.runtime.snapshot().await.epoch, epoch);
    assert_eq!(std::fs::read_to_string(marker).unwrap(), pids);
    assert!(
        server
            .runtime
            .session_store()
            .unwrap()
            .read_metadata_document(FILE)
            .await
            .unwrap()
            .is_some()
    );
    server.shutdown().await;
}

#[tokio::test]
async fn another_model_on_the_same_bound_route_reuses_worker_and_refreshes_exact_reasoning() {
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let marker = root.path().join("model-pids");
    let mut baseline = config();
    baseline
        .module_config
        .get_mut("model")
        .unwrap()
        .get_mut("first")
        .unwrap()["pid_marker"] = json!(marker);
    let server = launch(baseline, root.path(), cwd.path()).await;
    let epoch = server.runtime.snapshot().await.epoch;
    let pids = std::fs::read_to_string(&marker).unwrap();
    server
        .apply_model_configuration(ModelRef::new("first", "first-other"), reasoning(), true)
        .await
        .unwrap();
    assert_eq!(server.runtime.snapshot().await.epoch, epoch);
    assert_eq!(std::fs::read_to_string(marker).unwrap(), pids);
    assert_eq!(
        server.runtime.model_ref().await,
        Some(ModelRef::new("first", "first-other"))
    );
    assert_eq!(server.runtime.reasoning().await, reasoning());
    assert_eq!(
        server
            .runtime
            .snapshot()
            .await
            .registry
            .model_config
            .as_ref()
            .unwrap()
            .model,
        "first-other"
    );
    server.set_reasoning_enabled(false).await.unwrap();
    server.set_reasoning_enabled(true).await.unwrap();
    assert_eq!(server.runtime.reasoning().await, reasoning());
    server.shutdown().await;
}

#[tokio::test]
async fn picker_discovers_both_routes_and_switches_an_identical_model_id() {
    use proteus_contracts::app_protocol::{
        config::ConfigSummary,
        settings::{SessionSettingControl, SessionSettingUpdate},
    };

    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let marker = root.path().join("inactive-catalog-started");
    let release = root.path().join("inactive-catalog-release");
    let mut baseline = config();
    let routes = baseline.module_config.get_mut("model").unwrap();
    for provider in ["first", "second"] {
        routes.get_mut(provider).unwrap()["catalog"]["models"][1]["id"] = json!("shared");
    }
    let second = routes.get_mut("second").unwrap();
    second["catalog_wait"] = json!(true);
    second["catalog_marker"] = json!(marker);
    second["catalog_release"] = json!(release);
    let server = launch(baseline.clone(), root.path(), cwd.path()).await;
    let original = std::fs::read(root.path().join("agent.json")).unwrap();
    let local: ConfigSummary = serde_json::from_value(server.local_config_summary().await).unwrap();
    assert_eq!(
        local
            .model_options
            .iter()
            .map(|option| (option.provider.as_str(), option.name.as_str()))
            .collect::<Vec<_>>(),
        [("first", "first-default"), ("second", "second-default")]
    );
    assert!(!marker.exists());

    std::fs::write(release, "ready").unwrap();
    let discovered: ConfigSummary = serde_json::from_value(server.config_summary().await).unwrap();
    assert!(marker.exists());
    assert_eq!(
        discovered
            .model_options
            .iter()
            .filter(|option| option.name == "shared")
            .map(|option| option.provider.as_str())
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
    let settings = server.session_settings().await;
    let SessionSettingControl::Select { options, .. } = &settings
        .iter()
        .find(|setting| setting.id == "model")
        .unwrap()
        .control
    else {
        panic!("model setting must be a selector");
    };
    assert_eq!(
        options
            .iter()
            .map(|option| option.value.as_str())
            .collect::<Vec<_>>(),
        ["first-default", "shared"],
        "the string selector remains scoped to its current provider"
    );

    let setting = |value| SessionSettingUpdate {
        id: "model".into(),
        value,
    };
    server
        .set_session_setting(setting(json!("shared")))
        .await
        .unwrap();
    assert_eq!(
        server.runtime.model_ref().await,
        Some(ModelRef::new("first", "shared"))
    );
    assert_eq!(
        server.runtime.reasoning().await.effort.as_deref(),
        Some("low")
    );
    server
        .set_session_setting(setting(json!({"provider": "second", "model": "shared"})))
        .await
        .unwrap();
    assert_eq!(
        server.runtime.model_ref().await,
        Some(ModelRef::new("second", "shared"))
    );
    assert_eq!(server.runtime.reasoning().await, ReasoningConfig::default());
    assert_eq!(
        std::fs::read(root.path().join("agent.json")).unwrap(),
        original
    );
    let directory = server.session_dir_path().unwrap();
    server.shutdown().await;
    drop(server);
    let resumed = AgentAppServer::launch_resumed(
        baseline,
        cwd.path().into(),
        Some(&root.path().join("agent.json")),
        directory,
    )
    .await
    .unwrap();
    assert_eq!(
        resumed.runtime.model_ref().await,
        Some(ModelRef::new("second", "shared"))
    );
    resumed.shutdown().await;
}

#[tokio::test]
async fn no_catalog_uses_all_aliases_capability_metadata_for_the_same_physical_model() {
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let mut baseline = config();
    let mut budget = baseline.providers["main"].clone();
    budget.reasoning_efforts = vec!["low".into()];
    baseline.providers.insert("budget".into(), budget);
    baseline
        .providers
        .get_mut("main")
        .unwrap()
        .reasoning_efforts = vec!["high".into()];
    let settings = baseline
        .module_config
        .get_mut("model")
        .unwrap()
        .get_mut("first")
        .unwrap();
    settings["features"] = json!([]);
    settings.as_object_mut().unwrap().remove("catalog");
    let server = launch(baseline, root.path(), cwd.path()).await;
    let model = ModelRef::new("first", "first-default");
    for effort in [Some("high"), Some("low"), None] {
        server
            .apply_model_configuration(
                model.clone(),
                ReasoningConfig::new(effort.map(str::to_owned), false),
                true,
            )
            .await
            .unwrap();
    }
    assert!(
        server
            .apply_model_configuration(
                model,
                ReasoningConfig::new(Some("unsupported".into()), false),
                true
            )
            .await
            .is_err()
    );
    assert_eq!(server.runtime.reasoning().await.effort, None);
    server.shutdown().await;
}

#[tokio::test]
async fn model_admission_shares_catalog_but_owned_consumers_cannot_edit_it() {
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let server = launch(config(), root.path(), cwd.path()).await;
    let snapshot = server.runtime.snapshot().await;
    let registry = &snapshot.registry;
    let refreshed = registry.model_catalog().await.unwrap().unwrap();
    let cached = registry.last_shared_model_catalog("first").unwrap();
    assert!(Arc::ptr_eq(&refreshed, &cached));
    // A missing row forces the interactive lookup, not the initial cache shortcut.
    let choice = registry
        .model_catalog_for_choice("first", false, |_| false)
        .await
        .unwrap()
        .unwrap();
    assert!(Arc::ptr_eq(&cached, &choice));

    let mut owned = server.runtime.model_catalog().await.unwrap().unwrap();
    owned.models.clear();
    let current = registry.last_shared_model_catalog("first").unwrap();
    assert_eq!(current.models, cached.models);
    server.shutdown().await;
}

#[tokio::test]
async fn refreshed_catalog_revalidates_admitted_effort_on_the_same_runtime() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let catalog_path = root.path().join("catalog.json");
    let staged_catalog = root.path().join("staged-catalog.json");
    let mut baseline = config();
    let first = baseline
        .module_config
        .get_mut("model")
        .unwrap()
        .get_mut("first")
        .unwrap();
    let mut catalog = first["catalog"].clone();
    first["catalog_path"] = json!(catalog_path);
    std::fs::write(&catalog_path, catalog.to_string()).unwrap();

    let server = launch(baseline, root.path(), cwd.path()).await;
    let admitted = server.runtime.configuration_view().await;
    let registry = &admitted.runtime.registry;
    registry.model_catalog().await.unwrap().unwrap();
    let (_, witness) = registry
        .admit_cached_model_choice("first", |catalog| {
            let model = catalog
                .models
                .iter()
                .find(|row| row.id == "first-default")?;
            model
                .reasoning_efforts
                .iter()
                .any(|effort| effort == "high")
                .then_some(())
        })
        .expect("positive cache witness");
    assert!(registry.choice_catalog_is_current("first", &witness));

    catalog["models"][0]["reasoning_efforts"] = json!(["low"]);
    std::fs::write(&staged_catalog, catalog.to_string()).unwrap();
    std::fs::rename(&staged_catalog, &catalog_path).unwrap();
    let refreshed = registry.model_catalog().await.unwrap().unwrap();
    assert_eq!(refreshed.models[0].reasoning_efforts, ["low"]);
    assert!(!registry.choice_catalog_is_current("first", &witness));
    let current = server.runtime.configuration_view().await;
    assert!(Arc::ptr_eq(&current.runtime, &admitted.runtime));
    assert_eq!(current.model_ref, admitted.model_ref);
    assert_eq!(current.reasoning, admitted.reasoning);
    let commits = AtomicUsize::new(0);
    let commit = |_, _, _| {
        commits.fetch_add(1, Ordering::SeqCst);
        async { Ok(()) }
    };
    let rejected = server
        .runtime
        .set_admitted_reasoning_effort_with_commit("high".into(), &admitted, Some(&witness), commit)
        .await
        .expect_err("the newer catalog no longer admits high");
    assert!(
        rejected
            .to_string()
            .contains("unsupported reasoning effort")
    );
    assert_eq!(commits.load(Ordering::SeqCst), 0);
    assert_eq!(server.runtime.reasoning().await, admitted.reasoning);

    // Changing cache identity alone is not a conflict when the fresh catalog
    // still admits the same effort. Exercise the ordinary fallback, not a new witness.
    catalog["models"][0]["reasoning_efforts"] = json!(["low", "high"]);
    catalog["models"][0]["display_name"] = json!("refreshed label");
    std::fs::write(&staged_catalog, catalog.to_string()).unwrap();
    std::fs::rename(&staged_catalog, &catalog_path).unwrap();
    let refreshed = registry.model_catalog().await.unwrap().unwrap();
    assert_eq!(refreshed.models[0].reasoning_efforts, ["low", "high"]);
    assert!(!registry.choice_catalog_is_current("first", &witness));
    server
        .runtime
        .set_admitted_reasoning_effort_with_commit("high".into(), &admitted, Some(&witness), commit)
        .await
        .expect("changed catalog now admits high");
    assert_eq!(commits.load(Ordering::SeqCst), 1);
    assert_eq!(
        server.runtime.reasoning().await.effort.as_deref(),
        Some("high")
    );
    server.shutdown().await;
}

#[tokio::test]
async fn exact_configuration_rebinds_provider_and_preserves_source_and_permission() {
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let baseline = config();
    let server = launch(baseline.clone(), root.path(), cwd.path()).await;
    let original = std::fs::read(root.path().join("agent.json")).unwrap();
    server
        .set_permission_mode(PermissionMode::Auto)
        .await
        .unwrap();
    server
        .apply_model_configuration(ModelRef::new("second", "second-other"), reasoning(), false)
        .await
        .unwrap();
    assert_eq!(
        server.runtime.model_ref().await,
        Some(ModelRef::new("second", "second-other"))
    );
    assert_eq!(server.runtime.reasoning().await, reasoning());
    assert_eq!(server.permission_mode().await, PermissionMode::Auto);
    let snapshot = server.runtime.snapshot().await;
    assert_eq!(
        snapshot.registry.model_config.as_ref().unwrap().provider,
        "second"
    );
    assert!(!snapshot.registry.model_config.as_ref().unwrap().stream);
    assert_eq!(
        snapshot
            .registry
            .model_capabilities(&ModelRef::new("second", "second-other"))
            .unwrap()
            .unwrap()
            .max_input_tokens,
        Some(222)
    );
    assert!(
        server
            .runtime
            .model_catalog()
            .await
            .unwrap()
            .unwrap()
            .models
            .iter()
            .all(|entry| entry.id.starts_with("second-"))
    );
    assert_eq!(
        serde_json::to_value(server.authored_profile().await.as_ref()).unwrap(),
        serde_json::to_value(baseline).unwrap()
    );
    assert_eq!(
        std::fs::read(root.path().join("agent.json")).unwrap(),
        original
    );
    assert!(last_files(root.path()).is_empty());
    server.shutdown().await;
}

#[tokio::test]
async fn scoped_choice_survives_cold_resume_without_changing_another_new_session_default() {
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let baseline = config();
    let server = launch(baseline.clone(), root.path(), cwd.path()).await;
    server.set_model_name("first-other".into()).await.unwrap();
    let defaults = last_files(root.path());
    assert_eq!(defaults.len(), 1);
    server
        .apply_model_configuration(ModelRef::new("second", "second-other"), reasoning(), false)
        .await
        .unwrap();
    server
        .set_model_name("second-default".into())
        .await
        .unwrap();
    server
        .set_reasoning_effort(Some("low".into()))
        .await
        .unwrap();
    assert_eq!(last_files(root.path()), defaults);
    let directory = server.session_dir_path().unwrap();
    server.shutdown().await;
    drop(server);
    let resumed = AgentAppServer::launch_resumed(
        baseline.clone(),
        cwd.path().into(),
        Some(&root.path().join("agent.json")),
        directory,
    )
    .await
    .unwrap();
    assert_eq!(
        resumed.runtime.model_ref().await,
        Some(ModelRef::new("second", "second-default"))
    );
    assert_eq!(
        resumed.runtime.reasoning().await.effort.as_deref(),
        Some("low")
    );
    assert_eq!(resumed.runtime.reasoning().await.budget_tokens, Some(73));
    assert!(
        !resumed
            .runtime
            .snapshot()
            .await
            .registry
            .model_config
            .as_ref()
            .unwrap()
            .stream
    );
    resumed.shutdown().await;
    drop(resumed);
    let fresh = launch(baseline, root.path(), cwd.path()).await;
    assert_eq!(
        fresh.runtime.model_ref().await,
        Some(ModelRef::new("first", "first-other"))
    );
    assert_eq!(last_files(root.path()), defaults);
    fresh.shutdown().await;
}

#[tokio::test]
async fn restore_scoped_picker_default_as_preference_not_an_exact_request() {
    use crate::domain::new_thread_id;
    use crate::model_standard::{CanonicalMessage, MessageRole};
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let mut baseline = config();
    let worker = baseline
        .module_config
        .get_mut("model")
        .unwrap()
        .get_mut("second")
        .unwrap();
    let mut other = worker["descriptor"].clone();
    other["capabilities"]["supports_reasoning_config"] = json!(false);
    worker["descriptors"] = json!({"second-default":worker["descriptor"], "second-other":other});

    let server = launch(baseline.clone(), root.path(), cwd.path()).await;
    let model = ModelRef::new("second", "second-other");
    select(&server, ModelRef::new("second", "second-default"))
        .await
        .unwrap();
    select(&server, model.clone()).await.unwrap();
    let effort = ReasoningConfig::new(Some("low".into()), false);
    assert_eq!(server.runtime.reasoning().await, effort);
    assert!(
        server
            .apply_model_configuration(model.clone(), effort.clone(), true)
            .await
            .is_err()
    );
    let dir = server.session_dir_path().unwrap();
    let stored = server.runtime.session_store().unwrap();
    let messages = [CanonicalMessage::text(MessageRole::User, "durable message")];
    stored
        .append_history(new_thread_id(), None, &messages)
        .await
        .unwrap();
    let before = stored.read_metadata_document(FILE).await.unwrap().unwrap();
    server.shutdown().await;
    drop(server);

    let resumed = AgentAppServer::launch_resumed(
        baseline.clone(),
        cwd.path().into(),
        Some(&root.path().join("agent.json")),
        dir,
    )
    .await
    .unwrap();
    assert_eq!(resumed.runtime.model_ref().await, Some(model));
    assert_eq!(resumed.runtime.reasoning().await, effort);
    let store = resumed.runtime.session_store().unwrap();
    assert_eq!(store.load_messages().unwrap(), messages);
    let after = store.read_metadata_document(FILE).await.unwrap().unwrap();
    assert_eq!(before.value, after.value);
    assert_eq!(before.etag, after.etag);
    resumed.shutdown().await;
    drop(resumed);
    // A new chat is not a recovery path for a rejected profile default.
    let fresh = launch(baseline, root.path(), cwd.path()).await;
    assert_eq!(
        fresh.runtime.model_ref().await,
        Some(ModelRef::new("first", "first-default"))
    );
    assert!(
        fresh
            .runtime
            .session_store()
            .unwrap()
            .read_metadata_document(FILE)
            .await
            .unwrap()
            .is_none()
    );
    fresh.shutdown().await;
}

#[tokio::test]
async fn resume_restores_scoped_model_while_catalog_is_unavailable() {
    use crate::domain::{BehaviorModeDefinition, new_thread_id};
    use crate::model_standard::{CanonicalMessage, MessageRole};

    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let marker = root.path().join("catalog-started");
    let release = root.path().join("catalog-release");
    let mut baseline = config();
    baseline.modes.insert(
        "quiet".into(),
        BehaviorModeDefinition {
            permission_mode: Some(PermissionMode::Plan),
            ..Default::default()
        },
    );
    let second = baseline
        .module_config
        .get_mut("model")
        .unwrap()
        .get_mut("second")
        .unwrap();
    second["catalog_wait"] = json!(true);
    second["catalog_marker"] = json!(marker);
    second["catalog_release"] = json!(release);
    std::fs::write(&release, "ready").unwrap();

    let server = launch(baseline.clone(), root.path(), cwd.path()).await;
    let model = ModelRef::new("second", "second-other");
    select(&server, model.clone()).await.unwrap();
    server.set_behavior_mode("quiet".into()).await.unwrap();
    assert!(marker.exists());
    let reasoning = server.runtime.reasoning().await;
    let directory = server.session_dir_path().unwrap();
    server
        .runtime
        .session_store()
        .unwrap()
        .append_history(
            new_thread_id(),
            None,
            &[CanonicalMessage::text(MessageRole::User, "saved message")],
        )
        .await
        .unwrap();
    server.shutdown().await;
    drop(server);
    std::fs::remove_file(&marker).unwrap();
    std::fs::remove_file(&release).unwrap();

    let resumed = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        AgentAppServer::launch_resumed(
            baseline,
            cwd.path().into(),
            Some(&root.path().join("agent.json")),
            directory,
        ),
    )
    .await
    .expect("resume does not wait for the catalog")
    .unwrap();
    assert!(!marker.exists());
    assert_eq!(resumed.permission_mode().await, PermissionMode::Plan);
    assert_eq!(resumed.runtime.model_ref().await, Some(model));
    assert_eq!(resumed.runtime.reasoning().await, reasoning);
    resumed.shutdown().await;
}

#[tokio::test]
async fn disabled_connection_does_not_block_history_or_override_a_later_choice() {
    use crate::domain::{BehaviorModeDefinition, new_thread_id};
    use crate::model_standard::{CanonicalMessage, MessageRole};

    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let path = root.path().join("agent.json");
    let mut baseline = config();
    baseline.modes.insert(
        "quiet".into(),
        BehaviorModeDefinition {
            permission_mode: Some(PermissionMode::Plan),
            ..Default::default()
        },
    );
    let server = launch(baseline.clone(), root.path(), cwd.path()).await;
    let scoped = ModelRef::new("second", "second-other");
    select(&server, scoped.clone()).await.unwrap();
    server.set_behavior_mode("quiet".into()).await.unwrap();
    let dir = server.session_dir_path().unwrap();
    let store = server.runtime.session_store().unwrap();
    store
        .append_history(
            new_thread_id(),
            None,
            &[CanonicalMessage::text(MessageRole::User, "before disable")],
        )
        .await
        .unwrap();
    let saved = store.read_metadata_document(FILE).await.unwrap().unwrap();
    server.shutdown().await;
    drop(server);

    let mut disabled = baseline.clone();
    disabled.disabled_model_connections.insert("second".into());
    let resumed = AgentAppServer::launch_resumed(
        disabled.clone(),
        cwd.path().into(),
        Some(&path),
        dir.clone(),
    )
    .await
    .unwrap();
    assert_eq!(
        resumed.transcript().await.unwrap()[0].text,
        "before disable"
    );
    assert_eq!(resumed.permission_mode().await, PermissionMode::Plan);
    assert_eq!(
        resumed.runtime.model_ref().await,
        Some(ModelRef::new("first", "first-default"))
    );
    assert!(matches!(
        stored(&resumed, &disabled).await.unwrap(),
        Stored::Disabled(_)
    ));
    assert!(select(&resumed, scoped).await.is_err());
    let after = resumed
        .runtime
        .session_store()
        .unwrap()
        .read_metadata_document(FILE)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved.etag, after.etag);
    // An explicit new selection must win even if the old provider comes back.
    resumed.set_model_name("first-other".into()).await.unwrap();
    resumed.shutdown().await;
    drop(resumed);
    let reopened = AgentAppServer::launch_resumed(baseline, cwd.path().into(), Some(&path), dir)
        .await
        .unwrap();
    assert_eq!(
        reopened.runtime.model_ref().await,
        Some(ModelRef::new("first", "first-other"))
    );
    reopened.shutdown().await;
}

#[tokio::test]
async fn cold_resume_falls_back_when_catalog_already_reports_scoped_model_missing() {
    cold_resume_after_catalog_removal(false).await;
}

#[tokio::test]
async fn cold_resume_checks_catalog_when_describe_rejects_scoped_model() {
    cold_resume_after_catalog_removal(true).await;
}

async fn cold_resume_after_catalog_removal(describe_from_catalog: bool) {
    use crate::domain::{BehaviorModeDefinition, new_thread_id};
    use crate::model_standard::{CanonicalMessage, MessageRole};

    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let catalog_path = root.path().join("catalog.json");
    let mut baseline = config();
    baseline.modes.insert(
        "quiet".into(),
        BehaviorModeDefinition {
            permission_mode: Some(PermissionMode::Plan),
            ..Default::default()
        },
    );
    let second = baseline
        .module_config
        .get_mut("model")
        .unwrap()
        .get_mut("second")
        .unwrap();
    let mut catalog = second["catalog"].clone();
    second["catalog_path"] = json!(catalog_path);
    second["describe_from_catalog"] = json!(describe_from_catalog);
    std::fs::write(&catalog_path, catalog.to_string()).unwrap();

    let server = launch(baseline.clone(), root.path(), cwd.path()).await;
    server.set_model_name("first-other".into()).await.unwrap();
    let scoped = ModelRef::new("second", "second-other");
    select(&server, scoped.clone()).await.unwrap();
    let defaults = last_files(root.path());
    assert_eq!(defaults.len(), 1);
    server.set_behavior_mode("quiet".into()).await.unwrap();
    let directory = server.session_dir_path().unwrap();
    server
        .runtime
        .session_store()
        .unwrap()
        .append_history(
            new_thread_id(),
            None,
            &[CanonicalMessage::text(MessageRole::User, "saved message")],
        )
        .await
        .unwrap();
    catalog["models"].as_array_mut().unwrap().pop().unwrap();
    std::fs::write(&catalog_path, catalog.to_string()).unwrap();
    if !describe_from_catalog {
        server.runtime.model_catalog().await.unwrap();
    }
    server.shutdown().await;
    drop(server);

    let resumed = AgentAppServer::launch_resumed(
        baseline,
        cwd.path().into(),
        Some(&root.path().join("agent.json")),
        directory,
    )
    .await
    .unwrap();
    assert_eq!(resumed.transcript().await.unwrap()[0].text, "saved message");
    assert_eq!(resumed.permission_mode().await, PermissionMode::Plan);
    let expected_model = Some(ModelRef::new("first", "first-other"));
    assert_eq!(resumed.runtime.model_ref().await, expected_model);
    let error = select(&resumed, scoped).await.unwrap_err();
    if describe_from_catalog {
        let failure = error.downcast_ref::<ProcessInvocationError>().unwrap();
        assert_eq!(failure.method(), PROCESS_MODEL_DESCRIBE_METHOD);
    } else {
        assert!(error.is::<ModelAbsentFromCatalog>(), "{error:#}");
    }
    assert_eq!(resumed.runtime.model_ref().await, expected_model);
    assert!(
        resumed
            .runtime
            .session_store()
            .unwrap()
            .read_metadata_document(FILE)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(last_files(root.path()), defaults);
    resumed.shutdown().await;
}

#[tokio::test]
async fn unsupported_model_effort_and_route_leave_the_current_configuration_unchanged() {
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let server = launch(config(), root.path(), cwd.path()).await;
    let epoch = server.runtime.snapshot().await.epoch;
    let before = server.runtime.model_ref().await;
    let reasoning_before = server.runtime.reasoning().await;
    for (model, reasoning) in [
        (ModelRef::new("unknown", "unknown"), reasoning()),
        (ModelRef::new("second", "missing"), reasoning()),
        (
            ModelRef::new("second", "second-default"),
            ReasoningConfig::new(Some("ultra".into()), true),
        ),
    ] {
        assert!(
            server
                .apply_model_configuration(model, reasoning, true)
                .await
                .is_err()
        );
        assert_eq!(server.runtime.snapshot().await.epoch, epoch);
        assert_eq!(server.runtime.model_ref().await, before);
        assert_eq!(server.runtime.reasoning().await, reasoning_before);
    }
    assert!(
        server
            .runtime
            .session_store()
            .unwrap()
            .read_metadata_document(FILE)
            .await
            .unwrap()
            .is_none()
    );
    assert!(last_files(root.path()).is_empty());
    server.close_idle_runs().await.unwrap();
    assert!(
        server
            .apply_model_configuration(ModelRef::new("second", "second-other"), reasoning(), false)
            .await
            .is_err()
    );
    server.shutdown().await;
}

#[tokio::test]
async fn profile_refresh_keeps_scoped_binding_until_its_source_route_is_changed() {
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let mut baseline = config();
    let server = launch(baseline.clone(), root.path(), cwd.path()).await;
    server
        .apply_model_configuration(ModelRef::new("second", "second-other"), reasoning(), false)
        .await
        .unwrap();
    baseline.runtime.context_timeout_ms += 1;
    let assembly = server
        .prepare_assembly(baseline.clone().into())
        .await
        .unwrap();
    server
        .publish_profile(assembly, None, || async { Ok(()) })
        .await
        .unwrap();
    assert_eq!(
        server.runtime.model_ref().await,
        Some(ModelRef::new("second", "second-other"))
    );
    assert_eq!(
        server
            .runtime
            .snapshot()
            .await
            .registry
            .model_config
            .as_ref()
            .unwrap()
            .provider,
        "second"
    );
    baseline.providers.get_mut("main").unwrap().model = "first-other".into();
    let assembly = server
        .prepare_assembly(baseline.clone().into())
        .await
        .unwrap();
    server
        .publish_profile(assembly, None, || async { Ok(()) })
        .await
        .unwrap();
    assert_eq!(
        server.runtime.model_ref().await,
        Some(ModelRef::new("first", "first-other"))
    );
    assert_eq!(
        server
            .runtime
            .snapshot()
            .await
            .registry
            .model_config
            .as_ref()
            .unwrap()
            .provider,
        "first"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn builder_model_definitions_remain_saved_when_session_uses_another_route() {
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let baseline = config();
    let server = launch(baseline.clone(), root.path(), cwd.path()).await;
    server
        .apply_model_configuration(ModelRef::new("second", "second-other"), reasoning(), false)
        .await
        .unwrap();
    let snapshot = server.config_builder_snapshot().await;
    assert_eq!(snapshot.model.as_deref(), Some("main"));
    assert_eq!(snapshot.models["main"].model, "first-default");
    assert_eq!(
        snapshot.models["main"].reasoning,
        baseline.providers["main"].reasoning
    );
    assert_eq!(snapshot.models["cheap"].model, "second-default");
    assert!(
        snapshot
            .model_modules
            .iter()
            .find(|module| module.id == "first")
            .unwrap()
            .active
    );
    assert!(
        !snapshot
            .model_modules
            .iter()
            .find(|module| module.id == "second")
            .unwrap()
            .active
    );
    assert_eq!(snapshot.module_config, baseline.module_config);
    assert_eq!(
        server.runtime.model_ref().await.unwrap(),
        ModelRef::new("second", "second-other")
    );
    server.shutdown().await;
}

#[test]
fn component_icon_does_not_invalidate_scoped_model_binding() {
    let mut config = config();
    let selected = ModelRef::new("second", "second-other");
    let before = binding(&config, &selected).unwrap();
    let component = config.components.get_mut("model-worker").unwrap();
    let mut source = serde_json::to_value(&*component).unwrap();
    source["icon"] = json!("assets/model.svg");
    *component = serde_json::from_value(source).unwrap();
    assert_eq!(binding(&config, &selected).unwrap(), before);
}

#[tokio::test]
async fn scoped_model_admission_accepts_equal_republish_but_rejects_changed_profile() {
    let root = tempfile::tempdir().unwrap();
    let server = launch(config(), root.path(), root.path()).await;
    let profile = server.authored_profile().await;
    let model = ModelRef::new("first", "first-other");
    let selected = Configuration {
        binding: binding(&profile, &model).unwrap(),
        model: model.clone(),
        reasoning: reasoning(),
        stream: true,
        interactive: false,
    };

    // A caller may have chosen the model against a previous but identical
    // profile, e.g. the profile was reloaded during dispatch.
    server.runtime.edit_authored_for_test(|_| {}).await;
    assert!(!Arc::ptr_eq(&server.authored_profile().await, &profile));
    apply(&server, &profile, &selected, true, Admission::Exact)
        .await
        .unwrap();
    assert_eq!(server.runtime.model_ref().await, Some(model));
    let store = server.runtime.session_store().unwrap();
    let before = store.read_metadata_document(FILE).await.unwrap().unwrap();
    let epoch = server.runtime.snapshot().await.epoch;

    // Change a field unrelated to model routing: the full stale-profile
    // check, not just the model binding, must still veto this transition.
    let mut changed = profile.as_ref().clone();
    changed.permissions.mode = PermissionMode::Plan;
    server
        .runtime
        .edit_authored_for_test(|current| *current = changed)
        .await;
    let mut stale = selected;
    stale.model.model = "first-default".into();
    let error = apply(&server, &profile, &stale, true, Admission::Exact)
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("profile changed during model configuration"),
        "{error:#}"
    );
    assert_eq!(
        server.runtime.model_ref().await.unwrap().model,
        "first-other"
    );
    assert_eq!(server.runtime.snapshot().await.epoch, epoch);
    let after = store.read_metadata_document(FILE).await.unwrap().unwrap();
    assert_eq!(after.etag, before.etag);
    assert_eq!(after.value, before.value);
    server.shutdown().await;
}

#[tokio::test]
async fn mixed_catalog_keeps_preset_choices_only_for_missing_levels() {
    use proteus_contracts::app_protocol::config::ConfigSummary;
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let mut baseline = config();
    baseline
        .providers
        .get_mut("cheap")
        .unwrap()
        .reasoning_efforts = vec!["medium".into(), "high".into(), "max".into()];
    let entry = &mut baseline
        .module_config
        .get_mut("model")
        .unwrap()
        .get_mut("second")
        .unwrap()["catalog"]["models"][0];
    entry["reasoning_efforts"] = json!([]);
    entry["default_reasoning_effort"] = serde_json::Value::Null;
    let server = launch(baseline, root.path(), cwd.path()).await;
    let full: ConfigSummary = serde_json::from_value(server.config_summary().await).unwrap();
    let choices = |id: &str| {
        &full
            .model_options
            .iter()
            .find(|row| row.name == id)
            .unwrap()
            .reasoning_efforts
    };
    assert_eq!(choices("second-default"), &["medium", "high", "max"]);
    assert_eq!(choices("second-other"), &["low", "high"]);
    assert_eq!(choices("first-default"), &["low", "high"]);
    server.shutdown().await;
}

#[tokio::test]
async fn id_only_provider_keeps_the_configured_effort_when_selected_from_the_picker() {
    use proteus_contracts::app_protocol::config::ConfigSummary;
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let mut baseline = config();
    let second = baseline
        .module_config
        .get_mut("model")
        .unwrap()
        .get_mut("second")
        .unwrap();
    for entry in second["catalog"]["models"].as_array_mut().unwrap() {
        entry["reasoning_efforts"] = json!([]);
        entry["default_reasoning_effort"] = serde_json::Value::Null;
    }
    let server = launch(baseline, root.path(), cwd.path()).await;
    let full: ConfigSummary = serde_json::from_value(server.config_summary().await).unwrap();
    let lookup = |id: &str| {
        full.model_options
            .iter()
            .find(|row| row.provider == "second" && row.name == id)
            .unwrap()
    };
    assert_eq!(lookup("second-default").reasoning_efforts, ["high"]);
    assert!(lookup("second-other").reasoning_efforts.is_empty());
    select(&server, ModelRef::new("second", "second-default"))
        .await
        .unwrap();
    assert_eq!(
        server.runtime.reasoning().await.effort.as_deref(),
        Some("high")
    );
    select(&server, ModelRef::new("second", "second-other"))
        .await
        .unwrap();
    assert!(server.runtime.reasoning().await.effort.is_none());
    server.shutdown().await;
}

#[tokio::test]
async fn active_reasoning_follows_the_descriptor_without_erasing_preferences() {
    use proteus_contracts::app_protocol::{
        config::{ConfigReasoning, ConfigSummary},
        settings::SessionSettingUpdate,
    };
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let mut profile = config();
    let first = profile
        .module_config
        .get_mut("model")
        .unwrap()
        .get_mut("first")
        .unwrap();
    let mut unsupported = first["descriptor"].clone();
    unsupported["capabilities"]["supports_reasoning_config"] = json!(false);
    first["descriptors"] = json!({
        "first-default": first["descriptor"], "first-other": unsupported
    });
    let server = launch(profile, root.path(), cwd.path()).await;
    let select_name = |name: &str| SessionSettingUpdate {
        id: "model".into(),
        value: json!(name),
    };
    server
        .set_reasoning_effort(Some("high".into()))
        .await
        .unwrap();
    server
        .set_session_setting(select_name("first-other"))
        .await
        .unwrap();
    // An older client can still save the preference, but this model ignores it.
    server
        .set_reasoning_effort(Some("high".into()))
        .await
        .unwrap();
    let before = last_files(root.path());
    for summary in [
        server.local_config_summary().await,
        server.config_summary().await,
    ] {
        let summary: ConfigSummary = serde_json::from_value(summary).unwrap();
        assert_eq!(summary.reasoning, ConfigReasoning::default());
        assert!(
            !summary
                .session_settings
                .iter()
                .any(|row| row.id == "reasoning_effort")
        );
        let row = summary
            .model_options
            .iter()
            .find(|row| row.name == "first-other")
            .unwrap();
        assert!(row.reasoning_efforts.is_empty());
        assert!(row.default_reasoning_effort.is_none());
    }
    assert!(
        !server
            .session_settings()
            .await
            .iter()
            .any(|s| s.id == "reasoning_effort")
    );
    assert_eq!(
        server.runtime.reasoning().await.effort.as_deref(),
        Some("high")
    );
    assert_eq!(before, last_files(root.path()));
    server
        .set_session_setting(select_name("first-default"))
        .await
        .unwrap();
    let back = server.config_summary().await;
    assert_eq!(back["reasoning"]["effort"], "high");
    assert_eq!(back["reasoning"]["effort_options"], json!(["low", "high"]));
    server.shutdown().await;
}

#[tokio::test]
async fn cold_name_stays_bound_to_the_provider_that_listed_it() {
    use proteus_contracts::app_protocol::settings::SessionSettingUpdate;
    use tokio::time::{Duration, sleep, timeout};
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let marker = root.path().join("started");
    let release = root.path().join("ready");
    let mut baseline = config();
    let routes = baseline.module_config.get_mut("model").unwrap();
    for provider in ["first", "second"] {
        routes.get_mut(provider).unwrap()["catalog"]["models"][1]["id"] = json!("shared");
    }
    let first = routes.get_mut("first").unwrap();
    first["catalog_wait"] = json!(true);
    first["catalog_marker"] = json!(marker);
    first["catalog_release"] = json!(release);
    let server = launch(baseline, root.path(), cwd.path()).await;
    let late = server.set_session_setting(SessionSettingUpdate {
        id: "model".into(),
        value: json!("shared"),
    });
    tokio::pin!(late);
    tokio::select! {
        result = &mut late => panic!("selection finished before discovery: {result:?}"),
        wait = timeout(Duration::from_secs(5), async {
            while !marker.exists() {
                sleep(Duration::from_millis(2)).await;
            }
        }) => wait.unwrap(),
    }
    // Do not poll the pending name again until the new route is committed.
    std::fs::write(release, "ready").unwrap();
    let new = ModelRef::new("second", "second-default");
    select(&server, new.clone()).await.unwrap();
    assert_eq!(
        late.await.unwrap_err().to_string(),
        "model provider changed during selection; retry selection"
    );
    assert_eq!(server.runtime.model_ref().await, Some(new));
    server.shutdown().await;
}

#[tokio::test]
async fn connection_without_presets_discovers_selects_and_restores_a_catalog_model() {
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let mut baseline = config();
    baseline.providers.remove("cheap");
    let server = launch(baseline.clone(), root.path(), cwd.path()).await;
    let local = server.local_config_summary().await;
    assert!(
        local["model_options"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["provider"] != "second")
    );
    let full = server.config_summary().await;
    let names = full["model_options"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["provider"] == "second")
        .map(|row| row["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(names, ["second-default", "second-other"]);
    for provider in ["second", "unknown"] {
        assert!(
            select(&server, ModelRef::new(provider, "absent"))
                .await
                .is_err()
        );
    }
    assert_eq!(
        server.runtime.model_ref().await,
        Some(ModelRef::new("first", "first-default"))
    );
    let target = ModelRef::new("second", "second-other");
    select(&server, target.clone()).await.unwrap();
    assert_eq!(server.runtime.model_ref().await, Some(target.clone()));
    assert_eq!(
        server.authored_profile().await.providers,
        baseline.providers
    );
    let dir = server.session_dir_path().unwrap();
    server.shutdown().await;
    drop(server);
    let resumed = AgentAppServer::launch_resumed(
        baseline,
        cwd.path().into(),
        Some(&root.path().join("agent.json")),
        dir,
    )
    .await
    .unwrap();
    assert_eq!(resumed.runtime.model_ref().await, Some(target));
    resumed.shutdown().await;
}

#[tokio::test]
async fn catalog_switch_preserves_the_providers_original_preset() {
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let mut baseline = config();
    let preset = baseline.providers.remove("cheap").unwrap();
    baseline.providers.insert("session-model".into(), preset);
    let server = launch(baseline, root.path(), cwd.path()).await;
    let target = ModelRef::new("second", "second-other");
    select(&server, target.clone()).await.unwrap();
    assert_eq!(server.runtime.model_ref().await, Some(target));
    let preset = ModelRef::new("second", "second-default");
    select(&server, preset.clone()).await.unwrap();
    assert_eq!(server.runtime.model_ref().await, Some(preset));
    assert_eq!(
        server.runtime.reasoning().await.effort.as_deref(),
        Some("high")
    );
    server.shutdown().await;
}
