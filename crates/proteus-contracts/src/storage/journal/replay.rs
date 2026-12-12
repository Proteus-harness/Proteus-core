//! A decoded record owns both the canonical DTO and its immutable block origins.
//! Block origins can only be registered while constructing the corresponding arrays.
use super::*;
use ring::digest::{Context, SHA256};
use serde::de::Error;
use serde_json::Value;
use std::{
    borrow::Cow,
    collections::HashMap,
    io::{self, BufWriter, Write},
    ops::Deref,
    sync::Arc,
};

#[derive(Clone)]
pub struct SharedJournalBlock {
    // Keep the original spelling/order for noncanonical or unusually large blocks.
    raw: Option<Arc<[Value]>>,
    messages: Arc<[CanonicalMessage]>,
    json_bytes: usize,
    fingerprint: [u8; 32],
}

impl SharedJournalBlock {
    pub fn decode(raw: Vec<Value>) -> serde_json::Result<Self> {
        let messages = raw
            .iter()
            .map(CanonicalMessage::deserialize)
            .collect::<serde_json::Result<Vec<_>>>()?;
        let mut hash = BlockHash {
            digest: Context::new(&SHA256),
            bytes: 0,
        };
        let mut writer = BufWriter::new(&mut hash);
        serde_json::to_writer(&mut writer, &raw)?;
        writer.flush().map_err(serde_json::Error::io)?;
        drop(writer);
        let fingerprint = hash
            .digest
            .finish()
            .as_ref()
            .try_into()
            .expect("SHA-256 size");
        // A replay origin normally needs only its typed messages and fingerprint.
        // A near-limit hook can ask for the exact original Value later. Prove
        // equivalence one message at a time; never drop extra fields or reorder
        // opaque maps. Keep the original path for large individual blocks so
        // that this optional comparison does not copy a giant leaf.
        let canonical = hash.bytes <= 128 * 1024
            && raw.iter().zip(&messages).all(|(original, message)| {
                serde_json::to_value(message)
                    .is_ok_and(|serialized| same_wire_value(original, &serialized))
            });
        Ok(Self {
            raw: (!canonical).then(|| raw.into()),
            messages: messages.into(),
            json_bytes: hash.bytes,
            fingerprint,
        })
    }

    pub fn messages(&self) -> &[CanonicalMessage] {
        &self.messages
    }

    pub fn json_bytes(&self) -> usize {
        self.json_bytes
    }

    pub fn fingerprint(&self) -> [u8; 32] {
        self.fingerprint
    }
}

// Value::eq does not preserve insertion order in ordered-map builds, nor
// the serialized spelling of a signed floating point zero.
fn same_wire_value(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same_wire_value(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .zip(b)
                    .all(|((ak, av), (bk, bv))| ak == bk && same_wire_value(av, bv))
        }
        (Value::Number(a), Value::Number(b)) => a.to_string() == b.to_string(),
        _ => left == right,
    }
}

struct BlockHash {
    digest: Context,
    bytes: usize,
}

impl Write for BlockHash {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.bytes = self
            .bytes
            .checked_add(bytes.len())
            .ok_or_else(|| io::Error::other("journal block size overflow"))?;
        self.digest.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub struct SharedJournalSequence {
    blocks: Vec<SharedJournalBlock>,
    json_bytes: usize,
}

impl SharedJournalSequence {
    pub fn new(blocks: Vec<SharedJournalBlock>) -> Self {
        let json_bytes = blocks
            .iter()
            .map(|block| block.json_bytes.saturating_sub(2))
            .fold(
                2_usize.saturating_add(blocks.len().saturating_sub(1)),
                usize::saturating_add,
            );
        Self { blocks, json_bytes }
    }
}

pub struct JournalRecordHeader {
    pub schema_version: u32,
    pub record_id: RecordId,
    pub session_seq: u64,
    pub timestamp_ms: i64,
    pub session_id: SessionId,
    pub execution_id: Option<ExecutionId>,
    pub thread_id: Option<ThreadId>,
    pub turn_id: Option<TurnId>,
}

impl JournalRecordHeader {
    pub fn with_entry(self, entry: JournalEntry) -> JournalRecord {
        JournalRecord {
            schema_version: self.schema_version,
            record_id: self.record_id,
            session_seq: self.session_seq,
            timestamp_ms: self.timestamp_ms,
            session_id: self.session_id,
            execution_id: self.execution_id,
            thread_id: self.thread_id,
            turn_id: self.turn_id,
            entry,
        }
    }
}

pub struct JournalReadRecord {
    record: JournalRecord,
    origins: Vec<MessageOrigin>,
}

impl From<JournalRecord> for JournalReadRecord {
    fn from(record: JournalRecord) -> Self {
        Self {
            record,
            origins: Vec::new(),
        }
    }
}

impl Deref for JournalReadRecord {
    type Target = JournalRecord;

