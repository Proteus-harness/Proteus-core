use super::*;
use crate::{text::wrap, tool};
use proteus_contracts::app_protocol::AppTranscriptMessage;
use std::collections::VecDeque;

pub(super) fn render(f: &mut Frame, area: Rect, ui: &Ui) -> (usize, bool) {
    if ui.chat.rows.is_empty() {
        if ui.connected && !ui.active() {
            let middle = area.height.saturating_sub(1) / 2;
            f.render_widget(
                Line::styled("Новый чат", accent(Color::Cyan)).centered(),
                row(area, middle),
            );
            if area.height >= 5 {
                let hint = if area.width > 47 {
                    "Ctrl+O  Открыть чат      Ctrl+L  Выбрать модель"
                } else {
                    "Ctrl+O  Чаты"
                };
                f.render_widget(
                    Line::styled(hint, muted()).centered(),
                    row(area, middle + 1),
                );
            }
        }
        return (0, true);
    }
    let height = area.height as usize;
    let need = ui.scroll.saturating_add(height);
    let mut lines = VecDeque::new();
    let mut separate = false;
    // Stop at the first offscreen row. Repainting a spinner should not walk
    // all the paged history above the viewport.
    for message in ui.chat.rows.iter().rev() {
        if lines.len() > need {
            break;
        }
        let next = format_message(message, area.width as usize, ui.expanded);
        if separate {
            lines.push_front(Line::default());
        }
        separate = message.role == "user";
        for line in next.into_iter().rev() {
            lines.push_front(line);
        }
    }
    if lines.len() <= need && ui.chat.cursor.as_ref().is_some_and(|c| c.before > 0) {
        lines.push_front(Line::styled("↑ PgUp · Загрузить ранее", muted()));
    }
    let max = lines.len().saturating_sub(height);
    let scroll = ui.scroll.min(max);
    for (i, line) in lines
        .into_iter()
        .skip(max - scroll)
        .take(height)
        .enumerate()
    {
        f.render_widget(line, row(area, i as u16));
    }
    (scroll, scroll == max)
}

fn format_message(
    message: &AppTranscriptMessage,
    width: usize,
    expanded: bool,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if let Some(tool) = &message.tool {
        let (mark, color) = match tool.status.as_str() {
            "done" | "completed" => ("✓", Color::Green),
            "failed" | "error" | "denied" | "rejected" | "interrupted" | "canceled"
            | "cancelled" => ("×", Color::Red),
            _ => ("•", Color::Yellow),
        };
        let name = clip(tool::label(tool), width.saturating_sub(4));
        let preview = tool::preview(tool, width.saturating_sub(name.width() + 5));
        lines.push(Line::from(vec![
            Span::styled(format!("  {mark} {name} "), Style::default().fg(color)),
            Span::styled(preview, muted()),
        ]));
        if expanded {
            paragraph(
                &mut lines,
                &tool::details(tool),
                width,
                false,
                Style::default(),
            );
        }
    } else if let Some(sub) = &message.subagent {
        let name = format!(
            "  ↳ {} · {}  {}",
            sub.role,
            tool::status(&sub.status),
            sub.description.as_deref().unwrap_or_default()
        );
        lines.push(Line::styled(
            clip(&name, width),
            Style::default().fg(Color::Magenta),
        ));
    } else if message.role == "reasoning" && !expanded {
        lines.push(Line::styled("  ◇ Рассуждения · Ctrl+T", muted()));
    } else {
        let (label, color) = match message.role.as_str() {
            "user" => ("› Вы", Color::Green),
            "assistant" => ("◆ Proteus", Color::Cyan),
            "reasoning" => ("◇ Рассуждения", Color::Magenta),
            _ => ("• Система", Color::Yellow),
        };
        let mut heading = vec![Span::styled(label, accent(color))];
        if message.streaming {
            heading.push(Span::styled("  ·  печатает", muted()));
        }
        if !message.images.is_empty() {
            heading.push(Span::styled(
                format!("  ·  изображений {}", message.images.len()),
                muted(),
            ));
        }
        let plain = !message.streaming
            && message.images.is_empty()
            && !message.text.contains(['\n', '\t'])
            && !message.text.starts_with(['#', '>', '`'])
            && label.width() + 2 + message.text.width() <= width;
        if plain {
            heading.push(Span::raw(format!("  {}", printable(&message.text))));
            lines.push(Line::from(heading));
        } else {
            lines.push(Line::from(heading));
            paragraph(
                &mut lines,
                &message.text,
                width,
                message.role == "assistant",
                Style::default(),
            );
        }
    }
    if let Some(metrics) = &message.turn_metrics
        && let (Some(tokens), Some(ms)) = (metrics.output_tokens, metrics.elapsed_ms)
    {
        lines.push(Line::styled(
            format!("  {} ток.  ·  {:.1} с", tokens, ms as f64 / 1000.),
            muted(),
        ));
    }
    lines
}

// Render structural Markdown without turning model text into terminal control
// sequences. In particular line breaks and leading whitespace in code survive.
fn paragraph(out: &mut Vec<Line<'static>>, raw: &str, width: usize, markdown: bool, normal: Style) {
    let text = printable(raw);
    let mut code = false;
    for source in text.split('\n') {
        if markdown && let Some(lang) = source.trim_start().strip_prefix("```") {
            code = !code;
            if code && !lang.is_empty() {
                out.push(Line::styled(
                    format!("  ┌ {}", clip(lang, width.saturating_sub(4))),
                    muted(),
                ));
            }
            continue;
        }
        let (indent, style, content) = if code {
            ("  │ ", Style::default().fg(Color::Cyan), source)
        } else if markdown
            && source.starts_with('#')
            && source.trim_start_matches('#').starts_with(' ')
        {
            (
                "  ",
                normal.add_modifier(Modifier::BOLD),
                source.trim_start_matches('#').trim_start(),
            )
        } else if markdown && source.starts_with("> ") {
            ("  │ ", muted(), &source[2..])
        } else {
            ("  ", normal, source)
        };
        for part in wrap(content, width.saturating_sub(indent.width())) {
            out.push(Line::styled(format!("{indent}{part}"), style));
        }
    }
}
