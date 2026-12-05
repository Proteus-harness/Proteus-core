use std::borrow::Cow;

use proteus_session_semantics::session_preview::TextPreview;

use crate::domain::{Event, EventEnvelope, ThreadId, ToolCall, ToolResult};

use super::transcript::{AppTranscriptMessage, AppTranscriptSubagent, AppTranscriptTool};

mod text;

const MAX_BACKGROUND_SUBAGENTS: usize = 64;
const MAX_SUBAGENT_TOOLS: usize = 64;
const MAX_SUBAGENT_TOOL_RESULT_BYTES: usize = 10_000;
const MAX_BACKGROUND_TOOL_JSON_BYTES: usize = 8_000;

/// Живой прогресс незавершённого хода: сегменты текста и tool-вызовы,
/// накопленные из stream-событий. History получает сообщения хода только при
/// его коммите в конце, а у SSE нет replay — клиент, открывший страницу
/// посреди хода, может восстановить уже настриманное только отсюда:
/// /history отдаёт эти сообщения хвостом после истории.
#[derive(Default)]
pub(super) struct TurnProgress {
    messages: Vec<AppTranscriptMessage>,
    // A lower bound: late deltas can reactivate any old text row.
    first_possible_stream: Option<usize>,
    turn_id: Option<crate::domain::TurnId>,
    submitted: Option<String>,
    submitted_at: Option<i64>,
    submitted_images: Vec<crate::domain::ImageRef>,
    // Undelivered input moved from the bounded queue when preparation fails.
    // These rows are ephemeral and follow the original submitted prompt.
    failed_queued_inputs: Vec<AppTranscriptMessage>,
    /// Collaboration-дети, запущенные через `spawn_agent`/`followup_task`,
    /// живут дольше родительского turn-а. Их карточки хранятся отдельно, чтобы
    /// TurnFinished/следующий TurnStarted не превращали поздние child events
    /// в плоские фантомные tool-карточки.
    background_subagents: Vec<AppTranscriptMessage>,
    /// Thread бегущего хода (из envelope TurnStarted). Text-дельты других
    /// threads (например, стрим дочернего цикла субагента из module
    /// runner-а) не подмешиваются в родительский текст.
    turn_thread_id: Option<ThreadId>,
}

