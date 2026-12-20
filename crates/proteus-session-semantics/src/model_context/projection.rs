//! Incremental context facts from committed journal records; no message payloads retained.
use std::collections::{HashMap, hash_map::Entry};

use super::ModelContextState;
use crate::{
    contracts::ModelContextObservation,
    domain::{ExecutionId, ThreadId, TurnId},
    journal::{HistoryMutationKind, JournalEntry, JournalRecord, ModelResponseOutcome},
};

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct ModelContextProjection {
    pub(super) context: ModelContextState,
    root_executions: HashMap<TurnId, (ThreadId, ExecutionId)>,
    before_latest_turn: Option<(TurnId, Vec<ModelContextObservation>)>,
    omit_turn_snapshots: bool,
}

impl ModelContextProjection {
    /// Project the current facts without retaining the prior state of each turn.
    /// Use only when the caller never queries before_turn; lineage filtering
    /// and the current observations are the same as in default mode.
    pub fn current_only() -> Self {
        Self {
            omit_turn_snapshots: true,
            ..Self::default()
        }
    }

    pub fn steps_for(
        &self,
        rows: &[crate::model_standard::CanonicalMessage],
    ) -> Option<crate::contracts::ModelSteps> {
        self.context.steps_for(rows)
    }

    pub fn snapshot(&self) -> Vec<ModelContextObservation> {
        self.context.snapshot()
    }

    /// Finish an owned fold without duplicating the observation buffer.
    pub fn into_snapshot(mut self) -> Vec<ModelContextObservation> {
        let observations = std::mem::take(&mut self.context.observations);
        drop(self);
        observations.into_boxed_slice().into_vec()
    }

    pub fn before_turn(&self, turn: TurnId) -> Option<Vec<ModelContextObservation>> {
        self.before_latest_turn
            .as_ref()
            .filter(|(id, _)| *id == turn)
            .map(|(_, observations)| observations.clone())
    }

    /// Model requests and their outcomes must belong to the same root turn lineage.
    fn is_root_exchange(&self, record: &JournalRecord) -> bool {
        let (Some(turn), Some(thread), Some(execution)) =
            (record.turn_id, record.thread_id, record.execution_id)
        else {
            return false;
        };
        self.root_executions.get(&turn) == Some(&(thread, execution))
    }

