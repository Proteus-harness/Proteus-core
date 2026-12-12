use super::*;
use crate::{
    picker::{Choice, Item, Picker},
    prompt::{Form, Prompt, custom_allowed},
    state::Panel,
    text::wrap,
    tool,
};
use proteus_contracts::app_protocol::AppApprovalRequest;

pub(super) fn render(f: &mut Frame, area: Rect, footer: Rect, ui: &mut Ui) {
    let (title, color) = match (&ui.prompt, &ui.panel) {
        (Some(Prompt::Approval { .. }), _) => ("Разрешение".into(), Color::Yellow),
        (Some(Prompt::Input(form)), _) => (
            format!(
                "Вопрос {} / {}",
                form.step + 1,
                form.request.questions.len()
            ),
            Color::Cyan,
        ),
        (_, Some(Panel::Text { title, .. })) => ((*title).into(), Color::Cyan),
        (_, Some(Panel::Tool { .. })) => ("Вызов инструмента".into(), Color::Cyan),
        (_, Some(Panel::Picker(p))) => (format!("{} · {}", p.title, p.visible.len()), Color::Cyan),
        (_, Some(Panel::Queue(q))) => {
            let title = if let Some(index) = q.position(&ui.queued) {
                let label = if ui.queued[index].retained {
                    "Черновик"
                } else {
                    "Очередь"
                };
                format!("{label} {} / {}", index + 1, ui.queued.len())
            } else {
                "Вне очереди".into()
            };
            (title, Color::Yellow)
        }
        _ => return,
    };
    let block = border(&title, color);
    let inner = block.inner(area);
    f.render_widget(block, area);
    let content = Rect::new(inner.x + 1, inner.y, inner.width - 2, inner.height);
    let narrow = footer.width < 64;
    let hint = match (&ui.prompt, &ui.panel) {
        (Some(Prompt::Approval { request, allow }), _) => {
            approval(f, content, request, *allow, &mut ui.panel_scroll);
            if narrow {
                "←→  Enter  Esc нет"
            } else {
                "← → выбор   Enter подтвердить   Esc отказ   PgUp/PgDn детали"
            }
        }
        (Some(Prompt::Input(form)), _) => {
            question(f, content, form, &mut ui.panel_scroll);
            let multiple = form.current().is_some_and(|(q, _)| q.multi_select);
            match (narrow, multiple) {
                (true, true) => "↑↓  Пробел  Enter  Esc",
                (true, false) => "↑↓ выбор   Enter   Esc",
                (false, true) => "↑↓ выбор   Пробел отметить   Enter далее   Esc пропустить",
                (false, false) => "↑↓ выбор   Enter далее   Shift+Tab назад   Esc пропустить",
            }
        }
        (_, Some(Panel::Queue(q))) => {
            let layout = q.draft.layout(content.width.into());
            draw_editor(f, content, &layout, "Введите текст");
            if q.confirming {
                "Удалить? Enter / Esc"
            } else if let Some(index) = q.position(&ui.queued) {
                match (narrow, ui.queued[index].retained) {
                    (true, false) => "Enter правка   ^D уд.",
                    (true, true) => "Enter правка   ^S ход",
                    (false, false) => {
                        "Enter сохранить   Ctrl+D удалить   PgUp/PgDn листать   Esc назад"
                    }
                    (false, true) => "Ctrl+S отправить   Enter правка   Ctrl+D удалить   Esc назад",
                }
            } else {
                "Esc назад"
            }
        }
        (_, Some(Panel::Picker(p))) => {
            picker(f, content, p);
            if p.palette && ui.loading_commands {
                "Ищу команды Core…"
            } else if narrow {
                "↑↓  Enter  Esc назад"
            } else if matches!(
                p.current().map(|item| &item.choice),
                Some(Choice::Command(_))
            ) {
                "↑↓ выбор   Enter вставить в поле ввода   Esc назад"
            } else {
                "↑↓ выбор   Enter открыть   Esc назад   Введите текст для поиска"
            }
        }
        (_, Some(Panel::Tool { call_id, .. })) => {
            let text = ui
                .chat
                .rows
                .iter()
                .rev()
                .filter_map(|row| row.tool.as_ref())
                .find(|call| call.call_id == *call_id)
                .map_or_else(
                    || "Вызов больше не входит в загруженную историю".into(),
                    tool::details,
                );
            let mut lines = Vec::new();
            append(&mut lines, &text, content.width, Style::default());
            document(f, content, lines, &mut ui.panel_scroll);
            if narrow {
                "↑↓ листать   Esc назад"
            } else {
                "↑↓ или PgUp/PgDn листать   Esc к списку   Enter в чат"
            }
        }
        (_, Some(Panel::Text { text, .. })) => {
            let mut lines = Vec::new();
            append(&mut lines, text, content.width, Style::default());
            document(f, content, lines, &mut ui.panel_scroll);
            if narrow {
                "↑↓ листать   Esc назад"
            } else {
                "↑↓ или PgUp/PgDn листать   Esc назад"
            }
        }
        _ => return,
    };
    let line = if ui.replying.is_some() {
        Line::styled("Отправляю ответ…", muted())
    } else if ui.queue_busy && matches!(ui.panel, Some(Panel::Queue(_))) {
        Line::styled("Обновляю очередь…", muted())
    } else if let Some(error) = &ui.notice
        && (ui.prompt.is_some() || matches!(ui.panel, Some(Panel::Queue(_))))
    {
        Line::styled(
            clip(error, footer.width.into()),
            Style::default().fg(Color::Red),
        )
    } else {
        Line::styled(hint, muted())
    };
    f.render_widget(line, footer);
}

