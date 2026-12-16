use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
};

use crate::core::{ModuleTopology, SlotTopology, ToolTopology, TopologyEdge, TopologySnapshot};

use super::helpers::{
    finish_plain_text, module_candidates, plain_text, write_config_and_hooks, write_profile,
    write_warnings,
};

const VISIBLE_ALTERNATIVES: usize = 4;

/// Resolve one display row for every section that prints the slot. Keep the
/// first selected match and alternative order even for unsorted snapshots.
pub(super) struct SlotRow<'a> {
    pub(super) slot: &'a SlotTopology,
    selected: Option<&'a ModuleTopology>,
    alternatives: [Option<&'a ModuleTopology>; VISIBLE_ALTERNATIVES],
    alternative_count: usize,
}

impl<'a> SlotRow<'a> {
    fn new(slot: &'a SlotTopology, modules: &'a [ModuleTopology]) -> Self {
        let mut row = Self {
            slot,
            selected: None,
            alternatives: [None; VISIBLE_ALTERNATIVES],
            alternative_count: 0,
        };
        let active = slot.active_module.as_deref();
        for module in modules.iter().filter(|module| module.slot == slot.id) {
            if Some(module.id.as_str()) == active {
                row.selected.get_or_insert(module);
            } else if slot.id != "hook" || !module.active {
                if let Some(value) = row.alternatives.get_mut(row.alternative_count) {
                    *value = Some(module);
                }
                row.alternative_count += 1;
            }
        }
        row
    }

    pub(super) fn selection(
        &self,
        missing_source: &'static str,
    ) -> Option<(&'a str, &'static str)> {
        Some((
            self.slot.active_module.as_deref()?,
            self.selected
                .map_or(missing_source, |module| module.source.kind()),
        ))
    }

    fn write_alternatives(&self, out: &mut String) {
        let visible = self.alternative_count.min(VISIBLE_ALTERNATIVES);
        for (index, module) in self.alternatives.iter().flatten().enumerate() {
            out.push_str(if index == 0 { " | available: " } else { ", " });
            out.push_str(&module.id);
        }
        if self.alternative_count > visible {
            write!(out, ", +{} more", self.alternative_count - visible)
                .expect("writing to String cannot fail");
        }
    }
}

pub(super) fn slot_rows(snapshot: &TopologySnapshot) -> Vec<SlotRow<'_>> {
    let candidates = module_candidates(&snapshot.modules, snapshot.slots.len() > 1);
    let mut rows: Vec<_> = snapshot
        .slots
        .iter()
        .map(|slot| SlotRow::new(slot, candidates(&slot.id)))
        .collect();
    rows.sort_by_key(|row| row.slot.order);
    rows
}

pub fn render_topology_map(snapshot: &TopologySnapshot) -> String {
    let mut out = String::new();
    write_topology_map(snapshot, &slot_rows(snapshot), &mut out);
    finish_plain_text(out)
}

pub(super) fn write_topology_map(
    snapshot: &TopologySnapshot,
    rows: &[SlotRow<'_>],
    out: &mut String,
) {
    out.push_str("Proteus topology map\n");
    write_profile(out, snapshot);
    writeln!(out, "cwd: {}", plain_text(&snapshot.cwd)).expect("writing to String cannot fail");
    write_config_and_hooks(out, snapshot);
    out.push_str("\nRuntime path\n");
    for row in rows {
        let Some((active, source)) = row.selection("unknown") else {
            continue;
        };
        writeln!(
            out,
            "  config -> slot:{:<14} -> module:{:<24} [{}]",
            row.slot.id, active, source
        )
        .expect("writing to String cannot fail");
    }

    out.push_str("\nSlot/module map\n");
    for row in rows {
        let slot = row.slot;
        let selected = row.selection("unknown");
        let active = selected.map(|(id, _)| id);
        let source = selected.map_or("-", |(_, source)| source);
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
        row.write_alternatives(out);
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
        const VISIBLE: usize = 24;
        let omitted = dangling.len().saturating_sub(VISIBLE);
        for node in dangling.into_iter().take(VISIBLE) {
            writeln!(out, "  - {node}").expect("writing to String cannot fail");
        }
        if omitted != 0 {
            writeln!(out, "  ... and {omitted} more").expect("writing to String cannot fail");
        }
    }

    write_warnings(out, snapshot);
}

fn tool_state(tool: &ToolTopology) -> &'static str {
    match (tool.enabled, tool.registered) {
        (true, true) => "enabled + registered",
        (false, true) => "registered",
        (true, false) => "enabled but not registered",
        (false, false) => "provided but disabled",
    }
}

fn edge_counts(edges: &[TopologyEdge]) -> BTreeMap<&str, usize> {
    let mut counts = BTreeMap::new();
    for edge in edges {
        *counts.entry(edge.kind.as_str()).or_default() += 1;
    }
    counts
}

fn dangling_nodes(snapshot: &TopologySnapshot) -> BTreeSet<String> {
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
    nodes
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
