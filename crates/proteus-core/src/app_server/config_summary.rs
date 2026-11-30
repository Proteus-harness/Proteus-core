use std::path::Path;

use proteus_contracts::app_protocol::config::ConfigTool;
use serde_json::Value;

use crate::{
    contracts::ToolSource,
    core::{AppConfig, config_files},
    domain::PermissionMode,
};

fn render_config_summary(
    config: &AppConfig,
    config_path: Option<&Path>,
    config_files: &[String],
    cwd: &Path,
    mode: PermissionMode,
    tools: &[ConfigTool],
    module_epoch: crate::core::ModuleEpoch,
) -> String {
    let mut lines = Vec::new();
    lines.push("Config summary".to_owned());
    lines.push(format!(
        "config path: {}",
        config_path
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "(default discovery / none)".to_owned())
    ));
    if !config_files.is_empty() {
        lines.push("config files:".to_owned());
        for path in config_files {
            lines.push(format!("  - {path}"));
        }
    }
    lines.push(format!("cwd: {}", cwd.display()));
    lines.push(format!("profile: {}", config.profile.name));
    lines.push(format!("module epoch: {}", module_epoch.as_u64()));
    if let Ok(model) = config.active_model_config() {
        lines.push(format!("model: {}/{}", model.provider, model.model));
    }
    lines.push(format!("permission mode: {mode:?}"));
    lines.push("modules:".to_owned());
    for (kind, id) in config.modules.iter() {
        lines.push(format!("  {}: {id}", kind.as_str()));
    }
    lines.push(format!(
        "subagent surface: {}",
        config.agent_control.surface.as_str()
    ));

    lines.push("tools.enabled:".to_owned());
    if config.tools.enabled.is_empty() {
        lines.push("  (none)".to_owned());
    } else {
        for tool in &config.tools.enabled {
            lines.push(format!("  - {tool}"));
        }
    }

    lines.push("registered tools:".to_owned());
    if tools.is_empty() {
        lines.push("  (none)".to_owned());
    } else {
        for tool in tools {
            lines.push(format!(
                "  - {} [{} {}] {}",
                tool.name, tool.source, tool.safety, tool.description
            ));
        }
    }

    lines.join("\n")
}

fn registered_tool_summaries(tools: Vec<(ToolSource, crate::domain::ToolSpec)>) -> Vec<ConfigTool> {
    let mut summaries = Vec::with_capacity(tools.len());
    for (source, mut spec) in tools {
        // A Tool can return spare capacity; don't retain it in the summary.
        spec.name.shrink_to_fit();
        spec.description.shrink_to_fit();
        summaries.push(ConfigTool {
            name: spec.name,
            source: source.label(),
            safety: format!("{:?}", spec.safety),
            supports_parallel_tool_calls: spec.supports_parallel_tool_calls,
            description: spec.description,
        });
    }
    summaries
}

pub(super) fn configured_model_options(config: &AppConfig) -> Vec<crate::domain::ModelRef> {
    let mut options = Vec::new();
    if let Ok(model) = config.active_model_config() {
        options.push(crate::domain::ModelRef::new(model.provider, model.model));
    }
    for profile in config.providers.values() {
        if !options
            .iter()
            .any(|item| item.provider == profile.provider && item.model == profile.model)
        {
            options.push(crate::domain::ModelRef::new(
                &profile.provider,
                &profile.model,
            ));
        }
    }
    options
}

pub(super) fn configured_reasoning_effort_options(
    config: &AppConfig,
    active_model: &crate::domain::ModelRef,
    reasoning: &crate::domain::ReasoningConfig,
) -> Vec<String> {
    let mut options = Vec::new();
    for profile in matching_provider_profiles(config, active_model) {
        push_unique_strings(&mut options, &profile.reasoning_efforts);
        if let Some(effort) = profile.reasoning.effort.as_deref() {
            push_unique(&mut options, effort);
        }
    }

    if let Some(effort) = reasoning.effort.as_deref() {
        push_unique(&mut options, effort);
    }

    options
}

fn matching_provider_profiles<'a>(
    config: &'a AppConfig,
    active_model: &crate::domain::ModelRef,
) -> Vec<&'a crate::core::ProviderProfileConfig> {
    let mut profiles = Vec::new();
    if let Some(profile) = active_provider_profile(config) {
        profiles.push(profile);
    }
    profiles.extend(config.providers.values().filter(|profile| {
        profile.provider == active_model.provider && profile.model == active_model.model
    }));
    profiles
}

fn active_provider_profile(config: &AppConfig) -> Option<&crate::core::ProviderProfileConfig> {
    config
        .active_provider
        .as_ref()
        .and_then(|id| config.providers.get(id))
}

fn push_unique_strings(options: &mut Vec<String>, values: &[String]) {
    for value in values {
        push_unique(options, value);
    }
}

fn push_unique(options: &mut Vec<String>, value: &str) {
    let value = value.trim();
    if value.is_empty() || options.iter().any(|item| item == value) {
        return;
    }
    options.push(value.to_owned());
}

impl super::AppServerHandle {
    pub async fn config_summary(&self) -> Value {
        let summary = self.config_summary_with_catalog(true).await;
        self.rearm_idle_worker_retirement().await;
        summary
    }

    /// Selected configuration is local data; remote discovery must not delay it.
    pub async fn local_config_summary(&self) -> Value {
        self.config_summary_with_catalog(false).await
    }

    async fn config_summary_with_catalog(&self, discover: bool) -> Value {
        use proteus_contracts::app_protocol::config::*;
        let (snapshot, model_ref, reasoning, mode) = self.runtime.configuration_view().await;
        let module_epoch = snapshot.epoch;
        let config = snapshot.assembly_plan.config();
        let (mut selection, inactive_options) = if discover {
            let (active_catalog, inactive) = tokio::join!(
                snapshot.registry.model_catalog(),
                super::model_selection::inactive_model_options(
                    config,
                    model_ref.as_ref(),
                    &snapshot.registry,
                ),
            );
            (
                super::model_selection::selection_summary(
                    config,
                    &model_ref,
                    &reasoning,
                    active_catalog,
                ),
                inactive,
            )
        } else {
            super::model_selection::local_model_options(config, &model_ref, &reasoning)
        };
        let registered_tools = registered_tool_summaries(snapshot.registry.tools.entries());
        let session_settings =
            super::session_settings::compose(self, mode, &model_ref, &reasoning, &selection).await;
        selection.models.extend(inactive_options);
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
            model: model_ref.as_ref().map(|model| ConfigModel {
                provider: model.provider.clone(),
                name: model.model.clone(),
                label: format!("{}/{}", model.provider, model.model),
            }),
            model_options: selection.models,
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
        serde_json::to_value(summary).expect("config summary JSON")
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
