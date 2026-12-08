use std::{path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Result, anyhow};
use async_trait::async_trait;
#[cfg(test)]
use futures_util::StreamExt;

#[path = "bound_model/hooks.rs"]
mod hooks;
#[path = "bound_model/presentation.rs"]
mod presentation;
#[path = "bound_model/progress.rs"]
mod progress;
#[path = "bound_model/recording.rs"]
mod recording;

use progress::CompletedMessageProgress;
use recording::{RecordedModelStream, bound_recording_stream};

use crate::{
    contracts::{
        EventEmitter, ExecutionRecorder, ExecutionScope, Model, ModelEventStream,
        NoopExecutionRecorder,
    },
    core::{ModelService, model_call_scope::current_model_call_origin},
    domain::{
        Event, EventContext, ExchangeId, ModelRef, SessionId, ThreadId, ToolSpec, TurnId,
        new_exchange_id,
    },
    model_standard::{CanonicalModelRequest, ModelCapabilities, ModelOperation, ModelStreamEvent},
};

const RESERVED_ATTRIBUTION_KEYS: [&str; 3] = ["session_id", "thread_id", "turn_id"];

/// Immutable model attribution for one logical execution.
///
/// A detached binding proves that model execution itself does not require a
/// conversational owner. A turn binding adds the current chat/journal
/// projection without putting those identities into `ExecutionScope`.
#[derive(Clone)]
pub struct ModelExecutionBinding {
    scope: ExecutionScope,
    model_options: Option<(
        crate::domain::ModelRef,
        std::collections::BTreeMap<String, String>,
    )>,
    conversation: Option<Arc<dyn crate::contracts::ConversationReader>>,
    recorder: Arc<dyn ExecutionRecorder>,
    turn: Option<ModelTurnAttribution>,
    tool_recorder: Arc<dyn crate::contracts::ToolExecutionRecorder>,
    terminal_factory: Option<super::tool_terminal_binding::ToolTerminalFactory>,
}

#[derive(Clone)]
struct ModelTurnAttribution {
    events: Arc<EventEmitter>,
    session_id: SessionId,
    thread_id: ThreadId,
    turn_id: TurnId,
}

impl ModelExecutionBinding {
    pub fn detached(scope: ExecutionScope) -> Self {
        Self::with_recorder(scope, Arc::new(NoopExecutionRecorder))
    }

    pub fn with_recorder(scope: ExecutionScope, recorder: Arc<dyn ExecutionRecorder>) -> Self {
        Self {
            scope,
            model_options: None,
            conversation: None,
            recorder,
            turn: None,
            tool_recorder: Arc::new(crate::contracts::NoopToolExecutionRecorder),
            terminal_factory: None,
        }
    }

    pub fn for_turn(
        scope: ExecutionScope,
        events: Arc<EventEmitter>,
        session_id: SessionId,
        thread_id: ThreadId,
        turn_id: TurnId,
        recorder: Arc<dyn ExecutionRecorder>,
    ) -> Self {
        Self {
            scope,
            model_options: None,
            conversation: None,
            recorder,
            tool_recorder: Arc::new(crate::contracts::NoopToolExecutionRecorder),
            terminal_factory: None,
            turn: Some(ModelTurnAttribution {
                events,
                session_id,
                thread_id,
                turn_id,
            }),
        }
    }

    pub(crate) fn with_model_options(
        mut self,
        options: Option<(
            crate::domain::ModelRef,
            std::collections::BTreeMap<String, String>,
        )>,
    ) -> Self {
        self.model_options = options;
        self
    }

    pub fn scope(&self) -> &ExecutionScope {
        &self.scope
    }

    pub(crate) fn with_conversation(
        mut self,
        reader: Arc<dyn crate::contracts::ConversationReader>,
    ) -> Self {
        self.conversation = Some(reader);
        self
    }

    pub fn with_tool_recorder(
        mut self,
        recorder: Arc<dyn crate::contracts::ToolExecutionRecorder>,
    ) -> Self {
        self.tool_recorder = recorder;
        self
    }
    pub(crate) fn tool_recorder(&self) -> Arc<dyn crate::contracts::ToolExecutionRecorder> {
        self.tool_recorder.clone()
    }

    pub(crate) fn with_tool_terminal_registry(
        mut self,
        registry: Arc<dyn crate::contracts::ToolTerminalHost>,
    ) -> Self {
        if let Some(turn) = &self.turn {
            self.terminal_factory = Some(super::tool_terminal_binding::for_turn(
                registry,
                turn.events.clone(),
                EventContext::new(turn.session_id, turn.thread_id, Some(turn.turn_id)),
            ));
        }
        self
    }

    pub(crate) fn tool_terminal_factory(
        &self,
    ) -> Option<super::tool_terminal_binding::ToolTerminalFactory> {
        self.terminal_factory.clone()
    }

