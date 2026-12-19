//! Apply only the root thread's display deltas. A session snapshot always
//! replaces provisional rows. The server, not the TUI, owns durable history.
use proteus_contracts::{
    app_protocol::{
        AppSessionSnapshot, AppTranscriptCursor, AppTranscriptMessage as Row,
        AppTranscriptSubagent, AppTranscriptTool,
    },
    domain::{Event, EventEnvelope, MessageId, SessionId, ThreadId},
};

#[derive(Default)]
pub(crate) struct Transcript {
    pub rows: Vec<Row>,
    pub cursor: Option<AppTranscriptCursor>,
    pub cursor_scope: crate::history::CursorScope,
    pub usage: Option<(u32, Option<u32>)>,
    pub activity: Option<&'static str>,
    session: Option<SessionId>,
    stream: String,
    paged_extent: usize,
    root: Option<ThreadId>,
}

fn row(role: &str, text: String) -> Row {
    Row {
        message_id: None,
        timestamp_ms: None,
        phase: None,
        role: role.into(),
        text,
        images: Vec::new(),
        tool: None,
        subagent: None,
        streaming: false,
        turn_metrics: None,
    }
}

pub(super) struct AdmittedRuntime(EventEnvelope);

impl AdmittedRuntime {
    pub(super) fn event(&self) -> &Event {
        &self.0.event
    }
}

impl Transcript {
    /// Return whether an already-open transcript just gained access to an older archive.
    pub fn replace(&mut self, snapshot: AppSessionSnapshot) -> bool {
        let same_session = self.session == Some(snapshot.session_id);
        let named = snapshot.history.as_ref().filter(|cursor| cursor.before > 0);
        let previous = self.cursor.as_ref().filter(|cursor| cursor.before > 0);
        let gained_older = same_session && previous.is_none() && named.is_some();
        let total = snapshot
            .history
            .as_ref()
            .map_or(0, |cursor| cursor.before)
            .saturating_add(snapshot.transcript.len());
        let archive_prefix = match (previous, named) {
            (Some(old), Some(next)) if old.revision != next.revision => {
                next.base.as_ref().is_some_and(|base| {
                    base.revision == old.revision && base.common_prefix >= self.paged_extent
                })
            }
            _ => true,
        };
        let old_total = self
            .cursor
            .as_ref()
            .map_or(0, |cursor| cursor.before)
            .saturating_add(self.rows.len());
        let same_coordinates = same_session
            && self.stream == snapshot.stream_id
            && previous.is_some() == named.is_some()
            && total >= old_total
            && archive_prefix;
        self.cursor_scope.update(named.is_some(), same_coordinates);
        if !same_coordinates {
            self.paged_extent = 0;
        }
        self.stream = snapshot.stream_id;
        if same_session
            && let (Some(cursor), Some(next)) = (&self.cursor, &snapshot.history)
            && cursor.revision == next.revision
            && cursor.before == next.before
        {
            self.rows.clear();
            self.rows.extend(snapshot.transcript);
        } else {
            self.rows = snapshot.transcript;
            self.cursor = snapshot.history;
        }
        self.session = Some(snapshot.session_id);
        self.root = snapshot.root_thread_id;
        self.activity = None;
        gained_older
    }

    pub(crate) fn own_page(&mut self, total: usize) {
        // Count the entire visible coordinate extent, not only the page or its
        // cursor cuts. In-flight pages are covered before dropping the lock.
        self.paged_extent = self.paged_extent.max(total);
    }

    pub fn has_answer(&self) -> bool {
        self.rows
            .iter()
            .rev()
            .take_while(|row| row.role != "user")
            .any(|row| row.role == "assistant" && !row.text.trim().is_empty())
    }

    pub fn user(&mut self, text: String, images: Vec<proteus_contracts::domain::ImageRef>) {
        let mut message = row("user", text);
        message.images = images;
        self.rows.push(message);
    }

    pub(super) fn admit(&mut self, envelope: EventEnvelope) -> Option<AdmittedRuntime> {
        self.accepts(&envelope).then_some(AdmittedRuntime(envelope))
    }

    fn accepts(&mut self, envelope: &EventEnvelope) -> bool {
        if self.session != Some(envelope.session_id) {
            return false;
        }
        if matches!(envelope.event, Event::TurnStarted { .. }) {
            self.root.get_or_insert(envelope.thread_id);
        }
        // Processes report durable binding on the child thread. Accept just
        // this control event for a child the parent has already announced.
        if let Event::SubagentSessionBound {
            child_thread_id, ..
        } = &envelope.event
        {
            return (*child_thread_id == envelope.thread_id
                || self.root == Some(envelope.thread_id))
                && self
                    .rows
                    .iter()
                    .rev()
                    .filter_map(|row| row.subagent.as_ref())
                    .any(|row| {
                        row.child_thread_id == child_thread_id.to_string() && row.session.is_none()
                    });
        }
        self.root == Some(envelope.thread_id)
    }

