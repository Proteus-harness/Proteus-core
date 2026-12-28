use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, Weak},
};

use proteus_session_semantics::{UsageProjection, session_preview::TextPreview};

use crate::domain::{Event, EventEnvelope, ThreadId, ToolCall, ToolResult};

use super::transcript::{
    AppTranscriptMessage, AppTranscriptSubagent, AppTranscriptTool, message_row, preview_rows,
    requested_tool, requested_tool_row,
};

mod text;

// Idle sessions reuse ordinary turn storage, not the largest burst ever seen.
// This bounds only the empty row array; it never limits a live transcript.
const MAX_IDLE_TURN_ROW_BYTES: usize = 256 * 1024;
const ROOT_TOOL_INDEX_AFTER_ROWS: usize = 128;
const ROOT_TOOL_INDEX_MAX_ID_BYTES: usize = 128;
const MAX_BACKGROUND_SUBAGENTS: usize = 64;
const MAX_SUBAGENT_TOOLS: usize = 64;
const MAX_SUBAGENT_TOOL_RESULT_BYTES: usize = 10_000;
const MAX_BACKGROUND_TOOL_JSON_BYTES: usize = 8_000;

#[derive(Clone)]
struct SubmittedInput {
    text: String,
    images: Vec<crate::domain::ImageRef>,
    timestamp_ms: Option<i64>,
}

impl SubmittedInput {
    fn into_message(self, fallback_ms: Option<i64>) -> AppTranscriptMessage {
        AppTranscriptMessage {
            images: self.images,
            ..message_row("user", self.text, self.timestamp_ms.or(fallback_ms))
        }
    }
}

#[derive(Default)]
struct StreamingRows {
    start: usize,
    // Exclusive upper bound, or zero for no live flags. Reopened rows can
    // overlap, but rows after their latest position need not be touched.
    end: usize,
}

impl StreamingRows {
    fn update(&mut self, index: usize, streaming: bool) {
        if streaming {
            if self.end == 0 {
                self.start = index;
                self.end = index + 1;
            } else if index < self.start {
                self.start = index;
            } else if index >= self.end {
                self.end = index + 1;
            }
        } else if self.start == index && self.end == index + 1 {
            *self = Self::default();
        }
    }

    fn remove(&mut self, index: usize) {
        if index < self.end {
            self.start -= usize::from(index < self.start);
            self.end -= 1;
            if self.start == self.end {
                *self = Self::default();
            }
        }
    }
}

type UsageLedger = Mutex<UsageProjection>;

#[derive(Default)]
struct MeasuredUsage {
    ledger: Weak<UsageLedger>,
    first_unsettled: usize,
    counted: HashSet<crate::domain::ExchangeId>,
}

