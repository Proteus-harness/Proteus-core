//! Separate answer and readable reasoning rows retain the same canonical item id.
use super::{AppTranscriptMessage, TurnProgress, message_row};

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
    // Look at the trailing pair first, then earlier revisions. A missing
    // reasoning row belongs just before its answer; new answers go last.
    fn ensure_text_row(
        &mut self,
        id: crate::domain::MessageId,
        role: &str,
        initial: Option<&str>,
        timestamp_ms: i64,
    ) -> Option<usize> {
        let len = self.messages.len();
        let split = len.saturating_sub(2);
        let mut before_answer = None;
        let (earlier, tail) = self.messages.split_at(split);
        for (start, rows) in [(split, tail), (0, earlier)] {
            for (i, row) in rows.iter().enumerate() {
                if row.message_id != Some(id) {
                    continue;
                }
                if row.role == role {
                    return Some(start + i);
                }
                if row.role == "assistant" {
                    before_answer.get_or_insert(start + i);
                }
            }
        }
        // An empty or invalid first delta must not interrupt another stream.
        // Reserve the first chunk; the caller writes it like any subsequent one.
        let initial = initial.filter(|text| !text.is_empty())?;
        let text = String::with_capacity(initial.len());
        self.clear_streaming();
        let row = AppTranscriptMessage {
            message_id: Some(id),
            ..message_row(role, text, Some(timestamp_ms))
        };
        if let Some(index) = before_answer {
            self.messages.insert(index, row);
            Some(index)
        } else {
            self.messages.push(row);
            Some(len)
        }
    }

    fn set_streaming(&mut self, index: usize, streaming: bool) {
        self.messages[index].streaming = streaming;
        if streaming {
            let first = self.first_possible_stream.get_or_insert(index);
            *first = (*first).min(index);
        }
    }

    pub(super) fn update_text(
        &mut self,
        message_id: crate::domain::MessageId,
        phase: Option<crate::model_standard::MessagePhase>,
        text: &str,
        completed: bool,
        timestamp_ms: i64,
    ) {
        let Some(index) = self.ensure_text_row(message_id, "assistant", Some(text), timestamp_ms)
        else {
            return;
        };
        let message = &mut self.messages[index];
        if completed {
            replace_final_text(&mut message.text, text);
            message.phase = phase;
        } else {
            message.text.push_str(text);
            message.phase = phase.or(message.phase);
        }
        self.set_streaming(index, !completed);
    }

    pub(super) fn update_reasoning(
        &mut self,
        message_id: crate::domain::MessageId,
        offset: Option<usize>,
        text: &str,
        timestamp_ms: i64,
    ) {
        let blank_final = offset.is_none() && text.trim_start().is_empty();
        let initial = (!blank_final && matches!(offset, None | Some(0))).then_some(text);
        let Some(index) = self.ensure_text_row(message_id, "reasoning", initial, timestamp_ms)
        else {
            return;
        };
        if blank_final {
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
        self.set_streaming(index, offset.is_some());
    }
}