    fn deref(&self) -> &Self::Target {
        &self.record
    }
}

impl JournalReadRecord {
    pub fn decode_shared(
        header: JournalRecordHeader,
        kind: JournalKind,
        payload: Value,
        sequences: HashMap<String, SharedJournalSequence>,
    ) -> serde_json::Result<Self> {
        if !sequences.is_empty() {
            let mut allowed = JournalEntry::stored_message_paths(kind, &payload);
            // Sort in place only if repeated scans would cost more than
            // n * log2(n) comparisons. A single sparse lookup needs no index.
            let indexed = sequences.len() > allowed.len().max(2).ilog2() as usize;
            if indexed {
                allowed.sort_unstable();
            }
            for path in sequences.keys() {
                let valid = if indexed {
                    allowed.binary_search(path).is_ok()
                } else {
                    allowed.contains(path)
                };
                if !valid
                    || !payload
                        .pointer(path)
                        .and_then(Value::as_array)
                        .is_some_and(Vec::is_empty)
                {
                    return Err(serde_json::Error::custom(
                        "invalid shared journal message slot",
                    ));
                }
            }
        }
        let mut shared = SharedMessageFields {
            sequences,
            origins: Vec::new(),
        };
        let entry = if kind == JournalKind::HookInvoked {
            JournalEntry::HookInvoked(hook_trace::decode_with_shared(payload, &mut shared)?)
        } else {
            let mut entry = JournalEntry::from_kind_and_payload(kind, payload)?;
            match &mut entry {
                JournalEntry::HistoryMutated(history) => {
                    shared.fill_once("/messages", &mut history.messages)
                }
                JournalEntry::ModelRequestRecorded(model) => {
                    shared.fill_once("/request/messages", &mut model.request.messages)
                }
                _ => {}
            }
            entry
        };
        Ok(Self {
            record: header.with_entry(entry),
            origins: shared.origins,
        })
    }

    pub fn into_record(self) -> JournalRecord {
        self.record
    }

    pub fn shared_blocks(&self, messages: &[CanonicalMessage]) -> Option<&[SharedJournalBlock]> {
        // The owning record is immutable while an origin is available. We only
        // compare its allocation identity and never dereference a saved pointer.
        self.origins
            .iter()
            .find(|origin| {
                origin.start == messages.as_ptr() as usize && origin.len == messages.len()
            })
            .map(|origin| origin.blocks.as_slice())
    }
}

struct MessageOrigin {
    start: usize,
    len: usize,
    blocks: Vec<SharedJournalBlock>,
}

#[derive(Default)]
pub(super) struct SharedMessageFields {
    sequences: HashMap<String, SharedJournalSequence>,
    origins: Vec<MessageOrigin>,
}

impl SharedMessageFields {
    pub(super) fn paths(&self) -> impl Iterator<Item = &str> {
        self.sequences.keys().map(String::as_str)
    }

    pub(super) fn json_bytes(&self, path: &str) -> Option<usize> {
        self.sequences.get(path).map(|sequence| sequence.json_bytes)
    }

    pub(super) fn expanded_trace_bytes(&self, raw: usize) -> usize {
        self.sequences
            .iter()
            .filter(|(path, _)| path.starts_with("/trace/"))
            .fold(raw, |size, (_, sequence)| {
                size.saturating_add(sequence.json_bytes.saturating_sub(2))
            })
    }

    // Unlike hook pools, these slots are consumed exactly once.
    fn fill_once(&mut self, path: &str, messages: &mut Vec<CanonicalMessage>) {
        if let Some(sequence) = self.sequences.remove(path) {
            Self::restore(
                path,
                Cow::Owned(sequence.blocks),
                messages,
                &mut self.origins,
            );
        }
    }

    pub(super) fn fill(&mut self, path: &str, messages: &mut Vec<CanonicalMessage>) {
        if let Some(sequence) = self.sequences.get(path) {
            Self::restore(
                path,
                Cow::Borrowed(&sequence.blocks),
                messages,
                &mut self.origins,
            );
        }
    }

    pub(super) fn fill_trace(
        &mut self,
        trace: &mut crate::contracts::HookTrace,
        prefix: &str,
    ) -> serde_json::Result<()> {
        for (path, sequence) in &self.sequences {
            if let Some(relative) = path.strip_prefix(prefix) {
                let target = hook_trace::message_slot(trace, relative).ok_or_else(|| {
                    serde_json::Error::custom("invalid shared hook message target")
                })?;
                Self::restore(
                    path,
                    Cow::Borrowed(&sequence.blocks),
                    target,
                    &mut self.origins,
                );
            }
        }
        Ok(())
    }

