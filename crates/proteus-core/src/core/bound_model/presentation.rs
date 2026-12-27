use std::collections::HashMap;

use super::{
    ModelEventStream, ModelStreamEvent, ModelTurnAttribution, RecordedModelStream,
    wait_for_deadline,
};
use crate::{
    contracts::CancellationToken,
    domain::{Event, EventContext, MessageId},
};
use futures_util::StreamExt;

pub(super) fn present_stream(
    stream: RecordedModelStream,
    turn: ModelTurnAttribution,
    deadline: Option<tokio::time::Instant>,
    cancellation: CancellationToken,
) -> ModelEventStream {
    let mut stream = stream.into_inner();
    Box::pin(async_stream::try_stream! {
        let mut messages = MessagePresentations::default();
        let mut anonymous_summary_published = false;

        while let Some(event) = stream.next().await {
            let event = match event {
                Ok(event) => event,
                Err(error) => {
                    drop((stream, messages, turn));
                    return Err(error)?;
                }
            };
            // The recorded stream stops after Response or Error. The
            // consumer may park at that frame without polling EOF.
            let terminal = matches!(
                event,
                ModelStreamEvent::Response { .. } | ModelStreamEvent::Error { .. }
            );
            // Recording may finish an accepted write after cancellation.
            // Forward the accepted frame, without publishing its progress.
            match &event {
                _ if cancellation.is_cancelled() => {}
                ModelStreamEvent::Response { response } => {
                    for message in &response.messages {
                        if !turn
                            .emit_message(message, &mut messages, anonymous_summary_published, deadline, &cancellation)
                            .await
                        {
                            break;
                        }
                    }
                }
                ModelStreamEvent::TextDelta {
                    message_id,
                    phase,
                    text,
                } => {
                    let state = messages.for_id(*message_id);
                    let offset = state.text_bytes;
                    state.text_bytes += text.len();
                    turn
                        .emit_delta_before_deadline(
                            Event::AssistantTextDelta {
                                offset,
                                message_id: *message_id,
                                phase: *phase,
                                text: text.clone(),
                            },
                            deadline,
                            &cancellation,
                        )
                        .await;
                }
                ModelStreamEvent::ReasoningDelta { message_id, text } => {
                    let state = messages.for_id(*message_id);
                    let offset = state.reasoning_bytes;
                    state.reasoning_bytes += text.len();
                    // Even an empty identified delta affects completion.
                    state.reasoning_streamed = true;
                    turn
                        .emit_delta_before_deadline(
                            Event::AssistantReasoningTextDelta {
                                message_id: *message_id,
                                offset,
                                text: text.clone(),
                            },
                            deadline,
                            &cancellation,
                        )
                        .await;
                }
                ModelStreamEvent::MessageCompleted { message } => {
                    turn
                        .emit_message(message, &mut messages, anonymous_summary_published, deadline, &cancellation)
                        .await;
                }
                ModelStreamEvent::ToolCallDelta {
                    call_id,
                    args_delta,
                    ..
                } => {
                    turn
                        .emit_delta_before_deadline(
                            Event::AssistantToolArgsDelta {
                                call_id: call_id.clone(),
                                args_delta: args_delta.clone(),
                            },
                            deadline,
                            &cancellation,
                        )
                        .await;
                }
                ModelStreamEvent::ReasoningSummaryDelta { text } => {
                    anonymous_summary_published |= turn
                        .emit_delta_before_deadline(
                            Event::AssistantReasoningDelta { text: text.clone() },
                            deadline,
                            &cancellation,
                        )
                        .await;
                }
                _ => {}
            }
            if terminal {
                drop((stream, messages, turn));
                yield event;
                return;
            }
            yield event;
        }
    })
}

/// Independent channel cursors and completion decisions belong to one item.
#[derive(Default)]
struct MessagePresentation {
    text_bytes: usize,
    reasoning_bytes: usize,
    text_projected: bool,
    reasoning_attempted: bool,
    reasoning_streamed: bool,
}

// Text and identified reasoning usually stream through one or two item IDs.
// Keep those cursors inline; a third ID promotes without losing either item.
enum MessagePresentations {
    Inline([Option<(MessageId, MessagePresentation)>; 2]),
    Indexed(HashMap<MessageId, MessagePresentation>),
}

