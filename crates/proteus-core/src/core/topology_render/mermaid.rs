use std::borrow::Cow;
use std::collections::{BTreeMap, btree_map::Entry};
use std::fmt::Write as _;

use crate::core::TopologySnapshot;

use super::helpers::{mermaid_label, ordered_slots};

/// Diagnostic Mermaid map: slots по `category`/`order`, ToolRegistry как
/// контейнер реальных tool нод и runtime/uses edges из snapshot.
pub fn render_topology_mermaid(snapshot: &TopologySnapshot) -> String {
    let mut ids = MermaidIds::default();
    let mut classes: Vec<(String, &'static str)> = Vec::new();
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
        let id = ids.get(&format!("slot:{}", slot.id));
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
    classes.push(("sg_pipeline".to_owned(), "zone"));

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
            let id = ids.get(&format!("tool:{}", tool.name));
            writeln!(out, "        {id}[\"{}\"]", quoted_node_label(&tool.name))
                .expect("writing to String cannot fail");
            classes.push((id, if tool.enabled { "tool" } else { "tooldisabled" }));
        }
        out.push_str("    end\n");
        classes.push(("sg_registry".to_owned(), "zone"));
    }

    if !unregistered_tools.is_empty() {
        out.push_str("    subgraph sg_disabled[\"Provided · не в registry\"]\n");
        for tool in &unregistered_tools {
            let id = ids.get(&format!("tool:{}", tool.name));
            writeln!(out, "        {id}[\"{}\"]", quoted_node_label(&tool.name))
                .expect("writing to String cannot fail");
            classes.push((id, "tooldisabled"));
        }
        out.push_str("    end\n");
        classes.push(("sg_disabled".to_owned(), "zone"));
    }

    if !backend_slots.is_empty() {
        out.push_str("    subgraph sg_backends[\"Backends / post-turn\"]\n");
        for slot in &backend_slots {
            let id = ids.get(&format!("slot:{}", slot.id));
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
        classes.push(("sg_backends".to_owned(), "zone"));
    }

    for (id, class) in classes {
        writeln!(out, "    class {id} {class}").expect("writing to String cannot fail");
    }

    let mut edges = BTreeMap::<String, ()>::new();
    let add_edge = |ids: &MermaidIds,
                    out: &mut String,
                    edges: &mut BTreeMap<String, ()>,
                    from_key: &str,
                    to_key: &str,
                    label: &str| {
        let (Some(from), Some(to)) = (ids.lookup(from_key), ids.lookup(to_key)) else {
            return;
        };
        let label = (!label.is_empty()).then(|| mermaid_label(label));
        let label_bytes = label.as_ref().map_or(0, |label| label.len() + "||".len());
        let mut line = String::with_capacity(
            from.len() + to.len() + "    ".len() + " --> ".len() + "\n".len() + label_bytes,
        );
        write!(line, "    {from} -->").expect("writing to String cannot fail");
        if let Some(label) = label {
            write!(line, "|{label}|").expect("writing to String cannot fail");
        }
        writeln!(line, " {to}").expect("writing to String cannot fail");
        if let Entry::Vacant(entry) = edges.entry(line) {
            out.push_str(entry.key());
            entry.insert(());
        }
    };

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

#[derive(Default)]
struct MermaidIds {
    ids: BTreeMap<String, String>,
}

impl MermaidIds {
    fn get(&mut self, key: &str) -> String {
        if let Some(id) = self.ids.get(key) {
            return id.clone();
        }
        let id = format!("n{}", self.ids.len() + 1);
        self.ids.insert(key.to_owned(), id.clone());
        id
    }

    fn alias(&mut self, key: &str, id: &str) {
        self.ids.insert(key.to_owned(), id.to_owned());
    }

    fn lookup(&self, key: &str) -> Option<&str> {
        self.ids.get(key).map(String::as_str)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
