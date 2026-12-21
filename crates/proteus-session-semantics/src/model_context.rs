//! Policy-free context accounting facts retained across workflow invocations.
//!
//! The workflow interprets window observations. The host never turns an error
//! into provider usage or chooses a compaction threshold.
use std::collections::HashMap;

use crate::{
    contracts::{
        HISTORY_REF_KEY, MAX_MODEL_STEPS, ModelCallOrigin, ModelContextObservation, ModelStepUsage,
        ModelSteps,
    },
    domain::{ExchangeId, TurnId},
    journal::{JournalEntry, JournalRecord},
    model_standard::{
        CanonicalMessage, CanonicalModelRequest, CanonicalModelResponse, MessageRole, ModelFailure,
        ModelFailureKind,
    },
};

pub mod projection;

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
        self.requests.clear();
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
                || assistant.metadata.get(HISTORY_REF_KEY).is_some()
                || tool.metadata.get(HISTORY_REF_KEY).is_some()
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
        let Some((origin, _)) = self.requests.remove(&exchange) else {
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
        let Some((ModelCallOrigin::Direct, Some(max_input_tokens))) =
            self.requests.remove(&exchange)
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