    pub(super) fn apply_admitted(&mut self, AdmittedRuntime(envelope): AdmittedRuntime) {
        self.activity = match &envelope.event {
            Event::TurnStarted { .. } => Some("Подготовка"),
            Event::ModelRequestPrepared { .. } => Some("Ожидаю модель"),
            Event::AssistantTextDelta { .. } => Some("Ответ"),
            Event::AssistantReasoningTextDelta { .. } | Event::AssistantReasoningDelta { .. } => {
                Some("Рассуждение")
            }
            Event::ToolCallRequested { .. } => Some("Вызов инструмента"),
            Event::ToolFinished { .. } => Some("Обработка результата"),
            Event::HistoryCompactionStarted { .. } => Some("Сжатие контекста"),
            Event::TurnFinished { .. } => Some("Сохранение"),
            _ => self.activity,
        };
        match envelope.event {
            Event::SubagentStarted {
                role,
                description,
                child_thread_id,
            } => {
                let mut item = row("system", String::new());
                item.subagent = Some(AppTranscriptSubagent {
                    role,
                    description,
                    child_thread_id: child_thread_id.to_string(),
                    session: None,
                    status: "running".into(),
                    iterations: None,
                    tools: vec![],
                });
                self.rows.push(item);
            }
            Event::SubagentSessionBound {
                child_thread_id,
                session_id,
                session_dir,
            } => {
                let id = child_thread_id.to_string();
                if let Some(agent) = self
                    .rows
                    .iter_mut()
                    .rev()
                    .filter_map(|row| row.subagent.as_mut())
                    .find(|row| row.child_thread_id == id)
                {
                    agent.session = Some(proteus_contracts::app_protocol::AppSubagentSession {
                        session_id,
                        session_dir,
                    });
                }
            }
            Event::SubagentFinished {
                status,
                child_thread_id,
                iterations,
                ..
            } => {
                let id = child_thread_id.to_string();
                if let Some(agent) = self
                    .rows
                    .iter_mut()
                    .rev()
                    .filter_map(|r| r.subagent.as_mut())
                    .find(|agent| agent.child_thread_id == id)
                {
                    agent.status = status;
                    agent.iterations = Some(iterations);
                }
            }
            Event::AssistantTextDelta {
                message_id,
                text,
                offset,
                ..
            } => self.text("assistant", message_id, Some(offset), text),
            Event::AssistantMessageCompleted {
                message_id, text, ..
            } => self.text("assistant", message_id, None, text),
            Event::AssistantReasoningTextDelta {
                message_id,
                text,
                offset,
            } => self.text("reasoning", message_id, Some(offset), text),
            Event::AssistantReasoningMessageCompleted { message_id, text } => {
                self.text("reasoning", message_id, None, text)
            }
            Event::SteeringDelivered { text, images, .. } => self.user(text, images),
            Event::ToolCallRequested {
                call,
                parent_call_id,
            } => {
                let mut item = row("tool", String::new());
                item.tool = Some(AppTranscriptTool {
                    call_id: call.id.to_string(),
                    name: call.name,
                    args: call.args,
                    effective_args: None,
                    status: "running".into(),
                    parent_call_id,
                    terminal: None,
                    result: None,
                    metadata: Default::default(),
                });
                self.rows.push(item);
            }
            Event::ToolCallResolved { call } => {
                if let Some(tool) = self.tool(&call.id) {
                    tool.effective_args = Some(call.args);
                }
            }
            Event::ToolFinished { result } => {
                if let Some(tool) = self.tool(&result.call_id) {
                    tool.status = if result.ok { "done" } else { "failed" }.into();
                    tool.result = Some(result.error.unwrap_or(result.output));
                    if crate::children::launch(&tool.name) {
                        tool.metadata = result.metadata;
                    }
                }
            }
            Event::HistoryCompactionCompleted { report } => {
                self.rows
                    .extend(Row::compaction_notice(&report, Some(envelope.timestamp_ms)));
            }
            Event::TokenUsageUpdated { usage } => {
                self.usage = Some((usage.estimated_input_tokens, usage.max_input_tokens));
            }
            _ => {}
        }
    }

    fn tool(&mut self, id: &str) -> Option<&mut AppTranscriptTool> {
        self.rows
            .iter_mut()
            .rev()
            .filter_map(|row| row.tool.as_mut())
            .find(|tool| tool.call_id == id)
    }

