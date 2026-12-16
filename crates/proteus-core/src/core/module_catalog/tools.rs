use std::{path::Path, sync::Arc};

use anyhow::{Result, bail};

use crate::{
    contracts::{ToolRegistry, ToolSource, register_provider_tools},
    core::AppConfig,
    tools::{BuiltinToolProvider, is_builtin_tool_name, register_mcp_tools},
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
        self.build_tools(config, cwd, &addons.skills, &addons.servers)
            .map(|surface| surface.tools)
    }

    pub(crate) fn discover_tool_specs(
        &self,
        cwd: &Path,
    ) -> Result<(Vec<(ToolSource, ToolListing)>, Vec<anyhow::Error>)> {
        let discovery = crate::process_adapters::build_process_tools(
            &self.process_tools,
            cwd,
            &Default::default(),
        )?;
        Ok((process_specs(&discovery), discovery.failures))
    }

    pub(crate) fn build_tools(
        &self,
        config: &AppConfig,
        cwd: &Path,
        skills: &crate::domain::SkillRuntimeSettings,
        plugin_servers: &[crate::domain::ConfiguredMcpServerConfig],
    ) -> Result<BuiltToolSurface> {
        let mut tools = ToolRegistry::new();
        let filtered;
        let selected = if config.disabled_components.is_empty() {
            &config.tools.enabled
        } else {
            filtered = config.available_tools().cloned().collect::<Vec<_>>();
            &filtered
        };
        let owners = &config.tools.owners;
        // An unqualified legacy selection may need any declared export. When
        // every selected process tool has a binding, no discovery is necessary
        // outside that set. The settings catalog can discover those on demand.
        let candidates = if !owners.is_empty()
            && selected
                .iter()
                .all(|name| is_builtin_tool_name(name) || owners.contains_key(name))
        {
            self.process_tools
                .iter()
                .filter(|export| {
                    selected
                        .iter()
                        .filter_map(|name| owners.get(name))
                        .any(|owner| {
                            owner.component_id == export.component_id()
                                && owner.module_id == export.module_id()
                        })
                })
                .cloned()
                .collect::<Vec<_>>()
        } else {
            self.process_tools.clone()
        };
        let discovery = crate::process_adapters::build_process_tools(&candidates, cwd, skills)?;
        let process_tool_specs = process_specs(&discovery);
        let mut selected_process_tools = Vec::new();
        let builtin_names = selected
            .iter()
            .filter(|name| is_builtin_tool_name(name))
            .cloned()
            .collect::<Vec<_>>();
        for name in selected.iter().filter(|name| !is_builtin_tool_name(name)) {
            let owner = owners.get(name);
            let mut offered = discovery
                .tools
                .get(name)
                .into_iter()
                .flatten()
                .filter(|item| {
                    owner.is_none_or(|owner| item.source.process_owner() == Some(owner))
                });
            if let Some(tool) = offered.next() {
                if offered.next().is_some() {
                    bail!(
                        "selected tool {name:?} is ambiguous; specify its component_id and module_id in tools.owners"
                    );
                }
                selected_process_tools.push(tool);
                continue;
            }
            if config.behavior_tools.is_some() && owner.is_none() {
                continue;
            }
            if let Some(owner) = owner {
                let errors = discovery
                    .failures
                    .iter()
                    .map(|error| format!("{error:#}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                bail!(
                    "selected tool {name:?} was not supplied by {}/tool/{}: {errors}",
                    owner.component_id,
                    owner.module_id
                );
            }
            if !discovery.failures.is_empty() {
                let failures = discovery
                    .failures
                    .iter()
                    .map(|error| format!("{error:#}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                bail!(
                    "selected tool {name:?} is unavailable; process tool discovery failed:\n{failures}"
                );
            }
            bail!(
                "unsupported tool: '{name}'. Configure a process Tool module that provides it or remove it from tools.enabled."
            );
        }
        for error in discovery.failures {
            eprintln!("warning: {error:#}");
        }

        let builtin_tools = BuiltinToolProvider::new(builtin_names);
        register_provider_tools(&mut tools, &builtin_tools)?;
        let mut mcp_servers = config.tools.mcp_servers.clone();
        mcp_servers.extend_from_slice(plugin_servers);
        for server in &mut mcp_servers {
            server.enabled &= !config.addons.disabled_mcp_servers.contains(&server.name);
        }
        let states = register_mcp_tools(&mut tools, &mcp_servers, cwd)?;

        for provided in selected_process_tools {
            let spec = provided.tool.spec();
            if tools.get(&spec.name).is_some() {
                bail!(
                    "process tool '{}' conflicts with an already registered host/MCP tool",
                    spec.name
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

pub(crate) fn process_specs(
    discovery: &crate::process_adapters::ProcessToolDiscovery,
) -> Vec<(ToolSource, ToolListing)> {
    let mut specs = discovery
        .tools
        .values()
        .flatten()
        .map(|provided| {
            (
                provided.source.clone(),
                ToolListing::from(provided.tool.spec()),
            )
        })
        .collect::<Vec<_>>();
    specs.sort_by(|(left_owner, left), (right_owner, right)| {
        left.name
            .cmp(&right.name)
            .then_with(|| left_owner.label().cmp(&right_owner.label()))
    });
    specs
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