    fn restore(
        path: &str,
        blocks: Cow<'_, [SharedJournalBlock]>,
        messages: &mut Vec<CanonicalMessage>,
        origins: &mut Vec<MessageOrigin>,
    ) {
        let source = blocks
            .iter()
            .flat_map(|block| block.messages.iter().cloned());
        // A history mutation can become the live conversation and grow on the next
        // append. Keep its growth policy; model and hook snapshots are read-only.
        *messages = if path == "/messages" {
            source.collect()
        } else {
            let count = blocks
                .iter()
                .fold(0_usize, |n, block| n.saturating_add(block.messages().len()));
            let mut restored = Vec::new();
            // An unavailable reservation falls back to incremental growth.
            let _ = restored.try_reserve_exact(count);
            restored.extend(source);
            restored
        };
        if !messages.is_empty() {
            origins.push(MessageOrigin {
                start: messages.as_ptr() as usize,
                len: messages.len(),
                // Do not pin a producer's oversized buffer for the lifetime of the record.
                blocks: match blocks {
                    Cow::Owned(v) if v.capacity() == v.len() => v,
                    _ => blocks.to_vec(),
                },
            });
        }
    }

    pub(super) fn expanded(&self, path: &str) -> serde_json::Result<Option<Value>> {
        let Some(sequence) = self.sequences.get(path) else {
            return Ok(None);
        };
        let mut output = Vec::new();
        for block in &sequence.blocks {
            if let Some(raw) = &block.raw {
                output.extend(raw.iter().cloned());
            } else {
                for message in block.messages() {
                    output.push(serde_json::to_value(message)?);
                }
            }
        }
        Ok(Some(Value::Array(output)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        contracts::{
            ContextPreparationInput, ContextPreparationOutput, ExecutionAttribution, HookEvent,
            HookInput, HookTrace, OperationOwner,
        },
        domain::{new_execution_id, new_record_id, new_session_id},
        model_standard::MessageRole,
    };
    use serde_json::json;

    #[test]
    fn compact_replay_origin_expands_to_the_exact_stored_message() {
        let canonical =
            serde_json::to_value(CanonicalMessage::text(MessageRole::User, "é\n🦀")).unwrap();
        let mut omitted = canonical.clone();
        omitted.as_object_mut().unwrap().remove("name");
        let big = serde_json::to_value(CanonicalMessage::text(
            MessageRole::User,
            "x".repeat(128 * 1024),
        ))
        .unwrap();
        for (original, should_defer) in [(canonical, true), (omitted, false), (big, false)] {
            let raw = vec![original];
            let expected = serde_json::to_vec(&raw).unwrap();
            let block = SharedJournalBlock::decode(raw).unwrap();
            assert_eq!(block.raw.is_none(), should_defer);
            let fields = SharedMessageFields {
                sequences: HashMap::from([(
                    "pool".into(),
                    SharedJournalSequence::new(vec![block]),
                )]),
                origins: Vec::new(),
            };
            assert_eq!(
                serde_json::to_vec(&fields.expanded("pool").unwrap().unwrap()).unwrap(),
                expected
            );
            assert!(fields.expanded("absent").unwrap().is_none());
        }
        assert!(!same_wire_value(&json!(-0.0), &json!(0.0)));
    }

    #[test]
    fn shared_hook_pool_preserves_the_canonical_trace_and_marks_its_message_slots() {
        let messages = vec![CanonicalMessage::text(
            MessageRole::User,
            "shared history ".repeat(1024),
        )];
        let event = HookEvent::BeforeContext {
            input: ContextPreparationInput::new(messages.clone(), None),
            output: ContextPreparationOutput::unchanged(messages),
            model_capabilities: None,
            target: None,
        };
        let execution = new_execution_id();
        let expected = JournalEntry::HookInvoked(HookTrace {
            owner: OperationOwner::Workflow,
            input: HookInput {
                event: event.clone(),
                attribution: ExecutionAttribution::detached(execution),
                cwd: ".".into(),
                conversation: None,
            },
            steps: Vec::new(),
            output: Some(event),
        });
        let mut payload = expected.stored_payload_value().unwrap();
        let raw = std::mem::replace(&mut payload["messages"][0], json!([]));
        let Value::Array(raw) = raw else {
            panic!("expected a shared message pool");
        };
        let block = SharedJournalBlock::decode(raw).unwrap();
        let fingerprint = block.fingerprint();
        let record = JournalReadRecord::decode_shared(
            JournalRecordHeader {
                schema_version: JOURNAL_SCHEMA_VERSION,
                record_id: new_record_id(),
                session_seq: 1,
                timestamp_ms: 1,
                session_id: new_session_id(),
                execution_id: Some(execution),
                thread_id: None,
                turn_id: None,
            },
            JournalKind::HookInvoked,
            payload,
            HashMap::from([(
                "/messages/0".to_owned(),
                SharedJournalSequence::new(vec![block]),
            )]),
        )
        .unwrap();

        assert_eq!(record.entry, expected);
        let JournalEntry::HookInvoked(trace) = &record.entry else {
            unreachable!()
        };
        let HookEvent::BeforeContext { input, output, .. } = &trace.input.event else {
            unreachable!()
        };
        for messages in [&input.messages, &output.messages] {
            assert_eq!(
                record.shared_blocks(messages).unwrap()[0].fingerprint(),
                fingerprint
            );
        }
        assert!(record.shared_blocks(&input.messages.clone()).is_none());
    }
}
