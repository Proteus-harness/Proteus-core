//! Search over server-owned choices. Display labels are not routing keys.
use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent};
use proteus_contracts::app_protocol::{
    AppSessionSummary,
    commands::UserCommand,
    config::ConfigSummary,
    settings::{SessionSetting, SessionSettingControl, SessionSettingUpdate},
};

use crate::text::Editor;

pub(crate) enum Choice {
    Session(PathBuf),
    Setting(SessionSettingUpdate),
    Options(SessionSetting),
    Command(String),
}

pub(crate) struct Item {
    pub title: String,
    pub detail: String,
    pub current: bool,
    pub choice: Choice,
}

pub(crate) struct Picker {
    pub title: &'static str,
    pub items: Vec<Item>,
    pub filter: Editor,
    pub selected: usize,
    pub visible: Vec<usize>,
}

impl Picker {
    fn new(title: &'static str, items: Vec<Item>) -> Self {
        let selected = items.iter().position(|item| item.current).unwrap_or(0);
        Self {
            title,
            visible: (0..items.len()).collect(),
            items,
            filter: Editor::default(),
            selected,
        }
    }

    pub fn current(&self) -> Option<&Item> {
        self.visible.get(self.selected).map(|&i| &self.items[i])
    }

    pub fn take(mut self) -> Option<Choice> {
        let index = *self.visible.get(self.selected)?;
        Some(self.items.swap_remove(index).choice)
    }

    pub fn refresh(&mut self) {
        let query = self.filter.text.to_lowercase();
        self.visible = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| {
                let searchable = format!("{} {}", item.title, item.detail).to_lowercase();
                query
                    .split_whitespace()
                    .all(|part| searchable.contains(part))
                    .then_some(i)
            })
            .collect();
        self.selected = 0;
    }

    pub fn key(&mut self, key: KeyEvent) {
        use KeyCode::*;
        let count = self.visible.len().max(1);
        self.selected = match key.code {
            Up | BackTab => (self.selected + count - 1) % count,
            Down | Tab => (self.selected + 1) % count,
            PageUp => self.selected.saturating_sub(8),
            PageDown => (self.selected + 8).min(count - 1),
            Home => 0,
            End => count - 1,
            _ => {
                if self.filter.key(key) {
                    self.refresh();
                }
                return;
            }
        };
    }

    pub fn sessions(sessions: Vec<AppSessionSummary>, dir: &Path) -> Self {
        let items = sessions
            .into_iter()
            .filter(|s| s.parent_session_id.is_none())
            .map(|s| {
                let title = s
                    .preview
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "Без названия".into());
                Item {
                    title,
                    detail: format!("{} сообщ.  ·  {}", s.message_count, s.session_dir.display()),
                    current: s.session_dir == dir,
                    choice: Choice::Session(s.session_dir),
                }
            })
            .collect();
        Self::new("Чаты проекта", items)
    }

    pub fn models(config: &ConfigSummary) -> Self {
        let items = config
            .model_options
            .iter()
            .filter_map(|m| {
                let current = config
                    .model
                    .as_ref()
                    .is_some_and(|a| a.provider == m.provider && a.name == m.name);
                if m.hidden && !current {
                    return None;
                }
                let description = m.description.as_deref().unwrap_or_default();
                Some(Item {
                    title: format!("{}  ·  {}", m.label, m.provider),
                    detail: format!("{}  {}", m.name, description),
                    current,
                    choice: Choice::Setting(SessionSettingUpdate {
                        id: "model".into(),
                        value: serde_json::json!({ "provider": m.provider, "model": m.name }),
                    }),
                })
            })
            .collect();
        Self::new("Модель", items)
    }

    pub fn settings(config: &ConfigSummary) -> Self {
        let items = config
            .session_settings
            .iter()
            .filter_map(|s| {
                let SessionSettingControl::Select { value, options } = &s.control else {
                    return None;
                };
                let active = options
                    .iter()
                    .find(|o| o.value == *value)
                    .map_or(value, |o| &o.name);
                Some(Item {
                    title: format!("{}  ·  {active}", s.name),
                    detail: s.id.clone(),
                    current: false,
                    choice: Choice::Options(s.clone()),
                })
            })
            .collect();
        Self::new("Настройки сессии", items)
    }

    pub fn choices(setting: SessionSetting) -> Self {
        let mut items = Vec::new();
        if let SessionSettingControl::Select { value, options } = setting.control {
            items.extend(options.into_iter().map(|option| Item {
                title: option.name,
                detail: option.description.unwrap_or_default(),
                current: option.value == value,
                choice: Choice::Setting(SessionSettingUpdate {
                    id: setting.id.clone(),
                    value: option.value.into(),
                }),
            }));
        }
        Self::new("Выберите значение", items)
    }

    pub fn commands(commands: Vec<UserCommand>) -> Self {
        let locals = [
            ("new", "Создать чат"),
            ("sessions", "Открыть чат проекта"),
            ("model", "Выбрать модель"),
            ("settings", "Настройки сессии"),
            ("help", "Клавиши и навигация"),
        ];
        let mut items = locals
            .iter()
            .map(|&(name, hint)| Item {
                title: format!("/{name}"),
                detail: hint.into(),
                current: false,
                choice: Choice::Command(name.into()),
            })
            .collect::<Vec<_>>();
        items.extend(
            commands
                .into_iter()
                .filter(|c| !locals.iter().any(|(name, _)| *name == c.name))
                .map(|c| Item {
                    title: format!("/{}  {}", c.name, c.arguments),
                    detail: c.description,
                    current: false,
                    choice: Choice::Command(c.name),
                }),
        );
        Self::new("Команды", items)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proteus_contracts::app_protocol::config::{ConfigModel, ModelOption};

    #[test]
    fn options_preserve_the_exact_provider_route_when_names_collide() {
        let config = ConfigSummary {
            model: Some(ConfigModel {
                provider: "a".into(),
                name: "shared".into(),
                ..Default::default()
            }),
            model_options: ["a", "b", "hidden"]
                .into_iter()
                .map(|p| ModelOption {
                    provider: p.into(),
                    name: "shared".into(),
                    label: "Тест".into(),
                    hidden: p == "hidden",
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let mut picker = Picker::models(&config);
        assert_eq!(picker.visible.len(), 2);
        assert!(picker.current().unwrap().current);
        picker.filter.insert("тест b");
        picker.refresh();
        let Some(Choice::Setting(setting)) = picker.take() else {
            panic!()
        };
        assert_eq!(
            setting.value,
            serde_json::json!({"provider":"b","model":"shared"})
        );
    }
}
