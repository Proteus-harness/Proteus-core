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
        let prefix = if text.len() >= 64 * 1024 && current.len() >= 64 * 1024 {
            display_completion_prefix(current, text)
        } else {
            0
        };
        if prefix == 0 {
            text.clone_into(current);
        } else {
            current.truncate(prefix);
            current.push_str(&text[prefix..]);
        }
        current.shrink_to_fit();
    } else {
        // The authoritative value will not fit; the old streamed bytes
        // serve no purpose while the new buffer is allocated.
        drop(std::mem::take(current));
        *current = text.to_owned();
    }
}

fn display_completion_prefix(current: &str, text: &str) -> usize {
    let shared = current.len().min(text.len());
    let blocks = current.as_bytes()[..shared]
        .chunks(4_096)
        .zip(text.as_bytes()[..shared].chunks(4_096));
    let mut prefix = 0;
    for (old, new) in blocks {
        if old != new {
            break;
        }
        prefix += old.len();
    }
    // A matching byte block can end inside a UTF-8 scalar. Both strings
    // share these bytes, so rounding down is a boundary in each.
    text.floor_char_boundary(prefix)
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
            self.reposition_root_tools::<true>(index);
            self.shift_root_subagent_rows(index, true);
        }
        self.reposition_text_slots::<true>(index);
        Some(index)
    }

    fn reposition_root_tools<const INSERTED: bool>(&mut self, start: usize) {
        let Some(tools) = &mut self.root_tool_rows else {
            return;
        };
        let suffix = self.messages.len() - start;
        if suffix < 128 || tools.capacity() > suffix.saturating_mul(2) {
            // A small affected suffix is cheaper than walking the index.
            super::index_root_tools(tools, &self.messages, start);
            return;
        }
        // A reasoning edit moves tool rows but cannot add or remove one.
        // Shift the existing latest position, even when the same ID appears
        // earlier. This preserves the tool owner and avoids rehashing its ID.
        for row in tools.values_mut() {
            if *row >= start {
                if INSERTED {
                    *row += 1;
                } else {
                    debug_assert!(*row > start, "removed row was reasoning");
                    *row -= 1;
                }
            }
        }
    }

    fn reposition_text_slots<const INSERTED: bool>(&mut self, start: usize) {
        let Some(index) = &mut self.text_slots else {
            return;
        };
        let suffix = &self.messages[start..];
        if suffix.len() < INDEX_AFTER_ROWS || index.0.capacity() > suffix.len().saturating_mul(2) {
            for (offset, row) in suffix.iter().enumerate() {
                index.note(row, start + offset);
            }
            return;
        }

        // ensure_text_row is the only producer of indexed (id, role) rows:
        // a lookup either finds that unique slot or creates it. Blank reasoning
        // clears its slot before this shift. Other rows only change positions.
        for positions in index.0.values_mut() {
            for position in positions {
                if *position != NO_ROW && *position >= start {
                    if INSERTED {
                        *position += 1;
                    } else {
                        debug_assert!(*position > start, "removed text slot was cleared");
                        *position -= 1;
                    }
                }
            }
        }
        if INSERTED {
            index.note(&suffix[0], start);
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
            self.reposition_text_slots::<false>(index);
            self.reposition_root_tools::<false>(index);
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

#[cfg(test)]
#[test]
fn wide_reasoning_edits_keep_every_text_slot_at_the_current_row() {
    fn check(progress: &TurnProgress) {
        let mut rebuilt = TextSlots::default();
        for (position, row) in progress.messages.iter().enumerate() {
            let Some(id) = row.message_id else { continue };
            let Some(role) = role_slot(&row.role) else {
                continue;
            };
            assert_eq!(
                rebuilt.0.get(&id).map_or(NO_ROW, |slots| slots[role]),
                NO_ROW,
                "each text role must have a unique slot per message"
            );
            rebuilt.note(row, position);
        }
        assert_eq!(progress.text_slots.as_ref().unwrap().0, rebuilt.0);
    }

    let id = MessageId::from_u128;
    let mut progress = TurnProgress::default();
    for n in 1..=640 {
        progress.update_text(id(n), None, None, "answer", n as i64);
        if n % 3 == 0 {
            progress.update_reasoning(id(n), None, "known note", n as i64);
        }
    }
    // First edits move a dense suffix; later edits keep the small-suffix
    // path. Reopen the same ID after deletion, and update another text role.
    for n in [1, 3, 19, 21, 399, 603, 639, 640] {
        progress.update_reasoning(id(n), None, "  ", 1);
        check(&progress);
        progress.update_reasoning(id(n), Some(0), "new 🦀 note", 2);
        progress.update_text(id(633), None, Some(6), "!", 3);
        check(&progress);
        progress.update_reasoning(id(n), None, "  ", 4);
        check(&progress);
    }
    progress.finish_started_turn();
    assert!(progress.text_slots.is_none());
    progress.update_text(id(1), None, None, "next turn", 5);
    assert_eq!(progress.messages[0].text, "next turn");
}