    pub(crate) fn tool_observer(&self) -> Option<Arc<dyn super::ToolExecutionObserver>> {
        self.turn.as_ref().map(|turn| {
            super::tool_terminal_binding::observer_for_turn(
                turn.events.clone(),
                EventContext::new(turn.session_id, turn.thread_id, Some(turn.turn_id)),
            )
        })
    }

    pub(crate) fn conversation_reader(
        &self,
    ) -> Option<Arc<dyn crate::contracts::ConversationReader>> {
        self.conversation.clone()
    }

    pub fn recorder(&self) -> Arc<dyn ExecutionRecorder> {
        self.recorder.clone()
    }

    pub fn attribution(&self) -> crate::contracts::ExecutionAttribution {
        match &self.turn {
            Some(turn) => crate::contracts::ExecutionAttribution::for_turn(
                self.scope.execution_id,
                turn.session_id,
                turn.thread_id,
                turn.turn_id,
            ),
            None => crate::contracts::ExecutionAttribution::detached(self.scope.execution_id),
        }
    }

    fn bind_request(&self, request: &mut CanonicalModelRequest) -> Result<()> {
        let key = crate::contracts::MODEL_SESSION_OPTIONS_KEY;
        if let Some(metadata) = request.metadata.as_object_mut() {
            metadata.remove(key);
        }
        if let Some((model, options)) = &self.model_options
            && model == &request.model
        {
            if request.metadata.is_null() {
                request.metadata = serde_json::Value::Object(Default::default());
            }
            let metadata = request
                .metadata
                .as_object_mut()
                .ok_or_else(|| anyhow!("model session options require object metadata"))?;
            metadata.insert(key.into(), serde_json::to_value(options)?);
        }
        let Some(turn) = &self.turn else {
            if let Some(key) = RESERVED_ATTRIBUTION_KEYS
                .iter()
                .find(|key| request.client_metadata.contains_key(**key))
            {
                return Err(anyhow!(
                    "detached model execution cannot claim reserved client_metadata.{key}"
                ));
            }
            return Ok(());
        };

        bind_reserved_id(request, "session_id", turn.session_id)?;
        bind_reserved_id(request, "thread_id", turn.thread_id)?;
        bind_reserved_id(request, "turn_id", turn.turn_id)?;
        Ok(())
    }

    async fn emit_delta(&self, event: Event) {
        let Some(turn) = &self.turn else {
            return;
        };
        let context = EventContext::new(turn.session_id, turn.thread_id, Some(turn.turn_id));
        // A failed presentation sink must not fail a model call.
        let _ = turn.events.emit(context, event).await;
    }

    async fn emit_delta_before_deadline(
        &self,
        event: Event,
        deadline: Option<tokio::time::Instant>,
        cancellation: &crate::contracts::CancellationToken,
    ) -> bool {
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => false,
            _ = wait_for_deadline(deadline), if deadline.is_some() => false,
            _ = self.emit_delta(event) => true,
        }
    }
}

/// A model capability bound immutably to one `ExecutionScope`.
///
/// The provider service may be shared, but attribution and cancellation never
/// live in that shared service.
pub struct BoundModel {
    service: Arc<ModelService>,
    binding: ModelExecutionBinding,
    model_timeout_ms: u64,
    hooks: Arc<dyn crate::contracts::ExecutionHooks>,
    hook_attribution: crate::contracts::ExecutionAttribution,
    hook_cwd: PathBuf,
    tool_authority: Option<crate::core::BoundTools>,
}

impl BoundModel {
    pub(crate) fn new(
        service: Arc<ModelService>,
        binding: ModelExecutionBinding,
        model_timeout_ms: u64,
    ) -> Self {
        let hook_attribution = binding.attribution();
        Self {
            service,
            binding,
            model_timeout_ms,
            hooks: Arc::new(crate::contracts::NoExecutionHooks),
            hook_attribution,
            hook_cwd: PathBuf::new(),
            tool_authority: None,
        }
    }

    pub fn binding(&self) -> &ModelExecutionBinding {
        &self.binding
    }

    pub(crate) fn with_tool_authority(mut self, tools: crate::core::BoundTools) -> Self {
        self.tool_authority = Some(tools);
        self
    }

    pub(crate) fn with_hooks(
        mut self,
        hooks: Arc<dyn crate::contracts::ExecutionHooks>,
        attribution: crate::contracts::ExecutionAttribution,
        cwd: PathBuf,
    ) -> Self {
        self.hooks = hooks;
        self.hook_attribution = attribution;
        self.hook_cwd = cwd;
        self
    }

    fn deadline(&self) -> Option<tokio::time::Instant> {
        (self.model_timeout_ms != 0)
            .then(|| tokio::time::Instant::now() + Duration::from_millis(self.model_timeout_ms))
    }

