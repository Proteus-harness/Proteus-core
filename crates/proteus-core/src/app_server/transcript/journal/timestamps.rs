//! Temporary identity index: dates come from the first durable occurrence,
//! including retained parts rehosted by a later replacement or compaction.
use std::{collections::HashMap, hash::Hash, num::NonZeroU64};

use crate::{
    core::{HistoryMutationKind, JournalEntry, JournalRecord, ModelResponseOutcome},
    domain::{CallId, MessageId, PartId},
    model_standard::{CanonicalMessage, ContentPart},
};

#[cfg(test)]
use crate::core::JournalProjection;

#[derive(Clone, Copy, Default)]
struct RecordedAt {
    // None is an explicitly vacant requested slot, not a guessed date. Validated
    // journal sequences start at one; Option<NonZeroU64> keeps a one-word key.
    sequence: Option<NonZeroU64>,
    timestamp_ms: i64,
}

// A single-record hint is not a date: only a validated text append can
// certify one timestamp for every message. Any later record consumes the proof.
#[derive(Default)]
enum StagedDate {
    #[default]
    Indexed,
    SingleRecordHint,
    UniformText(i64),
}

#[derive(Default)]
pub(super) struct TranscriptTimestamps {
    messages: HashMap<MessageId, RecordedAt>,
    parts: HashMap<PartId, RecordedAt>,
    // Call dates keep the first timestamp; only message and part dates need sequences.
    calls: HashMap<CallId, i64>,
    staged_date: StagedDate,
}

