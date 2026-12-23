use std::collections::{BTreeSet, HashMap};

use super::{JournalEntry, JournalRecord, ModelResponseOutcome, TurnSettlementStatus};
use crate::domain::{
    ExchangeId, ModelRequestUsage, ModelUsageStatus, SessionId, SessionUsageSnapshot, TurnId,
};

/// Компактная проекция: не удерживает тексты prompts, ответов и tools.
/// Обновляется только после успешной durable записи, под mutex writer-а.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct UsageProjection {
    revision: u64,
    latest_turn_id: Option<TurnId>,
    requests: Vec<ModelRequestUsage>,
    pending: HashMap<ExchangeId, usize>,
    // Single-request turns do not need a second index. On a busy settlement
    // index live rows only; keep `pending` even after settlement because a
    // child can still finish and report real usage for its original exchange.
    #[serde(skip)]
    pending_by_turn: Option<BTreeSet<(Option<TurnId>, usize)>>,
}

const INDEX_PENDING_THRESHOLD: usize = 32;

impl UsageProjection {
    pub fn apply(&mut self, record: &JournalRecord) {
        match &record.entry {
            JournalEntry::TurnOpened(_) => self.latest_turn_id = record.turn_id,
            entry @ (JournalEntry::ModelRequestRecorded(_)
            | JournalEntry::ModelRequestSummaryRecorded(_)) => {
                // Full and compact records differ only in where these facts
                // come from; the usage row has one initial lifecycle.
                let (exchange_id, origin, model, limits, reasoning, message_count, tool_count) =
                    match entry {
                        JournalEntry::ModelRequestRecorded(full) => (
                            full.exchange_id,
                            full.origin,
                            &full.request.model,
                            &full.request.limits,
                            &full.request.reasoning,
                            full.request.messages.len(),
                            full.request.tools.len(),
                        ),
                        JournalEntry::ModelRequestSummaryRecorded(summary) => (
                            summary.exchange_id,
                            summary.origin,
                            &summary.model,
                            &summary.limits,
                            &summary.reasoning,
                            summary.message_count,
                            summary.tool_count,
                        ),
                        _ => unreachable!(),
                    };
                self.record_request(ModelRequestUsage {
                    exchange_id,
                    turn_id: record.turn_id,
                    model: model.clone(),
                    origin,
                    started_at_ms: record.timestamp_ms,
                    finished_at_ms: None,
                    status: ModelUsageStatus::Unfinished,
                    finish_reason: None,
                    usage: None,
                    message_count,
                    tool_count,
                    reasoning_effort: reasoning.effort.clone(),
                    max_output_tokens: limits.max_output_tokens,
                });
            }
            JournalEntry::ModelResponseRecorded(model) => {
                let index = self
                    .pending
                    .remove(&model.exchange_id)
                    .expect("validated model exchange");
                let request = &mut self.requests[index];
                if let Some(by_turn) = &mut self.pending_by_turn {
                    by_turn.remove(&(request.turn_id, index));
                    if by_turn.is_empty() {
                        self.pending_by_turn = None;
                    }
                }
                // A single late child may keep an exchange pending long
                // after the burst drained. Rehash only after a fourfold
                // drop, leaving room for newly arriving exchanges.
                let live = self.pending.len();
                let capacity = self.pending.capacity();
                if live == 0 || (capacity > 64 && live <= capacity / 4) {
                    self.pending
                        .shrink_to(INDEX_PENDING_THRESHOLD.max(live * 2));
                }
                request.finished_at_ms = Some(record.timestamp_ms);
                match &model.outcome {
                    ModelResponseOutcome::Response { response } => {
                        request.status = ModelUsageStatus::Completed;
                        request.usage = response.usage.clone();
                        request.finish_reason = Some(response.finish_reason.clone());
                    }
                    ModelResponseOutcome::Error { .. } => request.status = ModelUsageStatus::Error,
                }
            }
            JournalEntry::TurnSettled(settled) => {
                if self.pending_by_turn.is_none() && self.pending.len() >= INDEX_PENDING_THRESHOLD {
                    self.pending_by_turn = Some(
                        self.pending
                            .values()
                            .map(|&index| (self.requests[index].turn_id, index))
                            .collect(),
                    );
                }
                let status = match settled.status {
                    TurnSettlementStatus::Canceled => ModelUsageStatus::Canceled,
                    TurnSettlementStatus::Timeout => ModelUsageStatus::Timeout,
                    _ => ModelUsageStatus::Unfinished,
                };
                if let Some(by_turn) = &self.pending_by_turn {
                    let range = (record.turn_id, 0)..=(record.turn_id, usize::MAX);
                    for &(_, index) in by_turn.range(range) {
                        self.requests[index].status = status;
                    }
                } else if !self.pending.is_empty() {
                    for &index in self.pending.values() {
                        let request = &mut self.requests[index];
                        if request.turn_id == record.turn_id {
                            request.status = status;
                        }
                    }
                }
            }
            _ => return,
        }
        self.revision = record.session_seq;
    }

