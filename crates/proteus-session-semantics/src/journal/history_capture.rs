use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    sync::{Arc, OnceLock},
};

use anyhow::{Result, ensure};

use crate::{
    contracts::WorkflowToolResultBinding,
    domain::{MessageId, ToolCall, ToolResult},
    model_standard::CanonicalMessage,
};

/// An explicitly declared ordered result suffix. Completion order may differ
/// from call order; stable identities and insertion positions preserve both
/// ordinary workflow output and cold projection.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct HistoryCapture {
    base: usize,
    calls: Vec<(WorkflowToolResultBinding, bool)>,
    #[serde(skip)]
    lookup: OnceLock<Option<BindingLookup>>,
}

#[derive(Debug, Clone)]
struct BindingLookup {
    by_call: HashMap<String, usize>,
    // Fenwick tree over the settled flags; calls remains the order authority.
    settled: Vec<usize>,
}

impl BindingLookup {
    fn build(calls: &[(WorkflowToolResultBinding, bool)]) -> Option<Self> {
        let mut index = Self {
            by_call: HashMap::with_capacity(calls.len()),
            settled: vec![0; calls.len() + 1],
        };
        for (at, (binding, recorded)) in calls.iter().enumerate() {
            // An older decoded state is still handled by the former search if
            // the execution and history IDs disagree. Do not merge their roles.
            if binding.call_id != binding.execution_call.id {
                return None;
            }
            index.by_call.entry(binding.call_id.clone()).or_insert(at);
            let node = at + 1;
            index.settled[node] += usize::from(*recorded);
            let parent = node + (node & node.wrapping_neg());
            if parent < index.settled.len() {
                index.settled[parent] += index.settled[node];
            }
        }
        Some(index)
    }

    fn before(&self, mut end: usize) -> usize {
        let mut total = 0;
        while end != 0 {
            total += self.settled[end];
            end &= end - 1;
        }
        total
    }

    fn note_settled(&mut self, at: usize) {
        let mut node = at + 1;
        while node < self.settled.len() {
            self.settled[node] += 1;
            node += node & node.wrapping_neg();
        }
    }
}

enum ResultPositions {
    Single(Option<usize>),
    Pair([Option<usize>; 2]),
    Indexed(HashMap<MessageId, Option<usize>>),
}

impl ResultPositions {
    // Keep the already-agreeing prefix path out of the mismatch's index code.
    #[inline(never)]
    fn from_mismatch(proposed: &[CanonicalMessage], suffix: &[CanonicalMessage]) -> Self {
        match suffix {
            [message] => Self::Single(proposed.iter().position(|row| row.id == message.id)),
            // Leave older decoded records with repeated IDs on the exact generic path.
            [first, second] if first.id != second.id => {
                Self::Pair(two_result_positions(proposed, first.id, second.id))
            }
            _ => {
                let keys = if suffix.len() < proposed.len() {
                    suffix
                } else {
                    proposed
                };
                let mut positions: HashMap<_, _> =
                    keys.iter().map(|message| (message.id, None)).collect();
                for (index, message) in proposed.iter().enumerate() {
                    if let Some(slot) = positions.get_mut(&message.id) {
                        slot.get_or_insert(index);
                    }
                }
                Self::Indexed(positions)
            }
        }
    }

    fn find(&self, row: &CanonicalMessage, suffix: &[CanonicalMessage]) -> Option<usize> {
        match self {
            Self::Single(index) => *index,
            Self::Pair(indices) => indices[usize::from(row.id != suffix[0].id)],
            Self::Indexed(positions) => positions.get(&row.id).copied().flatten(),
        }
    }
}

