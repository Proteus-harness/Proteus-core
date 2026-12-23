//! Policy-free context accounting facts retained across workflow invocations.
//!
//! The workflow interprets window observations. The host never turns an error
//! into provider usage or chooses a compaction threshold.
use std::collections::HashMap;

use crate::{
    contracts::{
        MAX_MODEL_STEPS, ModelCallOrigin, ModelContextObservation, ModelStepUsage, ModelSteps,
    },
    domain::{ExchangeId, TurnId},
    journal::{JournalEntry, JournalRecord},
    model_standard::{
        CanonicalMessage, CanonicalModelRequest, CanonicalModelResponse, MessageRole, ModelFailure,
        ModelFailureKind,
    },
};

pub mod projection;

const PENDING_REQUEST_REUSE_LIMIT: usize = 64;

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct ModelContextState {
    observations: Vec<ModelContextObservation>,
    // Derived only from successful responses. Old disposable checkpoints
    // without steps still decode; the canonical journal needs no migration.
    #[serde(default, skip_serializing_if = "ModelSteps::is_empty")]
    steps: ModelSteps,
    #[serde(skip)]
    legacy_steps: bool,
    requests: HashMap<ExchangeId, (ModelCallOrigin, Option<u32>)>,
}

impl ModelContextState {
    pub fn from_snapshot(observations: Vec<ModelContextObservation>) -> Self {
        Self {
            observations,
            ..Self::default()
        }
    }

    /// Replace the aggregate facts at admission without losing the ordered
    /// history cut already provided under the writer lease.
    pub fn reset_observations(&mut self, observations: Vec<ModelContextObservation>) {
        self.observations = observations;
        self.discard_requests();
    }

    fn discard_requests(&mut self) {
        if self.requests.capacity() > PENDING_REQUEST_REUSE_LIMIT {
            self.requests = HashMap::new();
        } else {
            self.requests.clear();
        }
    }

    fn release_sparse_requests(&mut self) {
        let capacity = self.requests.capacity();
        let live = self.requests.len();
        if capacity > PENDING_REQUEST_REUSE_LIMIT && live <= capacity / 4 {
            // Add headroom for another wave. Steady small tables remain
            // reusable; a long-lived root need not keep its highest fanout.
            self.requests
                .shrink_to((PENDING_REQUEST_REUSE_LIMIT / 2).max(live * 2));
        }
    }

    fn take_request(&mut self, exchange: ExchangeId) -> Option<(ModelCallOrigin, Option<u32>)> {
        let request = self.requests.remove(&exchange)?;
        self.release_sparse_requests();
        Some(request)
    }

    pub fn restore_steps(&mut self, steps: Option<ModelSteps>) {
        self.legacy_steps = steps.is_none();
        self.steps = steps.unwrap_or_default();
    }

    /// A step can annotate only the end of an assistant batch followed by
    /// tool results. Never read a cold page or send usage for a reference.
    pub fn steps_for(&self, rows: &[CanonicalMessage]) -> Option<ModelSteps> {
        if self.legacy_steps {
            return None;
        }
        if self.steps.is_empty() {
            return Some(ModelSteps::new());
        }
        let candidates = rows.windows(2).filter_map(|pair| {
            let (assistant, tool) = (&pair[0], &pair[1]);
            if assistant.role != MessageRole::Assistant
                || tool.role != MessageRole::Tool
                || assistant.metadata.is_history_ref()
                || tool.metadata.is_history_ref()
            {
                return None;
            }
            Some((assistant.id, *self.steps.get(&assistant.id)?))
        });
        let mut selected = ModelSteps::new();
        for (id, usage) in candidates {
            selected.insert(id, usage);
            // Further matches can only repeat a stored ID with the same usage.
            // Count distinct matches because a caller may repeat input rows.
            if selected.len() == self.steps.len() {
                break;
            }
        }
        Some(selected)
    }

    pub fn snapshot(&self) -> Vec<ModelContextObservation> {
        self.observations.clone()
    }

    pub fn request(
        &mut self,
        exchange: ExchangeId,
        origin: ModelCallOrigin,
        request: &CanonicalModelRequest,
    ) {
        self.request_limits(exchange, origin, request.limits.max_input_tokens);
    }

    pub(super) fn request_limits(
        &mut self,
        exchange: ExchangeId,
        origin: ModelCallOrigin,
        max_input_tokens: Option<u32>,
    ) {
        self.requests.insert(exchange, (origin, max_input_tokens));
    }

