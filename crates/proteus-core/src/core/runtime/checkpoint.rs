use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use anyhow::{Result, ensure};
use async_trait::async_trait;
use tokio::sync::Mutex;

use crate::{
    contracts::{
        ExecutionAttribution, ToolExecutionRecorder, WorkflowCheckpointAck,
        WorkflowHistoryCheckpoint, WorkflowHistoryRecorder, WorkflowHistoryUpdate,
    },
    core::{HistoryMutationKind, SessionStore, session_journal::history_capture::HistoryCapture},
    domain::{ToolCall, ToolCallResolution, ToolResult},
    model_standard::CanonicalMessage,
};

use super::{
    history::prepare_progress,
    steering::{SteeringModel, weave_deliveries_into_failed_history, weave_deliveries_into_output},
};

fn in_memory_history_changed(history: &[CanonicalMessage], inserted: bool) -> bool {
    // Capture only inserts. Without an insertion, preserve comparison with an
    // equal-value clone, including non-reflexive scores in typed history.
    inserted || history.iter().any(|message| !message.eq(message))
}

// Capture and cumulative report cursor advance at the same checkpoint.
#[derive(Default)]
pub(super) struct CheckpointState {
    capture: HistoryCapture,
    recorded_compactions: usize,
    has_bindings: bool,
    // A result persisted by capture after this boundary still needs to appear
    // in an explicit history record for transcript replay.
    explicit_prefix_len: Option<usize>,
    // Only a durable ACK with no carried suffix can certify an exact repeat.
    acknowledged_bindings: Option<(u64, String)>,
}

impl CheckpointState {
    fn record_result(
        &mut self,
        history: &mut Arc<Vec<CanonicalMessage>>,
        result: &ToolResult,
    ) -> Result<bool> {
        // Unbound calls do not insert a row. Avoid copying a shared opening
        // history for the common no-binding case.
        if Arc::strong_count(history) != 1 && !self.capture.contains_call(&result.call_id) {
            return Ok(false);
        }
        self.capture.record(Arc::make_mut(history), result)
    }

    pub(super) fn at_turn_open(explicit_prefix_len: Option<usize>) -> Self {
        Self {
            explicit_prefix_len,
            ..Self::default()
        }
    }
}

/// Raw effects wait for a transformed final, or are replayed in their
/// original arrival order if the turn ends without one.
#[derive(Default)]
pub(super) struct PendingEffects {
    small: Vec<ToolResult>,
    next: usize,
    latest: HashMap<String, usize>,
    ordered: BTreeMap<usize, (ToolResult, Option<usize>)>,
}

impl PendingEffects {
    fn is_empty(&self) -> bool {
        self.small.is_empty() && self.ordered.is_empty()
    }

    fn push(&mut self, result: &ToolResult) {
        // Avoid an index for the usual one or two simultaneous hooks.
        const SMALL: usize = 32;
        if self.ordered.is_empty() && self.small.len() < SMALL {
            self.small.push(result.clone());
            return;
        }
        for effect in std::mem::take(&mut self.small) {
            self.push_indexed(effect);
        }
        self.push_indexed(result.clone());
    }

    fn push_indexed(&mut self, result: ToolResult) {
        let index = self.next;
        self.next = self.next.checked_add(1).expect("tool effect sequence");
        // Repeated effects for the same call only advance the existing link.
        let previous = if let Some(latest) = self.latest.get_mut(&result.call_id) {
            Some(std::mem::replace(latest, index))
        } else {
            self.latest.insert(result.call_id.clone(), index);
            None
        };
        self.ordered.insert(index, (result, previous));
    }

    fn finish(&mut self, call_id: &str) {
        if self.ordered.is_empty() {
            self.small.retain(|effect| effect.call_id != call_id);
            return;
        }
        let mut next = self.latest.remove(call_id);
        while let Some(index) = next {
            let (_, previous) = self
                .ordered
                .remove(&index)
                .expect("linked pending tool effect");
            next = previous;
        }
    }

