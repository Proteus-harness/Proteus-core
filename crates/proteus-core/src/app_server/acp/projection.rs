//! Append-only ACP projection of one canonical root turn.
use super::super::text_delta::{OverlapError, matching_overlap};
use crate::app_server::AppServerEvent;
#[cfg(test)]
use crate::domain::EventEnvelope;
use crate::domain::{
    Event, MessageId, SessionId as RuntimeSessionId, ThreadId, ToolContent, ToolResult,
};
use Channel::{Answer, Thought};
use agent_client_protocol::{Result, schema::v1::*};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    sync::Arc,
};

enum Channel {
    Answer,
    Thought,
}

pub(super) struct Projection {
    session: RuntimeSessionId,
    root: Option<ThreadId>,
    texts: HashMap<MessageId, String>,
    thoughts: HashMap<MessageId, String>,
    last_message: Option<MessageId>,
    tools: HashSet<Box<str>>,
}

impl Projection {
    pub(super) fn new(session: RuntimeSessionId) -> Self {
        Self {
            session,
            root: None,
            texts: HashMap::new(),
            thoughts: HashMap::new(),
            last_message: None,
            tools: HashSet::new(),
        }
    }

    pub(super) fn event(
        &mut self,
        event: Arc<AppServerEvent>,
        emit: impl FnMut(SessionUpdate) -> Result<()>,
    ) -> Result<()> {
        // Check the borrowed envelope before taking ownership of a shared payload.
        let AppServerEvent::Runtime { envelope } = event.as_ref() else {
            return Ok(());
        };
        if envelope.session_id != self.session {
            return Ok(());
        }
        if matches!(envelope.event, Event::TurnStarted { .. }) {
            self.root.get_or_insert(envelope.thread_id);
            return Ok(());
        }
        if self.root != Some(envelope.thread_id) {
            return Ok(());
        }
        // These events never produce an ACP update, but can carry complete
        // prompts, effective tool arguments or a terminal output. Don't copy
        // their bodies just because another subscriber still owns the event.
        if matches!(
            &envelope.event,
            Event::TaskReceived { .. }
                | Event::SteeringQueued { .. }
                | Event::SteeringEdited { .. }
                | Event::SteeringDelivered { .. }
                | Event::AssistantToolArgsDelta { .. }
                | Event::ToolCallResolved { .. }
                | Event::TurnFinished { .. }
        ) {
            return Ok(());
        }
        let completed = match &envelope.event {
            Event::AssistantMessageCompleted {
                message_id, text, ..
            } => Some((Answer, *message_id, text)),
            Event::AssistantReasoningMessageCompleted { message_id, text } => {
                Some((Thought, *message_id, text))
            }
            _ => None,
        };
        if let Some((channel, id, text)) = completed
            && Arc::strong_count(&event) > 1
            && let Some(current) = match channel {
                Answer => self.texts.get_mut(&id),
                Thought => self.thoughts.get_mut(&id),
            }
        {
            if current.as_str() == text.as_str() {
                // Exact final verification has no suffix to send. Compact the
                // existing prefix instead of cloning the shared full message.
                current.shrink_to_fit();
                return Ok(());
            }
            if current.len() >= 64 * 1024 && text.len() > current.len() {
                // The published prefix already owns these bytes. Validate the
                // shared completion before replacing or extending that prefix.
                let suffix = advance_shared_completion(current, text)
                    .map_err(|error| chunk_error(&channel, None, error))?;
                return self
                    .chunk_update(channel, id, suffix)
                    .into_iter()
                    .try_for_each(emit);
            }
        }
        if let Event::ToolFinished { result } = &envelope.event
            && Arc::strong_count(&event) > 1
        {
            return self.emit_finished_tool(Cow::Borrowed(result), emit);
        }
        let AppServerEvent::Runtime { envelope } = Arc::unwrap_or_clone(event) else {
            unreachable!("matched runtime event");
        };
        let update = match envelope.event {
            Event::AssistantTextDelta {
                message_id,
                offset,
                text,
                ..
            } => self.chunk(Answer, message_id, Some(offset), text)?,
            Event::AssistantMessageCompleted {
                message_id, text, ..
            } => {
                if text.len() >= 32 * 1024
                    && self
                        .last_message
                        .is_some_and(|previous| previous != message_id)
                {
                    self.complete_separated_answer(message_id, text)?
                } else {
                    self.chunk(Answer, message_id, None, text)?
                }
            }
            Event::AssistantReasoningTextDelta {
                message_id,
                offset,
                text,
            } => self.chunk(Thought, message_id, Some(offset), text)?,
            Event::AssistantReasoningMessageCompleted { message_id, text } => {
                self.chunk(Thought, message_id, None, text)?
            }
            Event::AssistantReasoningDelta { text } => {
                Some(SessionUpdate::AgentThoughtChunk(text_chunk(text)))
            }
            Event::ToolCallRequested { call, .. } => {
                let id = ToolCallId::new(call.id.as_str());
                self.tools.insert(call.id.into_boxed_str());
                Some(SessionUpdate::ToolCall(
                    ToolCall::new(id, call.name)
                        .status(ToolCallStatus::Pending)
                        .raw_input(call.args),
                ))
            }
            Event::ApprovalResolved { call_id, approved } => {
                Some(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                    ToolCallId::new(call_id.as_str()),
                    ToolCallUpdateFields::new().status(if approved {
                        ToolCallStatus::InProgress
                    } else {
                        ToolCallStatus::Failed
                    }),
                )))
            }
            Event::ToolFinished { result } => {
                return self.emit_finished_tool(Cow::Owned(result), emit);
            }
            _ => None,
        };
        update.into_iter().try_for_each(emit)
    }

    fn emit_finished_tool(
        &mut self,
        result: Cow<'_, crate::domain::ToolResult>,
        mut emit: impl FnMut(SessionUpdate) -> Result<()>,
    ) -> Result<()> {
        self.tools.remove(result.call_id.as_str());
        let plan = super::tool_updates::plan(&result);
        let id = ToolCallId::new(result.call_id.as_str());
        let status = if result.ok {
            ToolCallStatus::Completed
        } else {
            ToolCallStatus::Failed
        };
        let (text, raw_output) = finished_tool_output(result)?;
        emit(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
            id,
            ToolCallUpdateFields::new()
                .status(status)
                .content(vec![ToolCallContent::Content(Content::new(
                    ContentBlock::Text(TextContent::new(text)),
                ))])
                .raw_output(raw_output),
        )))?;
        plan.into_iter().try_for_each(emit)
    }

    #[cfg(test)]
    pub(super) fn collect_event(&mut self, envelope: EventEnvelope) -> Result<Vec<SessionUpdate>> {
        let mut updates = Vec::new();
        let event = Arc::new(AppServerEvent::Runtime {
            envelope: Box::new(envelope),
        });
        self.event(event, |update| {
            updates.push(update);
            Ok(())
        })?;
        Ok(updates)
    }

    pub(super) fn fallback_output(&self, text: String) -> Option<SessionUpdate> {
        // Only a nonempty answer chunk sets last_message; thought chunks don't.
        if self.last_message.is_none() {
            message(text)
        } else {
            None
        }
    }

    // Both identified channels publish only the suffix; equal IDs still have
    // independent prefixes. Only an answer can advance the message separator.
    fn chunk(
        &mut self,
        channel: Channel,
        id: MessageId,
        offset: Option<usize>,
        text: String,
    ) -> Result<Option<SessionUpdate>> {
        let current = match channel {
            Answer => &mut self.texts,
            Thought => &mut self.thoughts,
        }
        .entry(id)
        .or_default();
        let suffix =
            advance(current, offset, text).map_err(|error| chunk_error(&channel, offset, error))?;
        Ok(self.chunk_update(channel, id, suffix))
    }

    #[inline(never)]
    fn complete_separated_answer(
        &mut self,
        id: MessageId,
        text: String,
    ) -> Result<Option<SessionUpdate>> {
        let current = self.texts.entry(id).or_default();
        let chunk = complete_chunk(current, text, |suffix| {
            if suffix.is_empty() {
                return String::new();
            }
            // Build the decorated notification at its final size without an
            // intermediate copy of the verified suffix.
            let mut chunk = String::with_capacity(suffix.len() + 2);
            chunk.push_str("\n\n");
            chunk.push_str(suffix);
            chunk
        })
        .map_err(|error| chunk_error(&Answer, None, error))?;
        if !chunk.is_empty() {
            self.last_message = Some(id);
        }
        Ok(message(chunk))
    }

    fn chunk_update(
        &mut self,
        channel: Channel,
        id: MessageId,
        suffix: String,
    ) -> Option<SessionUpdate> {
        if suffix.is_empty() {
            return None;
        }
        if let Thought = channel {
            return Some(SessionUpdate::AgentThoughtChunk(text_chunk(suffix)));
        }
        let separated = self.last_message.is_some_and(|previous| previous != id);
        self.last_message = Some(id);
        message(if separated {
            format!("\n\n{suffix}")
        } else {
            suffix
        })
    }

    pub(super) fn settle_tools(&mut self) -> impl Iterator<Item = SessionUpdate> + '_ {
        self.tools.drain().map(|id| {
            SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                ToolCallId::new(id),
                ToolCallUpdateFields::new()
                    .status(ToolCallStatus::Failed)
                    .content(vec![ToolCallContent::Content(Content::new(
                        ContentBlock::Text(TextContent::new(
                            "Turn ended before this tool completed",
                        )),
                    ))]),
            ))
        })
    }
}

