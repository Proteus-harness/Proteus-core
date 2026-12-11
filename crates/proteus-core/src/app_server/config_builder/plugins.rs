//! Process component inventory and tool provenance for the settings builder.
//! Discovery stays separate from the executable ToolRegistry.
use std::collections::{BTreeMap, HashSet, btree_map::Entry};

use proteus_contracts::app_protocol::config_builder::{
    ConfigBuilderPlugin, ConfigBuilderPluginExport, ConfigBuilderToolPack,
};

use crate::{
    contracts::ToolSource,
    core::{AppConfig, ToolListing, runtime_managed_tool},
    tool_diagnostics::tool_safety_label,
};

use super::{ConfigBuilderTool, ConfigBuilderWarning};

struct PendingTool<'a> {
    source: &'a ToolSource,
    spec: &'a ToolListing,
    enabled: bool,
    runtime_managed: bool,
}

impl<'a> PendingTool<'a> {
    fn new(
        source: &'a ToolSource,
        spec: &'a ToolListing,
        enabled: bool,
        runtime_managed: bool,
    ) -> Self {
        Self {
            source,
            spec,
            enabled,
            runtime_managed,
        }
    }

    fn into_row(self) -> ConfigBuilderTool {
        ConfigBuilderTool {
            name: self.spec.name.clone(),
            source: self.source.label(),
            owner: self.source.process_owner().cloned(),
            safety: tool_safety_label(&self.spec.safety).to_owned(),
            description: self.spec.description.clone(),
            enabled: self.enabled,
            runtime_managed: self.runtime_managed,
            registered: self.enabled,
        }
    }
}

pub(super) fn builder_tools(
    inventory: &[(ToolSource, ToolListing)],
    process_tool_specs: &[(ToolSource, ToolListing)],
    enabled_tools: &[String],
) -> (Vec<ConfigBuilderTool>, Vec<ConfigBuilderWarning>) {
    // Most profiles are cheaper to scan. For large inventories, also give
    // managed tools and occasional membership checks a no-allocation path.
    let use_index = inventory.len() >= 128 && enabled_tools.len() >= 128;
    let mut linear_probes = 8usize;
    let mut enabled_index = None;
    let mut tools = inventory
        .iter()
        .map(|(source, spec)| {
            let runtime_managed = runtime_managed_tool(source);
            let enabled = runtime_managed
                || if use_index && linear_probes == 0 {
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
                };
            (
                spec.name.as_str(),
                PendingTool::new(source, spec, enabled, runtime_managed),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let mut warnings = Vec::new();
    for (source, spec) in process_tool_specs {
        let occupied = match tools.entry(spec.name.as_str()) {
            Entry::Vacant(slot) => {
                slot.insert(PendingTool::new(source, spec, false, false));
                continue;
            }
            Entry::Occupied(slot) => slot,
        };
        let registered = occupied.get();
        let incoming_owner = source.process_owner();
        let current_owner = registered.source.process_owner();
        if current_owner != incoming_owner {
            let current_label = registered.source.label();
            let source_label = source.label();
            // The concatenated display label can hide where one owner field ends.
            let message = match (incoming_owner, current_owner) {
                (Some(incoming), Some(current)) if source_label == current_label => {
                    format!(
                        "Tool {} from process [component={:?}, module={:?}] conflicts with registered source process [component={:?}, module={:?}]; its pack cannot enable it.",
                        spec.name,
                        incoming.component_id,
                        incoming.module_id,
                        current.component_id,
                        current.module_id,
                    )
                }
                _ => format!(
                    "Tool {} from {} conflicts with registered source {}; its pack cannot enable it.",
                    spec.name, source_label, current_label,
                ),
            };
            warnings.push(ConfigBuilderWarning {
                severity: "warning".into(),
                message,
            });
        }
    }
    // The ordered merge needs only provenance until the final rows are built.
    (
        tools.into_values().map(PendingTool::into_row).collect(),
        warnings,
    )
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
                        "hook" => config.modules.hooks.iter().any(|id| id == module_id),
                        "model" => active_model_provider == Some(module_id),
                        "context_provider" => true, // All declared providers are admitted to the registry.
                        _ => config
                            .modules
                            .iter()
                            .any(|(kind, id)| kind.as_str() == slot && id == module_id),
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
            &[(registered, spec.clone().into())],
            &[(candidate, spec.into())],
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