// Two results can settle before the next checkpoint. Find each first
// match without hashing every proposal row, and stop when both are known.
fn two_result_positions(
    proposed: &[CanonicalMessage],
    first: MessageId,
    second: MessageId,
) -> [Option<usize>; 2] {
    let Some(index) = proposed
        .iter()
        .position(|row| row.id == first || row.id == second)
    else {
        return [None, None];
    };
    let remaining = |id| {
        proposed[index + 1..]
            .iter()
            .position(|row| row.id == id)
            .map(|position| index + 1 + position)
    };
    if proposed[index].id == first {
        [Some(index), remaining(second)]
    } else {
        [remaining(first), Some(index)]
    }
}

impl HistoryCapture {
    fn lookup(&self) -> Option<&BindingLookup> {
        const WIDE: usize = 128;
        if self.calls.len() < WIDE {
            return None;
        }
        self.lookup
            .get_or_init(|| BindingLookup::build(&self.calls))
            .as_ref()
    }

    pub fn contains_call(&self, call_id: &str) -> bool {
        if let Some(index) = self.lookup() {
            return index.by_call.contains_key(call_id);
        }
        self.calls
            .iter()
            .any(|(binding, _)| binding.call_id == call_id)
    }

    pub fn has_binding(&self, binding: &WorkflowToolResultBinding) -> bool {
        self.calls.iter().any(|(existing, _)| existing == binding)
    }

    /// Extend the model prefix while retaining the already committed result
    /// suffix. Only an identical binding may carry a result across checkpoints.
    /// This is shared by live history and cold journal projection.
    pub fn rebase(
        &self,
        current: &[CanonicalMessage],
        proposed: &[CanonicalMessage],
        bindings: &[WorkflowToolResultBinding],
        compacted: bool,
    ) -> Result<(Self, Vec<CanonicalMessage>)> {
        self.rebase_proposal(current, Cow::Borrowed(proposed), bindings, compacted)
    }

    /// A checkpoint delta has already assembled a private proposal. Reuse
    /// that buffer after the same checks as a borrowed full checkpoint.
    pub(super) fn rebase_proposal(
        &self,
        current: &[CanonicalMessage],
        proposed: Cow<'_, [CanonicalMessage]>,
        bindings: &[WorkflowToolResultBinding],
        compacted: bool,
    ) -> Result<(Self, Vec<CanonicalMessage>)> {
        let mut next = Self::new(&proposed, bindings)?;
        // new() has already rejected duplicate call IDs. Borrow this checkpoint's
        // bindings only; the ordered calls vector remains the result authority.
        let bindings_by_call = bindings
            .iter()
            .map(|binding| (binding.call_id.as_str(), binding))
            .collect::<HashMap<_, _>>();
        self.validate_reused_bindings(&bindings_by_call)?;
        if compacted {
            return Ok((next, proposed.into_owned()));
        }
        // A completed tool can make the proposed suffix differ after a very
        // long equal prefix. Keep the first mismatch instead of comparing
        // that immutable prefix again when checking whether the result can carry.
        let first_difference = if let Some(prefix) = proposed.get(..current.len()) {
            let Some(index) = prefix
                .iter()
                .zip(current)
                .position(|(next, old)| next != old)
            else {
                return Ok((next, proposed.into_owned()));
            };
            Some(index)
        } else {
            None
        };
        let recorded = self.calls.iter().filter(|(_, recorded)| *recorded).count();
        ensure!(
            self.base + recorded == current.len()
                && first_difference.map_or_else(
                    || proposed.starts_with(&current[..self.base]),
                    |index| index >= self.base,
                ),
            "checkpoint discarded committed history without a new compaction"
        );
        // Only recorded results can carry across the checkpoint. A small
        // suffix needs just the first match for each ID, not an index.
        let suffix = &current[self.base..];
        let positions = ResultPositions::from_mismatch(&proposed, suffix);
        let accepted = |message: &CanonicalMessage| positions.find(message, suffix);
        // Reserve space before copying the prefix: one pending result should
        // not double the retained capacity of the entire conversation.
        let carry = suffix
            .iter()
            .filter(|message| accepted(message).is_none())
            .count();
        // Carried results are inserted strictly after the proposal. Its
        // indices remain stable even if reserving the suffix moves the Vec.
        let mut history = match proposed {
            Cow::Borrowed(rows) => {
                let mut history = Vec::with_capacity(rows.len() + carry);
                history.extend_from_slice(rows);
                history
            }
            Cow::Owned(mut rows) => {
                rows.reserve_exact(carry);
                rows
            }
        };
        for ((binding, _), message) in self
            .calls
            .iter()
            .filter(|(_, recorded)| *recorded)
            .zip(suffix)
        {
            // An earlier ACK can already have delivered some results to the
            // workflow while other calls settle before this checkpoint. Those
            // acknowledged messages are now part of the proposed prefix; only
            // the still-pending suffix needs to be carried over. Keep exact
            // canonical identities and payloads rather than synthesizing them.
            if let Some(accepted) = accepted(message) {
                ensure!(
                    &history[accepted] == message,
                    "checkpoint changed a committed tool result"
                );
                continue;
            }
            ensure!(
                bindings_by_call
                    .get(binding.call_id.as_str())
                    .is_some_and(|existing| *existing == binding),
                "checkpoint discarded a committed tool result"
            );
            binding
                .with_message_result(message, |result| -> Result<()> {
                    // Preserve equality to the result previously cloned for
                    // this check, including any non-reflexive result fields.
                    ensure!(
                        PartialEq::eq(result, result),
                        "checkpoint result suffix was changed"
                    );
                    if result.call_id == binding.call_id {
                        // The exact committed row already has the right
                        // reserved identities and payload; share its page.
                        next.record_message_at(&mut history, &result.call_id, |_| message.clone())?;
                    } else {
                        // Preserve ordinary lookup for a mismatched raw call ID.
                        next.record(&mut history, result)?;
                    }
                    Ok(())
                })
                .ok_or_else(|| anyhow::anyhow!("checkpoint result suffix was changed"))??;
        }
        Ok((next, history))
    }

