use std::fmt::{self, Display, Write as _};

use crate::core::TopologySnapshot;

use super::{
    helpers::{ordered_slots, yes_no},
    map::write_topology_map,
    runtime::write_topology_runtime_path,
};

pub fn render_topology_markdown(snapshot: &TopologySnapshot) -> String {
    let mut out = String::new();
    out.push_str("# Proteus Topology\n\n");
    out.push_str(&format!("profile: {}\n", md_code_span(&snapshot.profile)));
    out.push_str(&format!("cwd: {}\n", md_code_span(&snapshot.cwd)));
    out.push_str(&format!("module_epoch: `{}`\n", snapshot.module_epoch));
    out.push_str(&format!(
        "permission_mode: {}\n",
        md_code_span(&snapshot.permission_mode)
    ));
    if let Some(model) = &snapshot.model {
        out.push_str(&format!(
            "model: {}\n",
            md_code_span(&format!("{}/{}", model.provider, model.name))
        ));
    }
    if let Some(path) = &snapshot.config_path {
        out.push_str(&format!("config_path: {}\n", md_code_span(path)));
    }

    out.push_str(&format!(
        "\nhooks (ordered): {}\n",
        md_code_span(&snapshot.hooks.join(" -> "))
    ));
    out.push_str("\n## Runtime Path\n\n");
    write_plain_block(&mut out, |out| write_topology_runtime_path(snapshot, out));

    let slots = ordered_slots(snapshot);
    out.push_str("\n## Diagnostic Map\n\n");
    write_plain_block(&mut out, |out| write_topology_map(snapshot, &slots, out));

    out.push_str("\n## Active Slots\n\n");
    out.push_str("| Slot | Active Module | Source | Responsibility |\n");
    out.push_str("|---|---|---|---|\n");
    for slot in slots {
        let active = slot.active_module.as_deref().unwrap_or("-");
        let source = slot
            .active_module
            .as_ref()
            .and_then(|active| {
                snapshot
                    .modules
                    .iter()
                    .find(|module| module.slot == slot.id && module.id == *active)
            })
            .map(|module| module.source.kind())
            .unwrap_or("-");
        writeln!(
            out,
            "| {} | {} | {} | {} |",
            md_cell(&slot.id),
            md_cell(active),
            md_cell(source),
            md_cell(&slot.responsibility)
        )
        .expect("writing to a String cannot fail");
    }

    out.push_str("\n## Tools\n\n");
    out.push_str("| Tool | Safety | Source | Enabled | Registered | Description |\n");
    out.push_str("|---|---|---|---|---|---|\n");
    for tool in &snapshot.tools {
        writeln!(
            out,
            "| {} | {} | {} | {} | {} | {} |",
            md_cell(&tool.name),
            md_cell(&tool.safety),
            md_cell(&tool.source),
            yes_no(tool.enabled),
            yes_no(tool.registered),
            md_cell(&tool.description)
        )
        .expect("writing to a String cannot fail");
    }

    out.push_str("\n## Warnings\n\n");
    if snapshot.warnings.is_empty() {
        out.push_str("(none)\n");
    } else {
        for warning in &snapshot.warnings {
            writeln!(
                out,
                "- {} {}",
                md_code_span(&warning.severity),
                md_cell(&warning.message)
            )
            .expect("writing to a String cannot fail");
        }
    }

    out.shrink_to_fit();
    out
}

fn write_plain_block(out: &mut String, append: impl FnOnce(&mut String)) {
    out.push_str("```text\n");
    let start = out.len();
    append(out);
    // Match the standalone plain-text renderer without trimming previous Markdown.
    out.truncate(start + out[start..].trim_end().len());
    out.push_str("\n```\n");
}

fn md_cell(value: &str) -> impl Display + '_ {
    struct MarkdownCell<'a>(&'a str);

    impl Display for MarkdownCell<'_> {
        fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
            let text = self.0.trim();
            let mut start = 0;
            for (i, byte) in text.bytes().enumerate() {
                let suffix = match byte {
                    b'|' => "\\|",
                    b'\n' if i > 0 && text.as_bytes()[i - 1] == b'\r' => {
                        start = i + 1;
                        continue;
                    }
                    b'\r' | b'\n' => " ",
                    _ => continue,
                };
                // Every separator is ASCII, so these offsets preserve UTF-8.
                out.write_str(&text[start..i])?;
                out.write_str(suffix)?;
                start = i + 1;
            }
            out.write_str(&text[start..])
        }
    }

    MarkdownCell(value)
}

fn md_code_span(value: &str) -> String {
    // Code spans strip one space at each end, except for all-space content.
    let padded_text =
        value.starts_with(' ') && value.ends_with(' ') && !value.trim_matches(' ').is_empty();
    if !value.contains('`') && !padded_text {
        return format!("`{value}`");
    }
    let longest_run = value.split(|ch| ch != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest_run + 1);
    format!("{fence} {value} {fence}")
}

#[cfg(test)]
mod tests {
    use super::md_code_span;

    #[test]
    fn code_spans_preserve_literal_ticks_and_boundary_spaces() {
        for (value, markdown) in [
            ("/home/me/my work", "`/home/me/my work`"),
            ("  ", "`  `"),
            (" work ", "`  work  `"),
            ("/tmp/a`b", "`` /tmp/a`b ``"),
            ("`a``b`", "``` `a``b` ```"),
        ] {
            assert_eq!(md_code_span(value), markdown);
        }
    }
}

#[cfg(test)]
mod markdown_cell_tests {
    use super::md_cell;

    #[test]
    fn one_cell_flattens_each_logical_line_break_once() {
        for br in ["\n", "\r\n", "\r"] {
            assert_eq!(
                md_cell(&format!(" first|part{br}{br}last ")).to_string(),
                "first\\|part  last"
            );
        }
    }
}
