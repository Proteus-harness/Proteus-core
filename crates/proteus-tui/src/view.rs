//! Responsive layout in terminal cells. Long documents, pickers, questions
//! and approvals use the whole viewport on a narrow terminal.
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Paragraph},
};
use unicode_width::UnicodeWidthStr;

use crate::{
    state::Ui,
    text::{clip, printable},
};

mod dialogs;
mod messages;

fn accent(color: Color) -> Style {
    Style::default().fg(color).add_modifier(Modifier::BOLD)
}

fn muted() -> Style {
    Style::default().fg(Color::DarkGray)
}

fn compact(area: Rect, limit: u16) -> Rect {
    let width = area.width.min(limit);
    Rect::new(
        area.x + (area.width - width) / 2,
        area.y,
        width,
        area.height,
    )
}

fn row(area: Rect, offset: u16) -> Rect {
    Rect::new(area.x, area.y + offset, area.width, 1)
}

fn border(title: &str, color: Color) -> Block<'_> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(color))
        .title(Span::styled(format!(" {title} "), accent(color)))
}

pub(crate) fn connecting(f: &mut Frame) {
    let area = f.area();
    if area.height == 0 {
        return;
    }
    let line = Line::from(vec![
        Span::styled("◆ Proteus", accent(Color::Cyan)),
        Span::styled("  ·  Запускаю Core…", muted()),
    ]);
    f.render_widget(line.centered(), row(area, area.height / 2));
}

pub(crate) fn render(f: &mut Frame, ui: &mut Ui, tick: usize) {
    let screen = f.area();
    ui.size = (screen.width, screen.height);
    if ui.active() {
        ui.turn_tick.get_or_insert(tick);
    } else {
        ui.turn_tick = None;
    }
    if ui.too_small() {
        f.render_widget(
            Paragraph::new("Proteus · минимум 22×7\nCtrl+Q — выход"),
            screen,
        );
        return;
    }
    let pad = if screen.width >= 48 { 2 } else { 0 };
    let area = compact(
        Rect::new(pad, 0, screen.width - 2 * pad, screen.height),
        124,
    );
    header(f, row(area, 0), ui);
    let gap = u16::from(area.height >= 13);
    let body = Rect::new(area.x, area.y + 1 + gap, area.width, area.height - 2 - gap);
    let footer = row(area, area.height - 1);
    if ui.prompt.is_some() || ui.panel.is_some() {
        dialogs::render(f, compact(body, 96), footer, ui);
        return;
    }

    ui.editor_width = (body.width - 5).into();
    let layout = ui.composer.draft.layout(ui.editor_width);
    let height = layout
        .rows
        .len()
        .min(usize::from((body.height / 3).clamp(1, 8))) as u16
        + 2;
    let composer = Rect::new(body.x, body.bottom() - height, body.width, height);
    let mut chat = Rect::new(body.x, body.y, body.width, body.height - height);
    if let Some(first) = ui.queued.first() {
        chat.height -= 1;
        let label = if first.retained {
            "Черновики"
        } else {
            "Очередь"
        };
        let prefix = format!("Ctrl+Y  {label} · {}", ui.queued.len());
        let preview = clip(
            &first.text,
            usize::from(chat.width).saturating_sub(prefix.width() + 3),
        );
        f.render_widget(
            Line::from(vec![
                Span::styled(prefix, accent(Color::Yellow)),
                Span::styled(format!("   {preview}"), muted()),
            ]),
            row(body, chat.height),
        );
    }
    if let Some(picker) = &ui.suggestions
        && !picker.visible.is_empty()
    {
        let height = picker.visible.len().min(5).min(usize::from(chat.height)) as u16;
        chat.height -= height;
        dialogs::choices(
            f,
            Rect::new(chat.x, chat.bottom(), chat.width, height),
            picker,
        );
    }
    if chat.height > 0 {
        (ui.scroll, ui.at_top) = messages::render(f, chat, ui);
    }

    let heading = if ui.active() {
        "Черновик"
    } else {
        "Сообщение"
    };
    let mut block = border(
        heading,
        if ui.connected {
            Color::Cyan
        } else {
            Color::DarkGray
        },
    );
    let info = if ui.scroll > 0 {
        Some(format!(" ↓ {}  Ctrl+End ", ui.scroll))
    } else if ui.expanded {
        Some(" Ctrl+T · свернуть ".into())
    } else {
        ui.chat
            .usage
            .map(|(used, limit)| match limit.filter(|&total| total > 0) {
                Some(total) => format!(
                    " Контекст ≈{:.0}% ",
                    f64::from(used) * 100.0 / f64::from(total)
                ),
                None => format!(" ≈{used} ток. "),
            })
            .or_else(|| {
                ui.chat
                    .rows
                    .iter()
                    .rev()
                    .take(20)
                    .any(|row| row.tool.is_some())
                    .then(|| " F2 · вызовы ".into())
            })
    };
    if let Some(info) = info
        && info.width() + 2 < composer.width.into()
    {
        block = block.title_bottom(Line::styled(info, muted()).right_aligned());
    }
    let input = block.inner(composer);
    f.render_widget(block, composer);
    f.render_widget(Span::styled(" ›", accent(Color::Cyan)), row(input, 0));
    let field = Rect::new(input.x + 3, input.y, input.width - 3, input.height);
    let hint = if ui.active() {
        "Уточните задачу…"
    } else if field.width >= 35 {
        "Что нужно сделать?   / команды"
    } else {
        "Ваше сообщение…"
    };
    draw_editor(f, field, &layout, hint);
    status(f, footer, ui, tick);
}

