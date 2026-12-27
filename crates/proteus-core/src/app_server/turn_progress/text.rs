//! Separate answer and readable reasoning rows retain the same canonical item id.
use super::{AppTranscriptMessage, TurnProgress, message_row};

use crate::domain::MessageId;
use std::collections::HashMap;

const INDEX_AFTER_ROWS: usize = 128;
const NO_ROW: usize = usize::MAX;

#[derive(Default)]
pub(super) struct TextSlots(HashMap<MessageId, [usize; 2]>);

fn role_slot(role: &str) -> Option<usize> {
    match role {
        "assistant" => Some(0),
        "reasoning" => Some(1),
        _ => None,
    }
}

impl TextSlots {
    fn note(&mut self, row: &AppTranscriptMessage, index: usize) {
        if let Some(id) = row.message_id
            && let Some(slot) = role_slot(&row.role)
        {
            self.0.entry(id).or_insert([NO_ROW; 2])[slot] = index;
        }
    }

    fn remove(&mut self, row: &AppTranscriptMessage) {
        if let Some(id) = row.message_id
            && let Some(slot) = role_slot(&row.role)
            && let std::collections::hash_map::Entry::Occupied(mut entry) = self.0.entry(id)
        {
            entry.get_mut()[slot] = NO_ROW;
            if *entry.get() == [NO_ROW; 2] {
                entry.remove();
            }
        }
    }
}

// Completion replaces (rather than extends) the streamed value. Reuse its
// existing allocation when possible, but don't retain slack from the stream.
fn replace_final_text(current: &mut String, text: &str) {
    if text.len() <= current.capacity() {
        text.clone_into(current);
        current.shrink_to_fit();
    } else {
        // The authoritative value will not fit; the old streamed bytes
        // serve no purpose while the new buffer is allocated.
        drop(std::mem::take(current));
        *current = text.to_owned();
    }
}

// Only new bytes advance a stream. Gaps and conflicts wait for a matching
// delta or the authoritative completion; a replay cannot reopen a row.
fn append_matching_delta(current: &mut String, offset: usize, text: &str) -> bool {
    let Ok(overlap) = crate::app_server::text_delta::matching_overlap(current, offset, text) else {
        return false;
    };
    if overlap == text.len() {
        return false;
    }
    current.push_str(&text[overlap..]);
    true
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
        let slot = role_slot(role).expect("text row role");
        // Ordinary stream updates remain a tail lookup. Build a point
        // index only when the prefix is long and the tail did not match.
        let split = len.saturating_sub(2);
        let mut before_answer = None;
        for (i, row) in self.messages[split..].iter().enumerate() {
            if row.message_id == Some(id) {
                if row.role == role {
                    return Some(split + i);
                }
                if row.role == "assistant" {
                    before_answer.get_or_insert(split + i);
                }
            }
        }
        if self.text_slots.is_some() || len >= INDEX_AFTER_ROWS {
            let index = self.text_slots.get_or_insert_with(|| {
                let mut index = TextSlots::default();
                for (i, row) in self.messages.iter().enumerate() {
                    index.note(row, i);
                }
                index
            });
            if let Some(slots) = index.0.get(&id) {
                if slots[slot] != NO_ROW {
                    return Some(slots[slot]);
                }
                before_answer = (slots[0] != NO_ROW).then_some(slots[0]);
            }
        } else {
            for (i, row) in self.messages[..split].iter().enumerate() {
                if row.message_id != Some(id) {
                    continue;
                }
                if row.role == role {
                    return Some(i);
                }
                if row.role == "assistant" {
                    before_answer.get_or_insert(i);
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
        let index = before_answer.unwrap_or(len);
        if index == len {
            self.messages.push(row);
        } else {
            self.messages.insert(index, row);
            self.reindex_root_tools(index);
            self.shift_root_subagent_rows(index, true);
        }
        self.reindex_text_suffix(index);
        Some(index)
    }

    fn reindex_text_suffix(&mut self, start: usize) {
        if let Some(index) = &mut self.text_slots {
            for (offset, row) in self.messages[start..].iter().enumerate() {
                index.note(row, start + offset);
            }
        }
    }

    fn set_streaming(&mut self, index: usize, streaming: bool) {
        self.messages[index].streaming = streaming;
        self.streaming_rows.update(index, streaming);
    }

    pub(super) fn update_text(
        &mut self,
        message_id: crate::domain::MessageId,
        phase: Option<crate::model_standard::MessagePhase>,
        offset: Option<usize>,
        text: &str,
        timestamp_ms: i64,
    ) {
        let initial = matches!(offset, None | Some(0)).then_some(text);
        let Some(index) = self.ensure_text_row(message_id, "assistant", initial, timestamp_ms)
        else {
            return;
        };
        let message = &mut self.messages[index];
        if let Some(offset) = offset {
            if !append_matching_delta(&mut message.text, offset, text) {
                return;
            }
            message.phase = phase.or(message.phase);
        } else {
            replace_final_text(&mut message.text, text);
            message.phase = phase;
        }
        self.set_streaming(index, offset.is_some());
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
            let removed = self.messages.remove(index);
            if let Some(slots) = &mut self.text_slots {
                slots.remove(&removed);
            }
            self.reindex_text_suffix(index);
            self.reindex_root_tools(index);
            self.shift_root_subagent_rows(index, false);
            self.streaming_rows.remove(index);
            return;
        }
        let message = &mut self.messages[index];
        if let Some(offset) = offset {
            if !append_matching_delta(&mut message.text, offset, text) {
                return;
            }
        } else {
            replace_final_text(&mut message.text, text);
        }
        self.set_streaming(index, offset.is_some());
    }
}