    /// Rebase on a proven extension without copying the accepted prefix.
    pub(super) fn rebase_extension(
        &self,
        history: &[CanonicalMessage],
        appended: &[CanonicalMessage],
        bindings: &[WorkflowToolResultBinding],
    ) -> Result<Self> {
        let next = Self::new_with_extension(history, appended, bindings)?;
        let bindings_by_call = bindings
            .iter()
            .map(|binding| (binding.call_id.as_str(), binding))
            .collect();
        self.validate_reused_bindings(&bindings_by_call)?;
        Ok(next)
    }

    fn validate_reused_bindings(
        &self,
        bindings: &HashMap<&str, &WorkflowToolResultBinding>,
    ) -> Result<()> {
        for (binding, _) in &self.calls {
            if let Some(reused) = bindings.get(binding.call_id.as_str()) {
                ensure!(
                    *reused == binding,
                    "checkpoint changed a pending tool result binding"
                );
            }
        }
        Ok(())
    }

    pub fn new(
        history: &[CanonicalMessage],
        bindings: &[WorkflowToolResultBinding],
    ) -> Result<Self> {
        Self::new_with_extension(history, &[], bindings)
    }

    fn new_with_extension(
        history: &[CanonicalMessage],
        appended: &[CanonicalMessage],
        bindings: &[WorkflowToolResultBinding],
    ) -> Result<Self> {
        let base = history.len() + appended.len();
        if bindings.is_empty() {
            return Ok(Self {
                base,
                calls: Vec::new(),
                lookup: OnceLock::new(),
            });
        }
        if let [binding] = bindings {
            return Self::new_small(history, appended, base, [binding]);
        }
        if let [first, second] = bindings {
            return Self::new_small(history, appended, base, [first, second]);
        }
        // Only reserved identities and calls from this checkpoint can affect its
        // validation. Do not build an index of every message and part in the chat.
        let mut message_ids: HashSet<_> = bindings.iter().map(|b| b.message_id).collect();
        let mut part_ids: HashSet<_> = bindings.iter().map(|b| b.part_id).collect();
        let mut pending: HashMap<_, _> = bindings
            .iter()
            .map(|b| (b.call_id.as_str(), (0u8, false)))
            .collect();
        for message in history.iter().chain(appended) {
            message_ids.remove(&message.id);
            message.parts.for_each_binding(|part_id, call, result| {
                part_ids.remove(&part_id);
                if let Some((count, _)) = call.and_then(|id| pending.get_mut(id)) {
                    *count = count.saturating_add(1);
                }
                if let Some((_, recorded)) = result.and_then(|id| pending.get_mut(id)) {
                    *recorded = true;
                }
            });
        }
        let mut calls = Vec::new();
        for binding in bindings {
            Self::validate_execution_id(binding)?;
            let (count, recorded) = pending.remove(binding.call_id.as_str()).ok_or_else(|| {
                anyhow::anyhow!("duplicate checkpoint tool binding {}", binding.call_id)
            })?;
            Self::validate_history_binding(
                binding,
                message_ids.remove(&binding.message_id) && part_ids.remove(&binding.part_id),
                count,
                recorded,
            )?;
            calls.push((binding.clone(), false));
        }
        Ok(Self {
            base,
            calls,
            lookup: OnceLock::new(),
        })
    }

