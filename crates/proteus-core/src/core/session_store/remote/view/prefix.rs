//! Compact identities required to certify an append to a published transcript.
use crate::{
    core::{JournalEntry, JournalRecord, ModelResponseOutcome},
    domain::{CallId, ExchangeId, MessageId, PartId, TurnId},
    model_standard::{CanonicalMessage, ContentPart},
};
use std::collections::{HashMap, HashSet};

mod packed;

/// Prefix-only identities. New identities are deliberately not inserted during
/// suffix inspection: repeats and forward references within one new turn need
/// the complete suffix renderer, but cannot affect previously cached rows.
#[derive(Debug, Default)]
pub(crate) struct PrefixIdentities {
    pub(super) history: Vec<[u8; 32]>,
    turns: HashSet<TurnId>,
    exchanges: HashSet<ExchangeId>,
    messages: HashSet<MessageId>,
    // Keep all observed parts; the bit records whether history ever committed one.
    parts: HashMap<PartId, bool>,
    calls: HashSet<CallId>,
}

impl PrefixIdentities {
    pub(crate) fn visit(&mut self, record: &JournalRecord, suffix: bool) -> bool {
        // A suffix is only a dependency probe, never an inventory update.
        // Once it cannot extend the cached view, leave the remaining work
        // to the full renderer rather than opening more history bodies here.
        if !self.visit_turn(record.turn_id, suffix) {
            return false;
        }
        match &record.entry {
            JournalEntry::HistoryMutated(mutation) => mutation
                .messages
                .iter()
                .all(|message| self.visit_history_message(message, suffix)),
            // Even invisible, uncommitted or hidden model messages determine
            // dates and may become visible when a later record commits a part.
            JournalEntry::ModelMessageRecorded(item) => {
                identity(&mut self.exchanges, item.exchange_id, suffix)
                    && self.message(&item.message, suffix, false)
            }
            JournalEntry::ModelResponseRecorded(item) => {
                identity(&mut self.exchanges, item.exchange_id, suffix)
                    && match &item.outcome {
                        ModelResponseOutcome::Response { response } => {
                            response
                                .messages
                                .iter()
                                .all(|message| self.message(message, suffix, false))
                                && response
                                    .tool_calls
                                    .iter()
                                    .all(|call| self.visit_call(&call.id, suffix))
                        }
                        _ => true,
                    }
            }
            JournalEntry::SubagentSessionBoundRecorded(binding) => {
                self.visit_call(&binding.source_call_id, suffix)
            }
            JournalEntry::ToolCallRecorded(item) => self.visit_call(&item.call.id, suffix),
            JournalEntry::ToolResultRecorded(item) | JournalEntry::ToolEffectRecorded(item) => {
                self.visit_call(&item.result.call_id, suffix)
            }
            _ => true,
        }
    }

    pub(in crate::core::session_store::remote) fn visit_owned_prefix(
        &mut self,
        record: JournalRecord,
    ) {
        let call_id = match record.entry {
            JournalEntry::HistoryMutated(mutation) => {
                self.visit_turn(record.turn_id, false);
                for message in mutation.messages {
                    self.visit_history_message(&message, false);
                    // No later prefix visit needs this row's decoded payload.
                }
                return;
            }
            JournalEntry::ToolCallRecorded(item) => item.call.id,
            JournalEntry::ToolResultRecorded(item) | JournalEntry::ToolEffectRecorded(item) => {
                item.result.call_id
            }
            JournalEntry::SubagentSessionBoundRecorded(binding) => binding.source_call_id,
            _ => {
                self.visit(&record, false);
                return;
            }
        };
        self.visit_turn(record.turn_id, false);
        // Reuse the decoded ID allocation. No other prefix fact depends on
        // these lifecycle records' bodies, and duplicates need no new String.
        self.calls.insert(call_id);
    }

    // The narrow reader has a single Text part per history message. Include
    // all IDs, before visibility/blank filtering, as the canonical visit does.
    pub(in crate::core::session_store::remote) fn from_staged_text(
        turn: Option<TurnId>,
        rows: impl Iterator<Item = (MessageId, PartId)>,
    ) -> Self {
        let mut prefix = Self::default();
        prefix.visit_staged_text(turn, rows);
        prefix
    }

