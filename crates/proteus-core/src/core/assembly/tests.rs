use std::path::PathBuf;

use serde_json::json;

use super::*;
use crate::{core::ModuleCatalog, domain::ModuleKind};

#[test]
fn session_storage_is_optional_and_selected_by_exact_process_export() {
    let cwd = tempfile::tempdir().unwrap();
    let mut config = crate::test_model::config();
    config.modules.session_storage = None;
    assert!(
        ModuleCatalog::selected_session_storage(&config, cwd.path())
            .unwrap()
            .is_none()
    );
    config.modules.session_storage = Some("history-backend".into());
    config.components.insert(
        "storage-worker".into(),
        serde_json::from_value(json!({
            "command":"deliberately-missing-storage-plan-worker",
            "exports":{"session_storage":{"history-backend":{}}}
        }))
        .unwrap(),
    );
    let catalog = ModuleCatalog::from_config(&config).unwrap();
    let plan =
        AssemblyPlan::resolve(config.clone(), None, cwd.path().to_owned(), &catalog).unwrap();
    assert!(plan.is_valid());
    let slot = plan
        .slots
        .iter()
        .find(|slot| slot.id == "session_storage")
        .unwrap();
    assert!(!slot.required);
    assert_eq!(slot.module_id.as_deref(), Some("history-backend"));
    let export = plan
        .components
        .iter()
        .find(|component| component.id == "storage-worker")
        .unwrap()
        .exports
        .first()
        .unwrap();
    assert_eq!(export.contract_version, "v2");
    assert_eq!(
        export.composition,
        crate::contracts::ProcessModuleComposition::SelectOne
    );
    assert_eq!(export.module_methods, ["execute"]);
    assert!(export.host_methods.is_empty());
    // The declaration-only plan above succeeds without launching the missing
    // worker. Building the selected service performs its ordinary handshake.
    config.modules.session_storage = Some("unregistered-storage".into());
    assert!(ModuleCatalog::selected_session_storage(&config, cwd.path()).is_err());
}

fn process_search_config(command: &str) -> AppConfig {
    let mut config = crate::test_model::config();
    config
        .module_config
        .entry("model".into())
        .or_default()
        .insert(
            "fake".into(),
            json!({"implementation": "fake", "api_key": "private-provider-secret"}),
        );
    config.modules.context = Some("external-search".to_owned());
    config.components.insert(
        "search-worker".to_owned(),
        serde_json::from_value(json!({
            "command": command,
            "args": ["private-component-arg"],
            "env": {"PRIVATE_PLAN_TEST": "must-not-be-serialized"},
            "exports": {
                "context": {
                    "external-search": {"timeout_ms": 1000}
                }
            }
        }))
        .expect("component config"),
    );
    config
}

#[test]
fn plan_resolves_exact_component_export_without_starting_it() {
    let configs = tempfile::tempdir().expect("config dir");
    for name in ["20-model.json", "10-runtime.toml", "notes.md"] {
        std::fs::write(configs.path().join(name), "").expect("config fixture");
    }
    std::fs::create_dir(configs.path().join("00-directory.toml")).expect("ignored directory");
    let config = process_search_config("definitely-missing-plan-worker");
    let catalog = ModuleCatalog::from_config(&config).expect("declaration-only catalog");
    let plan = AssemblyPlan::resolve(config, Some(configs.path()), PathBuf::from("."), &catalog)
        .expect("assembly plan");

    assert!(plan.is_valid());
    assert_eq!(
        plan.config_files,
        ["10-runtime.toml", "20-model.json"].map(|name| configs.path().join(name))
    );
    let search = plan
        .slots
        .iter()
        .find(|slot| slot.id == "context")
        .expect("context slot");
    assert_eq!(search.module_id.as_deref(), Some("external-search"));
    assert_eq!(search.source, Some(AssemblyModuleSource::Process));
    assert_eq!(search.component_id.as_deref(), Some("search-worker"));

    let export = &plan.components[0].exports[0];
    assert_eq!(export.slot, "context");
    assert_eq!(export.use_state, AssemblyExportUse::Selected);
    assert_eq!(export.contract_version, "v3");
    assert_eq!(
        export.host_methods,
        [crate::contracts::CONTEXT_HOST_PROVIDER_METHOD]
    );

    let serialized = serde_json::to_string(&plan).expect("plan JSON");
    assert!(!serialized.contains("must-not-be-serialized"));
    assert!(!serialized.contains("private-provider-secret"));
    assert!(!serialized.contains("private-component-arg"));
    assert!(!serialized.contains("module_config"));
}