    fn drain(&mut self) -> impl Iterator<Item = ToolResult> + use<> {
        self.latest.clear();
        self.next = 0;
        std::mem::take(&mut self.small).into_iter().chain(
            std::mem::take(&mut self.ordered)
                .into_values()
                .map(|(effect, _)| effect),
        )
    }
}

/// Per-invocation binding. The same object records tool facts and explicit
/// workflow checkpoints; neither module identity nor component location matters.
pub(super) struct TurnHistoryRecorder {
    pub(super) attribution: ExecutionAttribution,
    pub(super) store: Option<SessionStore>,
    pub(super) history: super::ResidentHistory,
    pub(super) pages: super::residency::SessionPages,
    pub(super) revision: Arc<std::sync::atomic::AtomicU64>,
    pub(super) model_context: Arc<Mutex<crate::core::model_context::ModelContextState>>,
    pub(super) interrupted_turns: Arc<Mutex<Vec<crate::contracts::WorkflowHistoryInterruption>>>,
    pub(super) initial_history: Arc<Vec<CanonicalMessage>>,
    pub(super) current_user: CanonicalMessage,
    pub(super) steering: Option<SteeringModel>,
    pub(super) tools: Arc<dyn ToolExecutionRecorder>,
    pub(super) recorded: Mutex<CheckpointState>,
    /// The journal admits requests durably when present. In-memory turns retain
    /// the same identity guard independently of compacted history checkpoints.
    pub(super) admitted_calls: Option<Mutex<std::collections::HashSet<String>>>,
    pub(super) recorded_changed_compactions: std::sync::atomic::AtomicUsize,
    pub(super) pending_effects: Mutex<PendingEffects>,
}

impl TurnHistoryRecorder {
    pub(super) fn validate_accepted_preparations(
        &self,
        reports: &[crate::domain::HistoryCompactionReport],
    ) -> Result<()> {
        ensure!(
            reports.iter().filter(|report| report.changed).count()
                >= self
                    .recorded_changed_compactions
                    .load(std::sync::atomic::Ordering::SeqCst),
            "workflow discarded a committed context preparation"
        );
        Ok(())
    }

    // Observe only already delivered input: review must not admit queued messages.
    pub(super) async fn normalize_candidate(
        &self,
        output: &mut crate::contracts::WorkflowOutput,
    ) -> Result<()> {
        let deliveries = SteeringModel::delivery_records(self.steering.as_ref()).await;
        self.validate_accepted_preparations(&output.compactions)?;
        weave_deliveries_into_output(output, &deliveries)?;
        Ok(())
    }