/// Живой прогресс незавершённого хода: сегменты текста и tool-вызовы,
/// накопленные из stream-событий. History получает сообщения хода только при
/// его коммите в конце, а у SSE нет replay — клиент, открывший страницу
/// посреди хода, может восстановить уже настриманное только отсюда:
/// /history отдаёт эти сообщения хвостом после истории.
#[derive(Default)]
pub(super) struct TurnProgress {
    messages: Vec<AppTranscriptMessage>,
    measured: MeasuredUsage,
    text_slots: Option<text::TextSlots>,
    root_tool_rows: Option<HashMap<String, usize>>,
    // Positions of child cards mixed into the current turn, in row order.
    root_subagent_rows: Vec<usize>,
    streaming_rows: StreamingRows,
    turn_id: Option<crate::domain::TurnId>,
    submitted: Option<SubmittedInput>,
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
                if let Some(input) = self.submitted.take() {
                    self.messages
                        .push(input.into_message(Some(envelope.timestamp_ms)));
                }
                self.turn_thread_id = Some(envelope.thread_id);
            }
            Event::AssistantTextDelta {
                message_id,
                phase,
                text,
                offset,
            } if self.accepts_assistant_text_from(envelope.thread_id) => {
                self.update_text(
                    *message_id,
                    *phase,
                    Some(*offset),
                    text,
                    envelope.timestamp_ms,
                );
            }
            Event::AssistantTextDelta { .. } => {}
            Event::AssistantMessageCompleted {
                message_id,
                phase,
                text,
            } if self.accepts_assistant_text_from(envelope.thread_id) => {
                self.update_text(*message_id, *phase, None, text, envelope.timestamp_ms);
            }
            Event::AssistantMessageCompleted { .. } => {}
            Event::AssistantReasoningTextDelta {
                message_id,
                offset,
                text,
            } if self.accepts_assistant_text_from(envelope.thread_id) => {
                self.update_reasoning(*message_id, Some(*offset), text, envelope.timestamp_ms);
            }
            Event::AssistantReasoningMessageCompleted { message_id, text }
                if self.accepts_assistant_text_from(envelope.thread_id) =>
            {
                self.update_reasoning(*message_id, None, text, envelope.timestamp_ms);
            }
            // The root thread also identifies the idle session. Only an
            // active turn owns live rows; settled rows come from history.
            Event::HistoryCompactionCompleted { report }
                if self.turn_identity().is_some_and(|(thread_id, turn_id)| {
                    thread_id == envelope.thread_id && Some(turn_id) == envelope.turn_id
                }) =>
            {
                self.messages.extend(super::transcript::compaction_row(
                    report,
                    envelope.timestamp_ms,
                ));
            }
            Event::SteeringDelivered {
                message_id,
                text,
                images,
                ..
            } => {
                self.messages.push(AppTranscriptMessage {
                    message_id: Some(*message_id),
                    images: images.clone(),
                    ..message_row("user", text.clone(), Some(envelope.timestamp_ms))
                });
            }
            Event::ToolCallRequested {
                call,
                parent_call_id,
            } => {
                self.append_tool_call(
                    envelope.thread_id,
                    call,
                    parent_call_id.as_deref(),
                    envelope.timestamp_ms,
                );
            }
            Event::ToolCallResolved { call } => {
                self.update_tool(envelope.thread_id, &call.id, &|tool, compact| {
                    tool.effective_args = Some(tool_card_json(&call.args, compact));
                });
            }
            Event::ToolTerminalBound { call_id, terminal } => {
                self.update_tool(envelope.thread_id, call_id, &|tool, _| {
                    tool.terminal = Some(terminal.clone());
                });
            }
            Event::ApprovalRequested { call_id, .. } => {
                self.update_tool(envelope.thread_id, call_id, &|tool, _| {
                    tool.status = "waiting_approval".to_owned();
                });
            }
            Event::ApprovalResolved { call_id, approved } => {
                self.update_tool(envelope.thread_id, call_id, &|tool, _| {
                    tool.status = if *approved { "approved" } else { "denied" }.to_owned();
                });
            }
            Event::ToolFinished { result } => {
                self.update_tool(envelope.thread_id, &result.call_id, &|tool, compact| {
                    finish_tool(tool, result, compact);
                });
            }
            Event::SubagentStarted {
                role,
                description,
                child_thread_id,
            } => {
                let message = || AppTranscriptMessage {
                    subagent: Some(AppTranscriptSubagent {
                        child_thread_id: child_thread_id.to_string(),
                        session: None,
                        role: role.clone(),
                        description: description.clone(),
                        status: "running".to_owned(),
                        iterations: None,
                        tools: Vec::new(),
                    }),
                    ..message_row("system", String::new(), Some(envelope.timestamp_ms))
                };
                if self.background_agent_parent_is_running(description.as_deref()) {
                    self.push_background_subagent(message);
                } else {
                    self.root_subagent_rows.push(self.messages.len());
                    self.messages.push(message());
                }
            }
            Event::SubagentSessionBound {
                child_thread_id,
                session_id,
                session_dir,
            } => {
                let mut key = ThreadId::encode_buffer();
                let child_thread_id: &str = child_thread_id.hyphenated().encode_lower(&mut key);
                for subagent in indexed_child_cards(
                    &mut self.messages,
                    &self.root_subagent_rows,
                    child_thread_id,
                )
                .chain(child_cards(&mut self.background_subagents, child_thread_id))
                {
                    subagent.session = Some(proteus_contracts::app_protocol::AppSubagentSession {
                        session_id: *session_id,
                        session_dir: session_dir.clone(),
                    });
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
                if let Some(subagent) = indexed_child_cards(
                    &mut self.messages,
                    &self.root_subagent_rows,
                    child_thread_id,
                )
                .next()
                .or_else(|| {
                    child_cards(&mut self.background_subagents, child_thread_id).next_back()
                }) {
                    subagent.status = status.to_owned();
                    subagent.iterations = Some(*iterations);
                }
            }
            _ => {}
        }
    }

    pub(super) fn finish_parent_turn(&mut self) {
        self.finish_started_turn();
        self.submitted = None;
    }

    // Some workflows only return a terminal output, without emitting text deltas.
    pub(super) fn complete_preview(&mut self, text: &str) {
        if self.turn_id.is_some()
            && !text.is_empty()
            && !self
                .messages
                .iter()
                .rev()
                .any(|message| message.role == "assistant" && message.text == text)
        {
            self.messages
                .push(message_row("assistant", text.to_owned(), None));
        }
    }

    // A queued prompt and background children are still live and stay in progress.
    pub(super) fn take_completed_rows(&mut self) -> Vec<AppTranscriptMessage> {
        self.clear_streaming();
        let rows = std::mem::take(&mut self.messages);
        self.finish_started_turn();
        rows
    }

    pub(super) fn finish_started_turn(&mut self) {
        self.clear_turn_rows();
        if self.messages.capacity() > MAX_IDLE_TURN_ROW_BYTES / size_of::<AppTranscriptMessage>() {
            self.messages = Vec::new();
        }
        self.turn_id = None;
    }

    // Before the first TurnStarted there is no selected thread to filter on.
    fn accepts_assistant_text_from(&self, source: ThreadId) -> bool {
        self.turn_thread_id.is_none_or(|current| current == source)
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

    pub(super) fn submit_input(&mut self, text: String, images: Vec<crate::domain::ImageRef>) {
        let timestamp_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok());
        self.submitted = Some(SubmittedInput {
            text,
            images,
            timestamp_ms,
        });
    }

    pub(super) fn snapshot_len(&self) -> usize {
        self.messages.len()
            + usize::from(self.submitted.is_some())
            + self.background_subagents.len()
    }

    pub(super) fn preview_after(&self, skip: usize) -> TextPreview {
        // This is snapshot()'s row order; a submitted prompt is a virtual row.
        let rows = preview_rows(&self.messages)
            .chain(
                self.submitted
                    .iter()
                    .map(|input| (true, input.text.as_str())),
            )
            .chain(preview_rows(&self.background_subagents));
        let mut preview = TextPreview::default();
        preview.observe_rows(rows.skip(skip));
        preview
    }

    /// Снимок прогресса для /history с теми же item ids и состоянием завершения.
    pub(super) fn snapshot(&self) -> Vec<AppTranscriptMessage> {
        let mut messages = Vec::with_capacity(self.snapshot_len());
        messages.extend_from_slice(&self.messages);
        if let Some(input) = &self.submitted {
            messages.push(input.clone().into_message(None));
        }
        messages.extend_from_slice(&self.background_subagents);
        messages
    }

    pub(super) fn close_steering_block(&mut self, ledger: &Arc<UsageLedger>) {
        if let Some(turn) = self.turn_id
            && let Some(last) = self.messages.last_mut().filter(|row| row.role != "user")
        {
            let measured = &mut self.measured;
            if !std::ptr::eq(measured.ledger.as_ptr(), Arc::as_ptr(ledger)) {
                // A fresh owner may publish a different prefix. The weak
                // identity cannot be reused while the cursor still exists.
                measured.ledger = Arc::downgrade(ledger);
                measured.first_unsettled = 0;
            }
            let usage = ledger.lock().expect("live usage");
            last.turn_metrics = super::transcript::live_block_metrics(
                usage.requests(),
                turn,
                &mut measured.counted,
                &mut measured.first_unsettled,
            );
        }
    }

    fn clear_turn_rows(&mut self) {
        self.measured = Default::default();
        self.messages.clear();
        self.text_slots = None;
        self.root_tool_rows = None;
        self.root_subagent_rows = Vec::new();
        self.streaming_rows = StreamingRows::default();
    }

    fn clear_streaming(&mut self) {
        let StreamingRows { start, end } = std::mem::take(&mut self.streaming_rows);
        if end == start + 1 {
            self.messages[start].streaming = false;
        } else if end != 0 {
            for message in &mut self.messages[start..end] {
                message.streaming = false;
            }
        }
    }

    fn append_tool_call(
        &mut self,
        thread_id: ThreadId,
        call: &ToolCall,
        parent: Option<&str>,
        timestamp_ms: i64,
    ) {
        if self.turn_thread_id != Some(thread_id) {
            let mut key = ThreadId::encode_buffer();
            let child: &str = thread_id.hyphenated().encode_lower(&mut key);
            if append_subagent_tool(
                child_cards(&mut self.background_subagents, child).rev(),
                call,
                parent,
                true,
            ) || append_subagent_tool(
                indexed_child_cards(&mut self.messages, &self.root_subagent_rows, child),
                call,
                parent,
                false,
            ) || self.turn_thread_id.is_some()
            {
                return;
            }
        }

        self.clear_streaming();
        let index = self.messages.len();
        self.messages
            .push(requested_tool_row(call, parent, Some(timestamp_ms)));
        self.reindex_root_tools(index);
    }

    // Only the owner can update a card. A missing child row (late or evicted)
    // never falls through to a root or sibling row with the same call id.
    fn update_tool(
        &mut self,
        thread_id: ThreadId,
        call_id: &str,
        update: &dyn Fn(&mut AppTranscriptTool, bool),
    ) {
        if self.turn_thread_id != Some(thread_id) {
            let mut key = ThreadId::encode_buffer();
            let child: &str = thread_id.hyphenated().encode_lower(&mut key);
            let mut child_has_card = false;
            let root = indexed_child_cards(&mut self.messages, &self.root_subagent_rows, child);
            let background = child_cards(&mut self.background_subagents, child).rev();
            for (card, compact) in root
                .map(|card| (card, false))
                .chain(background.map(|card| (card, true)))
            {
                child_has_card = true;
                if let Some(tool) = card.tools.iter_mut().rfind(|t| t.call_id == call_id) {
                    return update(tool, compact);
                }
            }
            if child_has_card || self.turn_thread_id.is_some() {
                return;
            }
        }
        let index = if call_id.len() <= ROOT_TOOL_INDEX_MAX_ID_BYTES
            && (self.root_tool_rows.is_some() || self.messages.len() >= ROOT_TOOL_INDEX_AFTER_ROWS)
        {
            if let Some(rows) = &self.root_tool_rows {
                rows.get(call_id).copied()
            } else {
                // Sequential and small parallel calls usually update a recent
                // row. Keep the whole-turn index lazy for older feedback.
                let start = self.messages.len() - 4;
                if let Some(offset) = self.messages[start..].iter().rposition(|row| {
                    row.tool
                        .as_ref()
                        .is_some_and(|tool| tool.call_id == call_id)
                }) {
                    Some(start + offset)
                } else {
                    let mut tools = HashMap::new();
                    index_root_tools(&mut tools, &self.messages, 0);
                    let matched = tools.get(call_id).copied();
                    self.root_tool_rows = Some(tools);
                    matched
                }
            }
        } else {
            self.messages.iter().rposition(|row| {
                row.tool
                    .as_ref()
                    .is_some_and(|tool| tool.call_id == call_id)
            })
        };
        if let Some(index) = index
            && let Some(tool) = self.messages[index].tool.as_mut()
        {
            update(tool, false);
        }
    }

    fn reindex_root_tools(&mut self, start: usize) {
        if let Some(tools) = &mut self.root_tool_rows {
            index_root_tools(tools, &self.messages, start);
        }
    }

    fn shift_root_subagent_rows(&mut self, at: usize, inserted: bool) {
        // Only text/reasoning edits insert or remove existing rows. A removed
        // reasoning row itself is never in this index.
        let first = self.root_subagent_rows.partition_point(|&pos| pos < at);
        for pos in &mut self.root_subagent_rows[first..] {
            if inserted {
                *pos += 1;
            } else {
                *pos -= 1;
            }
        }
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

    fn push_background_subagent(&mut self, message: impl FnOnce() -> AppTranscriptMessage) {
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
        self.background_subagents.push(message());
    }
}

