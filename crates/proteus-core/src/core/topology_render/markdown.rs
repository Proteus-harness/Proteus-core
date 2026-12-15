use std::fmt::{self, Display, Write as _};

use crate::core::TopologySnapshot;

use super::{
    helpers::{module_candidates, ordered_slots, selected_module, yes_no},
    map::write_topology_map,
    runtime::write_topology_runtime_path,
};

pub fn render_topology_markdown(snapshot: &TopologySnapshot) -> String {
    let mut out = String::new();
    out.push_str("# Proteus Topology\n\n");
    writeln!(
        out,
        "profile: {}\ncwd: {}\nmodule_epoch: `{}`\npermission_mode: {}",
        md_code_span(&snapshot.profile),
        md_code_span(&snapshot.cwd),
        snapshot.module_epoch,
        md_code_span(&snapshot.permission_mode)
    )
    .expect("writing to a String cannot fail");
    if let Some(model) = &snapshot.model {
        writeln!(
            out,
            "model: {}",
            md_code_span(&format!("{}/{}", model.provider, model.name))
        )
        .expect("writing to a String cannot fail");
    }
    if let Some(path) = &snapshot.config_path {
        writeln!(out, "config_path: {}", md_code_span(path))
            .expect("writing to a String cannot fail");
    }

    writeln!(
        out,
        "\nhooks (ordered): {}",
        md_code_span(&snapshot.hooks.join(" -> "))
    )
    .expect("writing to a String cannot fail");
    out.push_str("\n## Runtime Path\n\n");
    write_plain_block(&mut out, |out| write_topology_runtime_path(snapshot, out));

    let slots = ordered_slots(snapshot);
    let for_slot = module_candidates(&snapshot.modules, slots.len() > 1);
    out.push_str("\n## Diagnostic Map\n\n");
    write_plain_block(&mut out, |out| {
        write_topology_map(snapshot, &slots, &for_slot, out)
    });

    out.push_str("\n## Active Slots\n\n");
    out.push_str("| Slot | Active Module | Source | Responsibility |\n");
    out.push_str("|---|---|---|---|\n");
    for slot in slots {
        let (active, source) = selected_module(slot, &for_slot, "-").unwrap_or(("-", "-"));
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

fn md_code_span(value: &str) -> impl Display + '_ {
    fmt::from_fn(move |out| {
        // Code spans strip one space at each end, except for all-space content.
        let padded_text =
            value.starts_with(' ') && value.ends_with(' ') && !value.trim_matches(' ').is_empty();
        if !value.contains('`') && !padded_text {
            return write!(out, "`{value}`");
        }
        let width = value.split(|ch| ch != '`').map(str::len).max().unwrap_or(0) + 1;
        write!(out, "{:`>width$} {value} {:`>width$}", "", "")
    })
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
            assert_eq!(md_code_span(value).to_string(), markdown);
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
