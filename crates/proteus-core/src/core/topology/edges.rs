use std::collections::BTreeMap;

use super::{ModuleTopology, ToolTopology, TopologyEdge};

pub(super) fn build_edges(
    active_modules: &BTreeMap<String, String>,
    modules: &[ModuleTopology],
    tools: &[ToolTopology],
    hooks: &[String],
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
    if tools.len() >= 128 && tools.is_sorted_by(|a, b| a.name <= b.name) {
        append_sorted_tool_edges(&mut edges, tools, hooks.len());
    } else {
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

        order_edges(&mut edges);
    }
    // Hook edges remain in configured order, outside the sorted/deduped prefix.
    for (index, id) in hooks.iter().enumerate() {
        edges.push(edge(
            "config",
            format!("module:hook:{id}"),
            "ordered_hook",
            (index + 1).to_string(),
        ));
    }
    edges
}

fn order_edges(edges: &mut Vec<TopologyEdge>) {
    // Stable sort keeps different labels for one key in insertion order.
    edges.sort_by(|left, right| {
        (&left.from, &left.to, &left.kind).cmp(&(&right.from, &right.to, &right.kind))
    });
    edges.dedup();
}

fn append_sorted_tool_edges(
    edges: &mut Vec<TopologyEdge>,
    tools: &[ToolTopology],
    hook_count: usize,
) {
    // build_tools already orders catalogue rows by name. Only the non-tool
    // edges need the general sort. A config edge to "slot:..." sorts before
    // "tool:..."; all "slot:..." sources precede "tools".
    order_edges(edges);
    let after_config = edges.partition_point(|edge| edge.from == "config");
    let enabled_names = || {
        let mut previous = None;
        tools.iter().filter_map(move |tool| {
            let name = tool.name.as_str();
            if !tool.enabled || previous == Some(name) {
                return None;
            }
            previous = Some(name);
            Some(name)
        })
    };
    // The general sort is stable and deduplicates adjacent *identical*
    // edges. Alternating labels for a repeated name must stay in order.
    let registrations = || {
        tools
            .chunk_by(|a, b| a.enabled == b.enabled && a.name == b.name)
            .map(|run| &run[0])
    };
    let enabled_count = enabled_names().count();
    edges.reserve_exact(enabled_count + registrations().count() + hook_count);
    if enabled_count != 0 {
        for name in enabled_names() {
            edges.push(edge(
                "config",
                ["tool:", name].concat(),
                "enables",
                "enabled",
            ));
        }
        // Move the new config-to-tool run ahead of existing slot edges
        // without staging a second allocation for that slot prefix.
        edges[after_config..].rotate_right(enabled_count);
    }
    for tool in registrations() {
        let node = ["tool:", &tool.name].concat();
        let label = if tool.enabled {
            "enabled"
        } else {
            "registered"
        };
        edges.push(edge("tools", node, "registered_tool", label));
    }
}

fn edge(
    from: impl Into<String>,
    to: impl Into<String>,
    kind: &str,
    label: impl Into<String>,
) -> TopologyEdge {
    TopologyEdge {
        from: from.into(),
        to: to.into(),
        kind: kind.to_owned(),
        label: Some(label.into()),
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
        let edges = build_edges(&BTreeMap::new(), &[], &tools, &[]);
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
    #[test]
    fn wide_sorted_edges_match_general_order_with_mixed_duplicate_labels() {
        let active = BTreeMap::from([
            ("workflow".into(), "core".into()),
            ("model".into(), "provider".into()),
        ]);
        let modules = [
            ModuleTopology {
                id: "work".into(),
                slot: "workflow".into(),
                active: true,
                ..Default::default()
            },
            ModuleTopology {
                id: "é".into(),
                slot: "extra".into(),
                ..Default::default()
            },
        ];
        let tools = (0..50)
            .flat_map(|i| {
                [true, true, false, true].map(move |enabled| ToolTopology {
                    name: format!("tool-{i:02}:🚀"),
                    enabled,
                    registered: true,
                    ..Default::default()
                })
            })
            .collect::<Vec<_>>();
        // Reverse distinct name groups, but preserve insertion order for
        // equal names to exercise the unchanged stable reference path.
        let shuffled = tools.chunks(4).rev().flatten().cloned().collect::<Vec<_>>();
        let hooks = ["z-hook".into(), "a-hook".into(), "z-hook".into()];
        let sorted = build_edges(&active, &modules, &tools, &hooks);
        let reference = build_edges(&active, &modules, &shuffled, &hooks);
        assert_eq!(
            serde_json::to_vec(&sorted).unwrap(),
            serde_json::to_vec(&reference).unwrap()
        );

        let labels = sorted
            .iter()
            .filter(|edge| edge.from == "tools" && edge.to == "tool:tool-00:🚀")
            .map(|edge| edge.label.as_deref().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(labels, ["enabled", "registered", "enabled"]);
        assert!(sorted.ends_with(&[
            edge("config", "module:hook:z-hook", "ordered_hook", "1"),
            edge("config", "module:hook:a-hook", "ordered_hook", "2"),
            edge("config", "module:hook:z-hook", "ordered_hook", "3"),
        ]));
    }
}