impl TurnProgress {
    /// Обновляет прогресс прямо из EventSink под lock сессионной проекции,
    /// до публикации события подписчикам.
    pub(super) fn apply(&mut self, envelope: &EventEnvelope) {
        let event = &envelope.event;
        match event {
            Event::TurnStarted { turn_id, .. } => {
                self.clear_turn_rows();
                self.turn_id = Some(*turn_id);
                if let Some(text) = self.submitted.take() {
                    self.messages.push(Self::user_message(
                        text,
                        self.submitted_at.take().or(Some(envelope.timestamp_ms)),
                    ));
                    if let Some(message) = self.messages.last_mut() {
                        message.images = std::mem::take(&mut self.submitted_images);
                    }
                }
                self.turn_thread_id = Some(envelope.thread_id);
            }
            Event::AssistantTextDelta {
                message_id,
                phase,
                text,
                ..
            } if self
                .turn_thread_id
                .is_none_or(|thread_id| thread_id == envelope.thread_id) =>
            {
                self.update_text(*message_id, *phase, text, false, envelope.timestamp_ms);
            }
            Event::AssistantTextDelta { .. } => {}
            Event::AssistantMessageCompleted {
                message_id,
                phase,
                text,
            } if self
                .turn_thread_id
                .is_none_or(|id| id == envelope.thread_id) =>
            {
                self.update_text(*message_id, *phase, text, true, envelope.timestamp_ms);
            }
            Event::AssistantMessageCompleted { .. } => {}
            Event::AssistantReasoningTextDelta {
                message_id,
                offset,
                text,
            } if self
                .turn_thread_id
                .is_none_or(|id| id == envelope.thread_id) =>
            {
                self.update_reasoning(*message_id, Some(*offset), text, envelope.timestamp_ms);
            }
            Event::AssistantReasoningMessageCompleted { message_id, text }
                if self
                    .turn_thread_id
                    .is_none_or(|id| id == envelope.thread_id) =>
            {
                self.update_reasoning(*message_id, None, text, envelope.timestamp_ms);
            }
            Event::SteeringDelivered {
                message_id,
                text,
                images,
                ..
            } => {
                self.messages.push(AppTranscriptMessage {
                    timestamp_ms: Some(envelope.timestamp_ms),
                    images: images.clone(),
                    message_id: Some(*message_id),
                    phase: None,
                    role: "user".to_owned(),
                    text: text.clone(),
                    tool: None,
                    subagent: None,
                    streaming: false,
                });
            }
            Event::ToolCallRequested { call } => {
                self.append_tool_call(envelope.thread_id, call, envelope.timestamp_ms);
            }
            Event::ToolCallResolved { call } => {
                if let Some((tool, _)) = self.tool_mut(envelope.thread_id, &call.id) {
                    tool.effective_args = Some(call.args.clone());
                }
            }
            Event::ToolTerminalBound { call_id, terminal } => {
                if let Some((tool, _)) = self.tool_mut(envelope.thread_id, call_id) {
                    tool.terminal = Some(terminal.clone());
                }
            }
            Event::ApprovalRequested { call_id, .. } => {
                self.set_tool_status(envelope.thread_id, call_id, "waiting_approval", None);
            }
            Event::ApprovalResolved { call_id, approved } => {
                let status = if *approved { "approved" } else { "denied" };
                self.set_tool_status(envelope.thread_id, call_id, status, None);
            }
            Event::ToolFinished { result } => {
                let status = if result.ok { "done" } else { "failed" };
                self.set_tool_status(envelope.thread_id, &result.call_id, status, Some(result));
            }
            Event::SubagentStarted {
                role,
                description,
                child_thread_id,
            } => {
                let message = AppTranscriptMessage {
                    timestamp_ms: Some(envelope.timestamp_ms),
                    images: Vec::new(),
                    message_id: None,
                    phase: None,
                    role: "system".to_owned(),
                    text: String::new(),
                    tool: None,
                    subagent: Some(AppTranscriptSubagent {
                        child_thread_id: child_thread_id.to_string(),
                        session: None,
                        role: role.clone(),
                        description: description.clone(),
                        status: "running".to_owned(),
                        iterations: None,
                        tools: Vec::new(),
                    }),
                    streaming: false,
                };
                if self.background_agent_parent_is_running(description.as_deref()) {
                    self.push_background_subagent(message);
                } else {
                    self.messages.push(message);
                }
            }
            Event::SubagentSessionBound {
                child_thread_id,
                session_id,
                session_dir,
            } => {
                let mut key = ThreadId::encode_buffer();
                let child_thread_id: &str = child_thread_id.hyphenated().encode_lower(&mut key);
                for message in self
                    .messages
                    .iter_mut()
                    .chain(self.background_subagents.iter_mut())
                {
                    if let Some(subagent) = message.subagent.as_mut()
                        && subagent.child_thread_id == child_thread_id
                    {
                        subagent.session =
                            Some(proteus_contracts::app_protocol::AppSubagentSession {
                                session_id: *session_id,
                                session_dir: session_dir.clone(),
                            });
                    }
                }
            }
            Event::SubagentFinished {
                role: _,
                status,
                iterations,
                child_thread_id,
            } => {
                let mut key = ThreadId::encode_buffer();
                let child_thread_id: &str = child_thread_id.hyphenated().encode_lower(&mut key);
                if !set_subagent_status_in(
                    &mut self.messages,
                    child_thread_id,
                    status,
                    Some(*iterations),
                ) {
                    set_subagent_status_in(
                        &mut self.background_subagents,
                        child_thread_id,
                        status,
                        Some(*iterations),
                    );
                }
            }
            _ => {}
        }
    }

    pub(super) fn finish_parent_turn(&mut self) {
        self.clear_turn_rows();
        self.turn_id = None;
        self.submitted = None;
        self.submitted_at = None;
        self.submitted_images.clear();
        self.failed_queued_inputs.clear();
    }

    pub(super) fn thread_id(&self) -> Option<ThreadId> {
        self.turn_thread_id
    }

    pub(super) fn turn_identity(&self) -> Option<(ThreadId, crate::domain::TurnId)> {
        Some((self.turn_thread_id?, self.turn_id?))
    }

    pub(super) fn has_unstarted_input(&self) -> bool {
        self.submitted.is_some()
    }

