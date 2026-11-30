use std::collections::BTreeSet;

use crate::{
    contracts::ToolSource,
    core::{AppConfig, agent_control},
    domain::{ToolSafety, ToolSpec},
};

use super::{ToolTopology, TopologyWarning};

pub(super) fn build_tools(
    config: &AppConfig,
    registered_tools: &[(ToolSource, ToolSpec)],
    warnings: &mut Vec<TopologyWarning>,
) -> Vec<ToolTopology> {
    let mut tools = registered_tools
        .iter()
        .map(|(source, spec)| ToolTopology {
            name: spec.name.clone(),
            description: spec.description.clone(),
            safety: tool_safety_label(&spec.safety).to_owned(),
            source: source.label(),
            owner: source.process_owner().cloned(),
            enabled: tool_enabled(config, source, &spec.name),
            runtime_managed: runtime_managed_tool(source),
            registered: true,
            input_schema: spec.input_schema.clone(),
        })
        .collect::<Vec<_>>();

    warnings
        .extend(missing_enabled_tool_messages(config, registered_tools).map(TopologyWarning::warn));

    tools.sort_by(|left, right| left.name.cmp(&right.name));
    tools
}

pub(crate) fn missing_enabled_tool_messages<'a>(
    config: &'a AppConfig,
    tools: &'a [(ToolSource, ToolSpec)],
) -> impl Iterator<Item = String> + 'a {
    let enabled = config
        .tools
        .enabled
        .iter()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    let known = tools
        .iter()
        .map(|(_, spec)| spec.name.as_str())
        .collect::<BTreeSet<_>>();
    enabled.into_iter().filter_map(move |name| {
        (!known.contains(name))
            .then(|| format!("tools.enabled contains {name}, but no registered tool provides it"))
    })
}

fn tool_enabled(config: &AppConfig, source: &ToolSource, name: &str) -> bool {
    config.tools.enabled.iter().any(|enabled| enabled == name) || runtime_managed_tool(source)
}

pub(crate) fn runtime_managed_tool(source: &ToolSource) -> bool {
    agent_control::owns_tool_source(source)
        || matches!(
            source,
            ToolSource::ProviderHosted { .. } | ToolSource::Mcp { .. }
        )
}

pub(crate) fn tool_safety_label(safety: &ToolSafety) -> &'static str {
    match safety {
        ToolSafety::ReadOnly => "ReadOnly",
        ToolSafety::WritesFiles => "WritesFiles",
        ToolSafety::RunsCommands => "RunsCommands",
        ToolSafety::Network => "Network",
        ToolSafety::Dangerous => "Dangerous",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_managed_tool_stays_managed_with_explicit_enabled_entry() {
        let mut config = AppConfig::default();
        let hosted = ToolSource::ProviderHosted {
            provider: "openai.responses".to_owned(),
        };
        let builtin = ToolSource::builtin("core");

        assert!(runtime_managed_tool(&hosted));
        assert!(tool_enabled(&config, &hosted, "web_search"));
        config.tools.enabled.push("web_search".to_owned());
        assert!(runtime_managed_tool(&hosted));
        assert!(tool_enabled(&config, &hosted, "web_search"));

        assert!(!runtime_managed_tool(&builtin));
        assert!(!tool_enabled(&config, &builtin, "read_file"));
        config.tools.enabled.push("read_file".to_owned());
        assert!(tool_enabled(&config, &builtin, "read_file"));
        assert!(!runtime_managed_tool(&builtin));
        for provider in ["agent-control-task", "agent-control-collaboration"] {
            let source = ToolSource::builtin(provider);
            assert!(runtime_managed_tool(&source));
            assert!(tool_enabled(&config, &source, "registered_facade_tool"));
        }
        assert!(runtime_managed_tool(&ToolSource::Mcp {
            server: "local".into()
        }));
    }
}
