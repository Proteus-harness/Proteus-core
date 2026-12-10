use std::borrow::Cow;
use std::collections::{BTreeMap, btree_map::Entry};
use std::fmt::{self, Write as _};

use crate::core::TopologySnapshot;

use super::helpers::{mermaid_label, ordered_slots};

/// Diagnostic Mermaid map: slots по `category`/`order`, ToolRegistry как
/// контейнер реальных tool нод и runtime/uses edges из snapshot.
pub fn render_topology_mermaid(snapshot: &TopologySnapshot) -> String {
    let mut ids = MermaidIds::default();
    let mut classes = Vec::new();
    let mut out = String::from("flowchart LR\n");
    for def in [
        "classDef config fill:#1f2937,stroke:#5b8cff,color:#e6e7ea",
        "classDef slot fill:#172033,stroke:#5b8cff,color:#e6e7ea",
        "classDef missing fill:#172033,stroke:#d8a21e,color:#e6e7ea",
        "classDef backend fill:#161d2b,stroke:#808eaa,color:#e6e7ea",
        "classDef tool fill:#14261f,stroke:#3fbf7f,color:#e6e7ea",
        "classDef tooldisabled fill:#241a1a,stroke:#e05252,color:#e6e7ea",
        "classDef context fill:#161d2b,stroke:#808eaa,color:#e6e7ea",
        "classDef zone fill:transparent,stroke:#3a4358,color:#aab3c5",
    ] {
        writeln!(out, "    {def}").expect("writing to String cannot fail");
    }

    let config_id = ids.get("config");
    writeln!(
        out,
        "    {config_id}([\"{}\"])",
        quoted_node_label(&format!(
            "config<br/>{}",
            if snapshot.profile.trim().is_empty() {
                "default"
            } else {
                snapshot.profile.as_str()
            }
        ))
    )
    .expect("writing to String cannot fail");
    classes.push((config_id, "config"));

    let mut pipeline_slots = Vec::new();
    let mut backend_slots = Vec::new();
    for slot in ordered_slots(snapshot) {
        match slot.category.as_str() {
            "orchestrator" | "pipeline" => pipeline_slots.push(slot),
            "registry" => {}
            _ => backend_slots.push(slot),
        }
    }

    out.push_str("    subgraph sg_pipeline[\"Turn pipeline\"]\n");
    out.push_str("        direction LR\n");
    for slot in &pipeline_slots {
        let id = ids.get(format!("slot:{}", slot.id));
        let active = slot.active_module.as_deref().unwrap_or("missing");
        writeln!(
            out,
            "        {id}[\"{}\"]",
            quoted_node_label(&format!("{}<br/>{active}", slot.id))
        )
        .expect("writing to String cannot fail");
        classes.push((
            id,
            if slot.active_module.is_some() {
                "slot"
            } else {
                "missing"
            },
        ));
    }
    out.push_str("    end\n");
    classes.push((MermaidId::Static("sg_pipeline"), "zone"));

    let (registered_tools, unregistered_tools): (Vec<_>, Vec<_>) =
        snapshot.tools.iter().partition(|tool| tool.registered);
    if !registered_tools.is_empty() {
        ids.alias("tools", "sg_registry");
        writeln!(
            out,
            "    subgraph sg_registry[\"ToolRegistry · {} registered\"]",
            registered_tools.len()
        )
        .expect("writing to String cannot fail");
        for tool in &registered_tools {
            let id = ids.get(format!("tool:{}", tool.name));
            writeln!(out, "        {id}[\"{}\"]", quoted_node_label(&tool.name))
                .expect("writing to String cannot fail");
            classes.push((id, if tool.enabled { "tool" } else { "tooldisabled" }));
        }
        out.push_str("    end\n");
        classes.push((MermaidId::Static("sg_registry"), "zone"));
    }

    if !unregistered_tools.is_empty() {
        out.push_str("    subgraph sg_disabled[\"Provided · не в registry\"]\n");
        for tool in &unregistered_tools {
            let id = ids.get(format!("tool:{}", tool.name));
            writeln!(out, "        {id}[\"{}\"]", quoted_node_label(&tool.name))
                .expect("writing to String cannot fail");
            classes.push((id, "tooldisabled"));
        }
        out.push_str("    end\n");
        classes.push((MermaidId::Static("sg_disabled"), "zone"));
    }

    if !backend_slots.is_empty() {
        out.push_str("    subgraph sg_backends[\"Backends / post-turn\"]\n");
        for slot in &backend_slots {
            let id = ids.get(format!("slot:{}", slot.id));
            let active = slot.active_module.as_deref().unwrap_or("missing");
            writeln!(
                out,
                "        {id}[\"{}\"]",
                quoted_node_label(&format!("{}<br/>{active}", slot.id))
            )
            .expect("writing to String cannot fail");
            classes.push((id, "backend"));
        }
        out.push_str("    end\n");
        classes.push((MermaidId::Static("sg_backends"), "zone"));
    }

    for (id, class) in classes {
        writeln!(out, "    class {id} {class}").expect("writing to String cannot fail");
    }

    let mut edges = BTreeMap::new();

    add_edge(
        &ids,
        &mut out,
        &mut edges,
        "config",
        "slot:workflow",
        "selects modules",
    );
    for edge in &snapshot.edges {
        match edge.kind.as_str() {
            "runtime" => {
                add_edge(
                    &ids,
                    &mut out,
                    &mut edges,
                    &edge.from,
                    &edge.to,
                    edge.label.as_deref().unwrap_or(""),
                );
            }
            "uses" => add_edge(&ids, &mut out, &mut edges, &edge.from, &edge.to, "uses"),
            _ => {}
        }
    }
    out
}