fn finished_tool_output(mut result: Cow<'_, ToolResult>) -> Result<(String, serde_json::Value)> {
    // A shared event cannot donate its payload. Keep the borrowed serializer
    // without first cloning the structured tool result.
    let raw = match &mut result {
        Cow::Borrowed(result) => serde_json::to_value(result).map_err(super::internal)?,
        Cow::Owned(result) => owned_raw_tool_output(result)?,
    };
    let text = match result {
        Cow::Borrowed(result) => result.error.as_ref().unwrap_or(&result.output).clone(),
        Cow::Owned(result) => {
            let selected = result.error.unwrap_or(result.output);
            if selected.len() == selected.capacity() {
                selected
            } else {
                selected.as_str().to_owned()
            }
        }
    };
    Ok((text, raw))
}

// Preserve the ordinary ToolResult serializer's shape and field order.
// For a privately owned result, its large raw-only strings need not be
// materialized twice. The displayed error/output still follows the old path.
fn owned_raw_tool_output(result: &mut ToolResult) -> Result<serde_json::Value> {
    use serde_json::Value;
    const MOVE_MIN_BYTES: usize = 64 * 1024;
    let raw_only_output = (result.error.is_some() && result.output.len() >= MOVE_MIN_BYTES)
        .then(|| std::mem::take(&mut result.output));
    let large_contents: Vec<_> = result
        .content
        .iter_mut()
        .enumerate()
        .filter_map(|(index, content)| {
            let (field, text) = match content {
                ToolContent::Text { text } => ("text", text),
                ToolContent::Image { data, .. } | ToolContent::Binary { data, .. } => {
                    ("data", data)
                }
                ToolContent::Json {
                    value: Value::String(text),
                } => ("value", text),
                _ => return None,
            };
            (text.len() >= MOVE_MIN_BYTES).then(|| (index, field, std::mem::take(text)))
        })
        .collect();
    let mut raw = serde_json::to_value(result).map_err(super::internal)?;
    let tight_string = |text: String| Value::String(text.into_boxed_str().into_string());
    if let Some(text) = raw_only_output {
        raw["output"] = tight_string(text);
    }
    for (index, field, text) in large_contents {
        // Each field was serialized as a present empty string above. Assign
        // the original allocation into the same key, not a new map entry.
        raw["content"][index][field] = tight_string(text);
    }
    Ok(raw)
}

