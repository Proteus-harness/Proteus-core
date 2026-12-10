mod edges;
mod modules;
mod slots;
mod tools;
pub(crate) use tools::{missing_enabled_tool_messages, runtime_managed_tool};
mod types;

pub use types::*;

use edges::build_edges;
use modules::build_modules;
use slots::build_slots;
use std::borrow::Cow;
use tools::build_tools;

use crate::{
    contracts::ToolSource,
    core::{AssemblyModelPlan, AssemblyPlan, ModuleEpoch},
    domain::{ModelRef, PermissionMode, ToolSpec},
};

pub fn build_topology_snapshot(input: TopologyBuildInput<'_>) -> TopologySnapshot {
    build_snapshot(
        input.plan,
        Cow::Borrowed(input.tools),
        input.module_epoch,
        input.permission_mode,
        None,
        input.extra_warnings,
    )
}

pub(super) fn build_owned_topology_snapshot(
    plan: &AssemblyPlan,
    tools: Vec<(ToolSource, ToolSpec)>,
    module_epoch: ModuleEpoch,
    permission_mode: PermissionMode,
    active_model: Option<ModelRef>,
) -> TopologySnapshot {
    build_snapshot(
        plan,
        Cow::Owned(tools),
        module_epoch,
        permission_mode,
        active_model,
        Vec::new(),
    )
}

fn build_snapshot(
    plan: &AssemblyPlan,
    tools: Cow<'_, [(ToolSource, ToolSpec)]>,
    module_epoch: ModuleEpoch,
    permission_mode: PermissionMode,
    active_model: Option<ModelRef>,
    extra_warnings: Vec<TopologyWarning>,
) -> TopologySnapshot {
    let config = plan.config();
    let model = plan
        .model
        .as_ref()
        .map(|model| model_topology(model, active_model));
    let active_modules = plan.active_modules();
    let mut warnings = plan
        .checks
        .iter()
        .map(|check| TopologyWarning {
            severity: check.severity.as_str().to_owned(),
            message: check.message.clone(),
        })
        .chain(extra_warnings)
        .collect::<Vec<_>>();

    let slots = build_slots(plan.catalog_entries(), active_modules);
    let mut modules = build_modules(plan.catalog_entries(), active_modules);
    for module in &mut modules {
        if module.slot == "hook" {
            module.active = plan.hooks.contains(&module.id);
        }
    }
    let tools = build_tools(config, tools, &mut warnings);
    let mut edges = build_edges(active_modules, &modules, &tools);
    for (index, id) in plan.hooks.iter().enumerate() {
        edges.push(TopologyEdge {
            from: "config".to_owned(),
            to: format!("module:hook:{id}"),
            kind: "ordered_hook".to_owned(),
            label: Some(format!("{}", index + 1)),
        });
    }

    TopologySnapshot {
        profile: plan.profile.clone(),
        cwd: plan.cwd.display().to_string(),
        config_path: plan
            .config_path
            .as_deref()
            .map(|path| path.display().to_string()),
        config_files: plan
            .config_files
            .iter()
            .map(|path| path.display().to_string())
            .collect(),
        module_epoch: module_epoch.as_u64(),
        permission_mode: format!("{permission_mode:?}"),
        model,
        slots,
        hooks: plan.hooks.clone(),
        modules,
        tools,
        edges,
        warnings,
    }
}