impl Default for MessagePresentations {
    fn default() -> Self {
        Self::Inline([None, None])
    }
}

impl MessagePresentations {
    fn for_id(&mut self, id: MessageId) -> &mut MessagePresentation {
        if let Self::Inline(entries) = &*self {
            if let Some(slot) = entries
                .iter()
                .position(|entry| entry.as_ref().is_none_or(|(key, _)| *key == id))
            {
                let Self::Inline(entries) = self else {
                    unreachable!()
                };
                return &mut entries[slot]
                    .get_or_insert_with(|| (id, MessagePresentation::default()))
                    .1;
            }
            let Self::Inline(entries) = std::mem::take(self) else {
                unreachable!()
            };
            let mut indexed = HashMap::with_capacity(entries.len() + 1);
            indexed.extend(entries.into_iter().flatten());
            *self = Self::Indexed(indexed);
        }
        let Self::Indexed(indexed) = self else {
            unreachable!()
        };
        indexed.entry(id).or_default()
    }
}

#[cfg(test)]
#[test]
fn presenting_third_item_keeps_both_existing_cursors_and_completion_flags() {
    let [first, second, third] = [1, 2, 3].map(MessageId::from_u128);
    let mut messages = MessagePresentations::default();
    let first_state = messages.for_id(first);
    first_state.text_bytes = 21;
    first_state.reasoning_streamed = true;
    messages.for_id(second).reasoning_bytes = 11;
    messages.for_id(second).text_projected = true;
    assert!(matches!(messages, MessagePresentations::Inline(_)));

    let third_state = messages.for_id(third);
    assert_eq!(third_state.reasoning_bytes, 0);
    assert!(!third_state.text_projected);
    third_state.reasoning_attempted = true;
    assert!(matches!(messages, MessagePresentations::Indexed(_)));
    assert_eq!(messages.for_id(first).text_bytes, 21);
    assert!(messages.for_id(first).reasoning_streamed);
    assert_eq!(messages.for_id(second).reasoning_bytes, 11);
    assert!(messages.for_id(second).text_projected);
    assert!(messages.for_id(third).reasoning_attempted);
}

impl ModelTurnAttribution {
    async fn emit_delta(&self, event: Event) {
        let context = EventContext::new(self.session_id, self.thread_id, Some(self.turn_id));
        // A failed presentation sink must not fail a model call.
        let _ = self.events.emit(context, event).await;
    }

    async fn emit_delta_before_deadline(
        &self,
        event: Event,
        deadline: Option<tokio::time::Instant>,
        cancellation: &CancellationToken,
    ) -> bool {
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => false,
            _ = wait_for_deadline(deadline), if deadline.is_some() => false,
            _ = self.emit_delta(event) => true,
        }
    }

    async fn emit_message(
        &self,
        message: &crate::model_standard::CanonicalMessage,
        messages: &mut MessagePresentations,
        anonymous_summary_published: bool,
        deadline: Option<tokio::time::Instant>,
        cancellation: &CancellationToken,
    ) -> bool {
        let state = messages.for_id(message.id);
        // Anonymous summaries have already been published as progress, but cannot
        // be associated honestly with any canonical item. Identified reasoning
        // still owns its completion; terminal-only reasoning has no prior progress.
        if !state.reasoning_attempted && (!anonymous_summary_published || state.reasoning_streamed)
        {
            let reasoning = message.reasoning_text();
            if !reasoning.is_empty() || state.reasoning_streamed {
                state.reasoning_attempted = true;
                if !self
                    .emit_delta_before_deadline(
                        Event::AssistantReasoningMessageCompleted {
                            message_id: message.id,
                            text: reasoning,
                        },
                        deadline,
                        cancellation,
                    )
                    .await
                {
                    return false;
                }
            }
        }
        // A recorded completion and the corresponding terminal item have
        // identical text and phase, so no flattened copy is needed for dedup.
        if !state.text_projected {
            state.text_projected = true;
            let text = message.display_text();
            if !text.is_empty() {
                return self
                    .emit_delta_before_deadline(
                        Event::AssistantMessageCompleted {
                            message_id: message.id,
                            phase: message.phase,
                            text,
                        },
                        deadline,
                        cancellation,
                    )
                    .await;
            }
        }
        true
    }
}