    /// Called only after journal validation and durable commit, or during replay.
    pub fn apply(&mut self, record: &JournalRecord) {
        match &record.entry {
            JournalEntry::TurnOpened(_) => {
                if !self.omit_turn_snapshots
                    && let Some(turn) = record.turn_id
                {
                    self.before_latest_turn = Some((turn, self.context.snapshot()));
                }
                if let (Some(turn), Some(thread), Some(execution)) =
                    (record.turn_id, record.thread_id, record.execution_id)
                {
                    self.root_executions.insert(turn, (thread, execution));
                }
            }
            JournalEntry::TurnSettled(_) if record.execution_id.is_none() => {
                // Validation rejects later root exchanges for this turn.
                // Child threads may finish later, but never contribute facts.
                if let Some((turn, thread)) = record.turn_id.zip(record.thread_id)
                    && let Entry::Occupied(root) = self.root_executions.entry(turn)
                    && root.get().0 == thread
                {
                    root.remove();
                    // Concurrent roots can still receive responses. Legacy
                    // checkpoints may also retain older roots, so wait for
                    // proof that no root can finish a pending exchange.
                    if self.root_executions.is_empty() {
                        // Reuse small tables between turns. A burst of
                        // cancellations must not pin their peak capacity.
                        const REUSE_LIMIT: usize = 64;
                        if self.context.requests.capacity() > REUSE_LIMIT {
                            self.context.requests = HashMap::new();
                        } else {
                            self.context.requests.clear();
                        }
                        if self.root_executions.capacity() > REUSE_LIMIT {
                            self.root_executions = HashMap::new();
                        }
                    }
                }
            }
            JournalEntry::HistoryMutated(mutation) => {
                if mutation
                    .compaction
                    .as_ref()
                    .is_some_and(|report| report.changed)
                {
                    if mutation.mutation.is_full_history() {
                        self.context.compacted_to(&mutation.messages);
                    } else {
                        self.context.compacted();
                    }
                } else if mutation.mutation == HistoryMutationKind::Replace {
                    self.context = ModelContextState::default();
                }
            }
            JournalEntry::ModelRequestRecorded(request) if self.is_root_exchange(record) => {
                self.context
                    .request(request.exchange_id, request.origin, &request.request);
            }
            JournalEntry::ModelRequestSummaryRecorded(request) if self.is_root_exchange(record) => {
                self.context.request_limits(
                    request.exchange_id,
                    request.origin,
                    request.limits.max_input_tokens,
                );
            }
            JournalEntry::ModelResponseRecorded(response) if self.is_root_exchange(record) => {
                match &response.outcome {
                    ModelResponseOutcome::Response { response: model } => {
                        self.context.response(response.exchange_id, model);
                    }
                    ModelResponseOutcome::Error { failure } => {
                        self.context.failure(response.exchange_id, failure);
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        domain::{
            AgentTask, new_execution_id, new_record_id, new_session_id, new_thread_id, new_turn_id,
        },
        journal::{JOURNAL_SCHEMA_VERSION, TurnOpened, TurnSettled, TurnSettlementStatus},
    };

    fn opened(turn: TurnId) -> JournalRecord {
        JournalRecord {
            schema_version: JOURNAL_SCHEMA_VERSION,
            record_id: new_record_id(),
            session_seq: 1,
            timestamp_ms: 0,
            session_id: new_session_id(),
            execution_id: Some(new_execution_id()),
            thread_id: Some(new_thread_id()),
            turn_id: Some(turn),
            entry: JournalEntry::TurnOpened(TurnOpened {
                task: AgentTask::new("fixture", "/tmp".into()),
                intent: None,
                base_history_revision: 0,
                module_epoch: 0,
                config_snapshot: serde_json::json!({}),
            }),
        }
    }

    fn settled(root: &JournalRecord) -> JournalRecord {
        JournalRecord {
            execution_id: None,
            entry: JournalEntry::TurnSettled(TurnSettled {
                status: TurnSettlementStatus::Success,
                output: None,
                error: None,
            }),
            ..root.clone()
        }
    }

    #[test]
    fn step_usage_is_from_direct_root_responses_and_survives_replay_without_bodies() {
        use crate::{
            contracts::{HISTORY_REF_KEY, ModelCallOrigin, OperationOwner},
            domain::{ModelRef, ToolCall, ToolResult, new_exchange_id},
            journal::{ModelRequestRecorded, ModelResponseRecorded},
            model_standard::{
                CanonicalMessage, CanonicalModelRequest, CanonicalModelResponse, ContentPart,
                FinishReason, MessageRole, TokenUsage,
            },
        };
        let root = opened(new_turn_id());
        let mut projection = ModelContextProjection::default();
        projection.apply(&root);
        let mut history = vec![];
        let mut direct = None;
        for (i, origin, cached) in [
            (0, ModelCallOrigin::Direct, Some(99)),
            (1, ModelCallOrigin::Auxiliary, Some(99)),
            (2, ModelCallOrigin::Direct, Some(101)),
            (3, ModelCallOrigin::Direct, None),
            (4, ModelCallOrigin::Direct, Some(100)),
        ] {
            let mut record = root.clone();
            if i == 4 {
                record.execution_id = Some(new_execution_id());
            }
            let exchange_id = new_exchange_id();
            let request = CanonicalModelRequest::new(ModelRef::new("test", "step"), vec![]);
            record.entry = JournalEntry::ModelRequestRecorded(ModelRequestRecorded {
                exchange_id,
                origin,
                owner: OperationOwner::Workflow,
                request,
            });
            projection.apply(&record);
            let call = ToolCall::new(format!("call{i}"), "read_file", serde_json::json!({}));
            let row = CanonicalMessage::new(
                MessageRole::Assistant,
                vec![ContentPart::ToolCall { call: call.clone() }],
            );
            if i == 0 {
                direct = Some(row.id);
            }
            let tool = CanonicalMessage::new(
                MessageRole::Tool,
                vec![ContentPart::ToolResult {
                    result: ToolResult::ok(call.id.clone(), "ok"),
                }],
            );
            let response =
                CanonicalModelResponse::new(row.clone(), vec![call], FinishReason::ToolCalls)
                    .with_usage(TokenUsage::new(100, 2).with_cached_input_tokens(cached));
            record.entry = JournalEntry::ModelResponseRecorded(ModelResponseRecorded {
                exchange_id,
                outcome: ModelResponseOutcome::Response { response },
            });
            projection.apply(&record);
            history.extend([row, tool]);
        }
        let mut replay: ModelContextProjection =
            serde_json::from_slice(&serde_json::to_vec(&projection).unwrap()).unwrap();
        let id = direct.unwrap();
        let steps = replay.steps_for(&history).unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[&id].cached, Some(99));
        assert_eq!(steps[&history[6].id].cached, None);
        assert_eq!(projection.steps_for(&history).unwrap(), steps);
        assert!(projection.steps_for(&history[..1]).unwrap().is_empty());
        let mut reduced = history.clone();
        reduced[0].metadata = serde_json::json!({(HISTORY_REF_KEY): "ref"});
        assert!(!replay.steps_for(&reduced).unwrap().contains_key(&id));
        assert!(replay.steps_for(&history).unwrap().contains_key(&id));
        replay.context.compacted_to(&history[..2]);
        assert_eq!(replay.steps_for(&history).unwrap().len(), 1);
        replay.context.restore_steps(None);
        assert_eq!(replay.steps_for(&history), None);
    }

    #[test]
    fn only_the_matching_root_can_retire_a_turn() {
        let mut projection = ModelContextProjection::current_only();
        let root = opened(new_turn_id());
        projection.apply(&root);
        let mut invalid = settled(&root);
        invalid.thread_id = Some(new_thread_id());
        projection.apply(&invalid);
        assert!(projection.is_root_exchange(&root));
        invalid.thread_id = root.thread_id;
        invalid.execution_id = root.execution_id;
        projection.apply(&invalid);
        assert!(projection.is_root_exchange(&root));
        projection.apply(&settled(&root));
        assert!(projection.root_executions.is_empty());
    }

    #[test]
    fn settlement_keeps_open_roots_and_replays_legacy_lineage() {
        use crate::{
            JournalValidationState,
            contracts::{ModelCallOrigin, OperationOwner},
            domain::{ModelRef, new_exchange_id},
            journal::{ModelRequestRecorded, ModelResponseRecorded},
            model_standard::{CanonicalModelRequest, ModelFailure, ModelFailureKind},
        };
        let first = opened(new_turn_id());
        let second = opened(new_turn_id());
        let mut validation = JournalValidationState::default();
        let mut next = 1;
        let mut validated = |mut row: JournalRecord| {
            row.record_id = new_record_id();
            row.session_id = first.session_id;
            row.session_seq = next;
            validation
                .apply_sequenced(first.session_id, &row, &mut next)
                .unwrap();
            row
        };
        let exchange = |source: &JournalRecord, limit| {
            let exchange_id = new_exchange_id();
            let mut request = CanonicalModelRequest::new(ModelRef::new("fixture", "model"), vec![]);
            request.limits.max_input_tokens = Some(limit);
            [
                JournalEntry::ModelRequestRecorded(ModelRequestRecorded {
                    exchange_id,
                    origin: ModelCallOrigin::Direct,
                    owner: OperationOwner::Workflow,
                    request,
                }),
                JournalEntry::ModelResponseRecorded(ModelResponseRecorded {
                    exchange_id,
                    outcome: ModelResponseOutcome::Error {
                        failure: ModelFailure::new(ModelFailureKind::ContextWindowExceeded, "full"),
                    },
                }),
            ]
            .map(|entry| JournalRecord {
                entry,
                ..source.clone()
            })
        };
        let mut live = ModelContextProjection::default();
        let [abandoned, late] = exchange(&first, 50);
        let [pending, response] = exchange(&second, 200);
        let prefix = [first.clone(), second.clone(), abandoned, pending].map(&mut validated);
        for row in &prefix {
            live.apply(row);
        }
        let cold = ModelContextState::from_records(&prefix, None);
        assert_eq!(cold.requests.capacity(), 0);
        // Old checkpoints kept both roots after settling the first turn.
        let old = serde_json::to_vec(&live).unwrap();
        let mut canceled = settled(&first);
        if let JournalEntry::TurnSettled(end) = &mut canceled.entry {
            end.status = TurnSettlementStatus::Canceled;
        }
        live.apply(&validated(canceled));
        assert_eq!(live.root_executions.len(), 1);
        assert!(live.is_root_exchange(&second));
        let mut legacy: ModelContextProjection = serde_json::from_slice(&old).unwrap();
        let mut restored: ModelContextProjection =
            serde_json::from_slice(&serde_json::to_vec(&live).unwrap()).unwrap();

        let child = JournalRecord {
            thread_id: Some(new_thread_id()),
            ..first.clone()
        };
        for row in exchange(&child, 100).into_iter().chain([response.clone()]) {
            let row = validated(row);
            for projection in [&mut legacy, &mut restored] {
                projection.apply(&row);
            }
        }
        // A late response is invalid even with a second root open. That
        // second root also cannot complete the same exchange twice.
        for mut invalid in [late, response] {
            invalid.record_id = new_record_id();
            invalid.session_id = first.session_id;
            invalid.session_seq = next;
            assert!(validation.clone().apply(&invalid).is_err());
        }
        let mut end = settled(&second);
        end.record_id = new_record_id();
        end.session_id = first.session_id;
        end.session_seq = next;
        validation
            .apply_sequenced(first.session_id, &end, &mut next)
            .unwrap();
        for projection in [&mut legacy, &mut restored] {
            projection.apply(&end);
            assert_eq!(
                projection.before_turn(second.turn_id.unwrap()),
                Some(vec![])
            );
            assert_eq!(
                projection.snapshot(),
                [ModelContextObservation::ContextWindowExceeded {
                    max_input_tokens: 200
                }]
            );
        }
        assert!(restored.root_executions.is_empty());
        assert!(restored.context.requests.is_empty());
        assert_eq!(legacy.context.requests.len(), 1);
    }

    #[test]
    fn completed_batches_release_large_pending_tables() {
        use crate::{contracts::ModelCallOrigin, domain::new_exchange_id};

        let mut projection = ModelContextProjection::current_only();
        let roots: Vec<_> = (0..128).map(|_| opened(new_turn_id())).collect();
        for root in &roots {
            projection.apply(root);
            projection.context.request_limits(
                new_exchange_id(),
                ModelCallOrigin::Direct,
                Some(100),
            );
        }
        for root in &roots {
            projection.apply(&settled(root));
        }
        assert_eq!(projection.root_executions.capacity(), 0);
        assert_eq!(projection.context.requests.capacity(), 0);
    }

    #[test]
    fn finished_projection_transfers_compaction_facts_and_drops_spare_capacity() {
        for capacity in [8, 128] {
            let mut projection = ModelContextProjection::current_only();
            projection.context.observations.reserve_exact(capacity);
            for count in 1..=4 {
                projection.context.compacted();
                projection
                    .context
                    .observations
                    .push(ModelContextObservation::Usage {
                        total_tokens: count,
                        last_tokens: count as u32,
                    });
            }
            let expected = projection.snapshot();
            let original = projection.context.observations.as_ptr();
            let len = expected.len();
            let finished = projection.into_snapshot();
            assert_eq!(finished, expected);
            assert_eq!(finished.capacity(), len);
            if capacity == len {
                assert_eq!(finished.as_ptr(), original);
            }
            assert_eq!(
                serde_json::to_vec(&finished).unwrap(),
                serde_json::to_vec(&expected).unwrap()
            );
        }
    }

    #[test]
    fn current_only_keeps_lineage_and_current_facts_but_not_turn_snapshots() {
        let turn = new_turn_id();
        let opening = opened(turn);
        let mut ordinary = ModelContextProjection::default();
        let mut current = ModelContextProjection::current_only();
        for projection in [&mut ordinary, &mut current] {
            projection.context.compacted();
            projection.apply(&opening);
        }
        assert_eq!(current.root_executions, ordinary.root_executions);
        assert_eq!(
            ordinary.before_turn(turn),
            Some(vec![ModelContextObservation::HistoryCompacted])
        );
        assert_eq!(current.before_turn(turn), None);
        for projection in [&mut ordinary, &mut current] {
            projection
                .context
                .observations
                .push(ModelContextObservation::Usage {
                    total_tokens: 12,
                    last_tokens: 12,
                });
        }
        assert_eq!(current.snapshot(), ordinary.snapshot());
        assert_eq!(
            ordinary.before_turn(turn),
            Some(vec![ModelContextObservation::HistoryCompacted])
        );
    }
}