fn index_root_tools(
    tools: &mut HashMap<String, usize>,
    rows: &[AppTranscriptMessage],
    start: usize,
) {
    for (offset, row) in rows[start..].iter().enumerate() {
        if let Some(tool) = &row.tool
            && tool.call_id.len() <= ROOT_TOOL_INDEX_MAX_ID_BYTES
        {
            let position = start + offset;
            if let Some(index) = tools.get_mut(&tool.call_id) {
                *index = position;
            } else {
                tools.insert(tool.call_id.clone(), position);
            }
        }
    }
}

fn child_cards<'a>(
    rows: &'a mut [AppTranscriptMessage],
    thread_id: &'a str,
) -> impl DoubleEndedIterator<Item = &'a mut AppTranscriptSubagent> {
    rows.iter_mut()
        .filter_map(|row| row.subagent.as_mut())
        .filter(move |card| card.child_thread_id == thread_id)
}

/// Walk only child-card positions, newest first. A tool frame from a child
/// does not need to visit the active turn's intervening text and tool rows.
fn indexed_child_cards<'a>(
    rows: &'a mut [AppTranscriptMessage],
    positions: &'a [usize],
    thread_id: &'a str,
) -> impl Iterator<Item = &'a mut AppTranscriptSubagent> {
    let mut end = rows.len();
    let mut rows = rows.iter_mut();
    positions.iter().rev().filter_map(move |&position| {
        let card = rows
            .nth_back(end - 1 - position)
            .and_then(|row| row.subagent.as_mut())
            .expect("indexed child card");
        end = position;
        (card.child_thread_id == thread_id).then_some(card)
    })
}