    pub fn response(&mut self, exchange: ExchangeId, response: &CanonicalModelResponse) {
        let Some((origin, _)) = self.take_request(exchange) else {
            return;
        };
        let Some(usage) = &response.usage else { return };
        let counters = ModelStepUsage {
            input: usage.input_tokens,
            cached: usage.cached_input_tokens,
        };
        if origin == ModelCallOrigin::Direct
            && !self.legacy_steps
            && !response.tool_calls.is_empty()
            && counters.valid()
            && self.steps.len() < MAX_MODEL_STEPS
            && let Some(message) = response.messages.last()
            && message.role == MessageRole::Assistant
        {
            self.steps.entry(message.id).or_insert(counters);
        }
        let tokens = u64::from(usage.input_tokens) + u64::from(usage.output_tokens);
        let last = tokens.min(u64::from(u32::MAX)) as u32;
        if let Some(ModelContextObservation::Usage {
            total_tokens,
            last_tokens,
        }) = self.observations.last_mut()
        {
            *total_tokens = total_tokens.saturating_add(tokens);
            *last_tokens = last;
        } else {
            self.observations.push(ModelContextObservation::Usage {
                total_tokens: tokens,
                last_tokens: last,
            });
        }
    }

    pub fn failure(&mut self, exchange: ExchangeId, failure: &ModelFailure) {
        let Some((ModelCallOrigin::Direct, Some(max_input_tokens))) = self.take_request(exchange)
        else {
            return;
        };
        if failure.kind == ModelFailureKind::ContextWindowExceeded {
            self.observations
                .push(ModelContextObservation::ContextWindowExceeded { max_input_tokens });
        }
    }

    pub fn compacted_to(&mut self, rows: &[CanonicalMessage]) {
        if !self.steps.is_empty() {
            self.steps = self.steps_for(rows).unwrap_or_default();
        }
        self.compacted();
    }

    pub fn compacted(&mut self) {
        if !matches!(
            self.observations.last(),
            Some(ModelContextObservation::HistoryCompacted)
        ) {
            self.observations
                .push(ModelContextObservation::HistoryCompacted);
        }
    }

    /// Build the same facts for cold resume and for the prefix preceding a
    /// replayed turn. Root TurnOpened lineage survives resume with a new thread;
    /// detached and child executions cannot affect the shared conversation.
    pub fn from_records(records: &[JournalRecord], before_turn: Option<TurnId>) -> Self {
        let mut projection = projection::ModelContextProjection::current_only();
        for record in records {
            if matches!(record.entry, JournalEntry::TurnOpened(_))
                && before_turn.is_some_and(|turn| record.turn_id == Some(turn))
            {
                break;
            }
            projection.apply(record);
        }
        let mut state = projection.context;
        // Incomplete exchanges from a dead process cannot complete in this one.
        state.requests = HashMap::new();
        state
    }
}

#[cfg(test)]
mod requests_tests {
    use super::*;
    use crate::{
        domain::new_exchange_id,
        model_standard::{FinishReason, TokenUsage},
    };

    #[test]
    fn a_live_request_burst_retires_buckets_before_the_survivors_finish() {
        let mut state = ModelContextState::default();
        let ids: Vec<_> = (0..4096).map(|_| new_exchange_id()).collect();
        for &id in &ids {
            state.request_limits(id, ModelCallOrigin::Direct, Some(1024));
        }
        let peak = state.requests.capacity();
        let empty = CanonicalModelResponse::from_messages(vec![], vec![], FinishReason::Stop);
        let error = ModelFailure::new(ModelFailureKind::ContextWindowExceeded, "full");
        let usage = empty.clone().with_usage(TokenUsage::new(10, 2));
        for (i, &id) in ids[..4094].iter().enumerate() {
            if i % 2 == 0 {
                state.response(id, &empty);
            } else {
                state.failure(id, &error);
            }
        }
        assert_eq!(state.requests.len(), 2);
        let sparse = state.requests.capacity();
        let observations = state.observations.len();
        state.response(ids[0], &usage);
        assert_eq!(state.observations.len(), observations);
        state.response(ids[4094], &usage);
        assert_eq!(
            state.observations.last(),
            Some(&ModelContextObservation::Usage {
                total_tokens: 12,
                last_tokens: 12
            })
        );
        state.failure(ids[4095], &error);
        assert_eq!(
            state.observations.last(),
            Some(&ModelContextObservation::ContextWindowExceeded {
                max_input_tokens: 1024
            })
        );
        assert!(state.requests.is_empty());
        println!("model request buckets peak={peak}, with two still active={sparse}");
        assert!(
            sparse <= 64,
            "two pending requests retained the old burst's buckets"
        );
    }

    #[test]
    fn admission_reset_discards_stale_requests_and_burst_buckets() {
        let mut state = ModelContextState::default();
        let mut old = new_exchange_id();
        for _ in 0..4096 {
            old = new_exchange_id();
            state.request_limits(old, ModelCallOrigin::Direct, Some(1024));
        }
        let peak = state.requests.capacity();
        let seed = ModelContextObservation::HistoryCompacted;
        state.reset_observations(vec![seed.clone()]);
        state.failure(
            old,
            &ModelFailure::new(ModelFailureKind::ContextWindowExceeded, "late"),
        );
        assert_eq!(state.snapshot(), [seed]);
        assert!(state.requests.is_empty());
        println!(
            "model request buckets peak={peak}, after reset={}",
            state.requests.capacity()
        );
        assert!(
            state.requests.capacity() <= 64,
            "admission retained a discarded burst's buckets"
        );
    }
}
