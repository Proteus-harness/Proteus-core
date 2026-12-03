use std::collections::BTreeMap;

use super::{ModuleTopology, ToolTopology, TopologyEdge};

pub(super) fn build_edges(
    active_modules: &BTreeMap<String, String>,
    modules: &[ModuleTopology],
    tools: &[ToolTopology],
) -> Vec<TopologyEdge> {
    let mut edges = Vec::new();
    for (slot, module) in active_modules {
        edges.push(edge("config", ["slot:", slot].concat(), "selects", module));
    }
    for module in modules {
        let (kind, label) = if module.active {
            ("active_module", "active")
        } else {
            ("available_module", "available")
        };
        edges.push(edge(
            ["slot:", &module.slot].concat(),
            ["module:", &module.slot, ":", &module.id].concat(),
            kind,
            label,
        ));
    }
    for (from, to, label) in [
        ("slot:workflow", "slot:context", "builds context"),
        ("slot:workflow", "slot:hook", "typed contributions"),
        ("slot:workflow", "slot:model", "model call"),
        ("slot:workflow", "slot:policy", "approval gate"),
        ("slot:hook", "tools", "tool selection"),
        ("slot:policy", "tools", "execution policy"),
    ] {
        edges.push(edge(from, to, "runtime", label));
    }

    // Registered and unregistered edges have distinct sort keys. A shared
    // config -> tool 'enables' edge has the same label in both cases.
    for tool in tools {
        let node = ["tool:", &tool.name].concat();
        if tool.enabled {
            edges.push(edge("config", node.clone(), "enables", "enabled"));
        }
        edges.push(if tool.registered {
            let label = if tool.enabled {
                "enabled"
            } else {
                "registered"
            };
            edge("tools", node, "registered_tool", label)
        } else {
            let label = if tool.enabled {
                "enabled but not registered"
            } else {
                "provided but disabled"
            };
            edge(node, "tools", "unregistered_tool", label)
        });
    }

    edges.sort_by(|left, right| {
        left.from
            .cmp(&right.from)
            .then_with(|| left.to.cmp(&right.to))
            .then_with(|| left.kind.cmp(&right.kind))
    });
    edges.dedup_by(|left, right| {
        left.from == right.from
            && left.to == right.to
            && left.kind == right.kind
            && left.label == right.label
    });
    edges
}

fn edge(from: impl Into<String>, to: impl Into<String>, kind: &str, label: &str) -> TopologyEdge {
    TopologyEdge {
        from: from.into(),
        to: to.into(),
        kind: kind.to_owned(),
        label: Some(label.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_tool_name_preserves_distinct_edges_and_label_order() {
        let tools = [(false, false), (true, true), (false, true), (true, false)]
            .into_iter()
            .map(|(registered, enabled)| ToolTopology {
                name: "same".into(),
                registered,
                enabled,
                ..Default::default()
            })
            .collect::<Vec<_>>();
        let edges = build_edges(&BTreeMap::new(), &[], &tools);
        let tool_edges = edges
            .iter()
            .filter(|edge| edge.to == "tool:same" || edge.from == "tool:same")
            .map(|edge| (edge.kind.as_str(), edge.label.as_deref().unwrap()))
            .collect::<Vec<_>>();
        assert_eq!(
            tool_edges,
            [
                ("enables", "enabled"),
                ("unregistered_tool", "provided but disabled"),
                ("unregistered_tool", "enabled but not registered"),
                ("registered_tool", "enabled"),
                ("registered_tool", "registered"),
            ]
        );
    }
}
