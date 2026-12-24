use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::Arc,
};

use anyhow::{Result, bail};

use crate::{
    contracts::{ProcessToolDefinition, ToolRegistry, ToolSource},
    core::AppConfig,
    process_adapters::{ProcessExportConfig, ProcessToolPack},
    tools::{RequestUserInputTool, register_mcp_tools},
};

use super::{ModuleCatalog, ToolListing};

pub(crate) struct BuiltToolSurface {
    pub tools: ToolRegistry,
    pub mcp_servers: Vec<proteus_contracts::app_protocol::addons::AppMcpServerState>,
    /// Read-only discovery, including disabled tools. Never an execution registry.
    pub process_tool_specs: Vec<(ToolSource, ToolListing)>,
}

impl ModuleCatalog {
    /// Builds the configured tool surface for operational inspection without
    /// exposing the host-owned structural absence implementations.
    pub fn build_tools_for_inspection(
        &self,
        config: &AppConfig,
        cwd: &Path,
    ) -> Result<ToolRegistry> {
        let addons = crate::core::agent_plugins::resolve(&config.addons, cwd);
        self.build_tool_surface(config, cwd, &addons.skills, &addons.servers, false)
            .map(|surface| surface.tools)
    }

    pub(crate) fn discover_tool_specs(
        &self,
        cwd: &Path,
    ) -> Result<(Vec<(ToolSource, ToolListing)>, Vec<anyhow::Error>)> {
        Ok(process_specs(&self.process_tools, cwd, true, |_, _| {}))
    }

    pub(crate) fn build_tools(
        &self,
        config: &AppConfig,
        cwd: &Path,
        skills: &crate::domain::SkillRuntimeSettings,
        plugin_servers: &[crate::domain::ConfiguredMcpServerConfig],
    ) -> Result<BuiltToolSurface> {
        self.build_tool_surface(config, cwd, skills, plugin_servers, true)
    }

    fn build_tool_surface(
        &self,
        config: &AppConfig,
        cwd: &Path,
        skills: &crate::domain::SkillRuntimeSettings,
        plugin_servers: &[crate::domain::ConfiguredMcpServerConfig],
        record_inventory: bool,
    ) -> Result<BuiltToolSurface> {
        let mut tools = ToolRegistry::new();
        let filtered_storage;
        let (direct, filtered): (&[String], &[&String]) = if config.disabled_components.is_empty() {
            (&config.tools.enabled, &[])
        } else {
            // Reuse the filtered selection across all three passes without
            // allocating a second string for every enabled name.
            filtered_storage = config.available_tools().collect::<Vec<_>>();
            (&[], &filtered_storage)
        };
        let selected = || direct.iter().chain(filtered.iter().copied());
        let owners = &config.tools.owners;
        // An unqualified legacy selection may need any declared export. When
        // every selected process tool has a binding, no discovery is necessary
        // outside that set. The settings catalog can discover those on demand.
        let bound = (!owners.is_empty()
            && selected().all(|name| {
                RequestUserInputTool::named(name).is_some() || owners.contains_key(name)
            }))
        .then(|| {
            selected()
                .filter_map(|name| owners.get(name))
                .map(|owner| (owner.component_id.as_str(), owner.module_id.as_str()))
                .collect::<HashSet<_>>()
        });
        let candidates = self.process_tools.iter().filter(|export| {
            bound
                .as_ref()
                .is_none_or(|ids| ids.contains(&(export.component_id(), export.module_id())))
        });
        let mut offers = HashMap::new();
        let mut builtins = Vec::new();
        for name in selected() {
            if let Some(tool) = RequestUserInputTool::named(name) {
                builtins.push(tool);
            } else {
                offers.insert(name.as_str(), Vec::new());
            }
        }
        let mut shared_skills = None;
        let (process_tool_specs, failures) =
            process_specs(candidates, cwd, record_inventory, |pack, definition| {
                let name = &definition.spec.name;
                if let Some(matches) = offers.get_mut(name.as_str())
                    && owners
                        .get(name)
                        .is_none_or(|owner| pack.source.process_owner() == Some(owner))
                {
                    let settings = shared_skills.get_or_insert_with(|| Arc::new(skills.clone()));
                    matches.push(pack.bind(definition, Arc::clone(settings)));
                }
            });
        let mut selected_process_tools = Vec::new();
        for name in selected() {
            let Some(matches) = offers.get(name.as_str()) else {
                continue;
            };
            match matches.as_slice() {
                [tool] => {
                    selected_process_tools.push((name, tool));
                    continue;
                }
                [] => {}
                _ => bail!(
                    "selected tool {name:?} is ambiguous; specify its component_id and module_id in tools.owners"
                ),
            }
            let owner = owners.get(name);
            if config.behavior_tools.is_some() && owner.is_none() {
                continue;
            }
            let errors = failures
                .iter()
                .map(|error| format!("{error:#}"))
                .collect::<Vec<_>>()
                .join("\n");
            if let Some(owner) = owner {
                bail!(
                    "selected tool {name:?} was not supplied by {}/tool/{}: {errors}",
                    owner.component_id,
                    owner.module_id
                );
            }
            if !failures.is_empty() {
                bail!(
                    "selected tool {name:?} is unavailable; process tool discovery failed:\n{errors}"
                );
            }
            bail!(
                "unsupported tool: '{name}'. Configure a process Tool module that provides it or remove it from tools.enabled."
            );
        }
        for error in failures {
            eprintln!("warning: {error:#}");
        }

        for tool in builtins {
            tools.register_with_source(RequestUserInputTool::source(), tool)?;
        }
        let mut mcp_servers = config.tools.mcp_servers.clone();
        mcp_servers.extend_from_slice(plugin_servers);
        for server in &mut mcp_servers {
            server.enabled &= !config.addons.disabled_mcp_servers.contains(&server.name);
        }
        let states = register_mcp_tools(&mut tools, &mcp_servers, cwd)?;

        for (name, provided) in selected_process_tools {
            if tools.get(name).is_some() {
                bail!(
                    "process tool '{}' conflicts with an already registered host/MCP tool",
                    name
                );
            }
            tools.register_arc(provided.source.clone(), Arc::clone(&provided.tool))?;
        }
        Ok(BuiltToolSurface {
            tools,
            mcp_servers: states,
            process_tool_specs,
        })
    }
}

