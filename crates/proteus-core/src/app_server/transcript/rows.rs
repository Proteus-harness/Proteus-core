use std::collections::HashMap;

use super::{AppTranscriptMessage, AppTranscriptTool};

/// One render's display rows and identity indexes. A late reasoning part can
/// insert before its existing answer; every index follows that insertion.
/// Neither result/resolution nor citation/image updates change call IDs or row
/// positions. A display reset must clear both rows and their lookup together.
#[derive(Default)]
pub(super) struct TranscriptRows {
    pub(super) rows: Vec<AppTranscriptMessage>,
    latest_tools: HashMap<String, usize>,
    // Every tool card is in this prefix, including cards with duplicate IDs.
    tool_rows_end: usize,
    reasoning_rows: HashMap<crate::domain::MessageId, usize>,
    answer_rows: HashMap<crate::domain::MessageId, usize>,
    // Only nonzero when the whole staged append is certified text-only.
    text_append_ceiling: usize,
}

#[cfg(test)]
mod tests;

/// A certified text-only append emits at most one row per input message.
/// Try smaller growth only when the next accepted row already requires it.
pub(super) fn reserve_text_append_tail<T>(rows: &mut Vec<T>, ceiling: usize) {
    let cap = rows.capacity();
    if rows.len() == cap && ceiling > cap && ceiling < cap.saturating_mul(2) {
        // A refused optional reserve leaves Vec's ordinary growth intact.
        let _ = rows.try_reserve_exact(ceiling - cap);
    }
}

impl TranscriptRows {
    /// A single text-only append produces at most one row per input message.
    /// Do not preallocate while all decoded inputs are still owned.
    pub(super) fn certify_text_append(&mut self, upper: usize) {
        // Keep the ordinary writer and sizing for short and oversized histories.
        if (4_096..=65_536).contains(&upper) {
            debug_assert!(self.rows.is_empty());
            self.text_append_ceiling = upper;
        }
    }

    pub(super) fn push(&mut self, row: AppTranscriptMessage) {
        if self.text_append_ceiling != 0 {
            reserve_text_append_tail(&mut self.rows, self.text_append_ceiling);
            // No reasoning row can search old answer positions in this append.
        } else if row.role == "assistant"
            && let Some(id) = row.message_id
        {
            self.answer_rows.entry(id).or_insert(self.rows.len());
        }
        if row.role == "reasoning"
            && let Some(id) = row.message_id
        {
            self.reasoning_rows.insert(id, self.rows.len());
        }
        if let Some(tool) = &row.tool {
            self.tool_rows_end = self.rows.len() + 1;
            self.latest_tools
                .insert(tool.call_id.clone(), self.rows.len());
        }
        self.rows.push(row);
    }

    /// Complete a durable view; live progress is projected separately.
    pub(super) fn into_finalized_rows(
        self,
        mut decorate: impl FnMut(&mut AppTranscriptTool),
    ) -> Vec<AppTranscriptMessage> {
        let (mut rows, tool_rows_end) = {
            let transcript = self;
            (transcript.rows, transcript.tool_rows_end)
        };
        for tool in tool_cards(&mut rows[..tool_rows_end]) {
            if tool.status == "running" {
                tool.status = "interrupted".to_owned();
            }
            decorate(tool);
        }
        rows
    }

    pub(super) fn clear(&mut self) {
        self.rows.clear();
        self.latest_tools.clear();
        self.tool_rows_end = 0;
        self.reasoning_rows.clear();
        self.answer_rows.clear();
        self.text_append_ceiling = 0;
    }

