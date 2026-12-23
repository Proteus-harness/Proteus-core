use std::fmt::{self, Display, Write as _};

use crate::core::{ModuleTopology, SlotTopology, TopologySnapshot};

pub(super) fn ordered_slots(snapshot: &TopologySnapshot) -> Vec<&SlotTopology> {
    let mut slots = snapshot.slots.iter().collect::<Vec<_>>();
    slots.sort_by_key(|slot| slot.order);
    slots
}

/// Narrow each lookup to one contiguous slot group when possible. For arbitrary
/// public snapshots callers still filter the original slice in source order.
pub(super) fn module_candidates<'a>(
    modules: &'a [ModuleTopology],
    multiple_lookups: bool,
) -> impl Fn(&str) -> &'a [ModuleTopology] {
    let grouped = multiple_lookups && modules.is_sorted_by(|left, right| left.slot <= right.slot);
    move |slot| {
        if !grouped {
            return modules;
        }
        let first = modules.partition_point(|module| module.slot.as_str() < slot);
        let end = first + modules[first..].partition_point(|module| module.slot.as_str() == slot);
        &modules[first..end]
    }
}

// Unselected slots and selected IDs absent from the catalogue are distinct.
// Only ask for a group when a selection exists. Keep the first exact match.
pub(super) fn selected_module<'a, 'm>(
    slot: &'a SlotTopology,
    for_slot: impl FnOnce(&str) -> &'m [ModuleTopology],
    missing_source: &'static str,
) -> Option<(&'a str, &'static str)> {
    let id = slot.active_module.as_deref()?;
    let source = for_slot(&slot.id)
        .iter()
        .find(|module| module.slot == slot.id && module.id == id)
        .map_or(missing_source, |module| module.source.kind());
    Some((id, source))
}

pub(super) fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

pub(super) fn mermaid_label(value: &str) -> MermaidLabel<'_> {
    MermaidLabel(value)
}

pub(super) struct MermaidLabel<'a>(&'a str);

impl MermaidLabel<'_> {
    pub(super) fn len(&self) -> usize {
        self.0.len() + self.0.match_indices(['\\', '"']).count()
    }
}

impl Display for MermaidLabel<'_> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut start = 0;
        for (index, matched) in self.0.match_indices(['\\', '"']) {
            out.write_str(&self.0[start..index])?;
            out.write_str("\\")?;
            out.write_str(matched)?;
            start = index + matched.len();
        }
        out.write_str(&self.0[start..])
    }
}

pub(super) fn plain_text(value: &str) -> impl Display + '_ {
    struct PlainText<'a>(&'a str);

    impl Display for PlainText<'_> {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            let mut words = self.0.split_whitespace();
            if let Some(first) = words.next() {
                formatter.write_str(first)?;
                for word in words {
                    formatter.write_str(" ")?;
                    formatter.write_str(word)?;
                }
            }
            Ok(())
        }
    }

    PlainText(value)
}

pub(super) fn write_profile(out: &mut String, snapshot: &TopologySnapshot) {
    let profile = plain_text(&snapshot.profile);
    let mode = plain_text(&snapshot.permission_mode);
    let epoch = snapshot.module_epoch;
    writeln!(out, "profile: {profile} | mode: {mode} | epoch: {epoch}")
        .expect("writing to String cannot fail");
}

/// Render the same ordered sequence without allocating or sharing escaping rules.
pub(super) fn ordered_hooks<'a, D: Display + 'a>(
    snapshot: &'a TopologySnapshot,
    render: impl Fn(&'a str) -> D + 'a,
) -> impl Display + 'a {
    fmt::from_fn(move |out| {
        for (index, hook) in snapshot.hooks.iter().enumerate() {
            if index != 0 {
                out.write_str(" -> ")?;
            }
            write!(out, "{}", render(hook))?;
        }
        Ok(())
    })
}

pub(super) fn profile_node_label(snapshot: &TopologySnapshot) -> &str {
    if snapshot.profile.trim().is_empty() {
        "default"
    } else {
        &snapshot.profile
    }
}

pub(super) fn write_config_and_hooks(out: &mut String, snapshot: &TopologySnapshot) {
    if let Some(config_path) = &snapshot.config_path {
        writeln!(out, "config: {}", plain_text(config_path))
            .expect("writing to String cannot fail");
    }

    writeln!(
        out,
        "hooks (ordered): {}",
        ordered_hooks(snapshot, plain_text)
    )
    .expect("writing to String cannot fail");
}

pub(super) fn write_warnings(out: &mut String, snapshot: &TopologySnapshot) {
    out.push_str("\nWarnings\n");
    if snapshot.warnings.is_empty() {
        out.push_str("  (none)\n");
    }
    for warning in &snapshot.warnings {
        let severity = plain_text(&warning.severity);
        let message = plain_text(&warning.message);
        writeln!(out, "  - {severity}: {message}").expect("writing to String cannot fail");
    }
}

pub(super) fn finish_plain_text(mut text: String) -> String {
    text.truncate(text.trim_end().len());
    text.shrink_to_fit();
    text
}