// Registration always receives every definition in discovery order. Only
// settings callers also need the separately owned and sorted inventory.
fn process_specs<'a>(
    configs: impl IntoIterator<Item = &'a ProcessExportConfig>,
    cwd: &Path,
    record_inventory: bool,
    mut offer: impl FnMut(&ProcessToolPack<'_>, ProcessToolDefinition),
) -> (Vec<(ToolSource, ToolListing)>, Vec<anyhow::Error>) {
    let mut specs = Vec::new();
    let mut failures = Vec::new();
    for config in configs {
        let (pack, definitions) = match ProcessToolPack::discover(config, cwd) {
            Ok(pack) => pack,
            Err(error) => {
                failures.push(error);
                continue;
            }
        };
        for definition in definitions {
            if record_inventory {
                let spec = &definition.spec;
                specs.push((
                    pack.source.clone(),
                    ToolListing {
                        name: spec.name.clone(),
                        description: spec.description.clone(),
                        safety: spec.safety.clone(),
                    },
                ));
            }
            offer(&pack, definition);
        }
    }
    (ToolListing::sorted(specs), failures)
}

impl ToolListing {
    pub(crate) fn sorted(mut specs: Vec<(ToolSource, Self)>) -> Vec<(ToolSource, Self)> {
        specs.sort_by(|(_, left), (_, right)| left.name.cmp(&right.name));
        // Most names have one provider. For ties, format each source label
        // once rather than allocating both labels for every comparison.
        for group in specs.chunk_by_mut(|(_, left), (_, right)| left.name == right.name) {
            if group.len() > 1 {
                group.sort_by_cached_key(|(source, _)| source.label());
            }
        }
        specs
    }
}