fn append_subagent_tool<'a>(
    mut cards: impl Iterator<Item = &'a mut AppTranscriptSubagent>,
    call: &ToolCall,
    parent: Option<&str>,
    compact: bool,
) -> bool {
    let Some(subagent) = cards.find(|subagent| subagent.status == "running") else {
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
        let args = tool_card_json(&call.args, compact);
        subagent.tools.push(requested_tool(call, parent, args));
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
            if let [crate::domain::ToolContent::Text { text }] = result.content.as_slice()
                && !text.is_empty()
            {
                // A single text item renders verbatim. Clip the borrowed
                // body before the card makes its one exact-sized copy.
                return Cow::Borrowed(truncate_utf8(text, MAX_SUBAGENT_TOOL_RESULT_BYTES));
            }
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

fn finish_tool(tool: &mut AppTranscriptTool, result: &ToolResult, compact: bool) {
    let text = tool_result_text(result);
    tool.status = if result.ok { "done" } else { "failed" }.to_owned();
    tool.result = Some(match text {
        Cow::Borrowed(text) => truncate_utf8(text, MAX_SUBAGENT_TOOL_RESULT_BYTES).to_owned(),
        // The structured formatter already bounded this text. Move the
        // prefix into the card without retaining the writer's spare space.
        Cow::Owned(text) => text.into_boxed_str().into_string(),
    });
    if let Some(value) = result.metadata.get("tool_terminal") {
        tool.terminal = serde::Deserialize::deserialize(value)
            .ok()
            .or(tool.terminal.take());
    }
    tool.metadata = tool_card_json(&result.metadata, compact);
}

fn tool_card_json(value: &serde_json::Value, compact: bool) -> serde_json::Value {
    if compact {
        compact_json(value, MAX_BACKGROUND_TOOL_JSON_BYTES)
    } else {
        value.clone()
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

    // A string needs two quotes and at most six JSON bytes per input byte
    // (a control character escaped as \u00XX). If even that fits, skip encoding.
    let fits_without_encoding = match value {
        Value::Null | Value::Bool(true) => max_bytes >= 4,
        Value::Bool(false) => max_bytes >= 5,
        Value::Array(items) if items.is_empty() => max_bytes >= 2,
        Value::Object(fields) if fields.is_empty() => max_bytes >= 2,
        Value::Object(fields)
            if fields.len() <= 8 && fields.values().all(small_tool_card_field_shape) =>
        {
            max_bytes
                .checked_sub(2)
                .and_then(|budget| {
                    fields.iter().try_fold(budget, |left, (key, value)| {
                        // Quotes, colon and a comma (even for the first field).
                        let key = key.len().checked_mul(6)?.checked_add(4)?;
                        left.checked_sub(key)?
                            .checked_sub(small_tool_card_field_bound(value)?)
                    })
                })
                .is_some()
        }
        Value::String(text) => max_bytes >= 2 && text.len() <= (max_bytes - 2) / 6,
        _ => false,
    };
    if fits_without_encoding {
        return value.clone();
    }

    let mut prefix = Vec::new();
    let writer = (&mut prefix).limit(max_bytes).writer();
    match write_tool_preview_json(writer, value, max_bytes) {
        Ok(()) => value.clone(),
        Err(error) if error.io_error_kind() == Some(std::io::ErrorKind::WriteZero) => {
            truncated_tool_preview(prefix)
        }
        Err(error) => panic!("failed to serialize JSON value: {error}"),
    }
}

// Only the final scalar can be split: serde has already supplied UTF-8.
// Transfer the bounded writer's buffer instead of allocating a second copy
// for the display string. Keep the old exact-length retained capacity.
#[inline(never)]
fn truncated_tool_preview(prefix: Vec<u8>) -> serde_json::Value {
    use serde_json::Value;

    let mut text = match String::from_utf8(prefix) {
        Ok(text) => text,
        Err(error) => {
            let valid = error.utf8_error().valid_up_to();
            let mut bytes = error.into_bytes();
            bytes.truncate(valid);
            String::from_utf8(bytes).expect("valid tool preview prefix")
        }
    };
    text.shrink_to_fit();
    Value::Object(
        [
            ("truncated".to_owned(), Value::Bool(true)),
            ("preview".to_owned(), Value::String(text)),
        ]
        .into_iter()
        .collect(),
    )
}

// A large unescaped string can make serde scan well past the bounded
// writer's clip point. Keep only source bytes that could reach the preview.
// Every UTF-8 input byte emits at least one JSON byte, so the clipped string
// still exceeds the budget including its quotes (also inside an object).
#[inline(never)]
fn write_tool_preview_json(
    writer: impl std::io::Write,
    value: &serde_json::Value,
    max_bytes: usize,
) -> serde_json::Result<()> {
    use serde::{Serialize, Serializer, ser::SerializeMap};
    use serde_json::{Map, Value};

    fn source_prefix(text: &str, budget: usize) -> &str {
        &text[..text.ceil_char_boundary(budget)]
    }

    struct LargeFields<'a>(&'a Map<String, Value>, usize);
    impl Serialize for LargeFields<'_> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut object = serializer.serialize_map(Some(self.0.len()))?;
            for (key, value) in self.0 {
                if let Some(text) = value.as_str().filter(|text| text.len() > self.1) {
                    object.serialize_entry(key, source_prefix(text, self.1))?;
                } else {
                    object.serialize_entry(key, value)?;
                }
            }
            object.end()
        }
    }

    // Cover the usual shallow write/command cards without a recursive proof
    // or an extra scan of wide objects. All escapes still come from serde.
    let large = max_bytes.max(32 * 1024);
    match value {
        Value::String(text) if text.len() > large => {
            serde_json::to_writer(writer, source_prefix(text, max_bytes))
        }
        Value::Object(fields)
            if fields.len() <= 8
                && fields
                    .values()
                    .any(|field| field.as_str().is_some_and(|text| text.len() > large)) =>
        {
            serde_json::to_writer(writer, &LargeFields(fields, max_bytes))
        }
        _ => serde_json::to_writer(writer, value),
    }
}