fn append(lines: &mut Vec<Line<'static>>, text: &str, width: u16, style: Style) {
    let text = printable(text);
    lines.extend(
        wrap(&text, width.into())
            .into_iter()
            .map(|s| Line::styled(s.to_owned(), style)),
    );
}

fn document(f: &mut Frame, area: Rect, lines: Vec<Line<'static>>, scroll: &mut usize) {
    let height = usize::from(area.height);
    let max = lines.len().saturating_sub(height);
    *scroll = (*scroll).min(max);
    for (i, line) in lines.into_iter().skip(*scroll).take(height).enumerate() {
        f.render_widget(line, row(area, i as u16));
    }
    // Use the gutter for progress, never cover a character of a command.
    if let Some(position) = (*scroll * (height - 1)).checked_div(max) {
        f.render_widget(
            Span::styled("┃", accent(Color::Cyan)),
            Rect::new(area.right(), area.y + position as u16, 1, 1),
        );
    }
}

fn selection(active: bool, color: Color) -> Style {
    if active {
        accent(color).add_modifier(Modifier::REVERSED)
    } else {
        Style::default()
    }
}

pub(super) fn choices(f: &mut Frame, area: Rect, p: &Picker) {
    let count = usize::from(area.height);
    let start = p.window(count);
    for (i, &idx) in p.visible.iter().skip(start).take(count).enumerate() {
        let item = &p.items[idx];
        let active = start + i == p.selected;
        f.render_widget(
            choice(item, p.palette, active, area.width.into()),
            row(area, i as u16),
        );
    }
}

fn choice(item: &Item, palette: bool, active: bool, width: usize) -> Line<'static> {
    let mark = if item.current {
        "● "
    } else if active {
        "› "
    } else {
        "  "
    };
    let hint = clip(&item.hint, width.saturating_sub(12).min(width / 2));
    let room = width.saturating_sub(3 + hint.width() + usize::from(!hint.is_empty()));
    let title = clip(&item.title, room);
    let detail = if palette && room >= title.width() + 10 && !item.detail.is_empty() {
        format!("  {}", clip(&item.detail, room - title.width() - 2))
    } else {
        String::new()
    };
    let gap = " ".repeat(
        width.saturating_sub(mark.width() + title.width() + detail.width() + hint.width() + 1),
    );
    let style = selection(active, Color::Cyan);
    let secondary = if active { style } else { muted() };
    Line::from(vec![
        Span::styled(format!("{mark}{title}"), style),
        Span::styled(detail, secondary),
        Span::styled(gap, style),
        Span::styled(format!("{hint} "), secondary),
    ])
}

fn picker(f: &mut Frame, area: Rect, p: &Picker) {
    let search = Rect::new(area.x + 2, area.y, area.width - 2, 1);
    f.render_widget(Span::styled("›", accent(Color::Cyan)), row(area, 0));
    draw_editor(f, search, &p.filter.layout(search.width.into()), "Поиск");
    let Some(item) = p.current() else {
        let empty = if p.items.is_empty() {
            "Список пуст"
        } else {
            "Нет совпадений"
        };
        f.render_widget(Line::styled(empty, muted()), row(area, 1));
        return;
    };
    let offset = if area.height >= 8 { 2 } else { 1 };
    let detail = match area.height {
        0..=4 => 0,
        5..=9 => 1,
        _ => 3,
    };
    choices(
        f,
        Rect::new(
            area.x,
            area.y + offset,
            area.width,
            area.height - offset - detail,
        ),
        p,
    );
    if detail > 0 {
        let text = printable(&item.detail);
        for (i, part) in wrap(&text, area.width.into())
            .into_iter()
            .take(detail as usize)
            .enumerate()
        {
            f.render_widget(
                Line::styled(part, muted()),
                row(area, area.height - detail + i as u16),
            );
        }
    }
}

