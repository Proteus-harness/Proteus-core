use std::fmt::Write as _;

use crate::core::{ToolTopology, TopologySnapshot};

use super::helpers::{
    active_module_source, finish_plain_text, mermaid_label, plain_text, write_ordered_hooks,
};

pub fn render_topology_runtime_path(snapshot: &TopologySnapshot) -> String {
    let mut out = String::new();
    write_topology_runtime_path(snapshot, &mut out);
    finish_plain_text(out)
}

pub(super) fn write_topology_runtime_path(snapshot: &TopologySnapshot, out: &mut String) {
    out.push_str("Proteus runtime path\n");
    writeln!(
        out,
        "profile: {} | mode: {} | epoch: {}",
        plain_text(&snapshot.profile),
        plain_text(&snapshot.permission_mode),
        snapshot.module_epoch
    )
    .expect("writing to String cannot fail");
    if let Some(model) = &snapshot.model {
        writeln!(
            out,
            "model: {}/{}",
            plain_text(&model.provider),
            plain_text(&model.name)
        )
        .expect("writing to String cannot fail");
    }
    if let Some(config_path) = &snapshot.config_path {
        writeln!(out, "config: {}", plain_text(config_path))
            .expect("writing to String cannot fail");
    }

    write_ordered_hooks(out, &snapshot.hooks);
    out.push_str("\nActive product path\n");
    render_runtime_slot(snapshot, "workflow", "turn loop", out);
    render_runtime_slot(snapshot, "context", "context build", out);
    render_runtime_slot(snapshot, "model", "model call", out);
    render_runtime_slot(snapshot, "policy", "approval gate", out);
    let (registered, enabled) = tool_counts(&snapshot.tools);
    writeln!(
        out,
        "  tools           -> ToolRegistry             [{registered} registered, {enabled} enabled]"
    )
    .expect("writing to String cannot fail");

    if !snapshot.warnings.is_empty() {
        out.push_str("\nWarnings\n");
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

pub fn render_topology_runtime_mermaid(snapshot: &TopologySnapshot) -> String {
    use RuntimeNode::*;

    let mut out = String::from(concat!(
        "flowchart LR\n",
        "    classDef config fill:#1f2937,stroke:#5b8cff,color:#e6e7ea\n",
        "    classDef slot fill:#172033,stroke:#5b8cff,color:#e6e7ea\n",
        "    classDef tool fill:#241a1a,stroke:#e05252,color:#e6e7ea\n",
        "    classDef output fill:#14261f,stroke:#3fbf7f,color:#e6e7ea\n",
        "    classDef warning fill:#2a1f13,stroke:#d8a21e,color:#e6e7ea\n",
    ));
    let profile = if snapshot.profile.trim().is_empty() {
        "default"
    } else {
        snapshot.profile.as_str()
    };
    Config.write(&mut out, &format!("config<br/>{profile}"));
    Output.write(&mut out, "Final output");
    for (node, slot) in [
        (Context, "context"),
        (Hook, "hook"),
        (Model, "model"),
        (Policy, "policy"),
        (Workflow, "workflow"),
    ] {
        node.write(&mut out, &runtime_mermaid_slot_label(snapshot, slot));
    }
    let (registered, enabled) = tool_counts(&snapshot.tools);
    Tools.write(
        &mut out,
        &format!("ToolRegistry<br/>{registered} registered / {enabled} enabled"),
    );
    User.write(&mut out, "User prompt");
    let show_warnings = !snapshot.warnings.is_empty();
    if show_warnings {
        Warnings.write(
            &mut out,
            &format!("warnings<br/>{}", snapshot.warnings.len()),
        );
    }

    let edges = [
        (User, Workflow, "request"),
        (Config, Workflow, "selects"),
        (Config, Model, "selects"),
        (Workflow, Context, "builds context"),
        (Context, Model, "context"),
        (Workflow, Hook, "typed contributions"),
        (Hook, Tools, "tool selection"),
        (Model, Workflow, "response/tool calls"),
        (Workflow, Policy, "approval gate"),
        (Policy, Tools, "executes allowed calls"),
        (Workflow, Output, "final answer"),
    ];
    for (from, to, label) in edges
        .into_iter()
        .chain(show_warnings.then_some((Warnings, Config, "review")))
    {
        writeln!(
            out,
            "    n{} -->|{}| n{}",
            from as u8,
            mermaid_label(label),
            to as u8
        )
        .expect("writing to String cannot fail");
    }
    out
}

fn tool_counts(tools: &[ToolTopology]) -> (usize, usize) {
    tools.iter().fold((0, 0), |(registered, enabled), tool| {
        (
            registered + usize::from(tool.registered),
            enabled + usize::from(tool.enabled),
        )
    })
}

// Stable IDs in the diagnostic's original lexicographic node order.
#[derive(Clone, Copy)]
enum RuntimeNode {
    Config = 1,
    Output,
    Context,
    Hook,
    Model,
    Policy,
    Workflow,
    Tools,
    User,
    Warnings,
}

impl RuntimeNode {
    fn write(self, out: &mut String, label: &str) {
        let (open, close, class) = match self {
            Self::Config => ("([", "])", "config"),
            Self::Output => ("[", "]", "output"),
            Self::Context | Self::Hook | Self::Model | Self::Policy | Self::Workflow => {
                ("{", "}", "slot")
            }
            Self::Tools => ("[", "]", "tool"),
            Self::User => ("[", "]", "config"),
            Self::Warnings => ("[", "]", "warning"),
        };
        let id = self as u8;
        let label = mermaid_label(label);
        write!(
            out,
            "    n{id}{open}\"{label}\"{close}\n    class n{id} {class}\n"
        )
        .expect("writing to String cannot fail");
    }
}

fn render_runtime_slot(snapshot: &TopologySnapshot, slot_id: &str, label: &str, out: &mut String) {
    let Some(slot) = snapshot.slots.iter().find(|slot| slot.id == slot_id) else {
        return;
    };
    let (active, source) = slot
        .active_module
        .as_deref()
        .map(|active| (active, active_module_source(snapshot, slot_id, active)))
        .unwrap_or(("-", "-"));
    writeln!(
        out,
        "  {:<15} -> {:<24} [{:<20}] {}",
        slot_id, active, source, label
    )
    .expect("writing to String cannot fail");
}

fn runtime_mermaid_slot_label(snapshot: &TopologySnapshot, slot_id: &str) -> String {
    if slot_id == "hook" {
        let chain = if snapshot.hooks.is_empty() {
            "none".to_owned()
        } else {
            snapshot.hooks.join(" -> ")
        };
        return format!("hook<br/>{chain}");
    }
    let (active, source) = match snapshot.slots.iter().find(|slot| slot.id == slot_id) {
        Some(slot) => match slot.active_module.as_deref() {
            Some(active) => (active, active_module_source(snapshot, slot_id, active)),
            None if !slot.required => ("not configured", "-"),
            None => ("missing", "-"),
        },
        None => ("missing", "-"),
    };
    format!("{slot_id}<br/>{active}<br/>{source}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{ModuleSourceTopology, ModuleTopology, SlotTopology};

    #[test]
    fn runtime_mermaid_distinguishes_an_unselected_optional_slot_from_a_missing_provider() {
        let mut snapshot = TopologySnapshot {
            slots: vec![
                SlotTopology {
                    id: "model".to_owned(),
                    ..Default::default()
                },
                SlotTopology {
                    id: "workflow".to_owned(),
                    required: true,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let output = render_topology_runtime_mermaid(&snapshot);
        assert!(output.contains("model<br/>not configured<br/>-"));
        assert!(output.contains("workflow<br/>missing<br/>-"));

        snapshot.slots[0].active_module = Some("unavailable-provider".to_owned());
        let output = render_topology_runtime_mermaid(&snapshot);
        assert!(output.contains("model<br/>unavailable-provider<br/>unknown"));

        snapshot.slots[0].active_module = Some("missing".to_owned());
        snapshot.modules.push(ModuleTopology {
            id: "missing".to_owned(),
            slot: "model".to_owned(),
            source: ModuleSourceTopology::Process,
            active: true,
            ..Default::default()
        });
        let output = render_topology_runtime_mermaid(&snapshot);
        assert!(output.contains("model<br/>missing<br/>process"));
    }
}
