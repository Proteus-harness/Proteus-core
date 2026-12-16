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
    assert!(slots[0].ends_with(" | available: -"));
    assert!(!slots[2].contains("available:"));
}

#[test]
fn map_grouped_modules_match_the_unsorted_scan_without_reordering_rows() {
    use super::render_topology_map;
    use crate::core::{ModuleSourceTopology, ModuleTopology};

    let slot = |id: &str, active: Option<&str>| SlotTopology {
        id: id.into(),
        active_module: active.map(str::to_owned),
        ..Default::default()
    };
    let module = |slot: &str, id: &str, source| ModuleTopology {
        id: id.into(),
        slot: slot.into(),
        source,
        ..Default::default()
    };
    let mut snapshot = TopologySnapshot {
        slots: vec![
            slot("β", Some("shown")),
            slot("hook", None),
            slot("after", Some("missing")),
            slot("", None),
        ],
        hooks: vec!["second".into(), "first".into()],
        modules: vec![
            module("hook", "first", ModuleSourceTopology::Builtin),
            module("hook", "second", ModuleSourceTopology::Process),
            module("β", "shown", ModuleSourceTopology::Process),
            module("β", "β1", ModuleSourceTopology::Process),
            module("β", "shown", ModuleSourceTopology::Builtin),
            module("β", "-", ModuleSourceTopology::Builtin),
            module("β", "β4", ModuleSourceTopology::Builtin),
            module("β", "β5", ModuleSourceTopology::Builtin),
            module("β", "β6", ModuleSourceTopology::Builtin),
            module("β", "β7", ModuleSourceTopology::Builtin),
        ],
        ..Default::default()
    };
    // Exercise the table's grouped lookup as well as the short-catalogue path.
    snapshot.modules.extend(
        (0..32).map(|i| module("ω", &format!("unused-{i}"), ModuleSourceTopology::Builtin)),
    );
    snapshot.modules[0].active = true;
    let grouped = render_topology_map(&snapshot);
    let table = render_topology_table(&snapshot);
    let markdown = render_topology_markdown(&snapshot);
    snapshot.modules.rotate_left(2);
    assert_eq!(render_topology_map(&snapshot), grouped);
    assert_eq!(render_topology_table(&snapshot), table);
    assert_eq!(render_topology_markdown(&snapshot), markdown);
    let beta = grouped
        .lines()
        .find(|line| line.starts_with("  slot:β") && line.contains(" active="))
        .unwrap();
    assert!(beta.contains("source=process"));
    assert!(beta.ends_with(" | available: β1, -, β4, β5, +2 more"));
}

#[test]
fn map_and_markdown_distinguish_unknown_source_from_missing_selection() {
    use super::render_topology_map;
    use crate::core::{ModuleSourceTopology, ModuleTopology};

    let slot = |id: &str, selection: Option<&str>| SlotTopology {
        id: id.into(),
        active_module: selection.map(str::to_owned),
        ..Default::default()
    };
    let module = |slot: &str, id: &str, source| ModuleTopology {
        slot: slot.into(),
        id: id.into(),
        source,
        ..Default::default()
    };
    let snapshot = TopologySnapshot {
        slots: vec![
            slot("unknown", Some("exists")),
            slot("missing", Some("configured")),
            slot("unused", None),
        ],
        modules: vec![
            module("unknown", "exists", ModuleSourceTopology::Unknown),
            module("missing", "", ModuleSourceTopology::Process),
            module("unknown", "exists", ModuleSourceTopology::Process),
        ],
        ..Default::default()
    };
    let markdown = render_topology_markdown(&snapshot);
    assert!(markdown.contains("| unknown | exists | unknown |"));
    assert!(markdown.contains("| missing | configured | - |"));
    assert!(markdown.contains("| unused | - | - |"));
    let map = render_topology_map(&snapshot);
    let row = |id: &str| map.lines().find(|line| line.starts_with(id)).unwrap();
    assert!(row("  slot:unknown").contains("source=unknown"));
    let missing = row("  slot:missing");
    assert!(missing.contains("source=unknown"));
    assert!(missing.ends_with(" | available: "));
    assert!(row("  slot:unused").contains("source=-"));
}