fn approval(
    f: &mut Frame,
    area: Rect,
    request: &AppApprovalRequest,
    allow: bool,
    scroll: &mut usize,
) {
    let mut lines = Vec::new();
    let w = area.width;
    append(&mut lines, &request.call.name, w, accent(Color::Yellow));
    if let Some(spec) = &request.tool_spec {
        append(
            &mut lines,
            &format!("Тип операции · {:?}", spec.safety),
            w,
            muted(),
        );
    }
    if let Some(label) = request.origin.as_ref().and_then(|o| o.label.as_deref()) {
        append(&mut lines, &format!("Агент · {label}"), w, muted());
    }
    append(
        &mut lines,
        &format!("Папка · {}", request.cwd.display()),
        w,
        muted(),
    );
    append(&mut lines, &request.reason, w, Style::default());
    lines.push(Line::default());
    let args = serde_json::to_string_pretty(&request.call.args).unwrap_or_default();
    append(&mut lines, &args, w, Style::default());
    if let Some(preview) = &request.preview {
        lines.push(Line::default());
        append(&mut lines, &preview.title, w, accent(Color::Yellow));
        append(&mut lines, &preview.summary, w, Style::default());
        for file in &preview.affected_files {
            append(&mut lines, file, w, muted());
        }
        if let Some(body) = &preview.body {
            append(&mut lines, body, w, Style::default());
        }
    }
    document(
        f,
        Rect::new(area.x, area.y, w, area.height - 1),
        lines,
        scroll,
    );
    let (no, yes) = if w < 34 {
        (" Нет ", " Да, разово ")
    } else {
        (" Отклонить ", " Разрешить один раз ")
    };
    f.render_widget(
        Line::from(vec![
            Span::styled(no, selection(!allow, Color::Yellow)),
            Span::raw(" "),
            Span::styled(yes, selection(allow, Color::Green)),
        ]),
        row(area, area.height - 1),
    );
}

fn question(f: &mut Frame, area: Rect, form: &Form, scroll: &mut usize) {
    let Some((q, field)) = form.current() else {
        f.render_widget(Line::from("Нет вопросов · Esc"), row(area, 0));
        return;
    };
    let mut lines = Vec::new();
    let w = area.width;
    if let Some(title) = &form.request.title {
        append(&mut lines, title, w, muted());
    }
    if let Some(label) = form
        .request
        .origin
        .as_ref()
        .and_then(|o| o.label.as_deref())
    {
        append(&mut lines, &format!("Агент · {label}"), w, muted());
    }
    append(&mut lines, &q.header, w, accent(Color::Cyan));
    append(&mut lines, &q.question, w, Style::default());
    if area.height > 5 {
        lines.push(Line::default());
    }
    let mut focus = 0;
    for (index, option) in q.options.iter().enumerate() {
        let active = field.index == index;
        if active {
            focus = lines.len();
        }
        let prefix = if q.multi_select {
            if field.selected.contains(&index) {
                "[×] "
            } else {
                "[ ] "
            }
        } else if active {
            "› "
        } else {
            "  "
        };
        append(
            &mut lines,
            &format!("{prefix}{}", option.label),
            w,
            selection(active, Color::Cyan),
        );
        if !option.description.is_empty() {
            append(&mut lines, &format!("  {}", option.description), w, muted());
        }
    }
    if custom_allowed(q) {
        let active = field.index == q.options.len();
        if active {
            focus = lines.len();
        }
        let label = if q.is_secret {
            "Скрытый ввод"
        } else {
            "Свой ответ"
        };
        append(&mut lines, label, w, selection(active, Color::Cyan));
    }
    if let Some(preview) = q
        .options
        .get(field.index)
        .and_then(|o| o.preview.as_deref())
    {
        append(&mut lines, preview, w, muted());
    }
    let mut doc = area;
    if field.index == q.options.len() {
        let masked;
        let editor = if q.is_secret {
            masked = field.custom.masked();
            &masked
        } else {
            &field.custom
        };
        let layout = editor.layout(w.into());
        let height = layout.rows.len().min(usize::from(area.height - 1).min(4)) as u16;
        doc.height -= height;
        let field = Rect::new(area.x, doc.bottom(), w, height);
        draw_editor(f, field, &layout, "Введите ответ…");
    }
    if *scroll == usize::MAX {
        *scroll = focus.saturating_sub(usize::from(doc.height / 2));
    }
    document(f, doc, lines, scroll);
}
