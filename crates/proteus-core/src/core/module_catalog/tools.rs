use std::{path::Path, sync::Arc};

use anyhow::{Result, bail};

use crate::{
    contracts::{ToolRegistry, ToolSource, register_provider_tools},
    core::AppConfig,
    domain::ToolSpec,
    tools::{BuiltinToolProvider, is_builtin_tool_name, register_mcp_tools},
};

use super::ModuleCatalog;

pub(crate) struct BuiltToolSurface {
    pub tools: ToolRegistry,
    pub mcp_servers: Vec<proteus_contracts::app_protocol::addons::AppMcpServerState>,
    /// Read-only discovery, including disabled tools. Never an execution registry.
    pub process_tool_specs: Vec<(ToolSource, ToolSpec)>,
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

    pub(crate) fn build_tools(
        &self,
        config: &AppConfig,
        cwd: &Path,
        skills: &crate::domain::SkillRuntimeSettings,
        plugin_servers: &[crate::domain::ConfiguredMcpServerConfig],
    ) -> Result<BuiltToolSurface> {
        let mut tools = ToolRegistry::new();
        let discovery =
            crate::process_adapters::build_process_tools(&self.process_tools, cwd, skills)?;
        let process_tools_by_name = discovery.tools;
        let mut process_tool_specs = process_tools_by_name
            .values()
            .map(|provided| (provided.source.clone(), provided.tool.spec()))
            .collect::<Vec<_>>();
        process_tool_specs.sort_by(|(_, left), (_, right)| left.name.cmp(&right.name));
        let builtin_names = config
            .tools
            .enabled
            .iter()
            .filter(|name| is_builtin_tool_name(name))
            .cloned()
            .collect::<Vec<_>>();
        if let Some(name) = config.tools.enabled.iter().find(|name| {
            config.behavior_tools.is_none()
                && !is_builtin_tool_name(name)
                && !process_tools_by_name.contains_key(*name)
        }) {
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

        for name in &config.tools.enabled {
            let Some(provided) = process_tools_by_name.get(name) else {
                continue;
            };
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

#[cfg(test)]
mod inspection_tests {
    use super::*;
    use serde_json::json;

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
