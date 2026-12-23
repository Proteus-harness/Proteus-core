mod active_ids;
mod build;
#[cfg(test)]
mod capture_tests;
mod facts;
mod part_identity;
#[cfg(test)]
mod retention_tests;
mod sequence;
pub use sequence::HistoryBatchValidator;
mod shared_blocks;
mod subagent;
mod suspended;
mod tool_calls;
use tool_calls::{RetainedCall, restore_tool_calls};

// Random IDs leave a hash trie nearly one entry per 32-slot node. Whole-journal
// indexes only grow, so keep them in dense ordered nodes; clones stay shared.
use im::{HashMap as SharedMap, HashSet as SharedSet, OrdMap as IndexMap, OrdSet as IndexSet};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use anyhow::{Result, bail};
use proteus_contracts::{
    domain::{
        CallId, ExchangeId, ExecutionId, PartId, RecordId, SessionId, ThreadId, ToolResult, TurnId,
    },
    model_standard::{CanonicalMessage, PartScope},
    storage::journal::JournalReadRecord,
};

use super::types::{
    HistoryMutationKind, JOURNAL_SCHEMA_VERSION, JournalEntry, JournalRecord, ToolCallRecordPhase,
};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
// Append clones this candidate before validation. Shared indices and immutable
// payloads keep that transaction cheap; mutations must preserve COW isolation.
pub struct JournalValidationState {
    capture: Arc<super::history_capture::HistoryCapture>,
    capture_owner: Option<JournalRecordAttributionOwner>,
    history: Arc<Vec<CanonicalMessage>>,
    #[serde(default)]
    explicit_history_prefix_len: usize,
    #[serde(skip)]
    active_ids: Option<Arc<active_ids::ActiveIds>>,
    history_revision: u64,
    history_turn: Option<TurnId>,
    interrupted_turns: Arc<Vec<proteus_contracts::contracts::WorkflowHistoryInterruption>>,
    record_ids: IndexSet<RecordId>,
    // Keep the persistent map's sparse nodes small. Identity values never mutate.
    known_parts: IndexMap<PartId, Arc<part_identity::PartIdentity>>,
    #[serde(skip)]
    shared_blocks: shared_blocks::SharedBlockChecks,
    opened_turns: IndexMap<TurnId, TurnLifecycle>,
    execution_turns: SharedMap<ExecutionId, TurnId>,
    detached_executions: SharedSet<ExecutionId>,
    settled_turns: IndexSet<TurnId>,
    model_requests: IndexMap<ExchangeId, ExecutionFactOwner>,
    model_responses: IndexSet<ExchangeId>,
    context: super::context::ContextLifecycle,
    #[serde(deserialize_with = "restore_tool_calls")]
    tool_calls: IndexMap<CallId, Arc<ToolLifecycle>>,
    // Only results still needed for validation or capture belong to this map.
    // Settlement can release an owner's effects without scanning past calls.
    #[serde(with = "suspended")]
    pending_tool_effects: SharedMap<ExecutionFactOwner, SharedMap<CallId, Arc<ToolResult>>>,
}