type EdgeKey<'a> = (&'a str, &'a str, &'a str);

fn add_edge<'a>(
    ids: &MermaidIds,
    out: &mut String,
    edges: &mut BTreeMap<EdgeKey<'a>, ()>,
    from_key: &'a str,
    to_key: &'a str,
    label: &'a str,
) {
    let (Some(from), Some(to)) = (ids.lookup(from_key), ids.lookup(to_key)) else {
        return;
    };
    // Node keys have unique printed IDs: "tools" is the only key for
    // sg_registry. Label escaping is lossless, so duplicates can be checked
    // before allocating escaped text or formatting the output line.
    if let Entry::Vacant(entry) = edges.entry((from_key, to_key, label)) {
        let label = (!label.is_empty()).then(|| mermaid_label(label));
        let label_bytes = label.as_ref().map_or(0, |label| label.len() + "||".len());
        let framing = "    ".len() + " --> ".len() + "\n".len();
        out.reserve(from.len() + to.len() + framing + label_bytes);
        write!(out, "    {from} -->").expect("writing to String cannot fail");
        if let Some(label) = label {
            write!(out, "|{label}|").expect("writing to String cannot fail");
        }
        writeln!(out, " {to}").expect("writing to String cannot fail");
        entry.insert(());
    }
}

/// Mermaid quoted strings use entity codes, not backslash escapes. Protect
/// literal entity introducers too, without re-encoding emitted codes.
fn quoted_node_label(value: &str) -> Cow<'_, str> {
    if !value.contains(['"', '#', '&']) {
        return Cow::Borrowed(value);
    }
    let mut encoded = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '"' => encoded.push_str("#quot;"),
            '#' => encoded.push_str("#35;"),
            '&' => encoded.push_str("#38;"),
            // An encoded label is literal text, not a style declaration.
            ':' => encoded.push_str("#58;"),
            other => encoded.push(other),
        }
    }
    Cow::Owned(encoded)
}

#[derive(Clone, Copy)]
enum MermaidId {
    Number(usize),
    Static(&'static str),
}

impl MermaidId {
    fn len(self) -> usize {
        match self {
            Self::Number(number) => 2 + number.ilog10() as usize,
            Self::Static(id) => id.len(),
        }
    }
}

impl fmt::Display for MermaidId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Number(number) => write!(formatter, "n{number}"),
            Self::Static(id) => formatter.write_str(id),
        }
    }
}

#[derive(Default)]
struct MermaidIds {
    ids: BTreeMap<Cow<'static, str>, MermaidId>,
}

impl MermaidIds {
    fn get(&mut self, key: impl Into<Cow<'static, str>>) -> MermaidId {
        let next = self.ids.len() + 1;
        *self
            .ids
            .entry(key.into())
            .or_insert(MermaidId::Number(next))
    }

    fn alias(&mut self, key: &'static str, id: &'static str) {
        self.ids.insert(Cow::Borrowed(key), MermaidId::Static(id));
    }

    fn lookup(&self, key: &str) -> Option<MermaidId> {
        self.ids.get(key).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mermaid_edges_keep_first_order_and_dedup_equivalent_labels() {
        use crate::core::{SlotTopology, TopologyEdge};

        let edge = |from: &str, to: &str, kind: &str, label: Option<&str>| TopologyEdge {
            from: from.into(),
            to: to.into(),
            kind: kind.into(),
            label: label.map(str::to_owned),
        };
        let snapshot = TopologySnapshot {
            slots: vec![SlotTopology {
                id: "workflow".into(),
                category: "pipeline".into(),
                ..Default::default()
            }],
            edges: vec![
                edge(
                    "config",
                    "slot:workflow",
                    "runtime",
                    Some("selects modules"),
                ),
                edge("config", "slot:absent", "runtime", Some("missing target")),
                edge("slot:workflow", "config", "runtime", None),
                edge("slot:workflow", "config", "runtime", Some("")),
                edge("slot:workflow", "config", "uses", Some("ignored label")),
                edge("slot:workflow", "config", "runtime", Some("uses")),
                edge(
                    "slot:workflow",
                    "config",
                    "ignored",
                    Some("skipped edge kind"),
                ),
                edge(
                    "slot:workflow",
                    "config",
                    "runtime",
                    Some(r#"Раз "два" \ три"#),
                ),
                edge(
                    "slot:workflow",
                    "config",
                    "runtime",
                    Some(r#"Раз "два" \ три"#),
                ),
            ],
            ..Default::default()
        };
        let rendered = render_topology_mermaid(&snapshot);
        let rendered_edges = rendered
            .lines()
            .filter(|line| line.contains(" -->"))
            .collect::<Vec<_>>();
        assert_eq!(
            rendered_edges,
            [
                "    n1 -->|selects modules| n2",
                "    n2 --> n1",
                "    n2 -->|uses| n1",
                r#"    n2 -->|Раз \"два\" \\ три| n1"#,
            ]
        );
    }

    #[test]
    fn quoted_profile_preserves_literal_punctuation() {
        let snapshot = TopologySnapshot {
            profile: r#"Research "Alpha" · C:\Notes · #quot; &amp;"#.to_owned(),
            ..Default::default()
        };
        let graph = render_topology_mermaid(&snapshot);
        assert!(graph.contains(
            r#"(["config<br/>Research #quot;Alpha#quot; · C#58;\Notes · #35;quot; #38;amp;"])"#,
        ));
    }
    #[test]
    fn style_word_in_profile_does_not_change_entity_text() {
        let snapshot = TopologySnapshot {
            profile: "Status style:C#".to_owned(),
            ..Default::default()
        };
        assert!(render_topology_mermaid(&snapshot).contains("config<br/>Status style#58;C#35;"));
    }
}