    pub(super) async fn settle_in_memory_effects(&self) -> Result<()> {
        if self.store.is_some() {
            return Ok(());
        }
        let mut state = self.recorded.lock().await;
        let mut effects = self.pending_effects.lock().await;
        if effects.is_empty() {
            return Ok(());
        }
        let mut history = self.history.lock().await;
        let mut inserted = false;
        for result in effects.drain() {
            inserted |= state.record_result(&mut history, &result)?;
        }
        if in_memory_history_changed(&history, inserted) {
            self.revision
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        Ok(())
    }

    // BeforeStop only waits for the commit, not a second owned transcript.
    pub(super) async fn commit_review(&self, history: WorkflowHistoryUpdate) -> Result<()> {
        self.commit(
            WorkflowHistoryCheckpoint {
                history,
                tool_results: vec![],
                preparation_target: None,
            },
            |_, _, _, _| (),
        )
        .await
    }

    async fn commit<T>(
        &self,
        mut checkpoint: WorkflowHistoryCheckpoint,
        committed: impl FnOnce(
            WorkflowHistoryUpdate,
            Option<Vec<CanonicalMessage>>,
            &[CanonicalMessage],
            u64,
        ) -> T
        + Send,
    ) -> Result<T> {
        let allowed = {
            let deliveries = SteeringModel::delivery_records(self.steering.as_ref()).await;
            weave_deliveries_into_failed_history(&mut checkpoint.history, &deliveries)?
        };
        let progress = checkpoint.history;
        let prepared = prepare_progress(
            &self.initial_history,
            &self.current_user,
            &progress,
            &allowed,
        )?;
        let mut state = self.recorded.lock().await;
        let mut history = self.history.lock().await;
        let current_revision = match &self.store {
            Some(store) => store.history_revision().await?,
            None => self.revision.load(std::sync::atomic::Ordering::SeqCst),
        };
        if let Some(target) = &checkpoint.preparation_target {
            ensure!(
                target.execution_id == self.attribution.execution_id
                    && target.revision == current_revision,
                "stale context preparation target"
            );
        }
        ensure!(
            progress.compactions.len() >= state.recorded_compactions,
            "checkpoint discarded previously reported compactions"
        );
        let compaction = prepared.latest_since(state.recorded_compactions);
        let (next_capture, mut next_history) = state.capture.rebase(
            &history,
            &prepared.final_messages,
            &checkpoint.tool_results,
            compaction.is_some(),
        )?;
        // Steering has already been woven in and rebase has validated the
        // proposal. A terminal repeat must not write a second full snapshot.
        let bindings = if self.store.is_some()
            && compaction.is_none()
            && checkpoint.preparation_target.is_none()
            && next_history == prepared.final_messages
        {
            Some(crate::digest_hex::json_sha256_hex(
                &checkpoint.tool_results,
            )?)
        } else {
            None
        };
        let repeated = state
            .acknowledged_bindings
            .as_ref()
            .is_some_and(|(revision, digest)| {
                *revision == current_revision
                    && bindings.as_ref() == Some(digest)
                    && **history == prepared.final_messages
            });
        // A plain extension needs no rebase in storage. Binding changes must
        // still reach the durable capture, even after the last result landed.
        let has_bindings = !checkpoint.tool_results.is_empty();
        let suffix = if self.store.is_some()
            && !has_bindings
            && !state.has_bindings
            && compaction.is_none()
            && checkpoint.preparation_target.is_none()
            && progress.history_replacement.is_none()
            && current_revision == self.revision.load(std::sync::atomic::Ordering::SeqCst)
            && history.len() >= 32
            && prepared.final_messages.len() > history.len()
        {
            prepared.final_messages.strip_prefix(history.as_slice())
        } else {
            None
        };
        let explicit_prefix_len =
            if repeated || (suffix.is_some() && state.explicit_prefix_len != Some(history.len())) {
                state.explicit_prefix_len
            } else {
                self.store
                    .is_some()
                    .then_some(prepared.final_messages.len())
            };
        let prepared_ack = if repeated {
            Some(prepared.final_messages)
        } else if let Some(store) = &self.store {
            let agent = self.attribution.agent.expect("root turn attribution");
            if let Some(suffix) = suffix {
                store
                    .append_checkpoint_suffix(
                        agent.thread_id,
                        agent.turn_id,
                        current_revision,
                        suffix,
                    )
                    .await?;
                Some(prepared.final_messages)
            } else if (has_bindings
                || state.has_bindings
                || checkpoint.preparation_target.is_some())
                && compaction.is_none()
                && let Some(prefix_len) = state.explicit_prefix_len
                && prefix_len != 0
                && let Some(prefix) = history.get(..prefix_len)
                && let Some(tail) = prepared.final_messages.strip_prefix(prefix)
                && store.service.supports_checkpoint_suffix()
                && let Some(mutation) = if tail.starts_with(&history[prefix_len..]) {
                    Some(HistoryMutationKind::CheckpointSuffix { prefix_len })
                } else if state.has_bindings && store.service.supports_checkpoint_rebase() {
                    // A fast tool finished while the model was still emitting calls.
                    // rebase() above verified the same immutable prefix and bindings.
                    Some(HistoryMutationKind::CheckpointRebase { prefix_len })
                } else {
                    None
                }
            {
                store
                    .checkpoint_history_suffix(
                        agent.thread_id,
                        agent.turn_id,
                        current_revision,
                        mutation,
                        tail,
                        checkpoint.tool_results,
                    )
                    .await?;
                // ACK the canonical order, including any result not yet drained
                // by the workflow. The proposed rows alone would lose that result.
                Some(prepared.final_messages).filter(|rows| rows.len() == next_history.len())
            } else {
                store
                    .checkpoint_history(
                        agent.thread_id,
                        agent.turn_id,
                        prepared.final_messages,
                        compaction.cloned(),
                        checkpoint.tool_results,
                    )
                    .await?;
                None
            }
        } else {
            // Rebase preserves the proposed prefix and can only append carried
            // tool results. Without a store, reuse the prefix for an exact ACK.
            Some(prepared.final_messages).filter(|rows| rows.len() == next_history.len())
        };
        if compaction.is_some() {
            self.model_context.lock().await.compacted_to(&next_history);
            self.interrupted_turns.lock().await.clear();
        }
        let revision = match &self.store {
            Some(store) => store.history_revision().await?,
            None => {
                if **history != next_history {
                    current_revision.saturating_add(1)
                } else {
                    current_revision
                }
            }
        };
        self.revision
            .store(revision, std::sync::atomic::Ordering::SeqCst);
        if compaction.is_some() {
            self.pages.rotate();
        } else {
            // Cumulative updates can carry the same tool output hundreds of
            // times. Retain the verified cold owner instead of re-spooling it.
            for (prev, next) in history.iter().zip(&mut next_history) {
                if prev.parts.is_cold() && !next.parts.is_cold() && prev == next {
                    next.parts = prev.parts.clone();
                }
            }
        }
        self.pages.cool(&mut next_history);
        *history = Arc::new(next_history);
        *state = CheckpointState {
            capture: next_capture,
            has_bindings,
            explicit_prefix_len,
            acknowledged_bindings: bindings.map(|digest| (revision, digest)),
            recorded_compactions: progress.compactions.len(),
        };
        self.recorded_changed_compactions
            .store(prepared.changed_count, std::sync::atomic::Ordering::SeqCst);
        Ok(committed(progress, prepared_ack, &history, revision))
    }
}

#[async_trait]
impl WorkflowHistoryRecorder for TurnHistoryRecorder {
    async fn checkpoint(
        &self,
        checkpoint: WorkflowHistoryCheckpoint,
    ) -> Result<WorkflowCheckpointAck> {
        self.commit(checkpoint, |history, prepared, current, revision| {
            WorkflowCheckpointAck {
                history,
                messages: prepared.unwrap_or_else(|| current.to_vec()),
                revision: Some(revision),
            }
        })
        .await
    }

