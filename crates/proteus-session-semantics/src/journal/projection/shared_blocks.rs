//! Reuse successful content checks within one ordered fold. Part identities
//! in that fold are only inserted, so a successful check remains valid.
use super::*;
use proteus_contracts::storage::journal::SharedJournalBlock;
use std::collections::HashMap;

const MAX_CHECKED_BLOCKS: usize = 8192;

#[derive(Debug, Clone, Default)]
pub(super) struct SharedBlockChecks {
    blocks: HashMap<[u8; 32], BlockChecks>,
}

#[derive(Debug, Clone, Default)]
struct BlockChecks {
    scopes: bool,
    stability: bool,
}

impl SharedBlockChecks {
    fn entry(&mut self, block: &SharedJournalBlock) -> Option<&mut BlockChecks> {
        let key = block.fingerprint();
        if self.blocks.len() >= MAX_CHECKED_BLOCKS && !self.blocks.contains_key(&key) {
            return None;
        }
        Some(self.blocks.entry(key).or_default())
    }
}

impl JournalValidationState {
    pub(super) fn check_message_content(
        &mut self,
        messages: &[CanonicalMessage],
        decoded: Option<&JournalReadRecord>,
        conversation: bool,
    ) -> Result<()> {
        let Some(blocks) = decoded.and_then(|record| record.shared_blocks(messages)) else {
            if conversation {
                validate_conversation_messages(messages)?;
            }
            return Self::validate_part_id_stability(&mut self.known_parts, messages);
        };
        // Keep the same order as the literal path: reject a bad conversation
        // scope anywhere in the array before comparing historical identities.
        if conversation {
            for block in blocks {
                let messages = block.messages();
                let checks = self.shared_blocks.entry(block);
                if checks.as_ref().is_none_or(|checked| !checked.scopes) {
                    validate_conversation_messages(messages)?;
                    if let Some(checked) = checks {
                        checked.scopes = true;
                    }
                }
            }
        }
        for block in blocks {
            let messages = block.messages();
            let checks = self.shared_blocks.entry(block);
            if checks.as_ref().is_none_or(|checked| !checked.stability) {
                Self::validate_part_id_stability(&mut self.known_parts, messages)?;
                if let Some(checked) = checks {
                    checked.stability = true;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        contracts::{ModelCallOrigin, OperationOwner},
        domain::{ModelRef, new_execution_id, new_record_id, new_session_id},
        model_standard::{CanonicalModelRequest, ContentPart, MessageRole},
    };
    use proteus_contracts::storage::journal::{
        HistoryMutated, JournalKind, JournalRecordHeader, ModelRequestRecorded,
        SharedJournalSequence,
    };
    use serde_json::{Value, json};

    fn model(messages: Vec<CanonicalMessage>, exchange: ExchangeId) -> JournalEntry {
        JournalEntry::ModelRequestRecorded(ModelRequestRecorded {
            exchange_id: exchange,
            origin: ModelCallOrigin::Direct,
            owner: OperationOwner::Workflow,
            request: CanonicalModelRequest::new(ModelRef::new("fake", "fake"), messages),
        })
    }

    fn replay(
        id: SessionId,
        execution: Option<ExecutionId>,
        sequence: u64,
        entry: JournalEntry,
        paths: &[&str],
    ) -> JournalReadRecord {
        let kind = entry.kind();
        let mut value = entry.stored_payload_value().unwrap();
        let shared = paths
            .iter()
            .map(|path| {
                let slot = value.pointer_mut(path).unwrap();
                let Value::Array(raw) = std::mem::replace(slot, json!([])) else {
                    panic!("expected a message array");
                };
                let block = SharedJournalBlock::decode(raw).unwrap();
                (path.to_string(), SharedJournalSequence::new(vec![block]))
            })
            .collect();
        JournalReadRecord::decode_shared(
            JournalRecordHeader {
                schema_version: JOURNAL_SCHEMA_VERSION,
                record_id: new_record_id(),
                session_seq: sequence,
                timestamp_ms: 1,
                session_id: id,
                execution_id: execution,
                thread_id: None,
                turn_id: None,
            },
            kind,
            value,
            shared,
        )
        .unwrap()
    }

    #[test]
    fn identical_blocks_are_checked_once_but_changed_content_and_exchange_order_are_checked() {
        let id = new_session_id();
        let owner = Some(new_execution_id());
        let message = CanonicalMessage::text(MessageRole::User, "shared context".repeat(4096));
        let mut state = JournalValidationState::default();
        let mut sequence = 1;
        part_identity::COMPUTED.with(|counter| counter.set(0));

        // Each input independently decodes the same bytes into a different allocation.
        for index in 1..=3 {
            let exchange = ExchangeId::new_v4();
            let entry = model(vec![message.clone()], exchange);
            let row = replay(id, owner, index, entry, &["/request/messages"]);
            state
                .apply_decoded_for_read(id, row, &mut sequence, |_| {})
                .unwrap();
        }
        assert_eq!(part_identity::COMPUTED.with(|counter| counter.get()), 1);
        let mut changed = message.clone();
        changed.parts[0].payload = ContentPart::Text {
            text: "different".into(),
        };
        let row = replay(
            id,
            owner,
            sequence,
            model(vec![changed], ExchangeId::new_v4()),
            &["/request/messages"],
        );
        let error = state
            .clone()
            .apply_decoded_ref(id, &row, &mut sequence)
            .unwrap_err();
        assert!(error.to_string().contains("changed after it was recorded"));

        let exchange = ExchangeId::new_v4();
        let entry = model(vec![message], exchange);
        let row = replay(id, owner, sequence, entry.clone(), &["/request/messages"]);
        state.apply_decoded_ref(id, &row, &mut sequence).unwrap();
        let repeated = replay(id, owner, sequence, entry, &["/request/messages"]);
        let error = state
            .apply_decoded_ref(id, &repeated, &mut sequence)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("duplicate model exchange request")
        );
    }

    #[test]
    fn passing_a_block_as_model_context_does_not_certify_conversation_scope() {
        let id = new_session_id();
        let mut message = CanonicalMessage::text(MessageRole::User, "request only");
        message.parts[0].scope = PartScope::Request;
        let mut state = JournalValidationState::default();
        let mut sequence = 1;
        let model = replay(
            id,
            Some(new_execution_id()),
            sequence,
            model(vec![message.clone()], ExchangeId::new_v4()),
            &["/request/messages"],
        );
        state.apply_decoded_ref(id, &model, &mut sequence).unwrap();
        let history = replay(
            id,
            None,
            sequence,
            JournalEntry::HistoryMutated(HistoryMutated {
                previous_revision: 0,
                new_revision: 1,
                mutation: HistoryMutationKind::Append,
                messages: vec![message],
                compaction: None,
                tool_results: Vec::new(),
            }),
            &["/messages"],
        );
        assert_eq!(history.entry.kind(), JournalKind::HistoryMutated);
        let error = state
            .apply_decoded_for_read(id, history, &mut sequence, |_| {})
            .unwrap_err();
        assert!(error.to_string().contains("non-conversation part"));
    }
}
