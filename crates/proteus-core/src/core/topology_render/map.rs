use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
};

use crate::core::{SlotTopology, ToolTopology, TopologyEdge, TopologySnapshot};

use super::helpers::{
    active_module_source, finish_plain_text, ordered_slots, plain_text, write_ordered_hooks,
};

pub fn render_topology_map(snapshot: &TopologySnapshot) -> String {
    let mut out = String::new();
    write_topology_map(snapshot, &ordered_slots(snapshot), &mut out);
    finish_plain_text(out)
}

pub(super) fn write_topology_map(
    snapshot: &TopologySnapshot,
    slots: &[&SlotTopology],
    out: &mut String,
) {
    out.push_str("Proteus topology map\n");
    writeln!(
        out,
        "profile: {} | mode: {} | epoch: {}",
        plain_text(&snapshot.profile),
        plain_text(&snapshot.permission_mode),
        snapshot.module_epoch
    )
    .expect("writing to String cannot fail");
    writeln!(out, "cwd: {}", plain_text(&snapshot.cwd)).expect("writing to String cannot fail");
    if let Some(config_path) = &snapshot.config_path {
        writeln!(out, "config: {}", plain_text(config_path))
            .expect("writing to String cannot fail");
    }

    write_ordered_hooks(out, &snapshot.hooks);
    out.push_str("\nRuntime path\n");
    for slot in slots.iter().filter(|slot| slot.active_module.is_some()) {
        let active = slot.active_module.as_deref().unwrap_or("-");
        let source = active_module_source(snapshot, &slot.id, active);
        writeln!(
            out,
            "  config -> slot:{:<14} -> module:{:<24} [{}]",
            slot.id, active, source
        )
        .expect("writing to String cannot fail");
    }

    out.push_str("\nSlot/module map\n");
    for slot in slots {
        let active = slot.active_module.as_deref().unwrap_or("-");
        let source = slot
            .active_module
            .as_deref()
            .map(|active| active_module_source(snapshot, &slot.id, active))
            .unwrap_or("-");
        let requirement = if slot.required {
            "required"
        } else {
            "optional"
        };
        write!(
            out,
            "  slot:{:<14} active={:<24} source={:<20} {}",
            slot.id, active, source, requirement
        )
        .expect("writing to String cannot fail");
        write_module_alternatives(out, snapshot, &slot.id, active);
        out.push('\n');
    }

    out.push_str("\nToolRegistry map\n");
    if snapshot.tools.is_empty() {
        out.push_str("  (no tools)\n");
    } else {
        for tool in &snapshot.tools {
            let state = tool_state(tool);
            writeln!(
                out,
                "  - tool:{:<22} {:<24} safety={:<12} source={}",
                tool.name,
                state,
                tool.safety,
                plain_text(&tool.source)
            )
            .expect("writing to String cannot fail");
        }
    }

    out.push_str("\nEdge summary\n");
    for (kind, count) in edge_counts(&snapshot.edges) {
        writeln!(out, "  - {:<20} {}", kind, count).expect("writing to String cannot fail");
    }
    if snapshot.edges.is_empty() {
        out.push_str("  (no edges)\n");
    }

    out.push_str("\nDangling nodes\n");
    let dangling = dangling_nodes(snapshot);
    if dangling.is_empty() {
        out.push_str("  (none)\n");
    } else {
        let (visible, omitted) = dangling.split_at(dangling.len().min(24));
        for node in visible {
            writeln!(out, "  - {node}").expect("writing to String cannot fail");
        }
        if !omitted.is_empty() {
            writeln!(out, "  ... and {} more", omitted.len())
                .expect("writing to String cannot fail");
        }
    }

    out.push_str("\nWarnings\n");
    if snapshot.warnings.is_empty() {
        out.push_str("  (none)\n");
    } else {
        for warning in &snapshot.warnings {
            writeln!(
                out,
                "  - {}: {}",
                plain_text(&warning.severity),
                plain_text(&warning.message)
            )
            .expect("writing to String cannot fail");
        }
    }
}

fn write_module_alternatives(
    out: &mut String,
    snapshot: &TopologySnapshot,
    slot_id: &str,
    active: &str,
) {
    const VISIBLE: usize = 4;
    let mut count = 0;
    for module in snapshot
        .modules
        .iter()
        .filter(|module| module.slot == slot_id && module.id != active)
    {
        if count < VISIBLE {
            out.push_str(if count == 0 { " | available: " } else { ", " });
            out.push_str(&module.id);
        }
        count += 1;
    }
    if count > VISIBLE {
        write!(out, ", +{} more", count - VISIBLE).expect("writing to String cannot fail");
    }
}

fn tool_state(tool: &ToolTopology) -> &'static str {
    match (tool.enabled, tool.registered) {
        (true, true) => "enabled + registered",
        (false, true) => "registered",
        (true, false) => "enabled but not registered",
        (false, false) => "provided but disabled",
    }
}

fn edge_counts(edges: &[TopologyEdge]) -> Vec<(&str, usize)> {
    let mut counts = BTreeMap::new();
    for edge in edges {
        *counts.entry(edge.kind.as_str()).or_default() += 1;
    }
    counts.into_iter().collect()
}

fn dangling_nodes(snapshot: &TopologySnapshot) -> Vec<String> {
    let mut nodes = BTreeSet::new();
    nodes.insert("config".to_owned());
    nodes.insert("tools".to_owned());
    for slot in &snapshot.slots {
        nodes.insert(format!("slot:{}", slot.id));
    }
    for module in &snapshot.modules {
        nodes.insert(format!("module:{}:{}", module.slot, module.id));
    }
    for tool in &snapshot.tools {
        nodes.insert(format!("tool:{}", tool.name));
    }
    for edge in &snapshot.edges {
        nodes.remove(&edge.from);
        nodes.remove(&edge.to);
    }
    nodes.into_iter().collect()
}
