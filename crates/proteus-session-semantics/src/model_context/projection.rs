//! Incremental context facts from committed journal records; no message payloads retained.
use std::collections::{HashMap, HashSet, hash_map::Entry};

use super::ModelContextState;
use crate::{
    contracts::ModelContextObservation,
    domain::{ExchangeId, ExecutionId, ThreadId, TurnId},
    journal::{HistoryMutationKind, JournalEntry, JournalRecord, ModelResponseOutcome},
};

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct ModelContextProjection {
    pub(super) context: ModelContextState,
    root_executions: HashMap<TurnId, RootExecution>,
    before_latest_turn: Option<(TurnId, Vec<ModelContextObservation>)>,
    omit_turn_snapshots: bool,
}

// Serialize the same (thread, execution) pair as earlier fold checkpoints.
// Requests restored from a checkpoint have no tracked owner and retain their
// conservative cleanup when the last known root settles.
#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct RootExecution(ThreadId, ExecutionId, #[serde(skip)] PendingExchanges);

#[derive(Debug, Default, PartialEq, Eq)]
enum PendingExchanges {
    #[default]
    Empty,
    One(ExchangeId),
    // Keep usual sequential requests inline; allocate only when they overlap.
    Many(Box<HashSet<ExchangeId>>),
}

impl PendingExchanges {
    fn insert(&mut self, exchange: ExchangeId) {
        match self {
            Self::Empty => *self = Self::One(exchange),
            Self::One(previous) if *previous != exchange => {
                *self = Self::Many(Box::new(HashSet::from([*previous, exchange])));
            }
            Self::One(_) => {}
            Self::Many(pending) => {
                pending.insert(exchange);
            }
        }
    }

    fn remove(&mut self, exchange: ExchangeId) {
        match self {
            Self::One(id) if *id == exchange => *self = Self::Empty,
            Self::Many(pending) => {
                pending.remove(&exchange);
                if pending.len() <= 1 {
                    *self = pending
                        .iter()
                        .next()
                        .copied()
                        .map_or(Self::Empty, Self::One);
                }
            }
            Self::Empty | Self::One(_) => {}
        }
    }

    fn retire(self, mut retire: impl FnMut(ExchangeId)) {
        match self {
            Self::Empty => {}
            Self::One(exchange) => retire(exchange),
            Self::Many(pending) => pending.into_iter().for_each(retire),
        }
    }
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

    /// Model requests and outcomes must belong to the same root turn lineage.
    fn pending_root(&mut self, record: &JournalRecord) -> Option<&mut PendingExchanges> {
        let (turn, thread, execution) = (record.turn_id?, record.thread_id?, record.execution_id?);
        let root = self.root_executions.get_mut(&turn)?;
        (root.0 == thread && root.1 == execution).then_some(&mut root.2)
    }

    #[cfg(test)]
    fn is_root_exchange(&mut self, record: &JournalRecord) -> bool {
        self.pending_root(record).is_some()
    }

