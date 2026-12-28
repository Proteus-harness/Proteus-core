use std::{borrow::Cow, collections::HashMap};

use serde_json::Value;

use super::{AppTranscriptMessage, AppTranscriptTool};

mod cold;

// Most plain transcripts need no answer-position lookup. Keep only the first
// eligible row until a reasoning part actually asks where its answer landed.
#[derive(Default)]
enum MessageIndex {
    #[default]
    Empty,
    FirstAnswer(usize),
    Active,
}

/// One render's display rows and identity indexes. A late reasoning part can
/// insert before its existing answer; every index follows that insertion.
/// Neither result/resolution nor citation/image updates change call IDs or row
/// positions. A display reset must clear both rows and their lookup together.
#[derive(Default)]
pub(super) struct TranscriptRows {
    pub(super) rows: Vec<AppTranscriptMessage>,
    latest_tools: HashMap<String, usize>,
    // Ordered positions of every card, including duplicate call IDs.
    tool_positions: Vec<usize>,
    // Citations bind to the latest hosted card of the corresponding kind,
    // even when that card cannot accept a citation.
    latest_hosted_search: [Option<usize>; 2],
    // A late thought goes before the first answer. Once a reasoning row
    // exists, all later thoughts append there and need no answer position.
    message_rows: HashMap<crate::domain::MessageId, usize>,
    message_index: MessageIndex,
    // Only nonzero when the whole staged append is certified text-only.
    text_append_ceiling: usize,
    cold: Option<Box<cold::ColdResults>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum HostedSearch {
    Web,
    File,
}

impl HostedSearch {
    fn of_tool(tool: &AppTranscriptTool) -> Option<Self> {
        Self::of_name(&tool.name).filter(|_| Self::marked(&tool.metadata))
    }

    fn of_name(name: &str) -> Option<Self> {
        match name {
            "web_search" => Some(Self::Web),
            "file_search" => Some(Self::File),
            _ => None,
        }
    }

    fn marked(metadata: &Value) -> bool {
        metadata.get("provider_hosted").and_then(Value::as_bool) == Some(true)
    }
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
            match self.message_index {
                MessageIndex::Empty => {
                    self.message_index = MessageIndex::FirstAnswer(self.rows.len())
                }
                MessageIndex::FirstAnswer(_) => {}
                MessageIndex::Active => {
                    self.message_rows.entry(id).or_insert(self.rows.len());
                }
            }
        }
        if row.role == "reasoning"
            && let Some(id) = row.message_id
        {
            self.message_rows.insert(id, self.rows.len());
        }
        if let Some(tool) = &row.tool {
            let index = self.rows.len();
            if let Some(kind) = HostedSearch::of_tool(tool) {
                self.latest_hosted_search[kind as usize] = Some(index);
            }
            self.tool_positions.push(index);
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
        let (mut rows, tool_positions) = {
            let transcript = self;
            (transcript.rows, transcript.tool_positions)
        };
        for tool in tool_cards(&mut rows, &tool_positions) {
            if tool.status == "running" {
                tool.status = "interrupted".to_owned();
            }
            decorate(tool);
        }
        // A journal replacement can leave a short view backed by its old
        // row allocation. Keep normal Vec headroom, not a discarded history.
        let capacity = rows.capacity();
        if capacity >= 4_096 && rows.len() <= capacity / 4 {
            rows.shrink_to_fit();
        }
        rows
    }

    pub(super) fn clear(&mut self) {
        // A reset discards the old display and all of its identities.
        // Do not hold large backing allocations through the replacement scan.
        const MAX_REUSABLE_CAPACITY: usize = 4_096;
        if self.rows.capacity() >= MAX_REUSABLE_CAPACITY {
            self.rows = Vec::new();
        } else {
            self.rows.clear();
        }
        if self.latest_tools.capacity() >= MAX_REUSABLE_CAPACITY {
            self.latest_tools = HashMap::new();
        } else {
            self.latest_tools.clear();
        }
        if self.tool_positions.capacity() >= MAX_REUSABLE_CAPACITY {
            self.tool_positions = Vec::new();
        } else {
            self.tool_positions.clear();
        }
        if self.message_rows.capacity() >= MAX_REUSABLE_CAPACITY {
            self.message_rows = HashMap::new();
        } else {
            self.message_rows.clear();
        }
        self.message_index = MessageIndex::Empty;
        self.latest_hosted_search = [None; 2];
        self.text_append_ceiling = 0;
        if let Some(cold) = &mut self.cold {
            cold.clear();
        }
    }