    fn new_small<const N: usize>(
        history: &[CanonicalMessage],
        appended: &[CanonicalMessage],
        base: usize,
        bindings: [&WorkflowToolResultBinding; N],
    ) -> Result<Self> {
        if N == 1 {
            Self::validate_execution_id(bindings[0])?;
        }
        let ids = bindings.map(|binding| Some(binding.call_id.as_str()));
        let mut unique = [true; N];
        let mut count = [0u8; N];
        let mut recorded = [false; N];
        // Ordinary one- and two-tool checkpoints need no hash probes on
        // unrelated old rows. Read the same bindings without loading cold bodies.
        for message in history.iter().chain(appended) {
            for index in 0..N {
                unique[index] &= message.id != bindings[index].message_id;
            }
            message.parts.for_each_binding(|part, call, result| {
                for index in 0..N {
                    unique[index] &= part != bindings[index].part_id;
                    count[index] = count[index].saturating_add(u8::from(call == ids[index]));
                    recorded[index] |= result == ids[index];
                }
            });
        }
        for (index, binding) in bindings.iter().enumerate() {
            if N != 1 {
                // The indexed path checks the execution id, duplicate call id,
                // then the reserved identities and history in declaration order.
                Self::validate_execution_id(binding)?;
                ensure!(
                    !ids[..index].contains(&ids[index]),
                    "duplicate checkpoint tool binding {}",
                    binding.call_id
                );
                unique[index] &= bindings[..index].iter().all(|old| {
                    old.message_id != binding.message_id && old.part_id != binding.part_id
                });
            }
            Self::validate_history_binding(binding, unique[index], count[index], recorded[index])?;
        }
        Ok(Self {
            base,
            calls: bindings
                .into_iter()
                .map(|binding| (binding.clone(), false))
                .collect(),
            lookup: OnceLock::new(),
        })
    }

    fn validate_execution_id(binding: &WorkflowToolResultBinding) -> Result<()> {
        ensure!(
            binding.execution_call.id == binding.call_id,
            "checkpoint execution call id disagrees with history binding"
        );
        Ok(())
    }

    fn validate_history_binding(
        binding: &WorkflowToolResultBinding,
        unique: bool,
        count: u8,
        recorded: bool,
    ) -> Result<()> {
        ensure!(unique, "checkpoint result identities are not unique");
        ensure!(
            count != 0,
            "checkpoint binding {} has no history call",
            binding.call_id
        );
        ensure!(count == 1, "checkpoint binding has ambiguous history call");
        ensure!(!recorded, "checkpoint binding already has a history result");
        Ok(())
    }