    /// Journal part de-duplication happens before this method. Multiple readable
    /// parts of one canonical item share one separate display row.
    pub(super) fn append_reasoning(
        &mut self,
        message_id: crate::domain::MessageId,
        text: &str,
        timestamp_ms: Option<i64>,
    ) {
        if text.trim_start().is_empty() {
            return;
        }
        if let Some(index) = self.reasoning_rows.get(&message_id) {
            let row = &mut self.rows[*index];
            let capacity = row.text.capacity();
            if capacity >= 8
                && row.text.len() == capacity
                && text.len() >= capacity.saturating_mul(3)
            {
                // Both pushes would grow this row. The final size dominates
                // both growth steps; keep that capacity and request it once.
                let _ = row.text.try_reserve(text.len() + 1);
            }
            row.text.push('\n');
            row.text.push_str(text);
            return;
        }
        let index = self
            .answer_rows
            .get(&message_id)
            .copied()
            .unwrap_or(self.rows.len());
        // Inserted reasoning inherits its existing answer's date, even if
        // unknown. Reasoning produced before any answer uses the message date.
        let timestamp_ms = self
            .rows
            .get(index)
            .map_or(timestamp_ms, |answer| answer.timestamp_ms);
        let row = AppTranscriptMessage {
            turn_metrics: None,
            message_id: Some(message_id),
            timestamp_ms,
            phase: None,
            role: "reasoning".to_owned(),
            text: text.to_owned(),
            images: Vec::new(),
            tool: None,
            subagent: None,
            streaming: false,
        };
        if index == self.rows.len() {
            self.push(row);
        } else {
            self.shift_inserted_suffix(index);
            self.reasoning_rows.insert(message_id, index);
            self.rows.insert(index, row);
        }
    }

    fn shift_inserted_suffix(&mut self, start: usize) {
        let tool_end = self.tool_rows_end;
        if start < tool_end {
            self.tool_rows_end += 1;
        }
        let moved = self.rows.len() - start;
        let indexed = self.latest_tools.len() + self.reasoning_rows.len() + self.answer_rows.len();
        if moved <= 16
            && indexed >= (moved * 8).max(64)
            && self.rows[start..tool_end.max(start)]
                .iter()
                .filter_map(|row| row.tool.as_ref())
                .all(|tool| tool.call_id.len() <= 128)
        {
            // A late reasoning row usually shifts just the current tail. Walk it
            // backwards so a shifted pointer never looks like another old row.
            for position in (start..self.rows.len()).rev() {
                let row = &self.rows[position];
                if let Some(tool) = &row.tool {
                    shift_if_selected(self.latest_tools.get_mut(&tool.call_id), position);
                }
                if let Some(id) = &row.message_id {
                    let slot = match row.role.as_str() {
                        "assistant" => self.answer_rows.get_mut(id),
                        "reasoning" => self.reasoning_rows.get_mut(id),
                        _ => None,
                    };
                    shift_if_selected(slot, position);
                }
            }
            return;
        }
        let shift = |position: &mut usize| {
            if *position >= start {
                *position += 1;
            }
        };
        // When the insertion follows every tool card, their indexes cannot move.
        if start < tool_end {
            self.latest_tools.values_mut().for_each(shift);
        }
        self.reasoning_rows
            .values_mut()
            .chain(self.answer_rows.values_mut())
            .for_each(shift);
    }

    pub(super) fn tool_cards_mut(
        &mut self,
    ) -> impl DoubleEndedIterator<Item = &mut AppTranscriptTool> {
        tool_cards(&mut self.rows[..self.tool_rows_end])
    }

    pub(super) fn tool_mut(&mut self, call_id: &str) -> Option<&mut AppTranscriptTool> {
        let index = *self.latest_tools.get(call_id)?;
        self.rows[index].tool.as_mut()
    }
}

fn tool_cards(
    rows: &mut [AppTranscriptMessage],
) -> impl DoubleEndedIterator<Item = &mut AppTranscriptTool> {
    rows.iter_mut().filter_map(|row| row.tool.as_mut())
}

fn shift_if_selected(slot: Option<&mut usize>, old: usize) {
    if let Some(slot) = slot
        && *slot == old
    {
        *slot += 1;
    }
}
