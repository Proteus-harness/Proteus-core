//! An editor is bound to an immutable Core message ID, never to its position.
//! If delivery wins the race with an edit, the next item cannot inherit it.
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use proteus_contracts::{app_protocol::AppQueuedUserMessage, domain::MessageId};

use crate::text::{Editor, printable};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Change {
    Add(String),
    Edit(MessageId, String),
    Delete(MessageId),
    Resend(MessageId),
}

pub(crate) struct QueueEditor {
    pub id: MessageId,
    pub draft: Editor,
    pub confirming: bool,
}

impl QueueEditor {
    pub fn new(item: &AppQueuedUserMessage) -> Self {
        let mut draft = Editor::default();
        draft.replace(printable(&item.text));
        Self {
            id: item.message_id,
            draft,
            confirming: false,
        }
    }

    pub fn position(&self, items: &[AppQueuedUserMessage]) -> Option<usize> {
        items.iter().position(|item| item.message_id == self.id)
    }

    pub fn key(
        &mut self,
        key: KeyEvent,
        items: &[AppQueuedUserMessage],
        idle: bool,
        width: usize,
    ) -> Result<Option<Change>, &'static str> {
        use KeyCode::*;
        let Some(index) = self.position(items) else {
            return Err("Сообщение уже покинуло очередь. Esc — закрыть");
        };
        if self.confirming {
            self.confirming = false;
            return Ok((key.code == Enter).then_some(Change::Delete(self.id)));
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let changed = || items[index].text != self.draft.text;
        match key.code {
            PageUp | PageDown if changed() => {
                return Err("Сохраните изменения или закройте редактор");
            }
            PageUp | PageDown => {
                let next = if key.code == PageUp {
                    index + items.len() - 1
                } else {
                    index + 1
                };
                *self = Self::new(&items[next % items.len()]);
            }
            Char('d') if ctrl => self.confirming = true,
            Char('s') if ctrl => {
                if !items[index].retained || !idle {
                    return Err(
                        "Отправка доступна только для остановленного черновика после завершения хода",
                    );
                }
                if changed() {
                    return Err("Сначала сохраните изменения клавишей Enter");
                }
                return Ok(Some(Change::Resend(self.id)));
            }
            Enter
                if !key
                    .modifiers
                    .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
            {
                if self.draft.text.trim().is_empty() {
                    return Err("Текст не должен быть пустым");
                }
                return Ok(Some(Change::Edit(self.id, self.draft.text.clone())));
            }
            Up | Down => {
                self.draft.vertical(key.code == Up, width);
            }
            _ => {
                self.draft.key(key);
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: u128) -> AppQueuedUserMessage {
        AppQueuedUserMessage::new(MessageId::from_u128(id), "follow up")
    }

    #[test]
    fn delivery_never_retargets_an_edit_or_a_delete() {
        let mut panel = QueueEditor::new(&item(1));
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let delete = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL);
        assert_eq!(panel.key(delete, &[item(1)], false, 40), Ok(None));
        assert!(panel.key(enter, &[item(2)], false, 40).is_err());
        assert_eq!(panel.id, MessageId::from_u128(1));
    }

    #[test]
    fn a_retained_message_requires_an_explicit_idle_resend() {
        let mut message = item(42);
        let mut panel = QueueEditor::new(&message);
        let send = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL);
        assert!(panel.key(send, &[message.clone()], true, 40).is_err());
        message.retained = true;
        assert!(panel.key(send, &[message.clone()], false, 40).is_err());
        assert_eq!(
            panel.key(send, &[message.clone()], true, 40),
            Ok(Some(Change::Resend(message.message_id)))
        );
        panel.draft.insert(" changed");
        assert!(panel.key(send, &[message], true, 40).is_err());
    }
}