fn text_chunk(text: String) -> ContentChunk {
    ContentChunk::new(ContentBlock::Text(TextContent::new(text)))
}

fn chunk_error(
    channel: &Channel,
    offset: Option<usize>,
    error: OverlapError,
) -> agent_client_protocol::schema::v1::Error {
    super::internal(match (channel, offset, error) {
        (Answer, None, _) => "completed assistant message changed published text",
        (Thought, None, _) => "completed reasoning changed published text",
        (Answer, _, OverlapError::Gap) => "assistant stream has a gap",
        (Thought, _, OverlapError::Gap) => "reasoning stream has a gap",
        (Answer, _, OverlapError::Conflict) => "assistant stream changed already published text",
        (Thought, _, OverlapError::Conflict) => "reasoning stream changed published text",
    })
}

/// Complete a shared, still-owned event without overlapping every copy of its text.
fn advance_shared_completion(
    current: &mut String,
    text: &str,
) -> std::result::Result<String, OverlapError> {
    let Some(suffix) = text.strip_prefix(current.as_str()) else {
        return Err(OverlapError::Conflict);
    };
    if text.len() <= current.capacity() || suffix.len() <= 16 * 1024 {
        // A small tail should grow the existing buffer instead of dropping
        // and touching every page again just to add a few bytes.
        current.reserve_exact(suffix.len());
        current.push_str(suffix);
        // Preserve the completed prefix's tight storage, not its streaming reserve.
        current.shrink_to_fit();
    } else {
        // If the final does need its own buffer, retire the verified prefix
        // before allocating it or the emitted suffix.
        drop(std::mem::take(current));
        *current = text.to_owned();
    }
    Ok(suffix.to_owned())
}