    async fn checkpoint_rows(
        &self,
        prefix: crate::contracts::WorkflowCheckpointPrefix,
    ) -> Result<Vec<CanonicalMessage>> {
        // A parallel tool may already have extended the live result suffix.
        // Borrow the recorded pages; never fault in a body just for its digest.
        let history = self.history.lock().await;
        let rows = history
            .get(self.initial_history.len()..)
            .unwrap_or_default();
        ensure!(
            prefix.matches(rows),
            "checkpoint prefix no longer matches committed history"
        );
        Ok(rows[..prefix.rows].to_vec())
    }

    async fn checkpoint_append(
        &self,
        prefix: Option<crate::contracts::WorkflowCheckpointPrefix>,
        mut checkpoint: WorkflowHistoryCheckpoint,
    ) -> Result<(WorkflowCheckpointAck, bool)> {
        ensure!(
            checkpoint.history.history_replacement.is_none(),
            "checkpoint append cannot replace history"
        );
        if let Some(prefix) = prefix {
            let mut rows = self.checkpoint_rows(prefix).await?;
            rows.reserve_exact(checkpoint.history.new_messages.len());
            rows.append(&mut checkpoint.history.new_messages);
            checkpoint.history.new_messages = rows;
        }
        // CAS, steering, result bindings and journal durability are all still
        // checked by the normal recorder, including after a racing commit.
        Ok((self.checkpoint(checkpoint).await?, true))
    }
}

#[async_trait]
impl ToolExecutionRecorder for TurnHistoryRecorder {
    async fn subagent_session_bound(
        &self,
        attribution: ExecutionAttribution,
        binding: &crate::domain::SubagentSessionBinding,
    ) -> Result<()> {
        self.tools
            .subagent_session_bound(attribution, binding)
            .await
    }