fn header(f: &mut Frame, area: Rect, ui: &Ui) {
    let width = usize::from(area.width);
    let brand = "◆ Proteus";
    let model = ui
        .config
        .model
        .as_ref()
        .map_or("Нет модели", |m| m.label.as_str());
    let (mode, mode_color) = match ui.config.permission_mode.as_str() {
        "FullAccess" | "full_access" => ("Полный доступ", Color::Red),
        "Plan" | "plan" => ("Чтение", Color::Green),
        "Normal" | "normal" => ("Normal", Color::Yellow),
        other => (other, Color::Yellow),
    };
    let show_mode = mode_color == Color::Red || width >= 38;
    let mode = if show_mode {
        format!("  {}", printable(mode))
    } else {
        String::new()
    };
    let brand = if mode.width() + brand.width() >= width {
        "◆"
    } else {
        brand
    };
    let remaining = width.saturating_sub(brand.width() + mode.width() + 1);
    let effort = ui
        .config
        .reasoning
        .effort
        .as_deref()
        .filter(|_| remaining >= 25)
        .map(|effort| format!(" · {}", clip(effort, 14)))
        .unwrap_or_default();
    let label = clip(
        model,
        remaining
            .saturating_sub(effort.width())
            .min(if width >= 80 { width / 2 } else { width }),
    );
    let label = format!("{label}{effort}");
    let space = width.saturating_sub(brand.width() + mode.width() + label.width());
    let path = std::path::Path::new(&ui.config.cwd)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&ui.config.cwd);
    let project = if space >= 9 {
        format!("  /  {}", clip(path, space - 7))
    } else {
        String::new()
    };
    let spacer = " ".repeat(space.saturating_sub(project.width()));
    let line = Line::from(vec![
        Span::styled(brand, accent(Color::Cyan)),
        Span::styled(project, muted()),
        Span::raw(spacer),
        Span::styled(label, Style::default().add_modifier(Modifier::BOLD)),
        Span::styled(mode, Style::default().fg(mode_color)),
    ]);
    f.render_widget(line, area);
}

fn draw_editor(f: &mut Frame, area: Rect, layout: &crate::text::Layout<'_>, hint: &str) {
    let start = (layout.row + 1).saturating_sub(area.height.into());
    if layout.rows == [""] {
        f.render_widget(Line::styled(hint, muted()), row(area, 0));
    } else {
        for (i, line) in layout
            .rows
            .iter()
            .skip(start)
            .take(area.height.into())
            .enumerate()
        {
            f.render_widget(Line::from(*line), row(area, i as u16));
        }
    }
    f.set_cursor_position((
        area.x + layout.column as u16,
        area.y + (layout.row - start) as u16,
    ));
}

fn status(f: &mut Frame, area: Rect, ui: &Ui, tick: usize) {
    const FRAMES: [&str; 8] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧"];
    let width = usize::from(area.width);
    let line = if ui.stopping() {
        Line::styled("Останавливаю ход…", accent(Color::Yellow))
    } else if ui.queue_busy {
        Line::styled("Обновляю очередь…", muted())
    } else if let Some(notice) = &ui.notice {
        let details = if notice.width() > width || notice.contains('\n') {
            " · Ctrl+G"
        } else {
            ""
        };
        let text = clip(notice, width.saturating_sub(details.width()));
        Line::styled(
            format!("{text}{details}"),
            Style::default().fg(Color::Yellow),
        )
    } else if !ui.connected {
        Line::styled("Подключение…", muted())
    } else if ui.busy.is_some() || ui.active() {
        let hint = if ui.active() && width >= 55 {
            "  ·  Ctrl+C стоп  ·  Ctrl+S уточнить"
        } else if ui.active() {
            "  ·  Ctrl+C стоп"
        } else {
            ""
        };
        let elapsed = ui
            .turn_tick
            .filter(|_| width >= 36)
            .map(|start| {
                let seconds = tick.saturating_sub(start) * 132 / 1000;
                format!("  {seconds} с")
            })
            .unwrap_or_default();
        let label = clip(
            ui.chat
                .activity
                .filter(|_| ui.active())
                .or(ui.busy)
                .unwrap_or("Выполнение"),
            width.saturating_sub(hint.width() + elapsed.width() + 2),
        );
        Line::from(vec![
            Span::styled(
                format!("{} {label}{elapsed}", FRAMES[tick % FRAMES.len()]),
                accent(Color::Cyan),
            ),
            Span::styled(hint, muted()),
        ])
    } else if let Some(picker) = &ui.suggestions {
        let hint = if ui.loading_commands {
            "Ищу команды Core…"
        } else if picker.current().is_none() {
            "Нет совпадений · Esc"
        } else if width < 50 {
            "↑↓ выбор   Tab список"
        } else {
            "↑↓ выбор   Enter принять   Tab список   Esc скрыть"
        };
        Line::styled(hint, muted())
    } else {
        let hint = [
            "Enter отправить   Alt+Enter строка   Ctrl+P команды   Ctrl+O чаты   F1 помощь   Ctrl+Q выход",
            "Enter отправить   Ctrl+P команды   Ctrl+O чаты   F1 помощь   Ctrl+Q выход",
            "Enter отправить   Ctrl+P команды   F1 помощь   Ctrl+Q выход",
            "Enter ввод   F1 помощь   Ctrl+Q выход",
            "Enter ввод   F1 помощь",
        ].into_iter().find(|s| s.width() <= width).unwrap_or("F1 помощь");
        Line::styled(hint, muted())
    };
    f.render_widget(line, area);
}

#[cfg(test)]
mod tests;
