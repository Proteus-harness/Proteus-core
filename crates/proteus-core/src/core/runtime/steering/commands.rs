use super::*;
use crate::core::AgentRuntime;

#[cfg(test)]
#[path = "command_tests.rs"]
mod tests;

impl SessionSteering {
    /// The same lock arbitrates editing/removal and delivery. Once popped, a
    /// message cannot be changed, recreated or mistaken for a pending one.
    fn update_pending(&self, message_id: MessageId, text: Option<&str>) -> Result<(TurnId, usize)> {
        if let Some(text) = text {
            validate_message(text)?;
        }
        let mut state = self.state.lock().expect("steering state lock");
        let SteeringQueueState {
            queued,
            retained,
            queued_bytes,
            ..
        } = &mut *state;
        let (items, index) = [queued, retained]
            .into_iter()
            .find_map(|items| {
                let index = items
                    .iter()
                    .position(|item| item.message.id == message_id)?;
                Some((items, index))
            })
            .ok_or_else(|| anyhow::anyhow!("queued message is no longer pending"))?;
        let active_turn_id = items[index].origin;
        let old_len = items[index].text.len();
        if let Some(text) = text {
            let next_bytes = *queued_bytes - old_len + text.len();
            ensure!(
                next_bytes <= MAX_QUEUED_BYTES,
                "root steering queue byte budget exceeded (max {MAX_QUEUED_BYTES} bytes)"
            );
            let queued = &mut items[index];
            use crate::model_standard::{ContentPart, PartProvenance, PartScope};
            // A byte-identical UI save must not silently replace the content
            // identity or allocate a second copy of an already normalized draft.
            if queued.text.as_str() == text
                && queued.message.parts.with_parts(|parts| {
                    parts.split_last().is_some_and(|(last, prefix)| {
                        last.provenance == PartProvenance::User
                            && last.scope == PartScope::Conversation
                            && matches!(
                                &last.payload,
                                ContentPart::Text { text: body } if body == text
                            )
                            && prefix
                                .iter()
                                .all(|part| !matches!(part.payload, ContentPart::Text { .. }))
                    })
                })
            {
                return Ok((active_turn_id, state.queued.len()));
            }
            queued
                .message
                .parts
                .retain(|p| !matches!(p.payload, ContentPart::Text { .. }));
            queued
                .message
                .parts
                .push(crate::model_standard::CanonicalPart::new(
                    PartProvenance::User,
                    PartScope::Conversation,
                    ContentPart::Text {
                        text: text.to_owned(),
                    },
                ));
            // Equal edits do not publish a new revision. Keep sharing its text.
            if queued.text.as_str() != text {
                queued.text = Arc::new(text.to_owned());
            }
            *queued_bytes = next_bytes;
        } else {
            items.remove(index).expect("pending index");
            *queued_bytes -= old_len;
        }
        let queued_count = self.publish_queue_state(&state);
        Ok((active_turn_id, queued_count))
    }
}

impl AgentRuntime {
    pub(crate) async fn edit_queued_user_message(
        &self,
        message_id: MessageId,
        text: String,
    ) -> Result<()> {
        let (turn_id, queued_count) = self
            .session
            .steering
            .update_pending(message_id, Some(&text))?;
        self.emit_steering_queue_change(
            turn_id,
            Event::SteeringEdited {
                message_id,
                text,
                queued_count,
            },
        )
        .await;
        Ok(())
    }

    pub(crate) async fn delete_queued_user_message(&self, message_id: MessageId) -> Result<()> {
        let (turn_id, queued_count) = self.session.steering.update_pending(message_id, None)?;
        self.emit_steering_queue_change(
            turn_id,
            Event::SteeringRemoved {
                message_id,
                queued_count,
            },
        )
        .await;
        Ok(())
    }

    pub(in crate::core::runtime) async fn emit_steering_queue_change(
        &self,
        turn_id: TurnId,
        event: Event,
    ) {
        // The queue watch already published the applied change. Keep the
        // command successful even if writing its diagnostic event fails.
        if let Err(error) = self
            .services
            .events
            .emit(
                EventContext::new(
                    self.session.session_id,
                    self.session.thread_id,
                    Some(turn_id),
                ),
                event,
            )
            .await
        {
            eprintln!("warning: could not log steering queue change: {error:#}");
        }
    }
}