    fn record_request(&mut self, request: ModelRequestUsage) {
        let index = self.requests.len();
        let replaced = self.pending.insert(request.exchange_id, index);
        if let Some(by_turn) = &mut self.pending_by_turn {
            if let Some(replaced) = replaced {
                by_turn.remove(&(self.requests[replaced].turn_id, replaced));
            }
            by_turn.insert((request.turn_id, index));
        }
        self.requests.push(request);
    }

    /// Ordered view while the owner holds the pinned writer or snapshot.
    pub fn requests(&self) -> &[ModelRequestUsage] {
        &self.requests
    }

    /// Finalize a temporary fold without duplicating its requests. Drop any
    /// geometric spare capacity before returning the detached view.
    pub fn into_snapshot(mut self, session_id: SessionId) -> SessionUsageSnapshot {
        let requests = std::mem::take(&mut self.requests)
            .into_boxed_slice()
            .into_vec();
        self.snapshot_with_requests(session_id, requests)
    }

    pub fn snapshot(&self, session_id: SessionId) -> SessionUsageSnapshot {
        self.snapshot_with_requests(session_id, self.requests.clone())
    }

    fn snapshot_with_requests(
        &self,
        session_id: SessionId,
        requests: Vec<ModelRequestUsage>,
    ) -> SessionUsageSnapshot {
        SessionUsageSnapshot {
            session_id,
            revision: self.revision,
            latest_turn_id: self.latest_turn_id,
            requests,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        contracts::{ModelCallOrigin, OperationOwner},
        domain::{ModelRef, new_record_id},
        model_standard::{CanonicalMessage, CanonicalModelRequest, MessageRole},
    };
    use proteus_contracts::storage::journal::{
        JOURNAL_SCHEMA_VERSION, ModelRequestRecorded, ModelRequestSummaryRecorded,
    };

    fn usage_record(turn: Option<u128>, seq: u64, entry: JournalEntry) -> JournalRecord {
        JournalRecord {
            schema_version: JOURNAL_SCHEMA_VERSION,
            record_id: new_record_id(),
            session_seq: seq,
            timestamp_ms: 100 + seq as i64,
            session_id: SessionId::from_u128(1),
            execution_id: None,
            thread_id: None,
            turn_id: turn.map(TurnId::from_u128),
            entry,
        }
    }

    fn usage_request(turn: Option<u128>, exchange: u128) -> JournalRecord {
        usage_record(
            turn,
            exchange as u64,
            JournalEntry::ModelRequestRecorded(ModelRequestRecorded {
                exchange_id: ExchangeId::from_u128(exchange),
                origin: ModelCallOrigin::Direct,
                owner: OperationOwner::Workflow,
                request: CanonicalModelRequest::new(
                    ModelRef::new("fixture", "usage-model"),
                    vec![CanonicalMessage::text(MessageRole::User, "usage request")],
                ),
            }),
        )
    }

    fn usage_settlement(
        turn: Option<u128>,
        seq: u64,
        status: TurnSettlementStatus,
    ) -> JournalRecord {
        use proteus_contracts::storage::journal::TurnSettled;
        usage_record(
            turn,
            seq,
            JournalEntry::TurnSettled(TurnSettled {
                status,
                output: None,
                error: None,
            }),
        )
    }

    #[test]
    fn successful_reply_burst_trims_pending_table_without_early_settlement() {
        use crate::model_standard::{CanonicalModelResponse, FinishReason, TokenUsage};
        use proteus_contracts::storage::journal::ModelResponseRecorded;

        const CALLS: u128 = 512;
        let mut usage = UsageProjection::default();
        for exchange in 1..=CALLS {
            usage.apply(&usage_request(Some(1000 + exchange), exchange));
        }
        let burst_capacity = usage.pending.capacity();
        assert!(burst_capacity >= CALLS as usize);
        let completed = |exchange: u128| {
            usage_record(
                Some(1000 + exchange),
                (CALLS + exchange) as u64,
                JournalEntry::ModelResponseRecorded(ModelResponseRecorded {
                    exchange_id: ExchangeId::from_u128(exchange),
                    outcome: ModelResponseOutcome::Response {
                        response: CanonicalModelResponse::new(
                            CanonicalMessage::text(MessageRole::Assistant, "answer"),
                            vec![],
                            FinishReason::Stop,
                        )
                        .with_usage(TokenUsage::new(128, 16)),
                    },
                }),
            )
        };
        for exchange in 1..CALLS {
            usage.apply(&completed(exchange));
        }
        assert_eq!(usage.pending.len(), 1);
        let sparse_capacity = usage.pending.capacity();
        eprintln!("one late exchange retains {sparse_capacity} slots from {burst_capacity}");
        assert!(
            sparse_capacity <= 64,
            "one late exchange pinned the burst index"
        );
        assert!(usage.pending_by_turn.is_none());
        usage.apply(&completed(CALLS));
        assert!(usage.pending.is_empty());
        let idle_capacity = usage.pending.capacity();
        eprintln!("interim-exchange table capacity: {burst_capacity} → {idle_capacity}");
        assert!(
            idle_capacity <= 64,
            "completed burst left a large pending table"
        );
        assert!(usage.requests.iter().all(|row| {
            row.status == ModelUsageStatus::Completed
                && row
                    .usage
                    .as_ref()
                    .is_some_and(|usage| usage.input_tokens == 128)
        }));
        assert_eq!(usage.requests.len(), CALLS as usize);

        let followup = CALLS + 1;
        let mut request = usage_request(Some(1000 + followup), followup);
        request.session_seq = 2 * CALLS as u64 + 1;
        request.timestamp_ms = 100 + request.session_seq as i64;
        usage.apply(&request);
        let small_capacity = usage.pending.capacity();
        let mut reply = completed(followup);
        reply.session_seq = request.session_seq + 1;
        reply.timestamp_ms = request.timestamp_ms + 1;
        usage.apply(&reply);
        assert_eq!(usage.pending.capacity(), small_capacity);
        assert_eq!(
            usage.requests.last().unwrap().status,
            ModelUsageStatus::Completed
        );
    }

    #[test]
    fn settlement_preserves_unrelated_pending_and_late_responses_across_restore() {
        use crate::model_standard::{CanonicalModelResponse, FinishReason};
        use proteus_contracts::storage::journal::ModelResponseRecorded;

        let mut live = UsageProjection::default();
        for i in 1..=64 {
            live.apply(&usage_request(Some(100 + i), i));
        }
        live.apply(&usage_request(None, 65));
        live.apply(&usage_request(Some(3), 66));
        live.apply(&usage_request(Some(3), 67));
        let canceled = usage_settlement(Some(3), 68, TurnSettlementStatus::Canceled);
        live.apply(&canceled);
        let saved = serde_json::to_value(&live).unwrap();
        let mut keys = saved
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>();
        keys.sort_unstable();
        assert_eq!(keys, ["latest_turn_id", "pending", "requests", "revision"]);
        let mut restored: UsageProjection = serde_json::from_value(saved).unwrap();
        let response = usage_record(
            Some(3),
            69,
            JournalEntry::ModelResponseRecorded(ModelResponseRecorded {
                exchange_id: ExchangeId::from_u128(66),
                outcome: ModelResponseOutcome::Response {
                    response: CanonicalModelResponse::new(
                        CanonicalMessage::text(MessageRole::Assistant, "late response"),
                        vec![],
                        FinishReason::Stop,
                    ),
                },
            }),
        );
        let timeout = usage_settlement(Some(164), 70, TurnSettlementStatus::Timeout);
        for projection in [&mut live, &mut restored] {
            projection.apply(&response);
            projection.apply(&timeout);
        }
        let snapshot = live.into_snapshot(canceled.session_id);
        assert_eq!(snapshot, restored.into_snapshot(canceled.session_id));
        assert_eq!(snapshot.revision, 70);
        assert!(
            snapshot.requests[..63]
                .iter()
                .all(|row| row.status == ModelUsageStatus::Unfinished)
        );
        assert_eq!(snapshot.requests[63].status, ModelUsageStatus::Timeout);
        assert_eq!(snapshot.requests[64].status, ModelUsageStatus::Unfinished);
        assert_eq!(snapshot.requests[65].status, ModelUsageStatus::Completed);
        assert_eq!(snapshot.requests[65].finished_at_ms, Some(169));
        assert_eq!(
            snapshot.requests[65].finish_reason,
            Some(FinishReason::Stop)
        );
        assert_eq!(snapshot.requests[66].status, ModelUsageStatus::Canceled);
        assert_eq!(snapshot.requests[66].finished_at_ms, None);
    }

    #[test]
    fn full_and_compact_requests_have_the_same_usage_lifecycle() {
        let mut request = CanonicalModelRequest::new(
            ModelRef::new("fixture", "usage-model"),
            vec![CanonicalMessage::text(MessageRole::User, "usage request")],
        );
        request.reasoning.effort = Some("high".into());
        request.limits.max_output_tokens = Some(321);
        let exchange_id = ExchangeId::from_u128(4);
        let compact = JournalEntry::ModelRequestSummaryRecorded(ModelRequestSummaryRecorded {
            exchange_id,
            origin: ModelCallOrigin::Direct,
            owner: OperationOwner::Workflow,
            model: request.model.clone(),
            operation: request.operation,
            limits: request.limits.clone(),
            reasoning: request.reasoning.clone(),
            message_count: request.messages.len(),
            tool_count: request.tools.len(),
            encoded_request_bytes: 123,
        });
        let mut row = JournalRecord {
            schema_version: JOURNAL_SCHEMA_VERSION,
            record_id: new_record_id(),
            session_seq: 7,
            timestamp_ms: 100,
            session_id: SessionId::from_u128(1),
            execution_id: None,
            thread_id: None,
            turn_id: Some(TurnId::from_u128(2)),
            entry: JournalEntry::ModelRequestRecorded(ModelRequestRecorded {
                exchange_id,
                origin: ModelCallOrigin::Direct,
                owner: OperationOwner::Workflow,
                request,
            }),
        };
        let mut full = UsageProjection::default();
        let mut summarized = UsageProjection::default();
        full.apply(&row);
        row.entry = compact;
        summarized.apply(&row);
        let expected = full.snapshot(row.session_id);
        assert_eq!(expected, summarized.into_snapshot(row.session_id));
        let usage = &expected.requests[0];
        assert_eq!(usage.status, ModelUsageStatus::Unfinished);
        assert_eq!(usage.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(usage.max_output_tokens, Some(321));
        assert_eq!(usage.message_count, 1);
        assert_eq!(usage.finished_at_ms, None);
    }
}