fn model_topology(plan: &AssemblyModelPlan, active: Option<ModelRef>) -> ModelTopology {
    // The session can pick another model on its already-bound provider.
    // The plan still owns the provider slot and the configured stream mode.
    let name = active
        .filter(|model| model.provider == plan.provider)
        .map_or_else(|| plan.name.clone(), |model| model.model);
    ModelTopology {
        provider: plan.provider.clone(),
        name,
        stream: plan.stream,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::*;
    use crate::{
        core::ModuleCatalogEntrySummary,
        domain::{ModuleKind, ModuleManifest},
    };

    #[test]
    fn model_topology_uses_the_session_name_only_for_the_bound_provider() {
        for stream in [false, true] {
            let plan = AssemblyModelPlan {
                profile_id: "preset".into(),
                provider: "bound".into(),
                name: "configured-default".into(),
                stream,
            };
            for (active, name) in [
                (
                    Some(ModelRef::new("bound", "session-choice")),
                    "session-choice",
                ),
                (None, "configured-default"),
                (
                    Some(ModelRef::new("different", "unbound")),
                    "configured-default",
                ),
            ] {
                assert_eq!(
                    model_topology(&plan, active),
                    ModelTopology {
                        provider: "bound".into(),
                        name: name.into(),
                        stream,
                    },
                );
            }
        }
    }

    #[test]
    fn build_edges_connects_slots_modules_tools_and_registry() {
        let active_modules = BTreeMap::from([
            ("workflow".to_owned(), "coding.single_loop".to_owned()),
            ("policy".to_owned(), "allow_all".to_owned()),
        ]);
        let modules = vec![
            ModuleTopology {
                id: "coding.single_loop".to_owned(),
                slot: "workflow".to_owned(),
                active: true,
                source: ModuleSourceTopology::Process,
                version: "0.1.0".to_owned(),
                api_version: "1".to_owned(),
                capabilities: Vec::new(),
                description: None,
            },
            ModuleTopology {
                id: "allow_all".to_owned(),
                slot: "policy".to_owned(),
                active: true,
                source: ModuleSourceTopology::Process,
                version: "0.1.0".to_owned(),
                api_version: "1".to_owned(),
                capabilities: Vec::new(),
                description: None,
            },
        ];
        let mut tools = vec![ToolTopology {
            name: "grep".to_owned(),
            description: "Search files".to_owned(),
            safety: "ReadOnly".to_owned(),
            source: "process:search-tools/grep-pack".to_owned(),
            owner: Some(crate::contracts::ProcessToolOwner {
                component_id: "search-tools".to_owned(),
                module_id: "grep-pack".to_owned(),
            }),
            enabled: true,
            runtime_managed: false,
            registered: true,
            input_schema: json!({ "type": "object" }),
        }];
        tools.push(ToolTopology {
            name: "apply_patch".to_owned(),
            description: "Apply a workspace patch".to_owned(),
            safety: "WritesFiles".to_owned(),
            source: "process:patch-tools/codex_patch".to_owned(),
            owner: Some(crate::contracts::ProcessToolOwner {
                component_id: "patch-tools".to_owned(),
                module_id: "codex_patch".to_owned(),
            }),
            enabled: true,
            runtime_managed: false,
            registered: true,
            input_schema: json!({ "type": "object" }),
        });

        let edges = build_edges(&active_modules, &modules, &tools);

        assert!(has_edge(
            &edges,
            "slot:workflow",
            "module:workflow:coding.single_loop",
            "active_module"
        ));
        assert!(has_edge(
            &edges,
            "slot:policy",
            "module:policy:allow_all",
            "active_module"
        ));
        assert!(has_edge(&edges, "tools", "tool:grep", "registered_tool"));
        assert!(has_edge(&edges, "config", "tool:grep", "enables"));
        assert!(has_edge(
            &edges,
            "tools",
            "tool:apply_patch",
            "registered_tool"
        ));
        assert!(!edges.iter().any(|edge| edge.to == "slot:patch"));
        assert!(
            !edges
                .iter()
                .any(|edge| edge.from == "slot:tool" || edge.to == "slot:tool")
        );
        assert!(has_edge(&edges, "slot:workflow", "slot:hook", "runtime"));
        assert!(has_edge(&edges, "slot:hook", "tools", "runtime"));
        assert!(has_edge(&edges, "slot:policy", "tools", "runtime"));
    }

    fn has_edge(edges: &[TopologyEdge], from: &str, to: &str, kind: &str) -> bool {
        edges
            .iter()
            .any(|edge| edge.from == from && edge.to == to && edge.kind == kind)
    }

    #[test]
    fn build_slots_orders_behavior_slots_and_excludes_tool_catalog_kind() {
        let tool_entry = ModuleCatalogEntrySummary {
            slot: ModuleKind::Tool.as_str().to_owned(),
            id: "read_file".to_owned(),
            manifest: ModuleManifest::builtin("read_file", ModuleKind::Tool, &["read"]),
        };
        let slots = build_slots(&[tool_entry], &BTreeMap::new());

        let ids = slots
            .iter()
            .map(|slot| slot.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            ids,
            vec![
                "workflow",
                "context",
                "model",
                "policy",
                "hook",
                "session_storage"
            ]
        );

        let category = |id: &str| {
            slots
                .iter()
                .find(|slot| slot.id == id)
                .map(|slot| slot.category.clone())
                .unwrap_or_default()
        };
        assert_eq!(category("workflow"), "orchestrator");
        assert_eq!(category("model"), "pipeline");
        assert_eq!(category("context"), "pipeline");

        let required = |id: &str| {
            slots
                .iter()
                .find(|slot| slot.id == id)
                .is_some_and(|slot| slot.required)
        };
        assert!(required("workflow"));
        assert!(!required("model"));
        assert!(!slots.iter().any(|slot| slot.id == "tool"));
    }

    #[test]
    fn slots_deduplicate_catalog_ids_before_building_owned_rows() {
        let entries = (0..1027)
            .map(|index| {
                let slot = ["custom-z", "model", "custom-a", "tool"][index % 4];
                ModuleCatalogEntrySummary {
                    slot: slot.to_owned(),
                    id: format!("fixture-{index}"),
                    manifest: ModuleManifest::builtin("fixture", ModuleKind::Model, &[]),
                }
            })
            .collect::<Vec<_>>();
        let active = BTreeMap::from([("custom-a".to_owned(), "fixture-2".to_owned())]);
        let slots = build_slots(&entries, &active);
        let builtins = build_slots(&[], &BTreeMap::new());
        let mut expected = builtins.into_iter().map(|slot| slot.id).collect::<Vec<_>>();
        expected.extend(["custom-a".to_owned(), "custom-z".to_owned()]);
        assert!(slots.iter().map(|slot| &slot.id).eq(&expected));
        let custom = slots.iter().find(|slot| slot.id == "custom-a").unwrap();
        assert_eq!(custom.active_module.as_deref(), Some("fixture-2"));
        assert_eq!(custom.category, "custom");
        assert!(!custom.required);
    }
}
