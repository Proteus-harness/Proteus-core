use std::sync::Arc;

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use futures_util::StreamExt;

use crate::{
    contracts::{Model, ModelEventStream},
    domain::{ModelRef, ToolSpec},
    model_standard::{
        CanonicalModelRequest, ModelCapabilities, ModelResponseValidationContext, ModelStreamEvent,
        RequestShaper,
    },
};

/// Shared model provider plus canonical request shaping.
///
/// Execution identity, cancellation and event/journal attribution deliberately
/// live in `BoundModel`, so this service is safe to share between executions.
pub struct ModelService {
    adapter: Arc<dyn Model>,
    shaper: RequestShaper,
}

impl ModelService {
    pub fn new(adapter: Arc<dyn Model>) -> Self {
        Self {
            adapter,
            shaper: RequestShaper,
        }
    }

    pub(crate) fn prepare_request(
        &self,
        request: CanonicalModelRequest,
    ) -> Result<CanonicalModelRequest> {
        let capabilities = self.adapter.capabilities(&request.model)?;
        self.shaper.shape(request, &capabilities)
    }

    pub(crate) async fn start_prepared(
        &self,
        request: CanonicalModelRequest,
    ) -> Result<ModelEventStream> {
        self.adapter.stream(request).await
    }
}

#[async_trait]
impl Model for ModelService {
    fn id(&self) -> std::borrow::Cow<'static, str> {
        self.adapter.id()
    }

    fn capabilities(&self, model: &ModelRef) -> anyhow::Result<ModelCapabilities> {
        self.adapter.capabilities(model)
    }

    fn provider_hosted_tools(&self, model: &ModelRef) -> anyhow::Result<Vec<ToolSpec>> {
        self.adapter.provider_hosted_tools(model)
    }

    fn session_options(
        &self,
        model: &ModelRef,
    ) -> Result<Vec<crate::contracts::ModelSessionOption>> {
        self.adapter.session_options(model)
    }

    async fn catalog(&self) -> Result<Option<crate::contracts::ModelCatalog>> {
        self.adapter.catalog().await
    }

    async fn quota(&self) -> Result<Option<crate::contracts::ModelQuotaSnapshot>> {
        self.adapter.quota().await
    }

    async fn estimate_input(
        &self,
        request: crate::contracts::ModelInputEstimateRequest,
    ) -> Result<Option<crate::contracts::ModelInputEstimate>> {
        let validation = request.validation_context().map_err(anyhow::Error::msg)?;
        let result = self.adapter.estimate_input(request).await?;
        if let Some(estimate) = &result {
            validation
                .validate_response(estimate)
                .map_err(anyhow::Error::msg)?;
        }
        Ok(result)
    }

    async fn stream(&self, request: CanonicalModelRequest) -> Result<ModelEventStream> {
        let request = self.prepare_request(request)?;
        let validation = ModelResponseValidationContext::from_request(&request).into_owned();
        let stream = self.start_prepared(request).await?;
        Ok(validating_stream(stream, validation))
    }
}

