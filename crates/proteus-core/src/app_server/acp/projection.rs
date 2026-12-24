//! Append-only ACP projection of one canonical root turn.
use super::super::text_delta::{OverlapError, matching_overlap};
use crate::app_server::AppServerEvent;
#[cfg(test)]
use crate::domain::EventEnvelope;
use crate::domain::{Event, MessageId, SessionId as RuntimeSessionId, ThreadId};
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
            } => Some((&mut self.texts, message_id, text)),
            Event::AssistantReasoningMessageCompleted { message_id, text } => {
                Some((&mut self.thoughts, message_id, text))
            }
            _ => None,
        };
        if let Some((chunks, id, text)) = completed
            && Arc::strong_count(&event) > 1
            && let Some(current) = chunks.get_mut(id)
            && current.as_str() == text.as_str()
        {
            // Exact final verification has no suffix to send. Compact the
            // existing prefix instead of cloning the shared full message.
            current.shrink_to_fit();
            return Ok(());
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
            } => self.chunk(Answer, message_id, None, text)?,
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
        let suffix = advance(current, offset, text).map_err(|error| {
            super::internal(match (&channel, offset, error) {
                (Answer, None, _) => "completed assistant message changed published text",
                (Thought, None, _) => "completed reasoning changed published text",
                (Answer, _, OverlapError::Gap) => "assistant stream has a gap",
                (Thought, _, OverlapError::Gap) => "reasoning stream has a gap",
                (Answer, _, OverlapError::Conflict) => {
                    "assistant stream changed already published text"
                }
                (Thought, _, OverlapError::Conflict) => "reasoning stream changed published text",
            })
        })?;
        if suffix.is_empty() {
            return Ok(None);
        }
        if let Thought = channel {
            return Ok(Some(SessionUpdate::AgentThoughtChunk(text_chunk(suffix))));
        }
        let separated = self.last_message.is_some_and(|previous| previous != id);
        self.last_message = Some(id);
        Ok(message(if separated {
            format!("\n\n{suffix}")
        } else {
            suffix
        }))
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

fn finished_tool_output(
    result: Cow<'_, crate::domain::ToolResult>,
) -> Result<(String, serde_json::Value)> {
    // The raw output needs its own JSON value, but an additional complete
    // ToolResult clone would copy every metadata field and content part.
    let raw = serde_json::to_value(result.as_ref()).map_err(super::internal)?;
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

fn text_chunk(text: String) -> ContentChunk {
    ContentChunk::new(ContentBlock::Text(TextContent::new(text)))
}

/// Verify a delta offset or a complete prefix before publishing any suffix.
fn advance(
    current: &mut String,
    offset: Option<usize>,
    text: String,
) -> std::result::Result<String, OverlapError> {
    let Some(offset) = offset else {
        let Some(suffix) = text.strip_prefix(current.as_str()) else {
            return Err(OverlapError::Conflict);
        };
        let suffix = suffix.to_owned();
        *current = text.into_boxed_str().into_string();
        return Ok(suffix);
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

pub(super) fn message(text: String) -> Option<SessionUpdate> {
    (!text.is_empty()).then(|| SessionUpdate::AgentMessageChunk(text_chunk(text)))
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