    #[cold]
    fn activate_message_index(&mut self) {
        if let MessageIndex::FirstAnswer(first) = self.message_index {
            for (offset, row) in self.rows[first..].iter().enumerate() {
                if row.role == "assistant"
                    && let Some(id) = row.message_id
                {
                    // A duplicate answer ID keeps its first position. An
                    // already inserted reasoning row has priority over it.
                    self.message_rows.entry(id).or_insert(first + offset);
                }
            }
        }
        self.message_index = MessageIndex::Active;
    }

    fn reasoning_position(&mut self, message_id: crate::domain::MessageId) -> Option<usize> {
        if let Some(&position) = self.message_rows.get(&message_id) {
            return Some(position);
        }
        match self.message_index {
            MessageIndex::Active => return None,
            MessageIndex::FirstAnswer(first)
                if self.message_rows.len() < 2 && self.rows.len() - first >= 512 =>
            {
                // One or two thoughts may arrive after thousands of plain
                // rows. Resolve their first positions without building a map
                // beside the finished output. Further distinct IDs index the
                // earlier answers once instead of repeatedly scanning them.
                return self.rows[first..]
                    .iter()
                    .position(|row| row.message_id == Some(message_id) && row.role == "assistant")
                    .map(|position| first + position);
            }
            _ => self.activate_message_index(),
        }
        self.message_rows.get(&message_id).copied()
    }