fn validating_stream(
    mut stream: ModelEventStream,
    validation: ModelResponseValidationContext<'static>,
) -> ModelEventStream {
    Box::pin(async_stream::stream! {
        let terminal = loop {
            let event = match stream.next().await {
                Some(Ok(event)) => event,
                Some(Err(error)) => break Err(error),
                None => break Err(anyhow!("model stream ended without Response event")),
            };
            match &event {
                ModelStreamEvent::Response { response } => {
                    if let Err(error) = validation.validate_response(response) {
                        break Err(anyhow!("model protocol error: {error}"));
                    }
                    break Ok(event);
                }
                ModelStreamEvent::Error { .. } => break Ok(event),
                _ => yield Ok(event),
            }
        };
        // A reader may keep this wrapper without polling again after its terminal item.
        drop(stream);
        drop(validation);
        yield terminal;
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        contracts::{
            CancellationToken, EventEmitter, EventSink, ExecutionScope, Model,
            NoopExecutionRecorder,
        },
        core::{BoundModel, ModelExecutionBinding},
        domain::{
            Event, EventEnvelope, ModelRef, ToolCall, ToolCallSurface, ToolSafety, ToolSpec,
            ToolSurface, new_call_id, new_session_id, new_thread_id, new_turn_id,
        },
        model_standard::{
            CanonicalMessage, CanonicalModelResponse, ContentPart, FinishReason, MessageRole,
            ModelStreamEvent,
        },
    };
    use futures_util::stream;
    use tokio::sync::Mutex as AsyncMutex;

    /// Адаптер, отдающий зафиксированный список stream events.
    struct ScriptedAdapter {
        events: std::sync::Mutex<Option<Vec<ModelStreamEvent>>>,
        capabilities: ModelCapabilities,
    }

    impl ScriptedAdapter {
        fn new(events: Vec<ModelStreamEvent>) -> Self {
            Self {
                events: std::sync::Mutex::new(Some(events)),
                capabilities: ModelCapabilities::empty(),
            }
        }

        fn with_capabilities(mut self, capabilities: ModelCapabilities) -> Self {
            self.capabilities = capabilities;
            self
        }
    }

    #[async_trait]
    impl Model for ScriptedAdapter {
        fn id(&self) -> std::borrow::Cow<'static, str> {
            "scripted".into()
        }
        fn capabilities(&self, _model: &ModelRef) -> anyhow::Result<ModelCapabilities> {
            Ok(self.capabilities.clone())
        }
        async fn stream(&self, _request: CanonicalModelRequest) -> Result<ModelEventStream> {
            let events = self
                .events
                .lock()
                .unwrap()
                .take()
                .unwrap_or_default()
                .into_iter()
                .map(Ok)
                .collect::<Vec<_>>();
            Ok(Box::pin(stream::iter(events)))
        }
    }

    #[derive(Default)]
    struct CollectingSink {
        events: AsyncMutex<Vec<EventEnvelope>>,
    }

    #[async_trait]
    impl EventSink for CollectingSink {
        async fn append(&self, envelope: EventEnvelope) -> Result<()> {
            self.events.lock().await.push(envelope);
            Ok(())
        }
    }

    fn final_response() -> CanonicalModelResponse {
        CanonicalModelResponse::new(
            CanonicalMessage::text(MessageRole::Assistant, "hello"),
            Vec::new(),
            FinishReason::Stop,
        )
    }

    fn sample_request() -> CanonicalModelRequest {
        CanonicalModelRequest::new(
            ModelRef::new("scripted", "x"),
            vec![CanonicalMessage::text(MessageRole::User, "hi")],
        )
    }

    #[tokio::test]
    async fn response_tool_surface_must_match_the_shaped_request() {
        let call = ToolCall::new(new_call_id(), "apply_patch", serde_json::json!(""))
            .with_surface(ToolCallSurface::Function)
            .with_raw_arguments("");
        let response = CanonicalModelResponse::new(
            CanonicalMessage::new(
                MessageRole::Assistant,
                vec![ContentPart::ToolCall { call: call.clone() }],
            ),
            vec![call],
            FinishReason::ToolCalls,
        );
        let adapter = Arc::new(
            ScriptedAdapter::new(vec![ModelStreamEvent::Response { response }]).with_capabilities(
                ModelCapabilities::empty()
                    .with_tools(true)
                    .with_freeform_tools(true),
            ),
        );
        let service = ModelService::new(adapter);
        let request = sample_request().with_tools(vec![
            ToolSpec::new(
                "apply_patch",
                "Apply a patch",
                serde_json::json!({}),
                ToolSafety::WritesFiles,
            )
            .with_surface(ToolSurface::freeform_lark("start: \"*** Begin Patch\"")),
        ]);

        let error = service
            .complete(request)
            .await
            .expect_err("surface mismatch must fail before tool execution");
        assert!(
            error.to_string().contains("model protocol error"),
            "{error}"
        );
        assert!(
            error
                .to_string()
                .contains("used function surface, but request declared freeform surface"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn complete_returns_response_drained_from_stream() {
        let adapter = Arc::new(ScriptedAdapter::new(vec![
            ModelStreamEvent::TextDelta {
                message_id: proteus_contracts::domain::new_message_id(),
                phase: None,
                text: "he".into(),
            },
            ModelStreamEvent::TextDelta {
                message_id: proteus_contracts::domain::new_message_id(),
                phase: None,
                text: "llo".into(),
            },
            ModelStreamEvent::Response {
                response: final_response(),
            },
        ]));
        let service = ModelService::new(adapter);
        let response = service.complete(sample_request()).await.unwrap();
        assert_eq!(response.finish_reason, FinishReason::Stop);
    }

    #[tokio::test]
    async fn empty_final_response_is_not_rewritten_by_model_service() {
        let empty = CanonicalModelResponse::new(
            CanonicalMessage::new(MessageRole::Assistant, Vec::new()),
            Vec::new(),
            FinishReason::Stop,
        )
        .with_end_turn(false);
        let adapter = Arc::new(ScriptedAdapter::new(vec![
            ModelStreamEvent::TextDelta {
                message_id: proteus_contracts::domain::new_message_id(),
                phase: None,
                text: "the time ".into(),
            },
            ModelStreamEvent::TextDelta {
                message_id: proteus_contracts::domain::new_message_id(),
                phase: None,
                text: "is 12:00".into(),
            },
            ModelStreamEvent::Response { response: empty },
        ]));
        let service = ModelService::new(adapter);
        let response = service.complete(sample_request()).await.unwrap();
        assert!(response.messages[0].parts.is_empty());
        assert_eq!(response.finish_reason, FinishReason::Stop);
        assert_eq!(response.end_turn, Some(false));
    }

    #[tokio::test]
    async fn terminal_response_releases_adapter_before_the_reader_polls_again() {
        let owner = Arc::new(());
        let held = Arc::downgrade(&owner);
        let events = stream::iter([Ok(ModelStreamEvent::Response {
            response: final_response(),
        })])
        .inspect(move |_| {
            let _ = &owner;
        });
        let request = sample_request();
        let validation = ModelResponseValidationContext::from_request(&request).into_owned();
        let mut stream = validating_stream(Box::pin(events), validation);

        assert!(matches!(
            stream.next().await.unwrap().unwrap(),
            ModelStreamEvent::Response { .. }
        ));
        assert!(held.upgrade().is_none());
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn deltas_flow_to_emitter_when_context_set() {
        let adapter = Arc::new(ScriptedAdapter::new(vec![
            ModelStreamEvent::TextDelta {
                message_id: proteus_contracts::domain::new_message_id(),
                phase: None,
                text: "foo".into(),
            },
            ModelStreamEvent::ToolCallDelta {
                call_id: "call-1".into(),
                name: None,
                args_delta: "{\"a".into(),
            },
            ModelStreamEvent::ReasoningSummaryDelta {
                text: "thinking".into(),
            },
            ModelStreamEvent::Response {
                response: final_response(),
            },
        ]));
        let service = Arc::new(ModelService::new(adapter));
        let sink = Arc::new(CollectingSink::default());
        let emitter = Arc::new(EventEmitter::new(sink.clone()));
        let model = BoundModel::new(
            service,
            ModelExecutionBinding::for_turn(
                ExecutionScope::fresh(CancellationToken::new()),
                emitter,
                new_session_id(),
                new_thread_id(),
                new_turn_id(),
                Arc::new(NoopExecutionRecorder),
            ),
            0,
        );

        let _ = model.complete(sample_request()).await.unwrap();
        let captured = sink.events.lock().await;
        let kinds: Vec<&str> = captured
            .iter()
            .map(|e| match &e.event {
                Event::AssistantTextDelta { .. } => "text",
                Event::AssistantMessageCompleted { .. } => "completed",
                Event::AssistantToolArgsDelta { .. } => "tool",
                Event::AssistantReasoningDelta { .. } => "reasoning",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, vec!["text", "tool", "reasoning", "completed"]);
    }

    #[tokio::test]
    async fn reasoning_has_independent_byte_offsets_and_authoritative_completion_once() {
        let message = CanonicalMessage::new(
            MessageRole::Assistant,
            vec![
                ContentPart::Reasoning {
                    text: "Мысль".into(),
                    signature: Some("opaque".into()),
                },
                ContentPart::Text {
                    text: "answer".into(),
                },
            ],
        );
        let id = message.id;
        let response = CanonicalModelResponse::new(message.clone(), vec![], FinishReason::Stop);
        let adapter = Arc::new(ScriptedAdapter::new(vec![
            ModelStreamEvent::ReasoningDelta {
                message_id: id,
                text: "Мы".into(),
            },
            ModelStreamEvent::TextDelta {
                message_id: id,
                phase: None,
                text: "a".into(),
            },
            ModelStreamEvent::ReasoningDelta {
                message_id: id,
                text: "сль".into(),
            },
            ModelStreamEvent::MessageCompleted { message },
            ModelStreamEvent::Response { response },
        ]));
        let sink = Arc::new(CollectingSink::default());
        let model = BoundModel::new(
            Arc::new(ModelService::new(adapter)),
            ModelExecutionBinding::for_turn(
                ExecutionScope::fresh(CancellationToken::new()),
                Arc::new(EventEmitter::new(sink.clone())),
                new_session_id(),
                new_thread_id(),
                new_turn_id(),
                Arc::new(NoopExecutionRecorder),
            ),
            0,
        );
        model.complete(sample_request()).await.unwrap();
        let captured = sink.events.lock().await;
        assert_eq!(
            captured.len(),
            5,
            "terminal response must not repeat completed item channels"
        );
        assert!(
            matches!(&captured[0].event, Event::AssistantReasoningTextDelta { message_id, offset:0, text } if *message_id == id && text == "Мы")
        );
        assert!(matches!(
            &captured[1].event,
            Event::AssistantTextDelta { offset: 0, .. }
        ));
        assert!(
            matches!(&captured[2].event, Event::AssistantReasoningTextDelta { offset, text, .. } if *offset == "Мы".len() && text == "сль")
        );
        assert!(
            matches!(&captured[3].event, Event::AssistantReasoningMessageCompleted { message_id, text } if *message_id == id && text == "Мысль")
        );
        assert!(
            matches!(&captured[4].event, Event::AssistantMessageCompleted { message_id, text, .. } if *message_id == id && text == "answer")
        );
    }

    #[tokio::test]
    async fn request_metadata_can_suppress_stream_deltas() {
        let adapter = Arc::new(ScriptedAdapter::new(vec![
            ModelStreamEvent::ReasoningDelta {
                message_id: proteus_contracts::domain::new_message_id(),
                text: "readable".into(),
            },
            ModelStreamEvent::TextDelta {
                message_id: proteus_contracts::domain::new_message_id(),
                phase: None,
                text: "foo".into(),
            },
            ModelStreamEvent::ReasoningSummaryDelta {
                text: "thinking".into(),
            },
            ModelStreamEvent::Response {
                response: final_response(),
            },
        ]));
        let service = Arc::new(ModelService::new(adapter));
        let sink = Arc::new(CollectingSink::default());
        let emitter = Arc::new(EventEmitter::new(sink.clone()));
        let model = BoundModel::new(
            service,
            ModelExecutionBinding::for_turn(
                ExecutionScope::fresh(CancellationToken::new()),
                emitter,
                new_session_id(),
                new_thread_id(),
                new_turn_id(),
                Arc::new(NoopExecutionRecorder),
            ),
            0,
        );

        let request = sample_request().with_metadata(serde_json::json!({
            "suppress_stream_deltas": true,
        }));
        let response = model.complete(request).await.unwrap();

        assert_eq!(response.finish_reason, FinishReason::Stop);
        assert!(sink.events.lock().await.is_empty());
    }

    #[tokio::test]
    async fn deltas_dropped_silently_without_emitter() {
        let adapter = Arc::new(ScriptedAdapter::new(vec![
            ModelStreamEvent::TextDelta {
                message_id: proteus_contracts::domain::new_message_id(),
                phase: None,
                text: "hi".into(),
            },
            ModelStreamEvent::Response {
                response: final_response(),
            },
        ]));
        let service = Arc::new(ModelService::new(adapter));
        let model = BoundModel::new(
            service,
            ModelExecutionBinding::detached(ExecutionScope::fresh(CancellationToken::new())),
            0,
        );
        let response = model.complete(sample_request()).await.unwrap();
        assert_eq!(response.finish_reason, FinishReason::Stop);
    }

    #[tokio::test]
    async fn stream_error_propagates_as_anyhow() {
        let failure = crate::model_standard::ModelFailure::new(
            crate::model_standard::ModelFailureKind::Retryable {
                retry_delay_ms: Some(17),
            },
            "provider exploded",
        )
        .with_completed_messages(vec![CanonicalMessage::text(
            MessageRole::Assistant,
            "completed before failure",
        )]);
        let adapter = Arc::new(ScriptedAdapter::new(vec![ModelStreamEvent::Error {
            failure: failure.clone(),
        }]));
        let service = ModelService::new(adapter);
        let err = service.complete(sample_request()).await.unwrap_err();
        assert_eq!(
            crate::model_standard::ModelFailure::from_error(&err),
            failure
        );
    }

    #[tokio::test]
    async fn stream_ending_with_text_without_response_is_error() {
        let adapter = Arc::new(ScriptedAdapter::new(vec![ModelStreamEvent::TextDelta {
            message_id: proteus_contracts::domain::new_message_id(),
            phase: None,
            text: "foo".into(),
        }]));
        let service = ModelService::new(adapter);
        let err = service.complete(sample_request()).await.unwrap_err();
        assert!(err.to_string().contains("without Response"), "{err}");
    }

    #[tokio::test]
    async fn stream_ending_without_text_or_response_is_error() {
        let adapter = Arc::new(ScriptedAdapter::new(Vec::new()));
        let service = ModelService::new(adapter);
        let err = service.complete(sample_request()).await.unwrap_err();
        assert!(err.to_string().contains("without Response"), "{err}");
    }

    #[tokio::test]
    async fn stream_ending_with_tool_delta_without_response_is_error() {
        let adapter = Arc::new(ScriptedAdapter::new(vec![
            ModelStreamEvent::TextDelta {
                message_id: proteus_contracts::domain::new_message_id(),
                phase: None,
                text: "calling".into(),
            },
            ModelStreamEvent::ToolCallDelta {
                call_id: "call-1".into(),
                name: Some("read_file".into()),
                args_delta: "{}".into(),
            },
        ]));
        let service = ModelService::new(adapter);
        let err = service.complete(sample_request()).await.unwrap_err();
        assert!(err.to_string().contains("without Response"), "{err}");
    }
}
