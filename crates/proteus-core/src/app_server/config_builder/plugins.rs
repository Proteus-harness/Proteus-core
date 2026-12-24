//! Process component inventory and tool provenance for the settings builder.
//! Discovery stays separate from the executable ToolRegistry.
use std::collections::{BTreeMap, HashSet};

use proteus_contracts::app_protocol::config_builder::{
    ConfigBuilderPlugin, ConfigBuilderPluginExport, ConfigBuilderToolPack,
};

use crate::{
    contracts::ToolSource,
    core::{AppConfig, AssemblyExportUse, ToolListing, runtime_managed_tool},
    tool_diagnostics::tool_safety_label,
};

use super::{ConfigBuilderTool, ConfigBuilderWarning};

pub(super) fn builder_tools(
    inventory: &crate::core::ToolInventory,
    refreshed_specs: Option<&[(ToolSource, ToolListing)]>,
    enabled_tools: &[String],
) -> (Vec<ConfigBuilderTool>, Vec<ConfigBuilderWarning>) {
    let use_index = inventory.rows.len() >= 128 && enabled_tools.len() >= 128;
    let mut warnings = Vec::new();
    let mut check = |name: &str, registered: &ToolSource, source: &ToolSource| {
        let incoming_owner = source.process_owner();
        let current_owner = registered.process_owner();
        if current_owner != incoming_owner {
            let current_label = registered.label();
            let source_label = source.label();
            // The concatenated display label can hide where one owner field ends.
            let message = match (incoming_owner, current_owner) {
                (Some(incoming), Some(current)) if source_label == current_label => {
                    format!(
                        "Tool {} from process [component={:?}, module={:?}] conflicts with registered source process [component={:?}, module={:?}]; its pack cannot enable it.",
                        name,
                        incoming.component_id,
                        incoming.module_id,
                        current.component_id,
                        current.module_id,
                    )
                }
                _ => format!(
                    "Tool {} from {} conflicts with registered source {}; its pack cannot enable it.",
                    name, source_label, current_label,
                ),
            };
            warnings.push(super::warning(message));
        }
    };
    let mut added = BTreeMap::new();
    if let Some(fresh) = refreshed_specs {
        for (source, spec) in fresh {
            let registered = match inventory.by_name(&spec.name) {
                Some((owner, _)) => owner,
                None => added.entry(&spec.name).or_insert((source, spec)).0,
            };
            check(&spec.name, registered, source);
        }
    } else {
        for (name, registered, source) in &inventory.conflicts {
            check(name, registered, source);
        }
    }
    let mut linear_probes = 8usize;
    let mut enabled_index = None;
    // Both sources are ordered and disjoint. Merge borrowed entries before
    // materializing their display rows, rather than sorting the owned rows.
    let mut rows = Vec::with_capacity(inventory.rows.len() + added.len());
    let mut registered = inventory.rows.iter().peekable();
    let mut discovered = added.into_values().peekable();
    let ordered = std::iter::from_fn(|| match (registered.peek(), discovered.peek()) {
        (Some((_, current)), Some((_, fresh))) if fresh.name.cmp(&current.name).is_lt() => {
            discovered
                .next()
                .map(|(source, spec)| (source, spec, false))
        }
        (Some(_), _) => registered.next().map(|(source, spec)| (source, spec, true)),
        (None, _) => discovered
            .next()
            .map(|(source, spec)| (source, spec, false)),
    });
    rows.extend(ordered.map(|(source, spec, in_inventory)| {
        let runtime_managed = in_inventory && runtime_managed_tool(source);
        let enabled = runtime_managed
            || (in_inventory
                && if use_index && linear_probes == 0 {
                    enabled_index
                        .get_or_insert_with(|| {
                            enabled_tools
                                .iter()
                                .map(String::as_str)
                                .collect::<HashSet<_>>()
                        })
                        .contains(spec.name.as_str())
                } else {
                    linear_probes = linear_probes.saturating_sub(1);
                    enabled_tools.contains(&spec.name)
                });
        ConfigBuilderTool {
            name: spec.name.clone(),
            source: source.label(),
            owner: source.process_owner().cloned(),
            safety: tool_safety_label(&spec.safety).to_owned(),
            description: spec.description.clone(),
            enabled,
            runtime_managed,
            registered: enabled,
        }
    }));
    (rows, warnings)
}