    /// Journal part de-duplication happens before this method. Multiple readable
    /// parts of one canonical item share one separate display row.
    pub(super) fn append_reasoning<'a>(
        &mut self,
        message_id: crate::domain::MessageId,
        text: impl Into<Cow<'a, str>>,
        timestamp_ms: Option<i64>,
    ) {
        let text = text.into();
        if text.trim_start().is_empty() {
            return;
        }
        let current = self.reasoning_position(message_id);
        if let Some(index) = current
            && self.rows[index].role == "reasoning"
        {
            let row = &mut self.rows[index];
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
            row.text.push_str(&text);
            return;
        }
        let index = current.unwrap_or(self.rows.len());
        // Inserted reasoning inherits its existing answer's date, even if
        // unknown. Reasoning produced before any answer uses the message date.
        let timestamp_ms = self
            .rows
            .get(index)
            .map_or(timestamp_ms, |answer| answer.timestamp_ms);
        let row = AppTranscriptMessage {
            message_id: Some(message_id),
            ..super::message_row("reasoning", text.into_owned(), timestamp_ms)
        };
        if index == self.rows.len() {
            self.push(row);
        } else {
            self.shift_inserted_suffix(index);
            if !matches!(self.message_index, MessageIndex::Active) {
                self.message_rows.insert(message_id, index);
            }
            self.rows.insert(index, row);
        }
    }

    // The inserted thought takes the first answer's exact position. Only
    // later message slots move; no second insert or map growth is needed.
    fn shift_inserted_suffix(&mut self, start: usize) {
        for position in self.latest_hosted_search.iter_mut().flatten() {
            if *position >= start {
                *position += 1;
            }
        }
        let first = self.tool_positions.partition_point(|&index| index < start);
        let tool_suffix = &mut self.tool_positions[first..];
        let shift_from = |first: usize| {
            move |position: &mut usize| {
                if *position >= first {
                    *position += 1;
                }
            }
        };
        // Compare each index with its own affected suffix. A wide text turn
        // need not sweep historical tools, and a duplicate-heavy tool turn
        // need not sweep historical messages. Bound lookup work and avoid
        // repeatedly hashing an unusually large ID.
        let cheaper_to_probe =
            |suffix: usize, indexed: usize| indexed >= suffix.saturating_mul(8).max(64);
        if !tool_suffix.is_empty() {
            if cheaper_to_probe(tool_suffix.len(), self.latest_tools.len())
                && tool_suffix.iter().all(|&position| {
                    self.rows[position].tool.as_ref().unwrap().call_id.len() <= 128
                })
            {
                // Backwards so a shifted duplicate never matches an old row.
                for &position in tool_suffix.iter().rev() {
                    let tool = self.rows[position]
                        .tool
                        .as_ref()
                        .expect("indexed tool card");
                    shift_if_selected(self.latest_tools.get_mut(&tool.call_id), position);
                }
            } else {
                self.latest_tools.values_mut().for_each(shift_from(start));
            }
            tool_suffix.iter_mut().for_each(|position| *position += 1);
        }
        let first_message = start + 1;
        let message_suffix = &self.rows[first_message..];
        if cheaper_to_probe(message_suffix.len(), self.message_rows.len()) {
            for (offset, row) in message_suffix.iter().enumerate().rev() {
                if let Some(id) = &row.message_id
                    && matches!(row.role.as_str(), "assistant" | "reasoning")
                {
                    shift_if_selected(self.message_rows.get_mut(id), first_message + offset);
                }
            }
        } else {
            self.message_rows
                .values_mut()
                .for_each(shift_from(first_message));
        }
    }

    #[cfg(test)]
    pub(super) fn tool_cards_mut(
        &mut self,
    ) -> impl DoubleEndedIterator<Item = &mut AppTranscriptTool> {
        tool_cards(&mut self.rows, &self.tool_positions)
    }

    // Use replace_tool_metadata for a result, because that may change which
    // card a later citation should target.
    pub(super) fn tool_mut(&mut self, call_id: &str) -> Option<&mut AppTranscriptTool> {
        let index = *self.latest_tools.get(call_id)?;
        self.rows[index].tool.as_mut()
    }

    pub(super) fn hosted_citations_mut(&mut self, kind: HostedSearch) -> Option<&mut Vec<Value>> {
        let index = self.latest_hosted_search[kind as usize]?;
        self.rows[index]
            .tool
            .as_mut()?
            .metadata
            .get_mut("citations")?
            .as_array_mut()
    }

    pub(super) fn replace_tool_metadata(
        &mut self,
        call_id: &str,
        metadata: Value,
    ) -> Result<&mut AppTranscriptTool, Value> {
        let Some(&index) = self.latest_tools.get(call_id) else {
            return Err(metadata);
        };
        let tool = self.rows[index].tool.as_mut().expect("indexed tool card");
        let changed = HostedSearch::of_name(&tool.name).and_then(|kind| {
            let hosted = HostedSearch::marked(&metadata);
            (hosted != HostedSearch::marked(&tool.metadata)).then_some((kind, hosted))
        });
        tool.metadata = metadata;
        if let Some((kind, hosted)) = changed {
            let latest = &mut self.latest_hosted_search[kind as usize];
            if hosted {
                if latest.is_none_or(|previous| previous < index) {
                    *latest = Some(index);
                }
            } else if *latest == Some(index) {
                // The newest eligible card lost its marker. No later card
                // could qualify, so search only its older tool-card prefix.
                let older = self
                    .tool_positions
                    .partition_point(|&position| position < index);
                *latest = self.tool_positions[..older]
                    .iter()
                    .copied()
                    .rev()
                    .find(|&position| {
                        let tool = self.rows[position]
                            .tool
                            .as_ref()
                            .expect("indexed tool card");
                        HostedSearch::of_tool(tool) == Some(kind)
                    });
            }
        }
        Ok(self.rows[index].tool.as_mut().expect("indexed tool card"))
    }
}

fn tool_cards<'a>(
    rows: &'a mut [AppTranscriptMessage],
    positions: &'a [usize],
) -> impl DoubleEndedIterator<Item = &'a mut AppTranscriptTool> {
    ToolCards {
        front: 0,
        back: rows.len(),
        rows: rows.iter_mut(),
        positions: positions.iter(),
    }
}

struct ToolCards<'a> {
    front: usize,
    back: usize,
    rows: std::slice::IterMut<'a, AppTranscriptMessage>,
    positions: std::slice::Iter<'a, usize>,
}

impl<'a> Iterator for ToolCards<'a> {
    type Item = &'a mut AppTranscriptTool;

    fn next(&mut self) -> Option<Self::Item> {
        let &index = self.positions.next()?;
        let row = self.rows.nth(index - self.front).expect("indexed tool row");
        self.front = index + 1;
        Some(row.tool.as_mut().expect("indexed tool card"))
    }
}

impl DoubleEndedIterator for ToolCards<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        let &index = self.positions.next_back()?;
        let row = self
            .rows
            .nth_back(self.back - index - 1)
            .expect("indexed tool row");
        self.back = index;
        Some(row.tool.as_mut().expect("indexed tool card"))
    }
}

fn shift_if_selected(slot: Option<&mut usize>, old: usize) {
    if let Some(slot) = slot
        && *slot == old
    {
        *slot += 1;
    }
}