impl TranscriptTimestamps {
    pub(super) fn staged(single_record: bool) -> Self {
        Self {
            staged_date: if single_record {
                StagedDate::SingleRecordHint
            } else {
                StagedDate::Indexed
            },
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(super) fn from_projection(projection: &JournalProjection) -> Self {
        Self::for_records(&projection.records, 0)
    }

    #[cfg(test)]
    pub(super) fn for_replay(projection: &JournalProjection, start: usize) -> Self {
        Self::for_records(&projection.records, start)
    }

    /// Restrict message/part keys to the replay suffix, but find their dates in
    /// the entire journal. Seed the same maps that will hold dates: no separate
    /// full-size wanted set or retained record payloads.
    #[cfg(test)]
    pub(super) fn for_records(records: &[JournalRecord], start: usize) -> Self {
        if start == 0 {
            return Self::default().collect::<false>(records);
        }
        let mut index = Self::default();
        for record in &records[start..] {
            match &record.entry {
                JournalEntry::HistoryMutated(mutation) => {
                    for message in &mutation.messages {
                        index.require_message(message);
                    }
                }
                JournalEntry::ModelResponseRecorded(item) => {
                    if let ModelResponseOutcome::Response { response } = &item.outcome {
                        for message in &response.messages {
                            index.require_message(message);
                        }
                    }
                }
                _ => {}
            }
        }
        index.collect::<true>(records)
    }

    pub(super) fn require_message(&mut self, message: &CanonicalMessage) {
        self.messages.entry(message.id).or_default();
        // Dates use all original parts, including hidden and duplicate parts.
        for part in &message.parts {
            self.parts.entry(part.part_id).or_default();
        }
    }

    #[cfg(test)]
    fn collect<const SCOPED: bool>(mut self, records: &[JournalRecord]) -> Self {
        for record in records {
            self.collect_record::<SCOPED>(record);
        }

        self
    }

    pub(super) fn collect_record<const SCOPED: bool>(&mut self, record: &JournalRecord) {
        let at = RecordedAt {
            sequence: Some(
                NonZeroU64::new(record.session_seq)
                    .expect("validated journal sequences start at one"),
            ),
            timestamp_ms: record.timestamp_ms,
        };
        // Keep the normal sequence check above. The staged count is only a
        // hint; scan still reads to EOF and validates the actual count.
        if matches!(
            std::mem::take(&mut self.staged_date),
            StagedDate::SingleRecordHint
        ) && let JournalEntry::HistoryMutated(mutation) = &record.entry
            && mutation.mutation == HistoryMutationKind::Append
            && mutation.compaction.is_none()
            && mutation.tool_results.is_empty()
            && mutation
                .messages
                .iter()
                .flat_map(|message| &message.parts)
                .all(|part| matches!(part.payload, ContentPart::Text { .. }))
        {
            self.staged_date = StagedDate::UniformText(at.timestamp_ms);
            return;
        }
        match &record.entry {
            JournalEntry::HistoryMutated(mutation) => {
                for message in &mutation.messages {
                    self.record_message::<SCOPED>(message, at);
                }
            }
            JournalEntry::ModelMessageRecorded(item) => {
                self.record_message::<SCOPED>(&item.message, at);
            }
            JournalEntry::ModelResponseRecorded(item) => {
                if let ModelResponseOutcome::Response { response } = &item.outcome {
                    for message in &response.messages {
                        self.record_message::<SCOPED>(message, at);
                    }
                }
            }
            JournalEntry::ToolCallRecorded(item) => {
                self.record_call(&item.call.id, at.timestamp_ms);
            }
            JournalEntry::ToolResultRecorded(item) | JournalEntry::ToolEffectRecorded(item) => {
                self.record_call(&item.result.call_id, at.timestamp_ms);
            }
            _ => {}
        }
    }

    fn record_message<const SCOPED: bool>(&mut self, message: &CanonicalMessage, at: RecordedAt) {
        record_date::<SCOPED, _>(&mut self.messages, message.id, at);
        for part in &message.parts {
            record_date::<SCOPED, _>(&mut self.parts, part.part_id, at);
            let call_id = match &part.payload {
                ContentPart::ToolCall { call } => Some(&call.id),
                ContentPart::ToolResult { result } => Some(&result.call_id),
                _ => None,
            };
            if let Some(id) = call_id {
                // Hosted cards can reuse an old call ID. Keep call dates global
                // instead of adding an unbounded set of absent hosted-call IDs.
                self.record_call(id, at.timestamp_ms);
            }
        }
    }

    pub(super) fn record_staged_text_append(&mut self, timestamp_ms: i64) {
        // The narrow record checks nonzero sequence and the single-Append
        // shape before calling us. Consume the same single-record hint.
        debug_assert!(matches!(self.staged_date, StagedDate::SingleRecordHint));
        self.staged_date = StagedDate::UniformText(timestamp_ms);
    }

    /// This is the single staged text-only Append proof, not just equal dates.
    pub(super) fn certified_text_append_date(&self) -> Option<i64> {
        match self.staged_date {
            StagedDate::UniformText(date) => Some(date),
            _ => None,
        }
    }

    pub(super) fn message(&self, message: &CanonicalMessage) -> Option<i64> {
        if let Some(date) = self.certified_text_append_date() {
            return Some(date);
        }
        self.messages
            .get(&message.id)
            .into_iter()
            .chain(
                message
                    .parts
                    .iter()
                    .filter_map(|part| self.parts.get(&part.part_id)),
            )
            .filter(|at| at.sequence.is_some())
            // Journal order, not wall-clock ordering: a clock adjustment must
            // not move an existing message's creation time to a later record.
            .min_by_key(|at| at.sequence)
            .map(|at| at.timestamp_ms)
    }

    fn record_call(&mut self, id: &str, timestamp_ms: i64) {
        // Lifecycle and canonical facts commonly repeat a call ID. Keep its
        // first journal date without allocating another key for a hit.
        if !self.calls.contains_key(id) {
            self.calls.insert(id.to_owned(), timestamp_ms);
        }
    }

    pub(super) fn call(&self, id: &str) -> Option<i64> {
        self.calls.get(id).copied()
    }
}

fn record_date<const SCOPED: bool, K: Eq + Hash>(
    dates: &mut HashMap<K, RecordedAt>,
    key: K,
    at: RecordedAt,
) {
    if SCOPED {
        if let Some(slot) = dates.get_mut(&key)
            && slot.sequence.is_none()
        {
            *slot = at;
        }
    } else {
        dates.entry(key).or_insert(at);
    }
}

#[cfg(test)]
mod tests;