    pub(super) fn retain_failed_queued_inputs(
        &mut self,
        queued: Vec<crate::model_standard::CanonicalMessage>,
    ) {
        use crate::model_standard::ContentPart;

        // Runtime already drained its bounded queue under the finalization
        // guard. Consume its payloads instead of cloning another queue copy.
        self.failed_queued_inputs = queued
            .into_iter()
            .map(|message| {
                let mut text = None::<String>;
                let mut images = Vec::new();
                for part in message.parts {
                    match part.payload {
                        ContentPart::Text { text: part } => {
                            if let Some(text) = &mut text {
                                text.push('\n');
                                text.push_str(&part);
                            } else {
                                text = Some(part);
                            }
                        }
                        ContentPart::Image { image } => images.push(image),
                        _ => {}
                    }
                }
                let mut row = Self::user_message(text.unwrap_or_default(), None);
                row.message_id = Some(message.id);
                row.phase = message.phase;
                row.images = images;
                row
            })
            .collect();
    }

    pub(super) fn submit_input(&mut self, text: String, images: Vec<crate::domain::ImageRef>) {
        self.failed_queued_inputs.clear();
        self.submitted = Some(text);
        self.submitted_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok());
        self.submitted_images = images;
    }

    fn user_message(text: String, timestamp_ms: Option<i64>) -> AppTranscriptMessage {
        AppTranscriptMessage {
            timestamp_ms,
            images: Vec::new(),
            message_id: None,
            phase: None,
            role: "user".to_owned(),
            text,
            tool: None,
            subagent: None,
            streaming: false,
        }
    }

    fn snapshot_len(&self) -> usize {
        self.messages.len()
            + usize::from(self.submitted.is_some())
            + self.failed_queued_inputs.len()
            + self.background_subagents.len()
    }

    pub(super) fn summary_after(&self, skip: usize) -> (usize, TextPreview) {
        // This is snapshot()'s row order; a submitted prompt is a virtual row.
        fn row_text(row: &AppTranscriptMessage) -> (bool, &str) {
            (row.role == "user", &row.text)
        }
        let rows = self
            .messages
            .iter()
            .map(row_text)
            .chain(self.submitted.as_deref().map(|text| (true, text)))
            .chain(self.failed_queued_inputs.iter().map(row_text))
            .chain(self.background_subagents.iter().map(row_text));
        let mut preview = TextPreview::default();
        preview.observe_rows(rows.skip(skip));
        (self.snapshot_len().saturating_sub(skip), preview)
    }

    /// Снимок прогресса для /history с теми же item ids и состоянием завершения.
    pub(super) fn snapshot(&self) -> Vec<AppTranscriptMessage> {
        let mut messages = Vec::with_capacity(self.snapshot_len());
        messages.extend_from_slice(&self.messages);
        if let Some(text) = &self.submitted {
            let mut message = Self::user_message(text.clone(), self.submitted_at);
            message.images = self.submitted_images.clone();
            messages.push(message);
        }
        messages.extend_from_slice(&self.failed_queued_inputs);
        messages.extend_from_slice(&self.background_subagents);
        messages
    }

    fn clear_turn_rows(&mut self) {
        self.messages.clear();
        self.first_possible_stream = None;
    }

    fn note_streaming(&mut self, index: usize) {
        let first = self.first_possible_stream.get_or_insert(index);
        *first = (*first).min(index);
    }

    fn clear_streaming(&mut self) {
        if let Some(start) = self.first_possible_stream.take() {
            for message in &mut self.messages[start..] {
                message.streaming = false;
            }
        }
    }

    fn append_tool_call(&mut self, thread_id: ThreadId, call: &ToolCall, timestamp_ms: i64) {
        if self.turn_thread_id != Some(thread_id) {
            let child = thread_id.to_string();
            if append_subagent_tool(&mut self.background_subagents, &child, call, true)
                || append_subagent_tool(&mut self.messages, &child, call, false)
                || self.turn_thread_id.is_some()
            {
                return;
            }
        }

        self.clear_streaming();
        self.messages.push(AppTranscriptMessage {
            timestamp_ms: Some(timestamp_ms),
            images: Vec::new(),
            message_id: None,
            phase: None,
            role: "system".to_owned(),
            text: String::new(),
            tool: Some(AppTranscriptTool {
                terminal: None,
                effective_args: None,
                call_id: call.id.clone(),
                name: call.name.clone(),
                args: call.args.clone(),
                status: "running".to_owned(),
                result: None,
                metadata: serde_json::Value::Null,
            }),
            subagent: None,
            streaming: false,
        });
    }

    // Only the owner can update a card. A missing child row (late or evicted)
    // never falls through to a root or sibling row with the same call id.
    fn tool_mut(
        &mut self,
        thread_id: ThreadId,
        call_id: &str,
    ) -> Option<(&mut AppTranscriptTool, bool)> {
        if self.turn_thread_id != Some(thread_id) {
            let mut key = ThreadId::encode_buffer();
            let child: &str = thread_id.hyphenated().encode_lower(&mut key);
            let mut child_has_card = false;
            let mut find_tool = |messages: &[AppTranscriptMessage]| {
                messages.iter().enumerate().rev().find_map(|(index, row)| {
                    let card = row
                        .subagent
                        .as_ref()
                        .filter(|card| card.child_thread_id == child)?;
                    child_has_card = true;
                    let tool = card
                        .tools
                        .iter()
                        .rposition(|tool| tool.call_id == call_id)?;
                    Some((index, tool))
                })
            };
            if let Some((index, tool)) = find_tool(&self.messages) {
                return Some((
                    &mut self.messages[index].subagent.as_mut()?.tools[tool],
                    false,
                ));
            }
            if let Some((index, tool)) = find_tool(&self.background_subagents) {
                return Some((
                    &mut self.background_subagents[index].subagent.as_mut()?.tools[tool],
                    true,
                ));
            }
            if child_has_card || self.turn_thread_id.is_some() {
                return None;
            }
        }
        self.messages
            .iter_mut()
            .rev()
            .filter_map(|message| message.tool.as_mut())
            .find(|tool| tool.call_id == call_id)
            .map(|tool| (tool, false))
    }

    fn set_tool_status(
        &mut self,
        thread_id: ThreadId,
        call_id: &str,
        status: &str,
        result: Option<&ToolResult>,
    ) {
        let Some((tool, compact)) = self.tool_mut(thread_id, call_id) else {
            return;
        };
        let text = result.map(tool_result_text);
        update_tool(tool, status, text, result.map(|r| &r.metadata), compact);
    }

    fn background_agent_parent_is_running(&self, description: Option<&str>) -> bool {
        self.messages.iter().rev().any(|message| {
            message.tool.as_ref().is_some_and(|tool| {
                tool.status == "running"
                    && match tool.name.as_str() {
                        "spawn_agent" => description.is_none_or(|task_name| {
                            tool.args
                                .get("task_name")
                                .and_then(serde_json::Value::as_str)
                                == Some(task_name)
                        }),
                        "followup_task" => description.is_none_or(|task_name| {
                            tool.args
                                .get("target")
                                .and_then(serde_json::Value::as_str)
                                .is_some_and(|target| {
                                    target == task_name
                                        || target.strip_prefix("/root/") == Some(task_name)
                                })
                        }),
                        _ => false,
                    }
            })
        })
    }

    fn push_background_subagent(&mut self, message: AppTranscriptMessage) {
        while self.background_subagents.len() >= MAX_BACKGROUND_SUBAGENTS {
            let Some(index) = self.background_subagents.iter().position(|message| {
                message
                    .subagent
                    .as_ref()
                    .is_none_or(|subagent| subagent.status != "running")
            }) else {
                // Control plane не допускает больше 64 одновременно активных
                // детей. Если события всё же разошлись, сохраняем уже
                // отслеживаемые карточки вместо неограниченного роста.
                return;
            };
            self.background_subagents.remove(index);
        }
        self.background_subagents.push(message);
    }
}