/// Verify a delta offset or a complete prefix before publishing any suffix.
fn advance(
    current: &mut String,
    offset: Option<usize>,
    text: String,
) -> std::result::Result<String, OverlapError> {
    let Some(offset) = offset else {
        return complete_chunk(current, text, str::to_owned);
    };
    let shared = matching_overlap(current, offset, &text)?;
    let suffix = &text[shared..];
    current.push_str(suffix);
    // Do not keep an oversized input buffer alive for a small notification.
    Ok(if shared == 0 && text.len() == text.capacity() {
        text
    } else {
        suffix.to_owned()
    })
}

fn complete_chunk(
    current: &mut String,
    text: String,
    output: impl FnOnce(&str) -> String,
) -> std::result::Result<String, OverlapError> {
    let Some(suffix) = text.strip_prefix(current.as_str()) else {
        return Err(OverlapError::Conflict);
    };
    let suffix = output(suffix);
    *current = text.into_boxed_str().into_string();
    Ok(suffix)
}

pub(super) fn message(text: String) -> Option<SessionUpdate> {
    (!text.is_empty()).then(|| SessionUpdate::AgentMessageChunk(text_chunk(text)))
}

#[cfg(test)]
#[test]
fn completing_a_separate_answer_decorates_only_the_visible_suffix() {
    use crate::domain::{new_message_id, new_session_id};

    let previous = new_message_id();
    let next = new_message_id();
    let retained = "é界".repeat(16 * 1024);
    let mut projection = Projection::new(new_session_id());
    projection.texts.insert(next, retained.clone());
    projection.last_message = Some(previous);

    assert!(
        projection
            .complete_separated_answer(next, retained.clone())
            .unwrap()
            .is_none()
    );
    assert_eq!(projection.last_message, Some(previous));
    assert!(
        projection
            .complete_separated_answer(next, "mismatched".repeat(32 * 1024))
            .is_err()
    );
    assert_eq!(projection.texts[&next], retained);
    assert_eq!(projection.last_message, Some(previous));

    let full = retained + "продолжение";
    let Some(SessionUpdate::AgentMessageChunk(update)) = projection
        .complete_separated_answer(next, full.clone())
        .unwrap()
    else {
        panic!("expected assistant text");
    };
    let ContentBlock::Text(text) = update.content else {
        panic!("expected text content");
    };
    assert_eq!(text.text, "\n\nпродолжение");
    assert_eq!(projection.texts[&next], full);
    assert_eq!(projection.last_message, Some(next));
}

#[cfg(test)]
#[test]
fn verified_delta_reuses_only_a_tight_whole_chunk() {
    let mut current = String::new();
    let whole = Box::<str>::from("é").into_string();
    let ptr = whole.as_ptr();
    let first = advance(&mut current, Some(0), whole).unwrap();
    assert_eq!(first.as_ptr(), ptr);

    let mut spare = String::with_capacity(1024);
    spare.push('界');
    let next = advance(&mut current, Some("é".len()), spare).unwrap();
    assert_eq!(next, "界");
    assert!(next.capacity() < 1024);

    let tail = advance(&mut current, Some("é".len()), "界!".to_owned()).unwrap();
    assert_eq!(tail, "!");
    assert_eq!(current, "é界!");
}