#[cfg(test)]
#[test]
fn large_tool_preview_keeps_the_exact_escaped_prefix() {
    use serde_json::json;
    let text = format!(
        "{}🦀\n\u{0}{}",
        "é".repeat(4_439),
        "readable ".repeat(6_000)
    );
    let escaped = format!("{}\n\t\u{0}\"\\{}🦀", "x".repeat(10), text);
    let values = [
        json!(text),
        json!(escaped),
        json!({"path": "пример.txt", "text": text, "after": [true, false]}),
        json!({"z":{"nested":[-0.0, u64::MAX]}, "before":null, "stdout":escaped, "a":"ignored tail"}),
        json!({"quoted\n🦀":text, "a":42}),
        json!({"width":"x".repeat(32*1024), "size":32768}),
        json!({"structured":{"text":text}, "plain":true}),
    ];
    for value in values {
        let wire = serde_json::to_vec(&value).unwrap();
        for limit in (0..100).chain(7_990..8_010).chain([
            32 * 1024 - 1,
            32 * 1024,
            wire.len() - 1,
            wire.len(),
        ]) {
            let expected = if wire.len() <= limit {
                value.clone()
            } else {
                let prefix = wire[..limit]
                    .utf8_chunks()
                    .next()
                    .map_or("", |part| part.valid());
                json!({"truncated":true, "preview":prefix})
            };
            assert_eq!(
                serde_json::to_vec(&compact_json(&value, limit)).unwrap(),
                serde_json::to_vec(&expected).unwrap()
            );
        }
    }
}