fn append_subagent_tool(
    messages: &mut [AppTranscriptMessage],
    thread_id: &str,
    call: &ToolCall,
    compact: bool,
) -> bool {
    let Some(subagent) = messages
        .iter_mut()
        .rev()
        .filter_map(|message| message.subagent.as_mut())
        .find(|subagent| subagent.child_thread_id == thread_id && subagent.status == "running")
    else {
        return false;
    };
    if !subagent.tools.iter().any(|tool| tool.call_id == call.id) {
        if subagent.tools.len() >= MAX_SUBAGENT_TOOLS {
            let index = subagent
                .tools
                .iter()
                .position(|tool| tool.status != "running")
                .unwrap_or(0);
            subagent.tools.remove(index);
        }
        subagent.tools.push(AppTranscriptTool {
            terminal: None,
            effective_args: None,
            call_id: call.id.clone(),
            name: call.name.clone(),
            args: if compact {
                compact_json(&call.args, MAX_BACKGROUND_TOOL_JSON_BYTES)
            } else {
                call.args.clone()
            },
            status: "running".to_owned(),
            result: None,
            metadata: serde_json::Value::Null,
        });
    }
    true
}

fn tool_result_text(result: &ToolResult) -> Cow<'_, str> {
    // Direct text is truncated for display; borrow it instead of cloning
    // the full result. Keep the same precedence and structured fallback.
    result
        .error
        .as_deref()
        .filter(|text| !text.is_empty())
        .or_else(|| (!result.output.is_empty()).then_some(result.output.as_str()))
        .map(Cow::Borrowed)
        .unwrap_or_else(|| {
            use bytes::BufMut;
            let mut prefix = Vec::new();
            let writer = (&mut prefix).limit(MAX_SUBAGENT_TOOL_RESULT_BYTES).writer();
            match result.write_text_or_status(writer) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::WriteZero => {
                    // A UTF-8 scalar may straddle the byte boundary.
                    let valid = prefix
                        .utf8_chunks()
                        .next()
                        .map_or(0, |chunk| chunk.valid().len());
                    prefix.truncate(valid);
                }
                Err(error) => panic!("failed to render tool result preview: {error}"),
            }
            Cow::Owned(String::from_utf8(prefix).expect("tool result text is UTF-8"))
        })
}