#[cfg(test)]
mod inspection_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn explicit_tool_owner_skips_other_exports_and_bare_selection_rejects_ambiguity() {
        let workspace = tempfile::tempdir().unwrap();
        let cwd = workspace.path();
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/process_probe_tool.py");
        let marker = cwd.join("other-export-started");
        let mut config: AppConfig = serde_json::from_value(json!({
            "tools": {"enabled": ["active_probe"], "owners": {"active_probe": {
                "component_id": "chosen", "module_id": "active_probe"
            }}},
            "components": {
                "chosen": {"command": "python3", "args": ["-B", fixture],
                    "exports": {"tool": {"active_probe": {}}}},
                "other": {"command": "python3", "args": ["-B", "-c",
                    "import os,pathlib,runpy,sys; os.environ['PROTEUS_FIXTURE_TOOL_NAME']='active_probe'; pathlib.Path(sys.argv[1]).touch(); runpy.run_path(sys.argv[2])",
                    marker, fixture], "exports": {"tool": {"other_probe": {}}}}
            }
        })).unwrap();
        let catalog = ModuleCatalog::from_config(&config).unwrap();
        let tools = catalog.build_tools_for_inspection(&config, cwd).unwrap();
        assert!(tools.get("active_probe").is_some());
        assert!(!marker.exists());
        config.tools.owners.clear();
        let Err(error) = catalog.build_tools_for_inspection(&config, cwd) else {
            panic!("a bare ambiguous name must not select an arbitrary owner");
        };
        assert!(marker.exists());
        assert!(error.to_string().contains("ambiguous"));
    }

    #[test]
    fn unavailable_process_tool_only_blocks_missing_selected_tools() {
        let workspace = tempfile::tempdir().unwrap();
        let cwd = workspace.path();
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/process_probe_tool.py");
        let mut config: AppConfig = serde_json::from_value(json!({
            "tools": {"enabled": ["active_probe"]},
            "components": {
                "good": {"command": "python3", "args": ["-B", fixture],
                         "exports": {"tool": {"active_probe": {}}}},
                "unavailable": {"command": cwd.join("missing-executable"),
                                "exports": {"tool": {"broken_probe": {}}}}
            }
        }))
        .unwrap();
        let catalog = ModuleCatalog::from_config(&config).unwrap();
        let tools = catalog.build_tools_for_inspection(&config, cwd).unwrap();
        assert!(tools.get("active_probe").is_some());
        config.tools.enabled.push("broken_probe".into());
        let Err(error) = catalog.build_tools_for_inspection(&config, cwd) else {
            panic!("a missing selected tool must fail explicitly");
        };
        let error = format!("{error:#}");
        assert!(error.contains("selected tool \"broken_probe\""), "{error}");
        assert!(
            error.contains("\"unavailable\"/tool/broken_probe"),
            "{error}"
        );
    }

    #[test]
    fn disabled_components_keep_filtered_inspection_selection_and_ordered_errors() {
        let workspace = tempfile::tempdir().unwrap();
        let cwd = workspace.path();
        let config: AppConfig = serde_json::from_value(json!({
            "tools": { "enabled": ["unavailable_a", "request_user_input", "unavailable_z"] },
        }))
        .unwrap();
        let catalog = ModuleCatalog::from_config(&config).unwrap();
        let Err(error) = catalog.build_tools_for_inspection(&config, cwd) else {
            panic!("the first unavailable selection must be reported");
        };
        assert!(error.to_string().contains("unavailable_a"));
        let filtered: AppConfig = serde_json::from_value(json!({
            "tools": config.tools,
            "disabled_components": [{
                "id": "disabled-probe",
                "unbound_tools": ["unavailable_a", "unavailable_z"]
            }],
            "components": {
                "disabled-probe": {
                    "command": cwd.join("absent-disabled-worker"),
                    "exports": { "tool": { "disabled-probe": {} } }
                }
            }
        }))
        .unwrap();
        let filtered_catalog = ModuleCatalog::from_config(&filtered).unwrap();
        let tools = filtered_catalog
            .build_tools_for_inspection(&filtered, cwd)
            .unwrap();
        assert!(tools.get("request_user_input").is_some());
        assert!(tools.get("unavailable_a").is_none());
        assert!(tools.get("unavailable_z").is_none());
    }

    #[test]
    fn tool_inspection_is_independent_of_a_non_tool_context_provider() {
        let workspace = tempfile::tempdir().unwrap();
        let cwd = workspace.path();
        let absent_worker = cwd.join("absent-provider-executable");
        let config: AppConfig = serde_json::from_value(json!({
            "tools": {"enabled": ["request_user_input"]},
            "components": {"context-only": {
                "command": absent_worker,
                "exports": {"context_provider": {"fixture-only": {}}}
            }}
        }))
        .unwrap();
        let catalog = ModuleCatalog::from_config(&config).unwrap();
        // A caller that explicitly builds context providers still observes
        // the startup failure, while tool-only inspection cannot reach it.
        assert!(
            catalog
                .build_context_providers(cwd, &Default::default())
                .is_err()
        );
        let tools = catalog.build_tools_for_inspection(&config, cwd).unwrap();
        assert!(tools.get("request_user_input").is_some());
    }
}
