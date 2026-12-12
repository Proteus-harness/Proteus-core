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
    fn text_row_index(
        &self,
        id: crate::domain::MessageId,
        role: &str,
        mut other_role: impl FnMut(usize, &str),
    ) -> Option<usize> {
        // Look at the usual trailing pair first, then search earlier revisions.
        let split = self.messages.len().saturating_sub(2);
        let (earlier, tail) = self.messages.split_at(split);
        let mut search = |rows: &[AppTranscriptMessage], start: usize| {
            rows.iter().enumerate().find_map(|(i, row)| {
                if row.message_id != Some(id) {
                    return None;
                }
                if row.role == role {
                    return Some(start + i);
                }
                other_role(start + i, &row.role);
                None
            })
        };
        search(tail, split).or_else(|| search(earlier, 0))
    }

    pub(super) fn update_text(
        &mut self,
        message_id: crate::domain::MessageId,
        phase: Option<crate::model_standard::MessagePhase>,
        text: &str,
        completed: bool,
        timestamp_ms: i64,
    ) {
        if let Some(index) = self.text_row_index(message_id, "assistant", |_, _| {}) {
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
            if !completed {
                self.note_streaming(index);
            }
            return;
        }
        if text.is_empty() {
            return;
        }
        self.clear_streaming();
        if !completed {
            self.note_streaming(self.messages.len());
        }
        self.messages.push(AppTranscriptMessage {
            turn_metrics: None,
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
        // If this is the first reasoning row, it goes immediately before its
        // answer. Remember that position in the same lookup.
        let mut answer = None;
        let existing = self.text_row_index(message_id, "reasoning", |index, role| {
            if role == "assistant" {
                answer.get_or_insert(index);
            }
        });
        if let Some(index) = existing {
            if offset.is_none() && text.trim_start().is_empty() {
                self.messages.remove(index);
                if let Some(start) = &mut self.first_possible_stream
                    && index < *start
                {
                    *start -= 1;
                }
                return;
            }
            let message = &mut self.messages[index];
            if let Some(offset) = offset {
                let Ok(overlap) =
                    crate::app_server::text_delta::matching_overlap(&message.text, offset, text)
                else {
                    return;
                };
                if overlap == text.len() {
                    // A retransmission has no new text and cannot reopen a row.
                    return;
                }
                message.text.push_str(&text[overlap..]);
            } else {
                replace_final_text(&mut message.text, text);
            }
            message.streaming = offset.is_some();
            if offset.is_some() {
                self.note_streaming(index);
            }
            return;
        }
        if text.is_empty()
            || (offset.is_none() && text.trim_start().is_empty())
            || offset.is_some_and(|offset| offset != 0)
        {
            return;
        }
        self.clear_streaming();
        let index = answer.unwrap_or(self.messages.len());
        if offset.is_some() {
            self.note_streaming(index);
        }
        self.messages.insert(
            index,
            AppTranscriptMessage {
                turn_metrics: None,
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