    pub(in crate::core::session_store::remote) fn visit_staged_text(
        &mut self,
        turn: Option<TurnId>,
        rows: impl Iterator<Item = (MessageId, PartId)>,
    ) {
        self.visit_turn(turn, false);
        for (message, part) in rows {
            self.messages.insert(message);
            self.parts.insert(part, true);
        }
    }

    // Only the prefix owns these variable-length IDs. Probing a suffix must
    // neither insert a new identity nor allocate a disposable copy of it.
    fn visit_call(&mut self, id: &str, suffix: bool) -> bool {
        if suffix {
            !self.calls.contains(id)
        } else {
            self.calls.insert(id.to_owned());
            true
        }
    }

    fn visit_turn(&mut self, turn: Option<TurnId>, suffix: bool) -> bool {
        turn.is_none_or(|turn| identity(&mut self.turns, turn, suffix))
    }

    pub(crate) fn has_explicit_part(&self, id: &PartId) -> bool {
        self.parts.get(id).copied().unwrap_or(false)
    }

    fn visit_history_message(&mut self, message: &CanonicalMessage, suffix: bool) -> bool {
        self.message(message, suffix, true)
    }

    fn message(&mut self, message: &CanonicalMessage, suffix: bool, explicit: bool) -> bool {
        // Suffix probes never record identities. A message already in the
        // prefix rules out incremental rendering without opening its parts.
        if !identity(&mut self.messages, message.id, suffix) {
            return false;
        }
        // Include every part, regardless of scope or provenance. Hidden parts
        // can be rehosted and still determine the first durable occurrence.
        message.parts.with_parts(|parts| {
            parts.iter().all(|part| {
                if suffix {
                    if self.parts.contains_key(&part.part_id) {
                        return false;
                    }
                } else if explicit {
                    self.parts.insert(part.part_id, true);
                } else {
                    // A later model observation must not undo an earlier commit.
                    self.parts.entry(part.part_id).or_insert(false);
                }
                match &part.payload {
                    ContentPart::ToolCall { call } => self.visit_call(&call.id, suffix),
                    ContentPart::ToolResult { result } => self.visit_call(&result.call_id, suffix),
                    ContentPart::HostedToolActivity { activity } => {
                        self.visit_call(activity.id(), suffix)
                    }
                    // Citation rendering searches backwards by tool name, without
                    // an explicit identity; it could update an old hosted card.
                    ContentPart::Citation { .. } if suffix => false,
                    _ => true,
                }
            })
        })
    }
}

fn identity<T: Eq + std::hash::Hash>(set: &mut HashSet<T>, id: T, suffix: bool) -> bool {
    if suffix {
        !set.contains(&id)
    } else {
        set.insert(id);
        true
    }
}

#[cfg(test)]
mod ownership_tests {
    use super::*;
    use crate::{
        core::{JOURNAL_SCHEMA_VERSION, ToolResultRecorded},
        domain::{ToolResult, new_record_id, new_session_id, new_turn_id},
    };

    #[test]
    fn owned_tool_effect_adopts_decoded_identity_without_copying() {
        let call_id = "historical tool call".to_owned();
        let allocation = call_id.as_ptr();
        let turn_id = new_turn_id();
        let mut prefix = PrefixIdentities::default();
        prefix.visit_owned_prefix(JournalRecord {
            schema_version: JOURNAL_SCHEMA_VERSION,
            record_id: new_record_id(),
            session_seq: 1,
            timestamp_ms: 1,
            session_id: new_session_id(),
            execution_id: None,
            thread_id: None,
            turn_id: Some(turn_id),
            entry: JournalEntry::ToolEffectRecorded(ToolResultRecorded {
                result: ToolResult::ok(call_id, "effect"),
            }),
        });
        assert_eq!(
            prefix.calls.get("historical tool call").unwrap().as_ptr(),
            allocation
        );
        assert!(prefix.turns.contains(&turn_id));
    }
}