#[test]
fn plan_projects_only_matching_bindings_in_config_order() {
    use proteus_module_protocol::{
        ProcessComponentBinding, ProcessContractAuthority, ProcessExportBinding,
    };

    use crate::{contracts::ProcessModuleComposition, process_adapters::ProcessComponentLauncher};

    const AUTHORITY: ProcessContractAuthority = ProcessContractAuthority {
        slot: "context",
        contract_version: "v999",
        composition: ProcessModuleComposition::SelectOne,
        module_methods: &["fixture.context"],
        module_method_features: &[],
        host_methods: &[],
        host_features: &[],
        required_features: &[],
    };
    let mut config = process_search_config("deliberately-missing-binding-worker");
    let component = config.components.get_mut("search-worker").unwrap();
    let mut launch = serde_json::to_value(&*component).unwrap();
    launch["exports"]["context"]["z-backup-search"] = json!({});
    *component = serde_json::from_value(launch).unwrap();
    let binding = ProcessComponentBinding::new(
        "search-worker",
        [
            ProcessExportBinding::new("context", "z-backup-search", "v999", json!({})).unwrap(),
            ProcessExportBinding::new("context", "external-search", "v999", json!({})).unwrap(),
        ],
        &[AUTHORITY],
    )
    .unwrap();
    let launcher = ProcessComponentLauncher::new(component.clone(), binding).unwrap();
    let mut catalog = ModuleCatalog::new();
    catalog.components.push(launcher);
    let plan = AssemblyPlan::resolve(config.clone(), None, PathBuf::from("."), &catalog).unwrap();
    let export = &plan.components[0].exports[0];
    assert_eq!(export.module_id, "external-search");
    assert_eq!(plan.components[0].exports[1].module_id, "z-backup-search");
    assert_eq!(export.contract_version, "v999");
    assert_eq!(export.module_methods, ["fixture.context"]);
    assert!(export.host_methods.is_empty());

    // Keep the same component ID, command, and export ID, but switch the launch
    // configuration. A declaration-only plan must not report the stale binding.
    let mut launch = serde_json::to_value(&config.components["search-worker"]).unwrap();
    launch["env"]["PRIVATE_PLAN_TEST"] = json!("changed");
    config.components.insert(
        "search-worker".into(),
        serde_json::from_value(launch).unwrap(),
    );
    let plan = AssemblyPlan::resolve(config, None, PathBuf::from("."), &catalog).unwrap();
    let export = &plan.components[0].exports[0];
    assert_eq!(export.module_id, "external-search");
    assert_eq!(plan.components[0].exports[1].module_id, "z-backup-search");
    assert_eq!(export.contract_version, "v3");
    assert_eq!(
        export.host_methods,
        [crate::contracts::CONTEXT_HOST_PROVIDER_METHOD]
    );
}

#[test]
fn declaration_only_plan_does_not_admit_a_new_family_from_config() {
    let mut config = AppConfig::default();
    config.components.insert(
        "unadmitted".into(),
        serde_json::from_value(json!({
            "command": "deliberately-missing-unadmitted-worker",
            "exports": {"calculations": {"fixture": {}}}
        }))
        .unwrap(),
    );
    let admission = ModuleCatalog::from_config(&config).err().unwrap();
    let declaration =
        AssemblyPlan::resolve(config, None, PathBuf::from("."), &ModuleCatalog::new())
            .err()
            .unwrap();
    assert_eq!(admission.to_string(), declaration.to_string());
    assert!(
        declaration
            .to_string()
            .contains("export calculations/fixture targets an unsupported component slot")
    );
}

