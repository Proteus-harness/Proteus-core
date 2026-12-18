use std::collections::HashMap;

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
}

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
                for index in self.pending.values() {
                    let request = &mut self.requests[*index];
                    if request.turn_id != record.turn_id {
                        continue;
                    }
                    request.status = match settled.status {
                        TurnSettlementStatus::Canceled => ModelUsageStatus::Canceled,
                        TurnSettlementStatus::Timeout => ModelUsageStatus::Timeout,
                        _ => ModelUsageStatus::Unfinished,
                    };
                }
            }
            _ => return,
        }
        self.revision = record.session_seq;
    }

    fn record_request(&mut self, request: ModelRequestUsage) {
        self.pending
            .insert(request.exchange_id, self.requests.len());
        self.requests.push(request);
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
