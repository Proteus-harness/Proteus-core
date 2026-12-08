use std::{fmt::Write, path::Path};

use proteus_contracts::app_protocol::config::ConfigTool;
use serde_json::Value;

use crate::{
    contracts::ToolRegistry,
    core::{AppConfig, config_files},
    domain::PermissionMode,
};

#[derive(Clone, Copy)]
pub(super) enum CatalogScope {
    Local,
    Cached,
    Active,
    All,
}

fn render_config_summary(
    config: &AppConfig,
    config_path: Option<&Path>,
    config_files: &[String],
    cwd: &Path,
    mode: PermissionMode,
    tools: &[ConfigTool],
    module_epoch: crate::core::ModuleEpoch,
) -> String {
    let mut text = String::from("Config summary\nconfig path: ");
    match config_path {
        Some(path) => write!(text, "{}", path.display()).unwrap(),
        None => text.push_str("(default discovery / none)"),
    }
    if !config_files.is_empty() {
        text.push_str("\nconfig files:");
        for path in config_files {
            write!(text, "\n  - {path}").unwrap();
        }
    }
    write!(
        text,
        "\ncwd: {}\nprofile: {}\nmodule epoch: {}",
        cwd.display(),
        config.profile.name,
        module_epoch.as_u64()
    )
    .unwrap();
    if let Ok(Some(model)) = config.selected_provider_profile() {
        write!(text, "\nmodel: {}/{}", model.provider, model.model).unwrap();
    }
    write!(text, "\npermission mode: {mode:?}\nmodules:").unwrap();
    for (kind, id) in config.modules.iter() {
        write!(text, "\n  {}: {id}", kind.as_str()).unwrap();
    }
    write!(
        text,
        "\nsubagent surface: {}\ntools.enabled:",
        config.agent_control.surface.as_str()
    )
    .unwrap();
    if config.tools.enabled.is_empty() {
        text.push_str("\n  (none)");
    } else {
        for tool in &config.tools.enabled {
            write!(text, "\n  - {tool}").unwrap();
        }
    }

    text.push_str("\nregistered tools:");
    if tools.is_empty() {
        text.push_str("\n  (none)");
    } else {
        for tool in tools {
            write!(
                text,
                "\n  - {} [{} {}] {}",
                tool.name, tool.source, tool.safety, tool.description
            )
            .unwrap();
        }
    }

    text
}

fn registered_tool_summaries(tools: &ToolRegistry) -> Vec<ConfigTool> {
    let mut summaries: Vec<_> = tools
        .iter()
        .map(|entry| {
            // A live spec may own a large schema, which the summary doesn't
            // use. Project one tool at a time instead of collecting schemas.
            let mut spec = entry.tool.spec();
            spec.name.shrink_to_fit();
            spec.description.shrink_to_fit();
            ConfigTool {
                name: spec.name,
                source: entry.source.label(),
                safety: format!("{:?}", spec.safety),
                supports_parallel_tool_calls: spec.supports_parallel_tool_calls,
                description: spec.description,
            }
        })
        .collect();
    summaries.sort_by(|left, right| {
        left.name
            .cmp(&right.name)
            .then_with(|| left.source.cmp(&right.source))
    });
    summaries
}

impl super::AppServerHandle {
    pub async fn config_summary(&self) -> Value {
        let summary =
            serde_json::to_value(self.config_summary_with_catalog(CatalogScope::All).await)
                .expect("config summary JSON");
        self.rearm_idle_worker_retirement().await;
        summary
    }

    /// Selected configuration is local data; remote discovery must not delay it.
    pub async fn local_config_summary(&self) -> Value {
        serde_json::to_value(self.config_summary_with_catalog(CatalogScope::Local).await)
            .expect("config summary JSON")
    }

    pub(super) async fn config_summary_with_catalog(
        &self,
        catalog: CatalogScope,
    ) -> proteus_contracts::app_protocol::config::ConfigSummary {
        self.project_config_summary(catalog).await.0
    }

