use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::{
    domain::{AgentTask, ExchangeId},
    model_standard::{CanonicalModelRequest, CanonicalModelResponse, ModelFailure},
};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ModelCallOrigin {
    /// An ordinary workflow or detached model call.
    Direct,
    /// Auxiliary generation initiated by an execution-bound hook or tool.
    Auxiliary,
}

/// Immutable provider counters for one completed direct tool-calling response.
/// Keyed by the final assistant item, never by position or provider call ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelStepUsage {
    pub input: u32,
    pub cached: Option<u32>,
}

impl ModelStepUsage {
    pub fn valid(self) -> bool {
        self.input > 0 && self.cached.is_none_or(|n| n <= self.input)
    }
}

pub type ModelSteps = std::collections::BTreeMap<crate::domain::MessageId, ModelStepUsage>;
pub const MAX_MODEL_STEPS: usize = 16_384;
pub const MODEL_STEPS_KEY: &str = "proteus/step_usage_v1";

/// Execution-bound sink for generic execution lifecycle facts.
///
/// The binding selects the execution owner before this surface reaches a
/// caller, so individual calls deliberately carry no session, thread or turn
/// identity. Implementations may persist the facts or keep them in memory.
#[async_trait]
pub trait ExecutionRecorder: Send + Sync {
    /// Only counters belonging to this request. None denotes a legacy recorder;
    /// an empty map is a positive answer (no completed steps in this view).
    async fn model_steps(
        &self,
        _messages: &[crate::model_standard::CanonicalMessage],
    ) -> Option<ModelSteps> {
        None
    }

    /// Persist the exact context input before invoking its implementation.
    async fn context_request_recorded(
        &self,
        _invocation_id: uuid::Uuid,
        _task: &AgentTask,
    ) -> Result<()> {
        Ok(())
    }

    /// Persist the context result before exposing it to the workflow.
    async fn context_response_recorded(
        &self,
        _invocation_id: uuid::Uuid,
        _outcome: &super::ContextBuildOutcome,
    ) -> Result<()> {
        Ok(())
    }

    /// Persist hook decisions before the next execution side effect.
    async fn hook_recorded(&self, _trace: &super::HookTrace) -> Result<()> {
        Ok(())
    }

    async fn model_request_recorded(
        &self,
        exchange_id: ExchangeId,
        origin: ModelCallOrigin,
        owner: super::OperationOwner,
        request: &CanonicalModelRequest,
    ) -> Result<()>;

    /// Validated canonical model progress, independent of chat history ownership.
    /// A recorder may retain completed items and omit presentation-only deltas.
    async fn model_stream_event_recorded(
        &self,
        _exchange_id: ExchangeId,
        _event: &crate::model_standard::ModelStreamEvent,
    ) -> Result<()> {
        Ok(())
    }

    async fn model_response_recorded(
        &self,
        exchange_id: ExchangeId,
        response: &CanonicalModelResponse,
    ) -> Result<()>;

    async fn model_error_recorded(
        &self,
        exchange_id: ExchangeId,
        failure: &ModelFailure,
    ) -> Result<()>;
}

#[derive(Debug, Default)]
pub struct NoopExecutionRecorder;

#[async_trait]
impl ExecutionRecorder for NoopExecutionRecorder {
    async fn model_request_recorded(
        &self,
        _exchange_id: ExchangeId,
        _origin: ModelCallOrigin,
        _owner: super::OperationOwner,
        _request: &CanonicalModelRequest,
    ) -> Result<()> {
        Ok(())
    }

    async fn model_response_recorded(
        &self,
        _exchange_id: ExchangeId,
        _response: &CanonicalModelResponse,
    ) -> Result<()> {
        Ok(())
    }

    async fn model_error_recorded(
        &self,
        _exchange_id: ExchangeId,
        _failure: &ModelFailure,
    ) -> Result<()> {
        Ok(())
    }
}
