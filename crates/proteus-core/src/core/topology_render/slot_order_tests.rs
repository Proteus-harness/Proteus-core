use super::{render_topology_markdown, render_topology_table};
use crate::core::{SlotTopology, TopologySnapshot};

#[test]
fn slot_tables_follow_display_order_without_changing_their_membership() {
    let slot = |id: &str, order, active: bool| SlotTopology {
        id: id.to_owned(),
        order,
        active_module: active.then(|| "example".to_owned()),
        ..Default::default()
    };
    let snapshot = TopologySnapshot {
        slots: vec![
            slot("custom", 900, true),
            slot("first", 1, false),
            slot("beta", 10, true),
            slot("alpha", 10, true),
        ],
        ..Default::default()
    };

    let table = render_topology_table(&snapshot);
    let table_rows = table
        .split_once("Active slots:\n")
        .unwrap()
        .1
        .lines()
        .skip(2)
        .take_while(|line| !line.is_empty())
        .map(|line| line.split_whitespace().next().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(table_rows, ["beta", "alpha", "custom"]);

    let markdown = render_topology_markdown(&snapshot);
    let markdown_rows = markdown
        .split_once("## Active Slots\n\n")
        .unwrap()
        .1
        .lines()
        .skip(2)
        .take_while(|line| line.starts_with("| "))
        .map(|line| line.split('|').nth(1).unwrap().trim())
        .collect::<Vec<_>>();
    assert_eq!(markdown_rows, ["first", "beta", "alpha", "custom"]);
}

#[test]
fn map_keeps_stable_slot_order_and_alternative_limit() {
    use super::render_topology_map;
    use crate::core::ModuleTopology;

    let slot = |id: &str, order, active: Option<&str>| SlotTopology {
        id: id.to_owned(),
        order,
        active_module: active.map(str::to_owned),
        ..Default::default()
    };
    let module = |slot: &str, id: &str| ModuleTopology {
        id: id.to_owned(),
        slot: slot.to_owned(),
        ..Default::default()
    };
    let snapshot = TopologySnapshot {
        slots: vec![
            slot("beta", 10, Some("active")),
            slot("first", 1, None),
            slot("alpha", 10, Some("alone")),
        ],
        modules: vec![
            module("beta", "β"),
            module("alpha", "alone"),
            module("beta", "active"),
            module("beta", "second"),
            module("first", "-"),
            module("beta", "second"),
            module("beta", "fourth"),
            module("beta", "hidden"),
            module("beta", "last"),
            module("beta", "active"),
        ],
        ..Default::default()
    };
    let map = render_topology_map(&snapshot);
    let (_, remainder) = map.split_once("Runtime path\n").unwrap();
    let (runtime, remainder) = remainder.split_once("\nSlot/module map\n").unwrap();
    let (slots, _) = remainder.split_once("\nToolRegistry map\n").unwrap();
    let runtime = runtime
        .lines()
        .map(|row| {
            row.split("slot:")
                .nth(1)
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap()
        })
        .collect::<Vec<_>>();
    assert_eq!(runtime, ["beta", "alpha"]);
    let slots = slots.lines().collect::<Vec<_>>();
    assert_eq!(slots.len(), 3);
    assert!(slots[0].starts_with("  slot:first"));
    assert!(slots[1].starts_with("  slot:beta"));
    assert!(slots[2].starts_with("  slot:alpha"));
    assert!(slots[1].ends_with(" | available: β, second, second, fourth, +2 more"));
    assert!(!slots[0].contains("available:"));
    assert!(!slots[2].contains("available:"));
}