// A quick shape check avoids formatting a long simple prefix when a
// later rich field requires the original serializer anyway.
fn small_tool_card_field_shape(value: &serde_json::Value) -> bool {
    use serde_json::Value;
    let atom = |value: &Value| match value {
        Value::Array(items) => items.is_empty(),
        Value::Object(fields) => fields.is_empty(),
        _ => true,
    };
    match value {
        Value::Array(items) => items.len() <= 8 && items.iter().all(atom),
        _ => atom(value),
    }
}

// Common read/run arguments and result metadata are shallow. Only prove
// that a small object fits; a wide, nested or uncertain value still uses
// the real serializer's original bounded-prefix path.
fn small_tool_card_field_bound(value: &serde_json::Value) -> Option<usize> {
    use serde_json::Value;

    fn atom(value: &Value) -> Option<usize> {
        match value {
            Value::Null | Value::Bool(true) => Some(4),
            Value::Bool(false) => Some(5),
            Value::String(text) => text.len().checked_mul(6)?.checked_add(2),
            // Use the same numeric spelling without allocating a wire buffer.
            Value::Number(number) => crate::json_size::encoded_len(number, 32),
            Value::Array(items) if items.is_empty() => Some(2),
            Value::Object(fields) if fields.is_empty() => Some(2),
            _ => None,
        }
    }

    match value {
        Value::Array(items) if items.len() <= 8 => {
            // Include brackets and conservatively charge a comma per item.
            items
                .iter()
                .try_fold(2 + items.len(), |size, item| size.checked_add(atom(item)?))
        }
        _ => atom(value),
    }
}

