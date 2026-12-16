//! Agent Plugins 1.0 directory importer. It supplies existing skills/MCP
//! boundaries, never runtime exports or client-specific hooks.
mod manifest;
mod mcp;
mod paths;
#[cfg(test)]
mod tests;

use super::{ConfigInputs, config::expand_user_path_from};
use crate::domain::{
    AddonConfig, ConfiguredMcpServerConfig, SkillPackageRoot, SkillRuntimeSettings,
};
use anyhow::{Context, Result, bail};
use proteus_contracts::app_protocol::addons::AppAgentPluginState;
use std::{collections::BTreeSet, path::Path};

const MANIFEST_FILE: &str = "plugin.json";
const MCP_FILE: &str = "mcp.json";
const INPUT_DOCUMENTS: [&str; 2] = [MANIFEST_FILE, MCP_FILE];

pub(crate) struct ResolvedAddons {
    pub skills: SkillRuntimeSettings,
    pub servers: Vec<ConfiguredMcpServerConfig>,
    pub plugins: Vec<AppAgentPluginState>,
}

pub(crate) fn configured_roots(config: &AddonConfig) -> impl Iterator<Item = &Path> {
    config.plugins.iter().map(|plugin| plugin.path.as_path())
}

pub(crate) fn observe_inputs<'a>(
    inputs: &mut ConfigInputs,
    roots: impl IntoIterator<Item = &'a Path>,
    cwd: &Path,
) {
    for root in roots {
        let root = expand_user_path_from(Some(cwd), root);
        inputs.observe(&root);
        for name in INPUT_DOCUMENTS {
            inputs.observe(&root.join(name));
        }
    }
}

/// Read only fixed package metadata, with the same containment as loading.
/// Skill bodies are invocation-time data owned by the provider, not registry wiring.
pub(crate) fn fingerprint_documents<'a>(
    config: &'a AddonConfig,
    cwd: &'a Path,
) -> impl Iterator<Item = Vec<serde_json::Value>> + 'a {
    configured_roots(config).map(move |path| {
        let path = expand_user_path_from(Some(cwd), path);
        match path.canonicalize() {
            Ok(root) => INPUT_DOCUMENTS
                .into_iter()
                .map(|name| {
                    if name == MCP_FILE && std::fs::symlink_metadata(root.join(name)).is_err() {
                        return serde_json::Value::Null;
                    }
                    match paths::read_json(&root, name) {
                        Ok(value) => value,
                        Err(error) => serde_json::json!({"error":format!("{error:#}")}),
                    }
                })
                .collect::<Vec<_>>(),
            Err(error) => vec![serde_json::json!({"error":error.to_string()})],
        }
    })
}

pub(crate) fn resolve(config: &AddonConfig, cwd: &Path) -> ResolvedAddons {
    let mut result = ResolvedAddons {
        skills: SkillRuntimeSettings {
            disabled: config.disabled_skills.clone(),
            packages: vec![],
        },
        servers: vec![],
        plugins: vec![],
    };
    let mut names = BTreeSet::new();
    for plugin in &config.plugins {
        let path = expand_user_path_from(Some(cwd), plugin.path.as_path());
        let mut state = AppAgentPluginState {
            path,
            name: None,
            version: None,
            description: None,
            enabled: plugin.enabled,
            warnings: vec![],
            error: None,
        };
        let loaded = (|| -> Result<_> {
            let root = state
                .path
                .canonicalize()
                .context("plugin root is unavailable")?;
            if plugin
                .data_key
                .as_ref()
                .is_some_and(|key| key.trim().is_empty())
            {
                bail!("plugin data_key must not be empty");
            }
            let manifest =
                manifest::parse(paths::read_json(&root, MANIFEST_FILE)?, &mut state.warnings)?;
            if !names.insert(manifest.name.clone()) {
                bail!("duplicate Agent Plugin name: {}", manifest.name);
            }
            state.version = manifest.version;
            state.description = manifest.description;
            Ok((root, manifest.name))
        })();
        match loaded {
            Err(error) => state.error = Some(format!("{error:#}")),
            Ok((root, name)) => {
                let skills = root.join("skills");
                if std::fs::symlink_metadata(&skills).is_ok() {
                    match paths::contained(&root, &skills) {
                        Ok(path) if path.is_dir() => {
                            result.skills.packages.push(SkillPackageRoot {
                                id: name.clone(),
                                root: root.clone(),
                                enabled: plugin.enabled,
                            })
                        }
                        _ => state
                            .warnings
                            .push("invalid plugin skills directory".into()),
                    }
                }
                if std::fs::symlink_metadata(root.join(MCP_FILE)).is_ok() {
                    let loaded = (|| -> Result<mcp::McpFile> {
                        let file: mcp::McpFile =
                            serde_json::from_value(paths::read_json(&root, MCP_FILE)?)?;
                        if file.schema != mcp::MCP_SCHEMA {
                            bail!("unsupported or mismatched Agent Plugins MCP schema");
                        }
                        Ok(file)
                    })();
                    match loaded {
                        Err(error) => state
                            .warnings
                            .push(format!("plugin MCP disabled: {error:#}")),
                        Ok(file) => {
                            let root_key = root.to_string_lossy();
                            let data_key = plugin.data_key.as_deref().unwrap_or(&root_key);
                            let id = crate::digest_hex::sha256(data_key.as_bytes());
                            let data = cwd.join(".proteus/plugin-data").join(id);
                            let writable = (|| -> Result<_> {
                                if plugin.enabled {
                                    std::fs::create_dir_all(&data)?;
                                }
                                paths::resolve(&data)
                            })();
                            match writable {
                                Err(error) => state.warnings.push(format!(
                                    "plugin MCP data directory unavailable: {error:#}"
                                )),
                                Ok(data) => {
                                    for (server, value) in file.servers {
                                        let qualified = format!("{name}:{server}");
                                        match mcp::server(
                                            &qualified,
                                            value,
                                            &root,
                                            &data,
                                            plugin.enabled,
                                        ) {
                                            Ok(Some(server)) => result.servers.push(server),
                                            Ok(None) => state.warnings.push(format!(
                                                "unsupported MCP transport: {qualified}"
                                            )),
                                            Err(error) => state.warnings.push(format!(
                                                "invalid MCP server {qualified}: {error:#}"
                                            )),
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                state.path = root;
                state.name = Some(name);
            }
        }
        result.plugins.push(state);
    }
    result
}