    /// Called only after journal validation and durable commit, or during replay.
    pub fn apply(&mut self, record: &JournalRecord) {
        match &record.entry {
            JournalEntry::TurnOpened(_) => {
                if !self.omit_turn_snapshots
                    && let Some(turn) = record.turn_id
                {
                    let observations = &self.context.observations;
                    if let Some((previous_turn, previous)) = self
                        .before_latest_turn
                        .as_mut()
                        .filter(|(_, previous)| previous.capacity() == observations.len())
                    {
                        // A new turn supersedes the previous snapshot. Reuse
                        // its storage only when this doesn't retain spare space.
                        previous.clone_from(observations);
                        *previous_turn = turn;
                    } else {
                        self.before_latest_turn = Some((turn, self.context.snapshot()));
                    }
                }
                if let (Some(turn), Some(thread), Some(execution)) =
                    (record.turn_id, record.thread_id, record.execution_id)
                {
                    self.root_executions.insert(
                        turn,
                        RootExecution(thread, execution, PendingExchanges::Empty),
                    );
                }
            }
            JournalEntry::TurnSettled(_) if record.execution_id.is_none() => {
                // Validation rejects later root exchanges for this turn.
                // Child threads may finish later, but never contribute facts.
                if let Some((turn, thread)) = record.turn_id.zip(record.thread_id)
                    && let Entry::Occupied(root) = self.root_executions.entry(turn)
                    && root.get().0 == thread
                {
                    root.remove().2.retire(|exchange| {
                        self.context.requests.remove(&exchange);
                    });
                    // Unknown owners in old checkpoints must wait for all
                    // known roots. Live tracked owners retire individually.
                    const REUSE_LIMIT: usize = 64;
                    if self.root_executions.is_empty() {
                        // Reuse small tables between turns. A burst of
                        // cancellations must not pin their peak capacity.
                        self.context.discard_requests();
                        if self.root_executions.capacity() > REUSE_LIMIT {
                            self.root_executions = HashMap::new();
                        }
                    } else {
                        self.context.release_sparse_requests();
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
                    for root in self.root_executions.values_mut() {
                        root.2 = PendingExchanges::Empty;
                    }
                }
            }
            JournalEntry::ModelRequestRecorded(request) => {
                if let Some(pending) = self.pending_root(record) {
                    pending.insert(request.exchange_id);
                    self.context
                        .request(request.exchange_id, request.origin, &request.request);
                }
            }
            JournalEntry::ModelRequestSummaryRecorded(request) => {
                if let Some(pending) = self.pending_root(record) {
                    pending.insert(request.exchange_id);
                    self.context.request_limits(
                        request.exchange_id,
                        request.origin,
                        request.limits.max_input_tokens,
                    );
                }
            }
            JournalEntry::ModelResponseRecorded(response) => {
                if let Some(pending) = self.pending_root(record) {
                    pending.remove(response.exchange_id);
                    match &response.outcome {
                        ModelResponseOutcome::Response { response: model } => {
                            self.context.response(response.exchange_id, model);
                        }
                        ModelResponseOutcome::Error { failure } => {
                            self.context.failure(response.exchange_id, failure);
                        }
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
        reduced[0].metadata = serde_json::json!({(HISTORY_REF_KEY): "ref"}).into();
        assert!(!replay.steps_for(&reduced).unwrap().contains_key(&id));
        assert!(replay.steps_for(&history).unwrap().contains_key(&id));
        replay.context.compacted_to(&history[..2]);
        assert_eq!(replay.steps_for(&history).unwrap().len(), 1);
        replay.context.restore_steps(None);
        assert_eq!(replay.steps_for(&history), None);
    }

    #[test]
    fn step_selection_matches_full_scan_with_duplicates_and_references() {
        use crate::{
            contracts::{HISTORY_REF_KEY, ModelStepUsage, ModelSteps},
            model_standard::{CanonicalMessage, MessageRole},
        };

        let first = CanonicalMessage::text(MessageRole::Assistant, "first");
        let second = CanonicalMessage::text(MessageRole::Assistant, "second");
        let tool = CanonicalMessage::text(MessageRole::Tool, "result");
        let mut reference = second.clone();
        reference.metadata = serde_json::json!({ (HISTORY_REF_KEY): "ref" }).into();
        let mut reference_result = tool.clone();
        reference_result.metadata = serde_json::json!({ (HISTORY_REF_KEY): "ref" }).into();
        let rows = [
            reference,
            tool.clone(),
            first.clone(),
            tool.clone(),
            first.clone(),
            tool.clone(),
            second.clone(),
            reference_result,
            second.clone(),
            tool.clone(),
            first.clone(),
            tool,
        ];
        let steps = ModelSteps::from([
            (
                first.id,
                ModelStepUsage {
                    input: 100,
                    cached: None,
                },
            ),
            (
                second.id,
                ModelStepUsage {
                    input: 200,
                    cached: Some(99),
                },
            ),
        ]);
        let mut context = ModelContextState::default();
        context.restore_steps(Some(steps.clone()));

        for end in 0..=rows.len() {
            let full: ModelSteps = rows[..end]
                .windows(2)
                .filter(|pair| {
                    pair[0].role == MessageRole::Assistant
                        && pair[1].role == MessageRole::Tool
                        && pair
                            .iter()
                            .all(|row| row.metadata.get(HISTORY_REF_KEY).is_none())
                })
                .filter_map(|pair| steps.get(&pair[0].id).map(|usage| (pair[0].id, *usage)))
                .collect();
            assert_eq!(context.steps_for(&rows[..end]), Some(full));
        }
        assert_eq!(context.steps_for(&rows), Some(steps));
        context.restore_steps(None);
        assert_eq!(context.steps_for(&rows), None);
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
    fn canceled_roots_release_their_pending_requests_while_another_is_live() {
        use crate::{
            JournalValidationState,
            contracts::{ModelCallOrigin, OperationOwner},
            domain::{ModelRef, new_exchange_id},
            journal::{ModelRequestRecorded, ModelRequestSummaryRecorded, ModelResponseRecorded},
            model_standard::{CanonicalModelRequest, ModelFailure, ModelFailureKind},
        };

        let survivor = opened(new_turn_id());
        let survivor_request = new_exchange_id();
        let mut projection = ModelContextProjection::default();
        let mut validation = JournalValidationState::default();
        let mut sequence = 1;
        let mut apply = |projection: &mut ModelContextProjection, mut row: JournalRecord| {
            row.record_id = new_record_id();
            row.session_id = survivor.session_id;
            row.session_seq = sequence;
            validation
                .apply_sequenced(survivor.session_id, &row, &mut sequence)
                .unwrap();
            projection.apply(&row);
        };
        let request = |root: &JournalRecord, exchange_id, summarized| {
            let mut request = CanonicalModelRequest::new(ModelRef::new("fixture", "model"), vec![]);
            request.limits.max_input_tokens = Some(250);
            let entry = if summarized {
                let encoded_request_bytes = serde_json::to_vec(&request).unwrap().len();
                JournalEntry::ModelRequestSummaryRecorded(ModelRequestSummaryRecorded {
                    exchange_id,
                    origin: ModelCallOrigin::Direct,
                    owner: OperationOwner::Workflow,
                    model: request.model,
                    operation: request.operation,
                    limits: request.limits,
                    reasoning: request.reasoning,
                    message_count: request.messages.len(),
                    tool_count: request.tools.len(),
                    encoded_request_bytes,
                })
            } else {
                JournalEntry::ModelRequestRecorded(ModelRequestRecorded {
                    exchange_id,
                    origin: ModelCallOrigin::Direct,
                    owner: OperationOwner::Workflow,
                    request,
                })
            };
            JournalRecord {
                entry,
                ..root.clone()
            }
        };
        apply(&mut projection, survivor.clone());
        apply(&mut projection, request(&survivor, survivor_request, true));

        for _ in 0..12 {
            let root = opened(new_turn_id());
            apply(&mut projection, root.clone());
            for index in 0..128 {
                apply(
                    &mut projection,
                    request(&root, new_exchange_id(), index % 2 == 0),
                );
            }
            let mut end = settled(&root);
            let JournalEntry::TurnSettled(settlement) = &mut end.entry else {
                unreachable!();
            };
            settlement.status = TurnSettlementStatus::Canceled;
            apply(&mut projection, end);
        }

        let retained = projection.context.requests.len();
        let capacity = projection.context.requests.capacity();
        let wire = serde_json::to_value(&projection).unwrap();
        assert_eq!(
            wire["root_executions"][survivor.turn_id.unwrap().to_string()],
            serde_json::json!([survivor.thread_id.unwrap(), survivor.execution_id.unwrap()])
        );
        // Restoring the original checkpoint shape retains a live exchange
        // even though its in-memory retirement index is not persisted.
        let mut restored: ModelContextProjection = serde_json::from_value(wire).unwrap();
        let response = JournalRecord {
            entry: JournalEntry::ModelResponseRecorded(ModelResponseRecorded {
                exchange_id: survivor_request,
                outcome: ModelResponseOutcome::Error {
                    failure: ModelFailure::new(ModelFailureKind::ContextWindowExceeded, "full"),
                },
            }),
            ..survivor.clone()
        };
        apply(&mut projection, response.clone());
        restored.apply(&response);
        assert_eq!(
            projection.snapshot(),
            [ModelContextObservation::ContextWindowExceeded {
                max_input_tokens: 250
            }]
        );
        assert_eq!(projection.snapshot(), restored.snapshot());
        apply(&mut projection, settled(&survivor));
        assert!(projection.context.requests.is_empty());
        eprintln!("after canceled roots: pending={retained} capacity={capacity}");
        assert_eq!(retained, 1);
        assert!(capacity <= 64);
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
    fn turn_snapshot_reuses_only_a_matching_buffer_and_stays_detached() {
        let mut projection = ModelContextProjection::default();
        let usage = |last_tokens| ModelContextObservation::Usage {
            total_tokens: u64::from(last_tokens),
            last_tokens,
        };
        projection
            .context
            .reset_observations(vec![ModelContextObservation::HistoryCompacted, usage(10)]);
        let first = opened(new_turn_id());
        projection.apply(&first);
        let first_snapshot = projection.before_turn(first.turn_id.unwrap()).unwrap();
        let original = projection.before_latest_turn.as_ref().unwrap().1.as_ptr();
        *projection.context.observations.last_mut().unwrap() = usage(20);
        assert_eq!(
            projection.before_turn(first.turn_id.unwrap()).unwrap(),
            first_snapshot
        );
        projection.apply(&settled(&first));

        let second = opened(new_turn_id());
        projection.apply(&second);
        let (_, saved) = projection.before_latest_turn.as_ref().unwrap();
        assert_eq!(saved.as_ptr(), original);
        assert_eq!(
            saved.as_slice(),
            &[ModelContextObservation::HistoryCompacted, usage(20)]
        );
        assert_eq!(projection.before_turn(first.turn_id.unwrap()), None);
        projection.apply(&settled(&second));

        projection.context.compacted();
        let third = opened(new_turn_id());
        projection.apply(&third);
        let (_, grown) = projection.before_latest_turn.as_ref().unwrap();
        assert_eq!(grown.as_slice(), projection.context.observations.as_slice());
        assert_eq!(grown.capacity(), 3);
        projection.apply(&settled(&third));

        projection.context.reset_observations(vec![usage(5)]);
        let fourth = opened(new_turn_id());
        projection.apply(&fourth);
        let (_, shrunk) = projection.before_latest_turn.as_ref().unwrap();
        assert_eq!(shrunk.as_slice(), &[usage(5)]);
        assert_eq!(shrunk.capacity(), 1);

        let encoded = serde_json::to_vec(&projection).unwrap();
        let reopened: ModelContextProjection = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(reopened.snapshot(), projection.snapshot());
        assert_eq!(
            reopened.before_turn(fourth.turn_id.unwrap()),
            Some(vec![usage(5)])
        );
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