    pub fn validate_call(&self, call: &ToolCall) -> Result<()> {
        let binding = match self.lookup() {
            Some(index) => index
                .by_call
                .get(call.id.as_str())
                .map(|at| &self.calls[*at]),
            None => self
                .calls
                .iter()
                .find(|(binding, _)| binding.execution_call.id == call.id),
        };
        if let Some((binding, _)) = binding {
            ensure!(
                call == &binding.execution_call,
                "executed tool call disagrees with checkpoint execution binding"
            );
        }
        Ok(())
    }

    pub fn record(
        &mut self,
        history: &mut Vec<CanonicalMessage>,
        result: &ToolResult,
    ) -> Result<bool> {
        self.record_at(history, result).map(|index| index.is_some())
    }

    /// Insert exactly one message without changing the retained prefix/suffix.
    /// The index identifies the only new payload that projection must validate.
    pub fn record_at(
        &mut self,
        history: &mut Vec<CanonicalMessage>,
        result: &ToolResult,
    ) -> Result<Option<usize>> {
        self.record_message_at(history, &result.call_id, |binding| {
            binding.message(result.clone())
        })
    }

    fn record_message_at(
        &mut self,
        history: &mut Vec<CanonicalMessage>,
        call_id: &str,
        message: impl FnOnce(&WorkflowToolResultBinding) -> CanonicalMessage,
    ) -> Result<Option<usize>> {
        let Some(slot) = self.result_slot(call_id) else {
            return Ok(None);
        };
        self.insert_message_at(history, slot, message).map(Some)
    }

    pub(super) fn record_shared(
        capture: &mut Arc<Self>,
        history: &mut Arc<Vec<CanonicalMessage>>,
        result: &ToolResult,
    ) -> Result<Option<usize>> {
        // Borrow first: a result without a binding must not copy the history
        // or the binding list. The chosen slot is preserved by copy-on-write.
        let Some(slot) = capture.result_slot(&result.call_id) else {
            return Ok(None);
        };
        Arc::make_mut(capture)
            .insert_message_at(Arc::make_mut(history), slot, |binding| {
                binding.message(result.clone())
            })
            .map(Some)
    }

    fn result_slot(&self, call_id: &str) -> Option<(usize, usize)> {
        if let Some(index) = self.lookup() {
            let at = *index.by_call.get(call_id)?;
            return Some((at, index.before(at)));
        }
        let mut offset = 0;
        for (index, (binding, recorded)) in self.calls.iter().enumerate() {
            if binding.call_id == call_id {
                return Some((index, offset));
            }
            offset += usize::from(*recorded);
        }
        None
    }

    fn insert_message_at(
        &mut self,
        history: &mut Vec<CanonicalMessage>,
        (index, offset): (usize, usize),
        message: impl FnOnce(&WorkflowToolResultBinding) -> CanonicalMessage,
    ) -> Result<usize> {
        let (binding, recorded) = &self.calls[index];
        ensure!(!*recorded, "checkpoint received a duplicate tool result");
        ensure!(
            self.base + offset <= history.len(),
            "checkpoint history suffix was lost"
        );
        let position = self.base + offset;
        if history.len() == history.capacity() {
            // A result can arrive after rebase or an unrelated append. Count
            // pending bindings, not rows, and keep normal growth for large batches.
            let pending = self
                .calls
                .iter()
                .filter(|(_, done)| !*done)
                .take(history.len())
                .count();
            if pending < history.len() {
                // Leave one slot for the following assistant message.
                history.reserve_exact(pending + 1);
            }
        }
        history.insert(position, message(binding));
        self.calls[index].1 = true;
        if let Some(Some(lookup)) = self.lookup.get_mut() {
            lookup.note_settled(index);
        }
        Ok(position)
    }
}

#[cfg(test)]
mod tests;