#[cfg(test)]
#[test]
fn owned_large_tool_contents_match_borrowed_wire_and_reuse_tight_strings() {
    use crate::domain::{EventContext, new_session_id, new_thread_id, new_turn_id};
    use serde_json::json;

    let session = new_session_id();
    let thread = new_thread_id();
    let context = EventContext::new(session, thread, None);
    let mut projector = Projection::new(session);
    projector
        .collect_event(EventEnvelope::new(
            context.clone(),
            1,
            Event::TurnStarted {
                session_id: session,
                thread_id: thread,
                turn_id: new_turn_id(),
            },
        ))
        .unwrap();

    let image = "Q".repeat(64 * 1024).into_boxed_str().into_string();
    let image_ptr = image.as_ptr();
    let raw_output = "raw".repeat(30_000).into_boxed_str().into_string();
    let output_ptr = raw_output.as_ptr();
    let mut oversized = String::with_capacity(512 * 1024);
    oversized.push_str(&"🦀\n".repeat(20_000));
    let result = ToolResult::error("fixture".into(), "displayed error")
        .with_content(vec![
            ToolContent::Image {
                mime_type: "image/png".into(),
                data: image,
            },
            ToolContent::Text { text: oversized },
            ToolContent::Binary {
                mime_type: "application/octet-stream".into(),
                data: "0".repeat(64 * 1024 - 1),
            },
            ToolContent::Json {
                value: json!("β\n".repeat(24_000)),
            },
            ToolContent::Json {
                value: json!({"arr":[1, "abc", true]}),
            },
        ])
        .with_metadata(json!({"source": "tool", "count": 5}));
    let mut result = result;
    result.output = raw_output;
    let event = Arc::new(AppServerEvent::Runtime {
        envelope: Box::new(EventEnvelope::new(
            context,
            2,
            Event::ToolFinished { result },
        )),
    });
    let mut borrowed = Vec::new();
    projector
        .event(Arc::clone(&event), |update| {
            borrowed.push(update);
            Ok(())
        })
        .unwrap();
    let mut owned = Vec::new();
    projector
        .event(event, |update| {
            owned.push(update);
            Ok(())
        })
        .unwrap();
    assert_eq!(
        serde_json::to_vec(&borrowed).unwrap(),
        serde_json::to_vec(&owned).unwrap()
    );
    let [SessionUpdate::ToolCallUpdate(update)] = owned.as_slice() else {
        panic!("expected one tool result");
    };
    let raw = update.fields.raw_output.as_ref().unwrap();
    assert_eq!(raw["output"].as_str().unwrap().as_ptr(), output_ptr);
    assert_eq!(
        raw["content"][0]["data"].as_str().unwrap().as_ptr(),
        image_ptr
    );
    let serde_json::Value::String(tight) = &raw["content"][1]["text"] else {
        panic!("expected compacted text");
    };
    assert_eq!(tight.capacity(), tight.len());
}

#[cfg(test)]
#[test]
fn shared_large_completion_preserves_both_channels_and_conflicts() {
    use crate::domain::{EventContext, new_message_id, new_session_id, new_thread_id, new_turn_id};

    let session = new_session_id();
    let thread = new_thread_id();
    let id = new_message_id();
    let cx = EventContext::new(session, thread, None);
    let event = |event| EventEnvelope::new(cx.clone(), 1, event);
    let mut projection = Projection::new(session);
    projection
        .collect_event(event(Event::TurnStarted {
            session_id: session,
            thread_id: thread,
            turn_id: new_turn_id(),
        }))
        .unwrap();

    let body = "前段 🦀".repeat(8000);
    let thought = body.replace("段", "置");
    let mut retained_prefix = String::with_capacity(body.len() + 1);
    retained_prefix.push_str(&body);
    projection.texts.insert(id, retained_prefix);
    let mut retained_thought = String::with_capacity(thought.len() + 1024);
    retained_thought.push_str(&thought);
    projection.thoughts.insert(id, retained_thought);

    let mut shared = |next: Event| {
        let envelope = Arc::new(AppServerEvent::Runtime {
            envelope: Box::new(event(next)),
        });
        let mut updates = Vec::new();
        projection.event(Arc::clone(&envelope), |item| {
            updates.push(item);
            Ok(())
        })?;
        Ok::<_, agent_client_protocol::schema::v1::Error>(updates)
    };
    let bad = shared(Event::AssistantMessageCompleted {
        message_id: id,
        phase: None,
        text: format!("!{body}"),
    })
    .unwrap_err();
    assert!(
        serde_json::to_string(&bad)
            .unwrap()
            .contains("completed assistant message changed published text")
    );
    let text = format!("{body} последняя строка 🦀");
    let completed = shared(Event::AssistantMessageCompleted {
        message_id: id,
        phase: None,
        text: text.clone(),
    })
    .unwrap();
    assert_eq!(
        serde_json::to_value(&completed[0]).unwrap()["content"]["text"],
        " последняя строка 🦀"
    );
    assert!(
        shared(Event::AssistantMessageCompleted {
            message_id: id,
            phase: None,
            text: text.clone()
        })
        .unwrap()
        .is_empty()
    );
    let thinking = format!("{thought} reasoning ✔");
    let completed = shared(Event::AssistantReasoningMessageCompleted {
        message_id: id,
        text: thinking.clone(),
    })
    .unwrap();
    let wire = serde_json::to_value(&completed[0]).unwrap();
    assert_eq!(wire["sessionUpdate"], "agent_thought_chunk");
    assert_eq!(wire["content"]["text"], " reasoning ✔");
    assert_eq!(projection.texts[&id], text);
    assert_eq!(projection.texts[&id].capacity(), text.len());
    assert_eq!(projection.thoughts[&id], thinking);
    assert_eq!(projection.thoughts[&id].capacity(), thinking.len());
}
