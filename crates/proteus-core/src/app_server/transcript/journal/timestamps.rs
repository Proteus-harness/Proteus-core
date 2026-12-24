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

// These entries can contribute rows to the projected suffix. A separate
// ModelMessageRecorded can supply an earlier date, but never requests a row.
pub(super) fn projected_messages(entry: &JournalEntry) -> &[CanonicalMessage] {
    match entry {
        JournalEntry::HistoryMutated(history) => &history.messages,
        JournalEntry::ModelResponseRecorded(item) => match &item.outcome {
            ModelResponseOutcome::Response { response } => &response.messages,
            ModelResponseOutcome::Error { .. } => &[],
        },
        _ => &[],
    }
}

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
    pub(super) fn for_records(records: &[JournalRecord], start: usize) -> Self {
        if start == 0 {
            return Self::default().collect::<false>(records);
        }
        let mut index = Self::default();
        for record in &records[start..] {
            for message in projected_messages(&record.entry) {
                index.require_message(message);
            }
        }
        index.collect::<true>(records)
    }

    pub(super) fn require_message(&mut self, message: &CanonicalMessage) {
        self.messages.entry(message.id).or_default();
        // Dates use all original parts, including hidden and duplicate parts.
        message.parts.for_each_binding(|part_id, _, _| {
            self.parts.entry(part_id).or_default();
        });
    }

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
            JournalEntry::ModelMessageRecorded(item) => {
                self.record_message::<SCOPED>(&item.message, at);
            }
            JournalEntry::ToolCallRecorded(item) => {
                self.record_call(&item.call.id, at.timestamp_ms);
            }
            JournalEntry::ToolResultRecorded(item) | JournalEntry::ToolEffectRecorded(item) => {
                self.record_call(&item.result.call_id, at.timestamp_ms);
            }
            entry => {
                for message in projected_messages(entry) {
                    self.record_message::<SCOPED>(message, at);
                }
            }
        }
    }

    fn record_message<const SCOPED: bool>(&mut self, message: &CanonicalMessage, at: RecordedAt) {
        record_date::<SCOPED, _>(&mut self.messages, message.id, at);
        message.parts.for_each_binding(|part_id, call, result| {
            record_date::<SCOPED, _>(&mut self.parts, part_id, at);
            if let Some(id) = call.or(result) {
                // Hosted cards can reuse an old call ID. Keep call dates global
                // instead of adding an unbounded set of absent hosted-call IDs.
                self.record_call(id, at.timestamp_ms);
            }
        });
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
        let mut first = self
            .messages
            .get(&message.id)
            .filter(|at| at.sequence.is_some());
        // No part can precede the first validated journal record, and a
        // same-record tie keeps the canonical message date.
        if let Some(at) = first
            && at.sequence.is_some_and(|sequence| sequence.get() == 1)
        {
            return Some(at.timestamp_ms);
        }
        message.parts.for_each_binding(|part_id, _, _| {
            if let Some(at) = self.parts.get(&part_id)
                && at.sequence.is_some()
                && first.is_none_or(|first| at.sequence < first.sequence)
            {
                // Journal sequence wins over clock adjustments. On a tie
                // keep the first message/part in the original order.
                first = Some(at);
            }
        });
        first.map(|at| at.timestamp_ms)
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