#[test]
fn missing_selection_blocks_prepared_assembly_before_module_build() {
    let mut config = crate::test_model::config();
    config.modules.context = Some("missing-context".to_owned());
    let catalog = ModuleCatalog::from_config(&config).expect("catalog");
    let plan = AssemblyPlan::resolve(config.clone(), None, PathBuf::from("."), &catalog)
        .expect("diagnostic plan");

    assert!(!plan.is_valid());
    assert!(plan.checks.iter().any(|check| {
        check.severity == AssemblyCheckSeverity::Error
            && check.code == "module_not_registered"
            && check.message.contains("context/missing-context")
    }));

    let inferred = PreparedAssembly::from_config(config.clone(), PathBuf::from("."), None)
        .err()
        .expect("invalid plan must block runtime assembly with an inferred catalog");
    let error = PreparedAssembly::from_catalog(config, PathBuf::from("."), None, catalog)
        .err()
        .expect("invalid plan must block runtime assembly with a supplied catalog");
    assert_eq!(error.to_string(), inferred.to_string());
    assert!(
        error
            .to_string()
            .contains("assembly plan is invalid: active module is not registered")
    );
}

#[test]
fn duplicate_requested_tool_is_one_shared_plan_error() {
    let mut config = crate::test_model::config();
    config.tools.enabled = vec!["search".to_owned(), "search".to_owned()];
    let catalog = ModuleCatalog::from_config(&config).expect("catalog");
    let plan =
        AssemblyPlan::resolve(config, None, PathBuf::from("."), &catalog).expect("diagnostic plan");

    assert_eq!(
        plan.checks
            .iter()
            .filter(|check| check.code == "duplicate_tool")
            .count(),
        1
    );
    assert!(plan.ensure_valid().is_err());
}

#[test]
fn prepared_registry_uses_the_plan_selection() {
    let cwd = tempfile::tempdir().expect("workspace");
    let config = crate::test_model::config();
    let assembly = PreparedAssembly::from_config(config, cwd.path().to_path_buf(), None)
        .expect("prepared assembly");

    assert_eq!(
        assembly.plan().module_id(ModuleKind::Model),
        Some(
            assembly
                .registry()
                .model_config
                .as_ref()
                .unwrap()
                .provider
                .as_str()
        )
    );
    assert_eq!(assembly.plan().cwd(), cwd.path());
}

#[test]
fn hooks_preserve_config_order_and_only_include_selected_exports() {
    let mut config = crate::test_model::config();
    config.modules.hooks = vec!["second".into(), "first".into()];
    config.components.insert(
        "hooks".into(),
        serde_json::from_value(json!({
            "command": "declaration-only-hook-worker",
            "exports": {"hook": {"first": {}, "second": {}, "unused": {}}}
        }))
        .unwrap(),
    );
    let catalog = ModuleCatalog::from_config(&config).unwrap();
    let plan = AssemblyPlan::resolve(config, None, PathBuf::from("."), &catalog).unwrap();
    assert!(plan.is_valid());
    assert_eq!(plan.hooks, ["second", "first"]);
    assert_eq!(plan.module_id(ModuleKind::Hook), None);
    let hooks = plan
        .components
        .iter()
        .find(|component| component.id == "hooks")
        .unwrap();
    for export in &hooks.exports {
        assert_eq!(
            export.host_methods,
            [
                crate::contracts::OPERATION_HOST_COMPLETE_MODEL_METHOD,
                crate::contracts::OPERATION_HOST_EXECUTE_TOOL_METHOD,
                crate::contracts::HOOK_HOST_ESTIMATE_MODEL_INPUT_METHOD,
            ]
        );
        assert_eq!(
            export.composition,
            crate::contracts::ProcessModuleComposition::OrderedMany
        );
        assert_eq!(
            export.use_state,
            if export.module_id == "unused" {
                AssemblyExportUse::Available
            } else {
                AssemblyExportUse::Included
            }
        );
    }
    assert!(render_assembly_plan(&plan).contains("second -> first"));
}

#[test]
fn invalid_hook_selections_block_the_plan_before_launch() {
    for ids in [vec![""], vec!["missing"], vec!["missing", "missing"]] {
        let mut config = crate::test_model::config();
        config.modules.hooks = ids.into_iter().map(str::to_owned).collect();
        let catalog = ModuleCatalog::from_config(&config).unwrap();
        let plan = AssemblyPlan::resolve(config, None, PathBuf::from("."), &catalog).unwrap();
        assert!(plan.ensure_valid().is_err());
    }
}
