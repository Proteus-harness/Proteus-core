use std::{borrow::Cow, fmt::Write};

use proteus_contracts::app_protocol::config::{ConfigSummary, ConfigTool};
use serde_json::Value;

use crate::contracts::ToolRegistry;

#[derive(Clone, Copy)]
pub(super) enum CatalogScope {
    Local,
    Cached,
    Active,
    All,
}

fn render_config_summary(summary: &ConfigSummary, subagent_surface: &str) -> String {
    let mut text = String::from("Config summary\nconfig path: ");
    text.push_str(
        summary
            .config_path
            .as_deref()
            .unwrap_or("(default discovery / none)"),
    );
    if !summary.config_files.is_empty() {
        text.push_str("\nconfig files:");
        for path in &summary.config_files {
            write!(text, "\n  - {path}").unwrap();
        }
    }
    write!(
        text,
        "\ncwd: {}\nprofile: {}\nmodule epoch: {}",
        summary.cwd, summary.profile, summary.module_epoch
    )
    .unwrap();
    if let Some(model) = &summary.model {
        write!(text, "\nmodel: {}", model.label).unwrap();
    }
    write!(
        text,
        "\npermission mode: {}\nmodules:",
        summary.permission_mode
    )
    .unwrap();
    for module in &summary.modules {
        write!(text, "\n  {}: {}", module.slot, module.id).unwrap();
    }
    write!(
        text,
        "\nsubagent surface: {subagent_surface}\ntools.enabled:"
    )
    .unwrap();
    if summary.tools_enabled.is_empty() {
        text.push_str("\n  (none)");
    } else {
        for tool in &summary.tools_enabled {
            write!(text, "\n  - {tool}").unwrap();
        }
    }

    text.push_str("\nregistered tools:");
    if summary.registered_tools.is_empty() {
        text.push_str("\n  (none)");
    } else {
        let tools = &summary.registered_tools;
        if tools.len() >= 32
            || tools
                .first()
                .is_some_and(|tool| tool.description.len() >= 16 * 1024)
            || tools
                .last()
                .is_some_and(|tool| tool.description.len() >= 16 * 1024)
        {
            reserve_tool_display(&mut text, tools);
        }
        for tool in tools {
            text.push_str("\n  - ");
            text.push_str(&tool.name);
            text.push_str(" [");
            text.push_str(&tool.source);
            text.push(' ');
            text.push_str(&tool.safety);
            text.push_str("] ");
            text.push_str(&tool.description);
        }
    }

    text
}

#[inline(never)]
fn reserve_tool_display(text: &mut String, tools: &[ConfigTool]) {
    const SEPARATORS: usize = "\n  - ".len() + " [".len() + " ".len() + "] ".len();
    // Descriptions can dominate the text. Size the final append once from
    // already owned UTF-8 strings rather than growing tier by tier.
    let extra = tools.iter().fold(0usize, |total, tool| {
        total.saturating_add(
            SEPARATORS
                + tool.name.len()
                + tool.source.len()
                + tool.safety.len()
                + tool.description.len(),
        )
    });
    let _ = text.try_reserve_exact(extra);
}

#[cfg(test)]
#[test]
fn tool_display_keeps_utf8_fields_and_exact_wide_capacity() {
    let mut summary = ConfigSummary::default();
    for (count, repeats) in [(1, 1), (31, 2), (32, 12), (33, 12), (2, 2_048)] {
        summary.registered_tools = (0..count)
            .map(|index| ConfigTool {
                name: format!("tool {index}\n"),
                source: "work/🧪".into(),
                safety: "[mode]".into(),
                description: "Résumé 例\0\n".repeat(repeats),
                ..Default::default()
            })
            .collect();
        let mut tail = String::from("\nregistered tools:");
        for tool in &summary.registered_tools {
            write!(
                tail,
                "\n  - {} [{} {}] {}",
                tool.name, tool.source, tool.safety, tool.description
            )
            .unwrap();
        }
        let display = render_config_summary(&summary, "fixture");
        assert!(display.ends_with(&tail));
        if count >= 32 || repeats >= 2_048 {
            assert_eq!(display.capacity(), display.len());
        }
    }
}