fn update_tool(
    tool: &mut AppTranscriptTool,
    status: &str,
    result: Option<Cow<'_, str>>,
    metadata: Option<&serde_json::Value>,
    compact: bool,
) {
    tool.status = status.to_owned();
    if let Some(result) = result {
        tool.result = Some(match result {
            Cow::Borrowed(text) => truncate_utf8(text, MAX_SUBAGENT_TOOL_RESULT_BYTES).to_owned(),
            // The structured formatter already bounded this text. Move the
            // prefix into the card without retaining the writer's spare space.
            Cow::Owned(text) => text.into_boxed_str().into_string(),
        });
    }
    if let Some(metadata) = metadata {
        if let Some(value) = metadata.get("tool_terminal") {
            tool.terminal = serde::Deserialize::deserialize(value)
                .ok()
                .or(tool.terminal.take());
        }
        tool.metadata = if compact {
            compact_json(metadata, MAX_BACKGROUND_TOOL_JSON_BYTES)
        } else {
            metadata.clone()
        };
    }
}

fn truncate_utf8(value: &str, max_bytes: usize) -> &str {
    if value.len() <= max_bytes {
        return value;
    }
    let mut end = max_bytes;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

fn compact_json(value: &serde_json::Value, max_bytes: usize) -> serde_json::Value {
    use bytes::BufMut;
    use serde_json::Value;

    // These values have a fixed compact encoding; no preview buffer is needed
    // when that encoding already fits. Keep the writer for smaller budgets.
    let fixed_len = match value {
        Value::Null | Value::Bool(true) => Some(4),
        Value::Bool(false) => Some(5),
        Value::Array(items) if items.is_empty() => Some(2),
        Value::Object(fields) if fields.is_empty() => Some(2),
        Value::String(text) if text.is_empty() => Some(2),
        _ => None,
    };
    if fixed_len.is_some_and(|len| len <= max_bytes) {
        return value.clone();
    }

    let mut prefix = Vec::new();
    let writer = (&mut prefix).limit(max_bytes).writer();
    match serde_json::to_writer(writer, value) {
        Ok(()) => value.clone(),
        Err(error) if error.io_error_kind() == Some(std::io::ErrorKind::WriteZero) => {
            // Serde writes valid UTF-8. Only the last scalar can be split by the limit.
            let preview = prefix
                .utf8_chunks()
                .next()
                .map_or("", |chunk| chunk.valid());
            serde_json::json!({"truncated": true, "preview": preview})
        }
        Err(error) => panic!("failed to serialize JSON value: {error}"),
    }
}

fn set_subagent_status_in(
    messages: &mut [AppTranscriptMessage],
    child_thread_id: &str,
    status: &str,
    iterations: Option<u32>,
) -> bool {
    if let Some(subagent) = messages
        .iter_mut()
        .rev()
        .filter_map(|message| message.subagent.as_mut())
        .find(|subagent| subagent.child_thread_id == child_thread_id)
    {
        subagent.status = status.to_owned();
        subagent.iterations = iterations;
        return true;
    }
    false
}

#[cfg(test)]
mod tests;
