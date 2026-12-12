//! One set of local bindings for the command palette and slash suggestions.
//! Only entries with an explicit slash name can shadow a Core command.
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use proteus_contracts::app_protocol::commands::{CommandKind, UserCommand};

use crate::picker::{Choice, Item, Picker};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Local {
    New,
    Sessions,
    Models,
    Settings,
    Effort,
    Tools,
    Expand,
    Queue,
    Info,
    Help,
}

impl Local {
    pub fn key(key: KeyEvent) -> Option<Self> {
        use KeyCode::*;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            Char('n') if ctrl => Some(Self::New),
            Char('o') if ctrl => Some(Self::Sessions),
            Char('l') if ctrl => Some(Self::Models),
            Char('r') if ctrl => Some(Self::Effort),
            Char('t') if ctrl => Some(Self::Expand),
            Char('y') if ctrl => Some(Self::Queue),
            Char('g') if ctrl => Some(Self::Info),
            F(1) => Some(Self::Help),
            F(2) => Some(Self::Tools),
            _ => None,
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        COMMANDS
            .iter()
            .find(|(_, slash, _, _)| !slash.is_empty() && *slash == text)
            .map(|c| c.0)
    }

    pub fn idle_only(self) -> bool {
        matches!(
            self,
            Self::New | Self::Sessions | Self::Models | Self::Settings | Self::Effort
        )
    }
}

const COMMANDS: &[(Local, &str, &str, &str)] = &[
    (
        Local::Sessions,
        "/sessions",
        "Открыть чат проекта",
        "Ctrl+O",
    ),
    (Local::New, "/new", "Создать чат", "Ctrl+N"),
    (Local::Models, "/model", "Выбрать модель", "Ctrl+L"),
    (Local::Effort, "", "Уровень рассуждения", "Ctrl+R"),
    (Local::Settings, "/settings", "Настройки сессии", ""),
    (Local::Tools, "", "Вызовы инструментов", "F2"),
    (Local::Expand, "", "Показать детали и рассуждения", "Ctrl+T"),
    (Local::Queue, "", "Очередь сообщений", "Ctrl+Y"),
    (Local::Info, "", "Ошибка или сводка профиля", "Ctrl+G"),
    (Local::Help, "/help", "Клавиши и навигация", "F1"),
];

impl Picker {
    pub fn commands(inline: bool, active: bool, expanded: bool) -> Self {
        let items = COMMANDS
            .iter()
            .filter(|(local, slash, _, _)| {
                !(inline && slash.is_empty() || active && local.idle_only())
            })
            .map(|&(local, slash, title, key)| {
                let title = if local == Local::Expand && expanded {
                    "Свернуть детали и рассуждения"
                } else {
                    title
                };
                Item {
                    title: if slash.is_empty() { title } else { slash }.into(),
                    detail: match local {
                        Local::Effort => "reasoning_effort · значения активной модели".into(),
                        Local::Tools => "Поиск в загруженной истории чата".into(),
                        _ if slash.is_empty() => String::new(),
                        _ => title.into(),
                    },
                    hint: key.into(),
                    current: false,
                    choice: Choice::Local(local),
                }
            })
            .collect();
        let mut picker = Self::new("Команды", items);
        picker.palette = true;
        picker
    }

    pub fn add_catalog(&mut self, commands: Vec<UserCommand>) {
        // Never retarget a deliberate selection when a late read completes.
        let selected = self
            .visible
            .get(self.selected)
            .copied()
            .filter(|_| self.moved);
        self.items.extend(commands.into_iter().filter_map(|c| {
            let title = format!("/{}", c.name);
            if Local::parse(&title).is_some() || title == "/commands" {
                return None;
            }
            let kind = match c.kind {
                CommandKind::Service => "Core",
                CommandKind::Tool => "Инструмент",
                CommandKind::Prompt => "Профиль",
            };
            Some(Item {
                title,
                detail: format!("{} {}", c.arguments, c.description).trim().into(),
                hint: kind.into(),
                current: false,
                choice: Choice::Command(c.name),
            })
        }));
        self.refresh();
        if let Some(index) = selected.and_then(|id| self.visible.iter().position(|&i| i == id)) {
            self.selected = index;
            self.moved = true;
        }
    }
}