    fn text(&mut self, role: &str, id: MessageId, offset: Option<usize>, text: String) {
        let item = match self
            .rows
            .iter_mut()
            .rev()
            .find(|row| row.message_id == Some(id) && row.role == role)
        {
            Some(item) => item,
            None => {
                if offset.is_some_and(|n| n != 0) {
                    return;
                }
                let mut item = row(role, String::new());
                item.message_id = Some(id);
                self.rows.push(item);
                self.rows.last_mut().expect("just inserted")
            }
        };
        if let Some(offset) = offset {
            // Deltas carry byte offsets, even for multi-byte UTF-8. A gap or
            // conflict must await the authoritative completed item or snapshot.
            let Some(existing) = item.text.get(offset..) else {
                return;
            };
            let common = existing.len().min(text.len());
            if common < text.len() && existing.as_bytes()[..common] == text.as_bytes()[..common] {
                item.text.push_str(&text[common..]);
                item.streaming = true;
            }
        } else {
            item.text = text;
            item.streaming = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proteus_contracts::domain::{EventContext, new_message_id, new_session_id, new_thread_id};

    impl Transcript {
        fn apply(&mut self, envelope: EventEnvelope) {
            if let Some(admitted) = self.admit(envelope) {
                self.apply_admitted(admitted);
            }
        }
    }

    #[test]
    fn a_child_binding_crosses_threads_only_after_the_parent_announces_it() {
        let mut transcript = Transcript::default();
        let session = new_session_id();
        let root = new_thread_id();
        let child = new_thread_id();
        let bound = new_session_id();
        transcript.root = Some(root);
        transcript.session = Some(session);
        let link = |thread| {
            EventEnvelope::new(
                EventContext::new(session, thread, None),
                1,
                Event::SubagentSessionBound {
                    child_thread_id: child,
                    session_id: bound,
                    session_dir: "/fixture/child".into(),
                },
            )
        };
        assert!(!transcript.accepts(&link(child)));
        transcript.apply(EventEnvelope::new(
            EventContext::new(session, root, None),
            0,
            Event::SubagentStarted {
                role: "explore".into(),
                description: None,
                child_thread_id: child,
            },
        ));
        assert!(!transcript.accepts(&link(new_thread_id())));
        transcript.apply(link(child));
        assert_eq!(
            transcript.rows[0]
                .subagent
                .as_ref()
                .unwrap()
                .session
                .as_ref()
                .unwrap()
                .session_id,
            bound
        );
        assert!(!transcript.accepts(&link(child)));
    }

    #[test]
    fn offsets_channels_and_thread_identity_survive_replayed_events() {
        let mut chat = Transcript::default();
        let id = new_message_id();
        chat.text("assistant", id, Some(0), "Пр".into());
        chat.text("assistant", id, Some(2), "ривет".into());
        chat.text("assistant", id, Some(0), "Привет".into());
        chat.text("assistant", id, Some(1), "ignored".into());
        chat.text("assistant", id, Some(99), "gap".into());
        chat.text("reasoning", id, Some(0), "отдельно".into());
        let session = new_session_id();
        chat.session = Some(session);
        chat.root = Some(new_thread_id());
        let child = EventContext::new(session, new_thread_id(), None);
        chat.apply(EventEnvelope::new(
            child,
            0,
            Event::AssistantMessageCompleted {
                message_id: id,
                phase: None,
                text: "child".into(),
            },
        ));
        assert_eq!(chat.rows[0].text, "Привет");
        assert!(chat.rows[0].streaming);
        assert_eq!(chat.rows[1].text, "отдельно");
        chat.text("assistant", id, None, "Итог".into());
        assert_eq!(chat.rows.len(), 2);
        assert_eq!(chat.rows[0].text, "Итог");
        assert!(!chat.rows[0].streaming);
    }

    #[test]
    fn snapshot_coordinate_transition_is_narrower_than_revision_change() {
        let mut chat = Transcript::default();
        let mut snapshot = AppSessionSnapshot {
            session_id: new_session_id(),
            stream_id: "s".into(),
            seq: 0,
            root_thread_id: None,
            transcript: vec![row("user", "first".into())],
            history: None,
            execution: Default::default(),
        };
        assert!(!chat.replace(snapshot.clone()));
        let initial = chat.cursor_scope;
        chat.user("append".into(), vec![]);
        assert_eq!(chat.cursor_scope, initial);
        snapshot.history = Some(AppTranscriptCursor {
            revision: "n1".into(),
            before: 2,
            base: None,
        });
        assert!(chat.replace(snapshot.clone()));
        let named = chat.cursor_scope;
        assert_ne!(named, initial);
        snapshot.history.as_mut().unwrap().revision = "n2".into();
        snapshot.history.as_mut().unwrap().before += 1;
        assert!(!chat.replace(snapshot.clone()));
        assert_ne!(
            chat.cursor_scope, named,
            "the new revision has no prefix proof"
        );
        let rebased = chat.cursor_scope;
        snapshot.session_id = new_session_id();
        assert!(!chat.replace(snapshot.clone()));
        assert_ne!(chat.cursor_scope, rebased);
        let other = chat.cursor_scope;
        snapshot.history = None;
        assert!(!chat.replace(snapshot));
        assert_ne!(chat.cursor_scope, other);
    }

    #[test]
    fn named_cursor_epoch_survives_only_a_direct_proof_of_the_whole_extent() {
        use crate::history::{StaleCursor, Window, page};
        use proteus_contracts::app_protocol::AppTranscriptBase;
        use serde_json::Value;

        let mut chat = Transcript::default();
        let mut snapshot = AppSessionSnapshot {
            session_id: new_session_id(),
            stream_id: "s".into(),
            seq: 1,
            root_thread_id: None,
            transcript: vec![row("user", "first".into())],
            history: Some(AppTranscriptCursor {
                revision: "R".into(),
                before: 8,
                base: None,
            }),
            execution: Default::default(),
        };
        let head = |chat: &mut Transcript| {
            let total = chat.cursor.as_ref().unwrap().before + chat.rows.len();
            let window = Window::new_scoped("", total, 1, chat.cursor_scope).unwrap();
            chat.own_page(window.total);
            let value = page(
                "fixture",
                Vec::new(),
                &Value::Null,
                window,
                true,
                &Default::default(),
            );
            format!("cursor={}", value["cursor"]["next"].as_str().unwrap())
        };
        chat.replace(snapshot.clone());
        let old_token = head(&mut chat);
        let old_scope = chat.cursor_scope;
        snapshot.seq += 1;
        snapshot.transcript.push(row("assistant", "append".into()));
        chat.replace(snapshot.clone()); // same named revision, no proof required
        assert_eq!(chat.cursor_scope, old_scope);
        let cursor = snapshot.history.as_mut().unwrap();
        cursor.revision = "S".into();
        cursor.base = Some(AppTranscriptBase {
            revision: "R".into(),
            common_prefix: 9,
        });
        chat.replace(snapshot.clone()); // previous maximum exposed extent was 9
        assert_eq!(chat.cursor_scope, old_scope);
        assert!(Window::new_scoped(&old_token, 10, 1, chat.cursor_scope).is_ok());

        // An in-flight page admitted now may expose the full 10, including the
        // resident suffix. A later same-size snapshot proof stopping at nine
        // must not retain its epoch, nor should a new HEAD repeat the old token.
        let now = head(&mut chat);
        snapshot.transcript[1].text = "replacement".into();
        let cursor = snapshot.history.as_mut().unwrap();
        cursor.revision = "T".into();
        cursor.base = Some(AppTranscriptBase {
            revision: "S".into(),
            common_prefix: 9,
        });
        chat.replace(snapshot.clone());
        let fresh = head(&mut chat);
        assert_ne!(fresh, now);
        assert!(Window::new_scoped(&fresh, 10, 1, chat.cursor_scope).is_ok());
        assert!(
            Window::new_scoped(&now, 10, 1, chat.cursor_scope)
                .unwrap_err()
                .is::<StaleCursor>()
        );

        let old_scope = chat.cursor_scope;
        let cursor = snapshot.history.as_mut().unwrap();
        cursor.revision = "U".into();
        cursor.base = Some(AppTranscriptBase {
            revision: "S".into(),
            common_prefix: 10,
        });
        chat.replace(snapshot.clone()); // no direct proof from T
        assert_ne!(chat.cursor_scope, old_scope);
        let old_scope = chat.cursor_scope;
        snapshot.stream_id = "new-stream".into();
        chat.replace(snapshot.clone());
        assert_ne!(chat.cursor_scope, old_scope);
        let old_scope = chat.cursor_scope;
        snapshot.transcript.pop();
        chat.replace(snapshot);
        assert_ne!(chat.cursor_scope, old_scope);
    }

    #[test]
    fn snapshots_replace_provisional_rows_even_at_the_same_offset() {
        let mut chat = Transcript::default();
        let mut snapshot = AppSessionSnapshot {
            session_id: new_session_id(),
            stream_id: "s".into(),
            seq: 0,
            root_thread_id: None,
            transcript: vec![row("user", "first".into())],
            history: Some(AppTranscriptCursor {
                revision: "v1".into(),
                before: 9,
                base: None,
            }),
            execution: Default::default(),
        };
        chat.replace(snapshot.clone());
        chat.user("provisional".into(), vec![]);
        snapshot.transcript[0].text = "current".into();
        chat.replace(snapshot.clone());
        assert_eq!(chat.rows.len(), 1);
        assert_eq!(chat.rows[0].text, "current");
        snapshot.history.as_mut().unwrap().revision = "v2".into();
        chat.replace(snapshot);
        assert_eq!(chat.cursor.unwrap().revision, "v2");
    }
}