    async fn stream_with_deadline(
        &self,
        request: CanonicalModelRequest,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<RecordedModelStream> {
        let request = self.apply_before_model(request).await?;
        let exchange_id = new_exchange_id();

        self.binding
            .recorder
            .model_request_recorded(
                exchange_id,
                current_model_call_origin(),
                crate::core::model_call_scope::current_operation_owner(),
                &request,
            )
            .await?;

        let progress = CompletedMessageProgress::new(&request);
        let cancellation =
            crate::core::model_call_scope::operation_cancellation(&self.binding.scope.cancellation);
        let recorder = self.binding.recorder();
        let stream = tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                let failure = crate::model_standard::ModelFailure::from_error(&model_cancelled());
                return Err(record_failure(&recorder, exchange_id, failure).await?.into());
            },
            _ = wait_for_deadline(deadline), if deadline.is_some() => {
                let error = model_timeout(self.model_timeout_ms);
                let failure = progress.attach_to_failure(
                    crate::model_standard::ModelFailure::from_error(&error),
                );
                let failure = record_failure(&recorder, exchange_id, failure).await?;
                return Err(anyhow::Error::new(failure));
            }
            result = self.service.start_prepared(request) => match result {
                Ok(stream) => stream,
                Err(error) => {
                    let failure = progress.attach_to_failure(
                        crate::model_standard::ModelFailure::from_error(&error),
                    );
                    let failure = record_failure(&recorder, exchange_id, failure).await?;
                    return Err(anyhow::Error::new(failure));
                }
            },
        };

        Ok(bound_recording_stream(
            stream,
            progress,
            recorder,
            exchange_id,
            cancellation,
            deadline,
            self.model_timeout_ms,
        ))
    }
}

#[async_trait]
impl Model for BoundModel {
    fn id(&self) -> std::borrow::Cow<'static, str> {
        self.service.id()
    }

    fn capabilities(&self, model: &ModelRef) -> anyhow::Result<ModelCapabilities> {
        self.service.capabilities(model)
    }

    fn provider_hosted_tools(&self, model: &ModelRef) -> anyhow::Result<Vec<ToolSpec>> {
        self.service.provider_hosted_tools(model)
    }

    async fn estimate_input(
        &self,
        request: crate::contracts::ModelInputEstimateRequest,
    ) -> Result<Option<crate::contracts::ModelInputEstimate>> {
        request.validate().map_err(anyhow::Error::msg)?;
        let cancellation =
            crate::core::model_call_scope::operation_cancellation(&self.binding.scope.cancellation);
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(model_cancelled()),
            _ = wait_for_deadline(self.deadline()), if self.model_timeout_ms != 0 => Err(model_timeout(self.model_timeout_ms)),
            result = self.service.estimate_input(request) => result,
        }
    }

    async fn stream(&self, request: CanonicalModelRequest) -> Result<ModelEventStream> {
        let deadline = self.deadline();
        let auxiliary = current_model_call_origin() == crate::contracts::ModelCallOrigin::Auxiliary;
        let suppress = request.operation == ModelOperation::Compact
            || request
                .metadata
                .get("suppress_stream_deltas")
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
        let stream = self.stream_with_deadline(request, deadline).await?;
        if auxiliary {
            return Ok(stream.into_inner());
        }
        Ok(presentation::present_stream(
            stream,
            self.binding.clone(),
            suppress,
            deadline,
            crate::core::model_call_scope::operation_cancellation(&self.binding.scope.cancellation),
        ))
    }
}

fn bind_reserved_id(
    request: &mut CanonicalModelRequest,
    key: &str,
    bound: uuid::Uuid,
) -> Result<()> {
    if let Some(value) = request.client_metadata.get(key) {
        let requested = value
            .parse::<uuid::Uuid>()
            .map_err(|error| anyhow!("invalid model request client_metadata.{key}: {error}"))?;
        if requested != bound {
            return Err(anyhow!(
                "model request client_metadata.{key} {requested} conflicts with bound value {bound}"
            ));
        }
    } else {
        request
            .client_metadata
            .insert(key.to_owned(), bound.to_string());
    }
    Ok(())
}

async fn record_failure(
    recorder: &Arc<dyn ExecutionRecorder>,
    exchange_id: ExchangeId,
    failure: crate::model_standard::ModelFailure,
) -> Result<crate::model_standard::ModelFailure> {
    recorder.model_error_recorded(exchange_id, &failure).await?;
    Ok(failure)
}

async fn wait_for_deadline(deadline: Option<tokio::time::Instant>) {
    tokio::time::sleep_until(deadline.expect("deadline branch is disabled without a deadline"))
        .await;
}

fn model_timeout(model_timeout_ms: u64) -> anyhow::Error {
    crate::model_standard::ModelFailure::other(format!(
        "model request timed out after {model_timeout_ms}ms"
    ))
    .into()
}

fn model_cancelled() -> anyhow::Error {
    crate::model_standard::ModelFailure::new(
        crate::model_standard::ModelFailureKind::Interrupted,
        "model execution canceled",
    )
    .into()
}

#[cfg(test)]
#[path = "bound_model_tests.rs"]
mod tests;
