use std::path::Path;

use serde_json::json;

use super::*;

#[tokio::test]
async fn registry_releases_discovery_only_brokers_and_can_reconnect_for_schema() {
    let workspace = tempfile::tempdir().unwrap();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/process_probe_tool.py");
    let config: AppConfig = serde_json::from_value(json!({
        "tools": {"enabled": ["active_probe"]},
        "components": {
            "active-component": {
                "command": "python3",
                "args": ["-B", script],
                "exports": {"tool": {"active_probe": {}, "disabled_sibling": {}}}
            },
            "discovery-component": {
                "command": "python3",
                "args": ["-B", script],
                "exports": {"tool": {"discovery_probe": {}}}
            }
        }
    }))
    .unwrap();
    let catalog = ModuleCatalog::from_config(&config).unwrap();
    assert_eq!(
        catalog
            .components
            .iter()
            .map(|c| c.component_id())
            .collect::<Vec<_>>(),
        ["active-component", "discovery-component"]
    );
    let active = catalog.components[0]
        .export("tool", "active_probe")
        .unwrap();
    let discovery = catalog.components[1]
        .export("tool", "discovery_probe")
        .unwrap();
    let active_broker = Arc::downgrade(&active.connect(workspace.path()).unwrap());
    let discovery_broker = Arc::downgrade(&discovery.connect(workspace.path()).unwrap());

    let registry = RuntimeRegistry::from_catalog(&config, workspace.path().to_owned(), catalog)
        .expect("tool discovery and registry assembly");
    assert!(discovery_broker.upgrade().is_none());
    assert!(active_broker.upgrade().is_some());
    assert!(registry.tools.get("active_probe").is_some());
    let retained = registry.clone();
    assert!(Arc::ptr_eq(
        &registry.tool_inventory,
        &retained.tool_inventory
    ));
    assert_eq!(
        registry
            .tool_inventory
            .rows
            .iter()
            .filter(|(_, spec)| spec.name == "active_probe")
            .count(),
        1
    );
    for name in ["disabled_sibling", "discovery_probe"] {
        assert!(registry.tools.get(name).is_none());
        assert!(
            registry
                .tool_inventory
                .rows
                .iter()
                .any(|(_, spec)| spec.name == name)
        );
    }
    let offers = registry
        .tool_inventory
        .rows
        .iter()
        .filter(|(source, _)| source.process_owner().is_some())
        .map(|(_, spec)| spec.name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        offers,
        ["active_probe", "disabled_sibling", "discovery_probe"]
    );
    assert!(registry.config_schemas().await.errors.is_empty());
    let restored_broker = Arc::downgrade(&discovery.connect(workspace.path()).unwrap());
    assert!(!restored_broker.ptr_eq(&discovery_broker));
    let retained_broker = Arc::downgrade(&active.connect(workspace.path()).unwrap());
    assert!(retained_broker.ptr_eq(&active_broker));
}

#[tokio::test]
async fn opted_in_tool_worker_parks_after_discovery_and_restarts_for_invocation() {
    use crate::{
        contracts::{ExecutionAttribution, ToolContext},
        domain::{ToolCall, new_execution_id},
    };
    let workspace = tempfile::tempdir().unwrap();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/process_probe_tool.py");
    let config: AppConfig = serde_json::from_value(json!({
        "tools": {"enabled": ["releasable_one", "releasable_two", "persistent_probe"]},
        "components": {
            "releasable": {
                "command": "python3",
                "args": ["-B", script],
                "release_when_idle": true,
                "exports": {"tool": {"releasable_one": {}, "releasable_two": {}}}
            },
            "persistent": {
                "command": "python3",
                "args": ["-B", script],
                "exports": {"tool": {"persistent_probe": {}}}
            }
        }
    }))
    .unwrap();
    let catalog = ModuleCatalog::from_config(&config).unwrap();
    let broker = |name| {
        catalog
            .components
            .iter()
            .find_map(|launcher| launcher.export("tool", name).ok())
            .unwrap()
            .connect(workspace.path())
            .unwrap()
    };
    let releasable = broker("releasable_one");
    let persistent = broker("persistent_probe");
    let registry = RuntimeRegistry::from_catalog(&config, workspace.path().to_owned(), catalog)
        .expect("tool discovery and registry assembly");
    let parked = releasable.snapshot().unwrap();
    let persistent_before = persistent.snapshot().unwrap();
    assert_eq!(parked.pid, None);
    assert!(persistent_before.pid.is_some());
    assert_eq!(registry.release_idle_component_workers().await.unwrap(), 0);
    assert!(registry.config_schemas().await.errors.is_empty());
    assert_eq!(releasable.snapshot().unwrap(), parked);
    assert!(registry.tools.get("releasable_two").is_some());

    let mut restricted = registry.clone();
    restricted.tool_allowlist = Some(["releasable_one".to_owned()].into());
    let selected = restricted.tools_for_model(None).unwrap();
    assert_eq!(selected.iter().len(), 1);
    assert!(Arc::ptr_eq(
        &selected.get("releasable_one").unwrap(),
        &registry.tools.get("releasable_one").unwrap(),
    ));
    assert_eq!(releasable.snapshot().unwrap(), parked);

    let result = registry
        .tools
        .get("releasable_one")
        .unwrap()
        .invoke(
            &ToolCall::new("probe-call", "releasable_one", json!({})),
            ToolContext::new(
                workspace.path().to_owned(),
                ExecutionAttribution::detached(new_execution_id()),
            ),
        )
        .await
        .unwrap();
    assert!(result.ok);
    assert_eq!(result.output, "ok");
    let active = releasable.snapshot().unwrap();
    assert!(active.pid.is_some());

    assert_eq!(registry.release_idle_component_workers().await.unwrap(), 1);
    let after = releasable.snapshot().unwrap();
    assert_eq!(after.pid, None);
    assert_eq!(after.generation, active.generation + 1);
    assert_eq!(persistent.snapshot().unwrap(), persistent_before);
    assert_eq!(registry.release_idle_component_workers().await.unwrap(), 0);
}
