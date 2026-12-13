use std::fmt::Write as _;

use crate::{core::TopologySnapshot, diagnostic_table::write_table};

use super::helpers::{active_module_source_in, module_candidates, ordered_slots, yes_no};

pub fn render_topology_table(snapshot: &TopologySnapshot) -> String {
    let mut out = String::from("Proteus topology\n");
    writeln!(out, "profile: {}", snapshot.profile).expect("writing to a String cannot fail");
    writeln!(out, "cwd: {}", snapshot.cwd).expect("writing to a String cannot fail");
    writeln!(out, "module epoch: {}", snapshot.module_epoch)
        .expect("writing to a String cannot fail");
    if let Some(model) = &snapshot.model {
        writeln!(out, "model: {}/{}", model.provider, model.name)
            .expect("writing to a String cannot fail");
    }
    out.push_str("\nHooks (ordered): ");
    for (index, hook) in snapshot.hooks.iter().enumerate() {
        if index != 0 {
            out.push_str(" -> ");
        }
        out.push_str(hook);
    }
    out.push_str("\nActive slots:\n");
    {
        let slots = ordered_slots(snapshot);
        let active = slots
            .iter()
            .filter_map(|slot| Some((slot.id.as_str(), slot.active_module.as_deref()?)));
        // A short catalogue is cheaper to scan than to range-search for each row.
        const LINEAR_MODULES: usize = 32;
        let use_ranges = snapshot.modules.len() > LINEAR_MODULES && active.clone().nth(1).is_some();
        let for_slot = module_candidates(&snapshot.modules, use_ranges);
        let active_rows = active
            .map(|(slot, active)| {
                let source = active_module_source_in(for_slot(slot), slot, active).unwrap_or("-");
                [slot, active, source]
            })
            .collect::<Vec<_>>();
        write_table(
            &mut out,
            ["slot", "active_module", "source"],
            active_rows.iter().copied(),
        );
    }
    out.push_str("\n\nTools:\n");
    write_table(
        &mut out,
        ["tool", "safety", "source", "enabled", "registered"],
        snapshot.tools.iter().map(|tool| {
            [
                tool.name.as_str(),
                tool.safety.as_str(),
                tool.source.as_str(),
                yes_no(tool.enabled),
                yes_no(tool.registered),
            ]
        }),
    );
    if !snapshot.warnings.is_empty() {
        out.push_str("\n\nWarnings:");
        for warning in &snapshot.warnings {
            write!(out, "\n- {}: {}", warning.severity, warning.message)
                .expect("writing to a String cannot fail");
        }
    }
    out.shrink_to_fit();
    out
}