    pub(super) async fn project_config_summary(
        &self,
        catalog: CatalogScope,
    ) -> (proteus_contracts::app_protocol::config::ConfigSummary, bool) {
        use proteus_contracts::app_protocol::config::*;
        let (snapshot, model_ref, reasoning, mode) = self.runtime.configuration_view().await;
        let module_epoch = snapshot.epoch;
        let config = snapshot.assembly_plan.config();
        use super::model_selection::{
            cached_inactive_model_options, inactive_model_options, local_model_options,
            selection_summary,
        };
        if matches!(catalog, CatalogScope::Local) {
            let snapshot = snapshot.clone();
            let mut providers = config
                .providers
                .values()
                .map(|profile| profile.provider.clone())
                .collect::<std::collections::BTreeSet<_>>();
            providers.extend(model_ref.iter().map(|model| model.provider.clone()));
            let _ = tokio::task::spawn_blocking(move || {
                for provider in providers {
                    snapshot.registry.preload_model_catalog(&provider);
                }
            })
            .await;
        }
        let active_catalog = |result: anyhow::Result<_>| {
            result.or_else(|error| {
                model_ref
                    .as_ref()
                    .and_then(|model| snapshot.registry.last_model_catalog(&model.provider))
                    .map(Some)
                    .ok_or(error)
            })
        };
        let mut catalog_pending = false;
        let (mut selection, inactive_options) = match catalog {
            CatalogScope::Local | CatalogScope::Cached => {
                let (local, inactive) = local_model_options(config, &model_ref, &reasoning);
                let inactive = cached_inactive_model_options(inactive, &snapshot.registry);
                match model_ref.as_ref().and_then(|model| {
                    snapshot
                        .registry
                        .cached_model_catalog(&model.provider)
                        .or_else(|| {
                            snapshot
                                .registry
                                .last_model_catalog(&model.provider)
                                .map(Some)
                        })
                }) {
                    Some(active) => (
                        selection_summary(config, &model_ref, &reasoning, Ok(active)),
                        inactive,
                    ),
                    None => {
                        catalog_pending = model_ref.is_some();
                        (local, inactive)
                    }
                }
            }
            CatalogScope::Active => {
                let (_, inactive) = local_model_options(config, &model_ref, &reasoning);
                let active = snapshot.registry.interactive_model_catalog().await;
                (
                    selection_summary(config, &model_ref, &reasoning, active_catalog(active)),
                    cached_inactive_model_options(inactive, &snapshot.registry),
                )
            }
            CatalogScope::All => {
                let (active, inactive) = tokio::join!(
                    snapshot.registry.interactive_model_catalog(),
                    inactive_model_options(config, model_ref.as_ref(), &snapshot.registry),
                );
                (
                    selection_summary(config, &model_ref, &reasoning, active_catalog(active)),
                    inactive,
                )
            }
        };
        let registered_tools = registered_tool_summaries(&snapshot.registry.tools);
        let session_settings =
            super::session_settings::compose(self, mode, &model_ref, &reasoning, &selection).await;
        let model_options = if selection.models.is_empty() {
            inactive_options
        } else {
            // This is the final list; keep any existing capacity, but don't
            // reserve extra rows for growth after merging the known suffix.
            selection.models.reserve_exact(inactive_options.len());
            selection.models.extend(inactive_options);
            selection.models
        };
        let config_files = config_files(self.config_path.as_deref())
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>();
        let summary = ConfigSummary {
            display_text: render_config_summary(
                config,
                self.config_path.as_deref(),
                &config_files,
                &self.cwd,
                mode,
                &registered_tools,
                module_epoch,
            ),
            config_path: self.config_path.as_ref().map(|p| p.display().to_string()),
            config_files,
            cwd: self.cwd.display().to_string(),
            session_dir: self.runtime.session_dir().map(|p| p.display().to_string()),
            profile: config.profile.name.clone(),
            model: model_ref.map(|model| ConfigModel {
                label: format!("{}/{}", model.provider, model.model),
                provider: model.provider,
                name: model.model,
            }),
            model_options,
            session_settings,
            model_catalog_error: selection.error,
            reasoning: ConfigReasoning {
                enabled: reasoning.is_enabled(),
                effort: reasoning.effort,
                effort_options: selection.efforts,
                summary: reasoning.summary,
                budget_tokens: reasoning.budget_tokens,
            },
            permission_mode: format!("{mode:?}"),
            module_epoch: module_epoch.as_u64(),
            modules: config
                .modules
                .iter()
                .map(|(slot, id)| ConfigModule {
                    slot: slot.as_str().into(),
                    id: id.into(),
                })
                .collect(),
            tools_enabled: config.tools.enabled.clone(),
            registered_tools,
            components: config
                .components
                .iter()
                .map(|(id, component)| ConfigComponent {
                    id: id.clone(),
                    exports: component
                        .exports()
                        .map(|(slot, module_id, _)| ConfigComponentExport {
                            slot: slot.to_string(),
                            module_id: module_id.to_owned(),
                        })
                        .collect(),
                })
                .collect(),
            activity: None,
        };
        (summary, catalog_pending)
    }
}

#[cfg(test)]
mod tests {
    use proteus_contracts::app_protocol::config::ConfigSummary;

    #[tokio::test]
    async fn config_text_and_json_use_the_same_registered_tools() {
        let root = tempfile::tempdir().unwrap();
        let config_path = root.path().join("config.toml");
        let mut config = crate::test_model::config();
        crate::test_model::add_direct_patch_tool(&mut config);
        config.tools.enabled = vec!["apply_patch".into()];
        std::fs::write(&config_path, toml::to_string(&config).unwrap()).unwrap();
        let server =
            super::super::AgentAppServer::launch(config, root.path().into(), Some(&config_path))
                .await
                .unwrap();
        let summary: ConfigSummary =
            serde_json::from_value(server.local_config_summary().await).unwrap();
        assert!(!summary.registered_tools.is_empty());
        let mut lines = summary.display_text.lines();
        assert!(lines.by_ref().any(|line| line == "registered tools:"));
        for tool in &summary.registered_tools {
            let expected = format!(
                "  - {} [{} {}] {}",
                tool.name, tool.source, tool.safety, tool.description
            );
            for line in expected.lines() {
                assert_eq!(lines.next(), Some(line));
            }
        }
        assert!(lines.next().is_none());
        server.shutdown().await;
    }
}