type JournalRecordAttributionOwner = (ThreadId, TurnId);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct TurnLifecycle {
    root_thread_id: ThreadId,
    execution_id: ExecutionId,
    history_compactions: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(super) struct ExecutionFactOwner {
    execution_id: ExecutionId,
    thread_id: Option<ThreadId>,
    turn_id: Option<TurnId>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ToolLifecycle {
    owner: Option<ExecutionFactOwner>,
    call: Option<RetainedCall>,
    hook_reviewed: bool,
    approval_requested: bool,
    resolved: bool,
    permitted: bool,
    // Allocate a reference only for subagent calls; ordinary tool lifecycles
    // must not reserve inline PathBuf/String/UUID payloads.
    subagent_binding: Option<Arc<proteus_contracts::domain::SubagentSessionBinding>>,
    binding_recorded: bool,
    completed: bool,
}

impl JournalValidationState {
    /// Stable record identity permits a storage worker to reconcile retries
    /// without keeping a second index or scanning on every fresh append.
    pub fn contains_record_id(&self, record_id: &RecordId) -> bool {
        self.record_ids.contains(record_id)
    }

    pub fn interrupted_turns(
        &self,
    ) -> Vec<proteus_contracts::contracts::WorkflowHistoryInterruption> {
        self.interrupted_turns.as_ref().clone()
    }

    pub fn history_revision(&self) -> u64 {
        self.history_revision
    }

    pub fn history(&self) -> &[CanonicalMessage] {
        &self.history
    }

    /// Only for a storage checkpoint whose authenticated envelope binds
    /// both this suffix and the omitted immutable prefix. Never use the
    /// detached validator to apply journal entries.
    pub fn checkpoint_suffix(&self, prefix: usize) -> Self {
        let mut checkpoint = self.clone();
        checkpoint.history = Arc::new(self.history[prefix..].to_vec());
        checkpoint.active_ids = None;
        checkpoint
    }

    /// Reassemble before replaying any suffix. Callers must have verified the
    /// checkpoint and the prefix's receipt, just as for a full deserialization.
    pub fn restore_checkpoint_prefix(&mut self, mut prefix: Vec<CanonicalMessage>) -> Result<()> {
        prefix.append(Arc::make_mut(&mut self.history));
        if prefix.len() < self.explicit_history_prefix_len {
            bail!("incomplete history prefix");
        }
        self.history = Arc::new(prefix);
        self.active_ids = None;
        Ok(())
    }

    // Arc::make_mut would clone a pinned Vec at exactly its current length,
    // then double the entire buffer for one more row. Size the copy once.
    fn extend_history(&mut self, added: impl ExactSizeIterator<Item = CanonicalMessage>) {
        if added.len() == 0 {
            return;
        }
        if let Some(rows) = Arc::get_mut(&mut self.history) {
            if rows.len() >= 1024 && rows.capacity() - rows.len() < added.len() {
                // Keep amortized growth for sequential replay, not a realloc per row.
                rows.reserve_exact(added.len().max(rows.len() / 8));
            }
            rows.extend(added);
        } else {
            let mut rows = Vec::with_capacity(self.history.len() + added.len());
            rows.extend_from_slice(&self.history);
            rows.extend(added);
            self.history = Arc::new(rows);
        }
    }

    /// Pin this accepted history while encoding a read outside a storage lock.
    /// Drop the pin after encoding: concurrent history mutation may copy on write.
    pub fn history_snapshot(&self) -> Arc<Vec<CanonicalMessage>> {
        Arc::clone(&self.history)
    }

    /// Change only the backing of accepted rows. Never expose mutable history
    /// (which would invalidate the identity indexes), or modify an older pin.
    pub fn evict_history(
        &mut self,
        pages: &proteus_contracts::model_standard::HistoryPages,
    ) -> std::io::Result<usize> {
        pages.evict(Arc::make_mut(&mut self.history).as_mut_slice())
    }

    /// Rows before this boundary already appeared in explicit history records.
    pub fn explicit_history_prefix_len(&self) -> usize {
        self.explicit_history_prefix_len
    }

    pub fn last_history_turn(&self) -> Option<TurnId> {
        self.history_turn
    }

    pub fn into_history(self) -> Vec<CanonicalMessage> {
        Arc::unwrap_or_clone(self.history)
    }

    pub fn committed_history(
        &self,
        thread_id: ThreadId,
        turn_id: TurnId,
    ) -> (Vec<CanonicalMessage>, usize) {
        (
            self.history.as_ref().clone(),
            self.committed_compactions(thread_id, turn_id),
        )
    }

    pub fn committed_compactions(&self, thread_id: ThreadId, turn_id: TurnId) -> usize {
        self.opened_turns
            .get(&turn_id)
            .filter(|turn| turn.root_thread_id == thread_id)
            .map(|turn| turn.history_compactions)
            .unwrap_or(0)
    }

    fn validate_part_id_stability(
        known_parts: &mut IndexMap<PartId, Arc<part_identity::PartIdentity>>,
        messages: &[CanonicalMessage],
    ) -> Result<()> {
        for message in messages {
            for part in &message.parts {
                if let Some(previous) = known_parts.get(&part.part_id) {
                    if !previous.matches(part) {
                        bail!(
                            "canonical part {} changed after it was recorded",
                            part.part_id
                        );
                    }
                } else {
                    known_parts.insert(
                        part.part_id,
                        Arc::new(part_identity::PartIdentity::new(part)),
                    );
                }
            }
        }
        Ok(())
    }

    fn require_execution_fact(&mut self, record: &JournalRecord) -> Result<ExecutionFactOwner> {
        let execution_id = required_execution_id(record)?;
        match (record.thread_id, record.turn_id) {
            (None, None) => {
                if let Some(turn_id) = self.execution_turns.get(&execution_id) {
                    bail!(
                        "execution {execution_id} is bound to turn {turn_id} and cannot emit detached facts"
                    );
                }
                self.detached_executions.insert(execution_id);
                Ok(ExecutionFactOwner {
                    execution_id,
                    thread_id: None,
                    turn_id: None,
                })
            }
            (Some(thread_id), Some(turn_id)) => {
                let Some(turn) = self.opened_turns.get(&turn_id) else {
                    bail!(
                        "journal record {} ({:?}) attributes execution {execution_id} to turn {turn_id} before it was opened",
                        record.record_id,
                        record.entry.kind()
                    );
                };
                if turn.execution_id != execution_id {
                    bail!(
                        "journal record {} ({:?}) maps turn {turn_id} to execution {execution_id}, expected {}",
                        record.record_id,
                        record.entry.kind(),
                        turn.execution_id
                    );
                }
                if self.settled_turns.contains(&turn_id) && turn.root_thread_id == thread_id {
                    bail!(
                        "journal record {} ({:?}) references settled root turn {turn_id}",
                        record.record_id,
                        record.entry.kind()
                    );
                }
                Ok(ExecutionFactOwner {
                    execution_id,
                    thread_id: Some(thread_id),
                    turn_id: Some(turn_id),
                })
            }
            _ => bail!(
                "journal record {} ({:?}) must provide both thread_id and turn_id for agent attribution, or neither for detached execution",
                record.record_id,
                record.entry.kind()
            ),
        }
    }

    fn require_root_turn(&self, record: &JournalRecord) -> Result<(TurnId, TurnLifecycle)> {
        let turn_id = required_turn_id(record)?;
        let Some(turn) = self.opened_turns.get(&turn_id) else {
            bail!("turn {turn_id} settled or mutated history before it was opened");
        };
        if Some(turn.root_thread_id) != record.thread_id {
            bail!("turn {turn_id} root lifecycle changed thread_id");
        }
        if self.settled_turns.contains(&turn_id) {
            bail!("turn {turn_id} was already settled");
        }
        Ok((turn_id, *turn))
    }
}

#[derive(Debug, Clone)]
pub struct JournalProjection {
    pub records: Vec<JournalRecord>,
    pub history: Vec<CanonicalMessage>,
    pub history_revision: u64,
    pub interrupted_turns: Vec<proteus_contracts::contracts::WorkflowHistoryInterruption>,
    pub interrupted_model_exchanges: Vec<ExchangeId>,
    pub interrupted_context_builds: Vec<uuid::Uuid>,
    pub unresolved_tool_calls: Vec<CallId>,
    pub unsettled_turns: Vec<TurnId>,
}

fn required_turn_id(record: &JournalRecord) -> Result<TurnId> {
    required_id(record, record.turn_id, "turn_id")
}

fn required_thread_id(record: &JournalRecord) -> Result<ThreadId> {
    required_id(record, record.thread_id, "thread_id")
}

fn required_execution_id(record: &JournalRecord) -> Result<ExecutionId> {
    required_id(record, record.execution_id, "execution_id")
}

fn required_id<T>(record: &JournalRecord, id: Option<T>, field: &'static str) -> Result<T> {
    id.ok_or_else(|| {
        anyhow::anyhow!(
            "journal record {} ({:?}) requires {field}",
            record.record_id,
            record.entry.kind()
        )
    })
}

fn reject_execution_id(record: &JournalRecord) -> Result<()> {
    if record.execution_id.is_some() {
        bail!(
            "journal record {} ({:?}) is a chat/session lifecycle fact and must not carry execution_id",
            record.record_id,
            record.entry.kind()
        );
    }
    Ok(())
}

fn validate_conversation_messages(messages: &[CanonicalMessage]) -> Result<()> {
    for message in messages {
        for part in &message.parts {
            if part.scope != PartScope::Conversation {
                bail!(
                    "history message {} contains non-conversation part {} with scope {:?}",
                    message.id,
                    part.part_id,
                    part.scope
                );
            }
        }
    }
    Ok(())
}
