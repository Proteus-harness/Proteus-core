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

    // build_tools projects registry entries only. Missing selections are
    // warnings, not extra tool nodes.
    for tool in tools {
        let node = ["tool:", &tool.name].concat();
        let label = if tool.enabled {
            edges.push(edge("config", node.clone(), "enables", "enabled"));
            "enabled"
        } else {
            "registered"
        };
        edges.push(edge("tools", node, "registered_tool", label));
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
        let tools = [true, true, false, false].map(|enabled| ToolTopology {
            name: "same".into(),
            registered: true,
            enabled,
            ..Default::default()
        });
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
                ("registered_tool", "enabled"),
                ("registered_tool", "registered"),
            ]
        );
    }
}
