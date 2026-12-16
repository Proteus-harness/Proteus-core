use std::{borrow::Cow, collections::BTreeSet};

use crate::{
    contracts::ToolSource,
    core::{AppConfig, agent_control},
    domain::ToolSpec,
    tool_diagnostics::{missing_enabled_tool_message, tool_safety_label},
};

use super::{ToolRows, ToolTopology, TopologyWarning};

pub(super) fn build_tools(
    config: &AppConfig,
    registered_tools: ToolRows<'_>,
    warnings: &mut Vec<TopologyWarning>,
) -> Vec<ToolTopology> {
    let live = matches!(registered_tools, ToolRows::Live(_));
    let mut tools = match registered_tools {
        ToolRows::Observed(entries) => entries
            .iter()
            .map(|(source, spec)| project_tool(config, source, Cow::Borrowed(spec)))
            .collect::<Vec<_>>(),
        ToolRows::Live(registry) => registry
            .iter()
            .map(|entry| project_tool(config, &entry.source, Cow::Owned(entry.tool.spec())))
            .collect(),
    };
    warnings.extend(
        missing_enabled_tool_messages(config, tools.iter().map(|tool| tool.name.as_str()))
            .map(TopologyWarning::warn),
    );
    // A live spec may now share a name with another registration. Live
    // rows keep the registry listing's source tie-break; borrowed callers
    // keep their input order for ties.
    if live {
        tools.sort_by(|left, right| {
            left.name
                .cmp(&right.name)
                .then_with(|| left.source.cmp(&right.source))
        });
    } else {
        tools.sort_by(|left, right| left.name.cmp(&right.name));
    }
    tools
}

fn project_tool(config: &AppConfig, source: &ToolSource, spec: Cow<'_, ToolSpec>) -> ToolTopology {
    let safety = tool_safety_label(&spec.safety).to_owned();
    let (name, description, input_schema) = match spec {
        Cow::Owned(spec) => (spec.name, spec.description, spec.input_schema),
        Cow::Borrowed(spec) => (
            spec.name.clone(),
            spec.description.clone(),
            spec.input_schema.clone(),
        ),
    };
    ToolTopology {
        enabled: tool_enabled(config, source, &name),
        name,
        description,
        safety,
        source: source.label(),
        owner: source.process_owner().cloned(),
        runtime_managed: runtime_managed_tool(source),
        registered: true,
        input_schema,
    }
}

fn missing_enabled_tool_messages<'a>(
    config: &'a AppConfig,
    mut tool_names: impl Iterator<Item = &'a str>,
) -> impl Iterator<Item = String> + 'a {
    let mut missing = config
        .available_tools()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    while !missing.is_empty()
        && let Some(name) = tool_names.next()
    {
        missing.remove(name);
    }
    missing.into_iter().map(missing_enabled_tool_message)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_safety_diagnostic_labels_keep_the_published_spelling() {
        use crate::domain::ToolSafety;

        for (safety, label) in [
            (ToolSafety::ReadOnly, "ReadOnly"),
            (ToolSafety::WritesFiles, "WritesFiles"),
            (ToolSafety::RunsCommands, "RunsCommands"),
            (ToolSafety::Network, "Network"),
            (ToolSafety::Dangerous, "Dangerous"),
        ] {
            assert_eq!(tool_safety_label(&safety), label);
        }
    }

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