fn registered_tool_summaries(tools: &ToolRegistry) -> Vec<ConfigTool> {
    let mut summaries: Vec<_> = tools
        .iter()
        .map(|entry| {
            let spec = entry.tool.display_spec();
            let safety = crate::tool_diagnostics::tool_safety_label(&spec.safety).to_owned();
            let supports_parallel_tool_calls = spec.supports_parallel_tool_calls;
            // Keep only the two strings this view actually shows. Dynamic
            // adapters can still transfer them from their fresh owned sample.
            let (mut name, mut description) = match spec {
                Cow::Borrowed(spec) => (spec.name.clone(), spec.description.clone()),
                Cow::Owned(spec) => (spec.name, spec.description),
            };
            name.shrink_to_fit();
            description.shrink_to_fit();
            ConfigTool {
                name,
                source: entry.source.label(),
                safety,
                supports_parallel_tool_calls,
                description,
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
        let (summary, _) = self.project_config_summary(CatalogScope::All).await;
        serde_json::to_value(summary).expect("config summary JSON")
    }

    pub(super) async fn config_status_summary(&self, catalog: CatalogScope) -> ConfigSummary {
        self.project_config_summary(catalog).await.0
    }

    /// Selected configuration is local data; remote discovery must not delay it.
    pub async fn local_config_summary(&self) -> Value {
        let (summary, _) = self.project_config_summary(CatalogScope::Local).await;
        serde_json::to_value(summary).expect("config summary JSON")
    }

    pub(super) async fn project_config_summary(
        &self,
        catalog: CatalogScope,
    ) -> (proteus_contracts::app_protocol::config::ConfigSummary, bool) {
        self.project_config_view(catalog, self.runtime.configuration_view().await)
            .await
    }

    pub(super) async fn project_config_view(
        &self,
        catalog: CatalogScope,
        mut state: crate::core::RuntimeExecutionState,
    ) -> (proteus_contracts::app_protocol::config::ConfigSummary, bool) {
        use proteus_contracts::app_protocol::config::*;
        let snapshot = &state.runtime;
        let model_ref = &state.model_ref;
        let module_epoch = snapshot.epoch;
        let config = snapshot.assembly_plan.config();
        use super::model_selection::{
            cached_inactive_model_catalogs, configured_inactive_model_groups,
            inactive_model_catalogs, selection_summary,
        };
        if matches!(catalog, CatalogScope::Local) {
            let snapshot = snapshot.clone();
            let active_provider = model_ref.as_ref().map(|model| model.provider.clone());
            let _ = tokio::task::spawn_blocking(move || {
                let mut providers = std::collections::BTreeSet::new();
                providers.extend(snapshot.assembly_plan.config().model_connections());
                providers.extend(
                    snapshot
                        .assembly_plan
                        .config()
                        .providers
                        .values()
                        .map(|profile| profile.provider.as_str())
                        .chain(active_provider.as_deref()),
                );
                for provider in providers {
                    if snapshot.assembly_plan.config().model_enabled(provider) {
                        snapshot.registry.preload_model_catalog(provider);
                    }
                }
            })
            .await;
        }
        let active_catalog = |result: anyhow::Result<_>| {
            result.or_else(|error| {
                model_ref
                    .as_ref()
                    .and_then(|model| snapshot.registry.last_shared_model_catalog(&model.provider))
                    .map(Some)
                    .ok_or(error)
            })
        };
        let last_catalog = |provider: &str| snapshot.registry.last_shared_model_catalog(provider);
        let (active, inactive_catalogs, catalog_pending, rearm_idle) = match catalog {
            CatalogScope::All => {
                let (active, inactive) = tokio::join!(
                    snapshot.registry.discover_active_model_catalog(),
                    inactive_model_catalogs(config, model_ref.as_ref(), &snapshot.registry),
                );
                (
                    active_catalog(active.map(|(catalog, _)| catalog)),
                    inactive,
                    false,
                    true,
                )
            }
            scope => {
                let groups = configured_inactive_model_groups(config, model_ref.as_ref());
                let cached_inactive = || cached_inactive_model_catalogs(groups, last_catalog);
                if matches!(scope, CatalogScope::Active) {
                    let active = snapshot.registry.discover_active_model_catalog().await;
                    let rearm_idle = !matches!(&active, Ok((_, false)));
                    (
                        active_catalog(active.map(|(catalog, _)| catalog)),
                        cached_inactive(),
                        false,
                        rearm_idle,
                    )
                } else {
                    let inactive = cached_inactive();
                    let display = model_ref.as_ref().and_then(|model| {
                        snapshot.registry.model_catalog_for_display(&model.provider)
                    });
                    // A cached negative uses the same configured rows as a miss,
                    // but only a miss is pending discovery.
                    let pending = model_ref.is_some() && display.is_none();
                    (Ok(display.flatten()), inactive, pending, false)
                }
            }
        };
        let mut selection = selection_summary(config, model_ref, &state.reasoning, active);
        selection.project_active_reasoning(
            &snapshot.registry,
            model_ref.as_ref(),
            &mut state.reasoning,
        );
        let registered_tools = registered_tool_summaries(&snapshot.registry.tools);
        let session_settings = super::session_settings::compose(self, &state, &selection).await;
        let reasoning = state.reasoning;
        let mode = state.permission_mode;
        let mut model_options = selection.models;
        inactive_catalogs.append_to(&mut model_options);
        // Report the file list captured with the applied module epoch, not
        // files currently present on disk but not yet loaded.
        let config_files = snapshot
            .assembly_plan
            .config_files
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>();
        let mut summary = ConfigSummary {
            display_text: String::new(),
            config_path: self.config_path.as_ref().map(|p| p.display().to_string()),
            config_files,
            cwd: self.cwd.display().to_string(),
            session_dir: self.runtime.session_dir().map(|p| p.display().to_string()),
            profile: config.profile.name.clone(),
            model: state.model_ref.map(|model| ConfigModel {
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
            tools_enabled: config.available_tools().cloned().collect(),
            registered_tools,
            components: config
                .enabled_components()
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
        // The plain-text view describes the same active session snapshot as JSON.
        summary.display_text =
            render_config_summary(&summary, config.agent_control.surface.as_str());
        // A warm active catalog did not use a worker. Resetting the idle
        // interval on every cache hit can keep unrelated workers resident.
        if rearm_idle {
            self.rearm_idle_worker_retirement().await;
        }
        (summary, catalog_pending)
    }
}

#[cfg(test)]
mod tests {
    use proteus_contracts::app_protocol::config::ConfigSummary;

    #[test]
    fn config_text_shows_only_the_active_model() {
        use proteus_contracts::app_protocol::config::{ConfigModel, ModelOption};

        let mut summary = ConfigSummary {
            model: Some(ConfigModel {
                provider: "profile".into(),
                name: "live".into(),
                label: "profile/live".into(),
            }),
            model_options: vec![ModelOption {
                provider: "profile".into(),
                name: "configured-default".into(),
                label: "profile/configured-default".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let text = super::render_config_summary(&summary, "none");
        assert!(text.lines().any(|line| line == "model: profile/live"));
        assert!(!text.contains("configured-default"));

        summary.model = None;
        let text = super::render_config_summary(&summary, "none");
        assert!(!text.lines().any(|line| line.starts_with("model:")));
    }

    #[test]
    fn config_tool_listing_borrows_static_specs_and_rereads_dynamic_tools() {
        use crate::{
            contracts::{Tool, ToolContext, ToolRegistry},
            domain::{ToolCall, ToolResult, ToolSafety, ToolSpec},
        };
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        struct Fixture {
            spec: ToolSpec,
            static_spec: bool,
            reads: Arc<AtomicUsize>,
        }

        #[async_trait::async_trait]
        impl Tool for Fixture {
            fn spec(&self) -> ToolSpec {
                let read = self.reads.fetch_add(1, Ordering::Relaxed);
                let mut spec = self.spec.clone();
                if !self.static_spec {
                    spec.description = format!("fresh {read}");
                }
                spec
            }

            fn display_spec(&self) -> super::Cow<'_, ToolSpec> {
                if self.static_spec {
                    super::Cow::Borrowed(&self.spec)
                } else {
                    super::Cow::Owned(self.spec())
                }
            }

            async fn invoke(&self, _: &ToolCall, _: ToolContext) -> anyhow::Result<ToolResult> {
                unreachable!("inventory never invokes a tool")
            }
        }

        let mut tools = ToolRegistry::new();
        let static_reads = Arc::new(AtomicUsize::new(0));
        let dynamic_reads = Arc::new(AtomicUsize::new(0));
        for (name, static_spec, reads) in [
            ("b-static", true, Arc::clone(&static_reads)),
            ("a-dynamic", false, Arc::clone(&dynamic_reads)),
        ] {
            tools.register(Fixture {
                spec: ToolSpec::new(
                    name, "🙂 fixture",
                    serde_json::json!({"type": "object", "description": "large schema".repeat(4096)}),
                    ToolSafety::ReadOnly,
                ).with_parallel_tool_calls(true),
                static_spec,
                reads,
            }).unwrap();
        }

        let first = super::registered_tool_summaries(&tools);
        let second = super::registered_tool_summaries(&tools);
        assert_eq!(first[0].name, "a-dynamic");
        assert_ne!(first[0].description, second[0].description);
        assert_eq!(dynamic_reads.load(Ordering::Relaxed), 3);
        assert_eq!(static_reads.load(Ordering::Relaxed), 1);
        assert_eq!(first[1], second[1]);
        assert_eq!(first[1].description, "🙂 fixture");
        assert_eq!(first[1].safety, "ReadOnly");
        assert!(first[1].supports_parallel_tool_calls);
    }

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
        for command in ["/status", "/model", "/mode"] {
            let status = server.execute_command(None, command).await.unwrap();
            assert_eq!(
                status,
                proteus_contracts::app_protocol::commands::CommandOutput::Display {
                    text: serde_json::to_string_pretty(&server.config_summary().await).unwrap(),
                },
            );
        }
        server.shutdown().await;
    }
}