    async fn tool_effect_recorded(
        &self,
        attribution: ExecutionAttribution,
        result: &ToolResult,
    ) -> Result<()> {
        self.tools.tool_effect_recorded(attribution, result).await?;
        if self.store.is_none() && attribution == self.attribution {
            self.pending_effects.lock().await.push(result);
        }
        Ok(())
    }

    async fn tool_call_requested(
        &self,
        attribution: ExecutionAttribution,
        owner: crate::contracts::OperationOwner,
        call: &ToolCall,
    ) -> Result<()> {
        if attribution == self.attribution && owner == crate::contracts::OperationOwner::Workflow {
            self.recorded.lock().await.capture.validate_call(call)?;
        }
        if let Some(admitted_calls) = &self.admitted_calls {
            ensure!(
                admitted_calls.lock().await.insert(call.id.clone()),
                "tool call {} was requested more than once",
                call.id
            );
        }
        self.tools
            .tool_call_requested(attribution, owner, call)
            .await
    }

    async fn tool_call_resolved(
        &self,
        attribution: ExecutionAttribution,
        call: &ToolCall,
        resolution: &ToolCallResolution,
    ) -> Result<()> {
        self.tools
            .tool_call_resolved(attribution, call, resolution)
            .await
    }

    async fn tool_approval_requested(
        &self,
        attribution: ExecutionAttribution,
        call: &ToolCall,
        reason: &str,
    ) -> Result<()> {
        self.tools
            .tool_approval_requested(attribution, call, reason)
            .await
    }

    async fn tool_result_recorded(
        &self,
        attribution: ExecutionAttribution,
        result: &ToolResult,
    ) -> Result<()> {
        let mut state = self.recorded.lock().await;
        self.tools.tool_result_recorded(attribution, result).await?;
        if attribution == self.attribution {
            let mut effects = self.pending_effects.lock().await;
            let mut history = self.history.lock().await;
            let inserted = state.record_result(&mut history, result)?;
            if self.store.is_none() && in_memory_history_changed(&history, inserted) {
                self.revision
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            // No cancellation point between accepting final and retiring raw.
            effects.finish(&result.call_id);
        }
        Ok(())
    }
}

#[cfg(test)]
mod pending_effect_tests {
    use super::*;

    #[test]
    fn final_tool_result_retires_all_matching_raw_effects_without_reordering_other_calls() {
        let mut effects = PendingEffects::default();
        for (id, output) in [
            ("first", "a"),
            ("second", "b"),
            ("first", "c"),
            ("settled", "raw"),
            ("second", "d"),
            ("settled", "again"),
        ] {
            effects.push(&ToolResult::ok(id.into(), output));
        }
        effects.finish("missing");
        effects.finish("settled");
        effects.finish("settled");
        let raw: Vec<_> = effects
            .drain()
            .map(|result| (result.call_id, result.output))
            .collect();
        assert_eq!(
            raw.iter()
                .map(|(id, output)| (id.as_str(), output.as_str()))
                .collect::<Vec<_>>(),
            [
                ("first", "a"),
                ("second", "b"),
                ("first", "c"),
                ("second", "d")
            ]
        );
        assert!(effects.is_empty());
        effects.push(&ToolResult::ok("old id".into(), "new checkpoint"));
        assert_eq!(effects.drain().next().unwrap().output, "new checkpoint");
    }
}
