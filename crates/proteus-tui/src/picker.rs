//! Search over server-owned choices. Display labels are not routing keys.
use std::{
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use crossterm::event::{KeyCode, KeyEvent};
use proteus_contracts::app_protocol::{
    AppSessionActivityStatus, AppSessionSummary, AppTranscriptMessage,
    config::ConfigSummary,
    settings::{SessionSetting, SessionSettingControl, SessionSettingUpdate},
};

use crate::{commands::Local, text::Editor, tool};

pub(crate) enum Choice {
    Session(PathBuf),
    Setting(SessionSettingUpdate),
    Options(SessionSetting),
    Local(Local),
    Command(String),
    Tool(String),
}

pub(crate) struct Item {
    pub title: String,
    pub detail: String,
    pub hint: String,
    pub current: bool,
    pub choice: Choice,
}

pub(crate) struct Picker {
    pub title: &'static str,
    pub items: Vec<Item>,
    pub filter: Editor,
    pub selected: usize,
    pub visible: Vec<usize>,
    pub palette: bool,
    pub moved: bool,
}

impl Picker {
    pub fn new(title: &'static str, items: Vec<Item>) -> Self {
        let selected = items.iter().position(|item| item.current).unwrap_or(0);
        Self {
            title,
            visible: (0..items.len()).collect(),
            items,
            filter: Editor::default(),
            selected,
            palette: false,
            moved: false,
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
        let query = query.trim();
        let term = if self.palette {
            query.trim_start_matches('/')
        } else {
            query
        };
        self.moved = false;
        let mut matches = Vec::new();
        for (i, item) in self.items.iter().enumerate() {
            let title = item.title.to_lowercase();
            let label = if self.palette {
                title.trim_start_matches('/')
            } else {
                &title
            };
            let score = if query.is_empty() || label == term {
                0
            } else if label.starts_with(term) {
                1
            } else if label.contains(term) {
                2
            } else {
                let fields = format!("{title} {} {}", item.hint, item.detail).to_lowercase();
                if term.split_whitespace().all(|part| fields.contains(part)) {
                    3
                } else if self.palette && term.chars().count() > 1 && subsequence(term, label) {
                    4
                } else {
                    continue;
                }
            };
            matches.push((score, i));
        }
        matches.sort_unstable();
        self.visible = matches.into_iter().map(|(_, i)| i).collect();
        self.selected = 0;
    }

    pub fn window(&self, count: usize) -> usize {
        self.selected
            .saturating_sub(count / 2)
            .min(self.visible.len().saturating_sub(count))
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
        self.moved = true;
    }

    pub fn sessions(
        sessions: Vec<AppSessionSummary>,
        dir: &Path,
        has_draft: impl Fn(&Path) -> bool,
    ) -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let items = sessions
            .into_iter()
            .filter(|s| s.parent_session_id.is_none())
            .map(|s| {
                let title = s
                    .preview
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "Без названия".into());
                let current = s.session_dir == dir;
                let activity = match s.activity.as_ref().map(|a| a.status) {
                    Some(AppSessionActivityStatus::Running) => "в работе",
                    Some(AppSessionActivityStatus::WaitingApproval) => "разрешение",
                    Some(AppSessionActivityStatus::WaitingInput) => "вопрос",
                    _ if has_draft(&s.session_dir) => "черновик",
                    _ if current => "открыт",
                    _ => "",
                };
                let mut hints = vec![];
                if !activity.is_empty() {
                    hints.push(activity.to_string());
                }
                hints.push(format!("{} сообщ.", s.message_count));
                if let Some(updated) = s.updated_at_ms {
                    hints.push(age(now.saturating_sub(updated) / 1000));
                }
                Item {
                    title,
                    detail: s.session_dir.display().to_string(),
                    hint: hints.join(" · "),
                    current,
                    choice: Choice::Session(s.session_dir),
                }
            })
            .collect();
        Self::new("Чаты проекта", items)
    }

    pub fn tools(rows: &[AppTranscriptMessage]) -> Self {
        let items = rows
            .iter()
            .rev()
            .filter_map(|row| row.tool.as_ref())
            .map(|call| Item {
                title: format!("{}  {}", tool::label(call), tool::preview(call, 120)),
                detail: format!("{} · {}", call.name, call.call_id),
                hint: tool::status(&call.status).into(),
                current: false,
                choice: Choice::Tool(call.call_id.clone()),
            })
            .collect();
        Self::new("Вызовы инструментов", items)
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
                    title: m.label.clone(),
                    hint: m.provider.clone(),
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
                    title: setting_label(s).into(),
                    hint: active.clone(),
                    detail: s.id.clone(),
                    current: false,
                    choice: Choice::Options(s.clone()),
                })
            })
            .collect();
        Self::new("Настройки сессии", items)
    }

    pub fn choices(setting: SessionSetting) -> Self {
        let title = match setting.id.as_str() {
            "reasoning_effort" => "Уровень рассуждения",
            "mode" => "Разрешения",
            _ => "Выберите значение",
        };
        let mut items = Vec::new();
        if let SessionSettingControl::Select { value, options } = setting.control {
            items.extend(options.into_iter().map(|option| Item {
                title: option.name,
                detail: option.description.unwrap_or_default(),
                hint: String::new(),
                current: option.value == value,
                choice: Choice::Setting(SessionSettingUpdate {
                    id: setting.id.clone(),
                    value: option.value.into(),
                }),
            }));
        }
        Self::new(title, items)
    }

    pub fn effort(config: &ConfigSummary) -> Option<Self> {
        let setting = config.session_settings.iter().find(|setting| {
            setting.id == "reasoning_effort"
                && matches!(&setting.control, SessionSettingControl::Select { options, .. } if !options.is_empty())
        })?;
        Some(Self::choices(setting.clone()))
    }
}

fn setting_label(s: &SessionSetting) -> &str {
    match s.id.as_str() {
        "model" => "Модель",
        "mode" => "Разрешения",
        "reasoning_effort" => "Уровень рассуждения",
        _ => &s.name,
    }
}

fn subsequence(query: &str, title: &str) -> bool {
    let mut letters = title.chars();
    query.chars().all(|ch| letters.any(|c| c == ch))
}

fn age(seconds: u64) -> String {
    match seconds {
        0..60 => "сейчас".into(),
        60..3600 => format!("{} мин", seconds / 60),
        3600..86400 => format!("{} ч", seconds / 3600),
        _ => format!("{} дн.", seconds / 86400),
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