#[cfg(test)]
#[test]
fn shallow_tool_card_proof_keeps_exact_json_and_clipping() {
    use serde_json::json;
    for value in [
        json!({"z":true,"a":-0.0,"range":[i64::MIN,u64::MAX],"path":"э\\quoted\n\0"}),
        json!({"unicode 🦀\0":[],"quote\\":{},"path":["тест\n",null,false,2.4e170]}),
        json!({"ordinary":1,"then":{"nested":"still use the serializer"}}),
        json!({"wide":"x".repeat(1_200),"headers":[true, null, false]}),
        json!({"oversized":"\0".repeat(2_100)}),
    ] {
        let wire = serde_json::to_vec(&value).unwrap();
        let sizes = (0..140).chain([wire.len() - 1, wire.len(), wire.len() + 1, 8_000]);
        for limit in sizes {
            let expected = if wire.len() <= limit {
                value.clone()
            } else {
                let end = wire[..limit]
                    .utf8_chunks()
                    .next()
                    .map_or("", |chunk| chunk.valid());
                json!({"truncated":true,"preview":end})
            };
            let actual = compact_json(&value, limit);
            assert_eq!(
                serde_json::to_vec(&actual).unwrap(),
                serde_json::to_vec(&expected).unwrap()
            );
        }
    }
}

#[cfg(test)]
#[test]
fn truncated_tool_preview_transfers_the_valid_prefix_without_capacity_slack() {
    let ascii = "current tool argument: ";
    let part = format!("{ascii}é🧪©你\n\u{0000}");
    for repeats in [1, 200, 400] {
        let text = part.repeat(repeats);
        for len in 0..text.len() {
            // Simulate a bounded writer that ended after any byte, with
            // spare allocation as it does after geometric growth.
            let mut prefix = Vec::with_capacity(len + 51);
            prefix.extend_from_slice(&text.as_bytes()[..len]);
            let expected = &text[..text.floor_char_boundary(len)];
            let value = truncated_tool_preview(prefix);
            assert_eq!(
                serde_json::to_vec(&value).unwrap(),
                serde_json::to_vec(&serde_json::json!({
                    "truncated": true, "preview": expected
                }))
                .unwrap()
            );
            let serde_json::Value::String(preview) = &value["preview"] else {
                panic!("expected a string");
            };
            assert_eq!(preview.capacity(), expected.len());
        }
    }
}

#[cfg(test)]
mod tests;