fn pack_members(tools: &[ConfigBuilderTool]) -> BTreeMap<(&str, &str), (Vec<&str>, bool)> {
    let mut packs = BTreeMap::<_, (Vec<_>, bool)>::new();
    for tool in tools {
        if let Some(owner) = tool.owner.as_ref() {
            let (names, active) = packs
                .entry((owner.component_id.as_str(), owner.module_id.as_str()))
                .or_default();
            names.push(tool.name.as_str());
            *active |= tool.enabled && tool.registered;
        }
    }
    packs
}

pub(super) fn builder_plugins(
    config: &AppConfig,
    tools: &[ConfigBuilderTool],
    active_model_provider: Option<&str>,
) -> Vec<ConfigBuilderPlugin> {
    // Build the index only if a configured component has a tool export.
    let mut members_by_pack = None;
    config
        .components
        .iter()
        .map(|(component_id, component)| {
            let mut tool_packs = Vec::new();
            let exports = component
                .exports()
                .filter(|_| config.component_enabled(component_id))
                .map(|(slot, module_id, launch)| {
                    let active = match slot {
                        "tool" => {
                            // The component's exports are unique by slot and
                            // module ID, so consume this pack's members once.
                            let (members, active) = members_by_pack
                                .get_or_insert_with(|| pack_members(tools))
                                .remove(&(component_id.as_str(), module_id))
                                .unwrap_or_default();
                            tool_packs.push(ConfigBuilderToolPack {
                                id: module_id.to_owned(),
                                tools: members.into_iter().map(str::to_owned).collect(),
                            });
                            active
                        }
                        "model" => active_model_provider == Some(module_id),
                        "context_provider" => true, // All declared providers are admitted to the registry.
                        _ => match AssemblyExportUse::explicit(config, slot, module_id) {
                            Some(state) => state != AssemblyExportUse::Available,
                            None => config
                                .modules
                                .iter()
                                .any(|(kind, id)| kind.as_str() == slot && id == module_id),
                        },
                    };
                    ConfigBuilderPluginExport {
                        slot: slot.to_owned(),
                        id: module_id.to_owned(),
                        active,
                        description: component.export_description(launch).map(str::to_owned),
                        config_schema: None,
                    }
                })
                .collect();
            ConfigBuilderPlugin {
                id: component_id.clone(),
                command: component.command().to_owned(),
                description: component.description().map(str::to_owned),
                icon: component.icon().map(str::to_owned),
                exports,
                tool_packs,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::ProcessToolOwner;

    #[test]
    fn profile_exports_without_module_editors_match_the_assembly_plan() {
        use crate::core::{AssemblyPlan, ModuleCatalog};

        let mut config: AppConfig = serde_json::from_value(serde_json::json!({
            "agent_control": {"coordinator": "batch"},
            "app_server": {"standalone_operations": {
                "root": "jobs", "aggregate": {"component": "sum"},
                "observers": {"aggregate/completed/v1": ["audit"]}
            }},
            "components": {
                "compute": {"command": "inert", "exports": {"aggregate": {"sum": {}}}},
                "events": {"command": "inert", "exports": {"domain_observer": {"audit": {}}}},
                "scheduler": {"command": "inert", "exports": {"agent_coordination": {"batch": {}}}},
                "chat": {"command": "inert", "exports": {"hook": {"audit": {}}}}
            }
        }))
        .unwrap();
        for expected in [3, 1] {
            let catalog = ModuleCatalog::from_config(&config).unwrap();
            let plan = AssemblyPlan::resolve(config.clone(), None, ".".into(), &catalog).unwrap();
            let plugins = builder_plugins(&config, &[], None);
            let active: Vec<_> = plugins
                .iter()
                .flat_map(|p| &p.exports)
                .filter(|e| e.active)
                .map(|e| (&e.slot, &e.id))
                .collect();
            let planned: Vec<_> = plan
                .components
                .iter()
                .flat_map(|c| &c.exports)
                .filter(|e| e.use_state != AssemblyExportUse::Available)
                .map(|e| (&e.slot, &e.module_id))
                .collect();
            assert_eq!(active, planned);
            assert_eq!(active.len(), expected);
            let operations = config.app_server.standalone_operations.as_mut().unwrap();
            operations.aggregate = Default::default();
            operations.observers.clear();
            config.agent_control.coordinator = None;
            config.modules.hooks = vec!["audit".into()];
        }
    }

    #[test]
    fn conflicting_owners_with_the_same_source_label_are_distinguishable() {
        let source = |component_id: &str, module_id: &str| ToolSource::Process {
            owner: ProcessToolOwner {
                component_id: component_id.to_owned(),
                module_id: module_id.to_owned(),
            },
        };
        let registered = source("team/shared", "text");
        let candidate = source("team", "shared/text");
        assert_eq!(registered.label(), candidate.label());
        let spec = crate::domain::ToolSpec::new(
            "fixture",
            "inert metadata",
            serde_json::json!({}),
            crate::domain::ToolSafety::ReadOnly,
        );
        let (_, warnings) = builder_tools(
            &crate::core::ToolInventory::new(vec![(registered, spec.clone().into())], vec![]),
            Some(&[(candidate, spec.into())]),
            &["fixture".into()],
        );
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0]
                .message
                .contains(r#"from process [component="team", module="shared/text"]"#)
        );
        assert!(
            warnings[0]
                .message
                .contains(r#"registered source process [component="team/shared", module="text"]"#)
        );
    }

    #[test]
    fn refresh_merges_display_rows_without_changing_registration() {
        let source = |module_id: &str| ToolSource::Process {
            owner: ProcessToolOwner {
                component_id: "component".into(),
                module_id: module_id.into(),
            },
        };
        let spec = |name: &str, description: &str| {
            crate::domain::ToolSpec::new(
                name,
                description,
                serde_json::json!({}),
                crate::domain::ToolSafety::ReadOnly,
            )
            .into()
        };
        let inventory = crate::core::ToolInventory::new(
            vec![
                (source("installed"), spec("merge-d", "installed d")),
                (source("installed"), spec("merge-b", "installed b")),
            ],
            vec![],
        );
        let (rows, warnings) = builder_tools(
            &inventory,
            Some(&[
                (source("new"), spec("merge-e", "new e")),
                (source("new"), spec("merge-a", "new a")),
                (source("new"), spec("merge-c", "first c")),
                (source("new"), spec("merge-c", "later c")),
                (source("new"), spec("merge-b", "do not replace b")),
            ]),
            &["merge-b".into(), "merge-c".into()],
        );
        assert_eq!(warnings.len(), 1);
        assert_eq!(
            rows.iter()
                .filter(|row| row.name.starts_with("merge-"))
                .map(|row| (row.description.as_str(), row.enabled, row.registered))
                .collect::<Vec<_>>(),
            [
                ("new a", false, false),
                ("installed b", true, true),
                ("first c", false, false),
                ("installed d", false, false),
                ("new e", false, false),
            ],
        );
    }

    #[test]
    fn packs_group_tools_by_full_owner_and_keep_empty_and_inactive_exports() {
        let config: AppConfig = serde_json::from_value(serde_json::json!({
            "components": {
                "alpha": {
                    "command": "inert-alpha",
                    "description": "plugin",
                    "exports": {"tool": {"empty": {}, "shared": {"description": "pack"}}}
                },
                "beta": {
                    "command": "inert-beta",
                    "exports": {"tool": {"shared": {}}}
                }
            }
        }))
        .unwrap();
        let tool = |name: &str, owner, enabled, registered| ConfigBuilderTool {
            name: name.to_owned(),
            owner,
            enabled,
            registered,
            ..Default::default()
        };
        let owner = |component: &str| {
            Some(ProcessToolOwner {
                component_id: component.to_owned(),
                module_id: "shared".into(),
            })
        };
        let plugins = builder_plugins(
            &config,
            &[
                tool("z", owner("alpha"), false, true),
                tool("external", None, true, true),
                tool("outside", owner("not-declared"), true, true),
                tool("a", owner("alpha"), true, false),
                tool("beta", owner("beta"), true, true),
            ],
            None,
        );
        assert_eq!(plugins[0].id, "alpha");
        assert_eq!(plugins[0].tool_packs[0].id, "empty");
        assert!(plugins[0].tool_packs[0].tools.is_empty());
        assert!(!plugins[0].exports[0].active);
        assert_eq!(plugins[0].tool_packs[1].tools, ["z", "a"]);
        assert!(!plugins[0].exports[1].active);
        assert_eq!(plugins[0].exports[1].description.as_deref(), Some("pack"));
        assert_eq!(plugins[1].id, "beta");
        assert_eq!(plugins[1].tool_packs[0].tools, ["beta"]);
        assert!(plugins[1].exports[0].active);
    }
}
