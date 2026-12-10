use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
};

use crate::core::{ModuleTopology, SlotTopology, ToolTopology, TopologyEdge, TopologySnapshot};

use super::helpers::{
    active_module_source_in, finish_plain_text, ordered_slots, plain_text, write_ordered_hooks,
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

    // Core-built topology snapshots already group modules by slot. Public
    // renderers also accept unsorted DTOs, which keep the original scan order.
    let modules = snapshot.modules.as_slice();
    let grouped = slots.len() > 1 && modules.is_sorted_by(|left, right| left.slot <= right.slot);
    let for_slot = |slot: &str| {
        if !grouped {
            return modules;
        }
        let first = modules.partition_point(|module| module.slot.as_str() < slot);
        let end = first + modules[first..].partition_point(|module| module.slot.as_str() == slot);
        &modules[first..end]
    };

    write_ordered_hooks(out, &snapshot.hooks);
    out.push_str("\nRuntime path\n");
    for slot in slots.iter().filter(|slot| slot.active_module.is_some()) {
        let active = slot.active_module.as_deref().unwrap_or("-");
        let source = active_module_source_in(for_slot(&slot.id), &slot.id, active);
        writeln!(
            out,
            "  config -> slot:{:<14} -> module:{:<24} [{}]",
            slot.id, active, source
        )
        .expect("writing to String cannot fail");
    }

    out.push_str("\nSlot/module map\n");
    for slot in slots {
        let slot_modules = for_slot(&slot.id);
        let active = slot.active_module.as_deref();
        let source = active
            .map(|active| active_module_source_in(slot_modules, &slot.id, active))
            .unwrap_or("-");
        let requirement = if slot.required {
            "required"
        } else {
            "optional"
        };
        // Hooks are ordered, not a single selection in active_module.
        let active_label = if slot.id == "hook" && !snapshot.hooks.is_empty() {
            "see hooks (ordered)"
        } else {
            active.unwrap_or("-")
        };
        write!(
            out,
            "  slot:{:<14} active={:<24} source={:<20} {}",
            slot.id, active_label, source, requirement
        )
        .expect("writing to String cannot fail");
        write_module_alternatives(out, slot_modules, &slot.id, active);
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
    modules: &[ModuleTopology],
    slot_id: &str,
    active: Option<&str>,
) {
    const VISIBLE: usize = 4;
    let mut count = 0;
    for module in modules.iter().filter(|module| {
        module.slot == slot_id
            && Some(module.id.as_str()) != active
            && !(slot_id == "hook" && module.active)
    }) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::ModuleTopology;

    #[test]
    fn map_does_not_list_configured_hooks_as_inactive_alternatives() {
        for hooks in [vec![], vec!["second"], vec!["second", "first"]] {
            let mut snapshot = TopologySnapshot {
                hooks: hooks.iter().copied().map(str::to_owned).collect(),
                slots: vec![SlotTopology {
                    id: "hook".into(),
                    ..Default::default()
                }],
                ..Default::default()
            };
            snapshot.modules = ["first", "second", "unused"]
                .into_iter()
                .map(|id| ModuleTopology {
                    id: id.into(),
                    slot: "hook".into(),
                    active: hooks.contains(&id),
                    ..Default::default()
                })
                .collect();
            let map = render_topology_map(&snapshot);
            let row = map
                .lines()
                .find(|row| row.starts_with("  slot:hook"))
                .unwrap();
            if hooks.is_empty() {
                assert!(row.contains("active=-"));
            } else {
                assert!(map.contains(&format!("hooks (ordered): {}\n", hooks.join(" -> "))));
                assert!(row.contains("active=see hooks (ordered)"));
            }
            let (_, alternatives) = row.split_once(" | available: ").unwrap();
            let expected = ["first", "second", "unused"]
                .into_iter()
                .filter(|id| !hooks.contains(id))
                .collect::<Vec<_>>()
                .join(", ");
            assert_eq!(alternatives, expected);
        }
    }

    #[test]
    fn literal_dash_keeps_its_provenance_and_is_offered_when_unselected() {
        let mut snapshot = TopologySnapshot {
            slots: vec![SlotTopology {
                id: "workflow".into(),
                ..Default::default()
            }],
            modules: vec![ModuleTopology {
                id: "-".into(),
                slot: "workflow".into(),
                source: crate::core::ModuleSourceTopology::Process,
                ..Default::default()
            }],
            ..Default::default()
        };
        let map = render_topology_map(&snapshot);
        assert!(
            map.lines().any(|row| {
                row.starts_with("  slot:workflow") && row.ends_with(" | available: -")
            })
        );

        snapshot.slots[0].active_module = Some("-".into());
        snapshot.modules[0].active = true;
        let map = render_topology_map(&snapshot);
        assert!(!map.contains(" | available: -"));
        let runtime = super::super::runtime::render_topology_runtime_path(&snapshot);
        assert!(
            runtime
                .lines()
                .any(|row| { row.starts_with("  workflow") && row.contains("[process") })
        );
    }
}
