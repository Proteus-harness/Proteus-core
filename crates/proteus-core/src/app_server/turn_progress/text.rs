//! Separate answer and readable reasoning rows retain the same canonical item id.
use super::{AppTranscriptMessage, TurnProgress};

// Completion replaces (rather than extends) the streamed value. Reuse its
// existing allocation when possible, but don't retain slack from the stream.
fn replace_final_text(current: &mut String, text: &str) {
    if text.len() <= current.capacity() {
        text.clone_into(current);
        current.shrink_to_fit();
    } else {
        *current = text.to_owned();
    }
}

impl TurnProgress {
    fn text_row_index(&self, id: crate::domain::MessageId, role: &str) -> Option<usize> {
        // Each item has at most one answer and one reasoning row. These
        // usually occupy the last two rows; late revisions can be anywhere.
        let split = self.messages.len().saturating_sub(2);
        let (earlier, tail) = self.messages.split_at(split);
        let matches = |row: &AppTranscriptMessage| row.message_id == Some(id) && row.role == role;
        tail.iter()
            .position(matches)
            .map(|index| index + split)
            .or_else(|| earlier.iter().position(matches))
    }

    pub(super) fn update_text(
        &mut self,
        message_id: crate::domain::MessageId,
        phase: Option<crate::model_standard::MessagePhase>,
        text: &str,
        completed: bool,
        timestamp_ms: i64,
    ) {
        if let Some(index) = self.text_row_index(message_id, "assistant") {
            let message = &mut self.messages[index];
            if completed {
                replace_final_text(&mut message.text, text);
            } else {
                message.text.push_str(text);
            }
            message.phase = if completed {
                phase
            } else {
                phase.or(message.phase)
            };
            message.streaming = !completed;
            return;
        }
        if text.is_empty() {
            return;
        }
        for message in &mut self.messages {
            message.streaming = false;
        }
        self.messages.push(AppTranscriptMessage {
            timestamp_ms: Some(timestamp_ms),
            images: Vec::new(),
            message_id: Some(message_id),
            phase,
            role: "assistant".to_owned(),
            text: text.to_owned(),
            tool: None,
            subagent: None,
            streaming: !completed,
        });
    }

    pub(super) fn update_reasoning(
        &mut self,
        message_id: crate::domain::MessageId,
        offset: Option<usize>,
        text: &str,
        timestamp_ms: i64,
    ) {
        if let Some(index) = self.text_row_index(message_id, "reasoning") {
            if offset.is_none() && text.trim().is_empty() {
                self.messages.remove(index);
                return;
            }
            let message = &mut self.messages[index];
            if let Some(offset) = offset {
                let Ok(overlap) =
                    crate::app_server::text_delta::matching_overlap(&message.text, offset, text)
                else {
                    return;
                };
                message.text.push_str(&text[overlap..]);
            } else {
                replace_final_text(&mut message.text, text);
            }
            message.streaming = offset.is_some();
            return;
        }
        if text.is_empty()
            || (offset.is_none() && text.trim().is_empty())
            || offset.is_some_and(|offset| offset != 0)
        {
            return;
        }
        for message in &mut self.messages {
            message.streaming = false;
        }
        let index = self
            .text_row_index(message_id, "assistant")
            .unwrap_or(self.messages.len());
        self.messages.insert(
            index,
            AppTranscriptMessage {
                timestamp_ms: Some(timestamp_ms),
                images: Vec::new(),
                message_id: Some(message_id),
                phase: None,
                role: "reasoning".to_owned(),
                text: text.to_owned(),
                tool: None,
                subagent: None,
                streaming: offset.is_some(),
            },
        );
    }
}
