use futures_util::stream;

use super::*;
use crate::{
    domain::{ToolCall, new_part_id},
    model_standard::{CanonicalPart, MessagePhase, ModelFailure, PartProvenance, PartScope},
};

struct ProgressAdapter {
    events: std::sync::Mutex<Option<Vec<ModelStreamEvent>>>,
}

struct StartFailureAdapter {
    failure: ModelFailure,
}

#[async_trait]
impl Model for StartFailureAdapter {
    fn id(&self) -> std::borrow::Cow<'static, str> {
        "start-failure-progress".into()
    }

    fn capabilities(&self, _model: &ModelRef) -> anyhow::Result<ModelCapabilities> {
        Ok(ModelCapabilities::empty())
    }

    async fn stream(&self, _request: CanonicalModelRequest) -> Result<ModelEventStream> {
        Err(anyhow::Error::new(self.failure.clone()))
    }
}

struct CompletedThenPendingAdapter {
    message: CanonicalMessage,
}

#[async_trait]
impl Model for CompletedThenPendingAdapter {
    fn id(&self) -> std::borrow::Cow<'static, str> {
        "completed-then-pending".into()
    }

    fn capabilities(&self, _model: &ModelRef) -> anyhow::Result<ModelCapabilities> {
        Ok(ModelCapabilities::empty())
    }

    async fn stream(&self, _request: CanonicalModelRequest) -> Result<ModelEventStream> {
        let message = self.message.clone();
        Ok(Box::pin(async_stream::try_stream! {
            yield ModelStreamEvent::MessageCompleted { message };
            futures_util::future::pending::<()>().await;
        }))
    }
}

impl ProgressAdapter {
    fn new(events: Vec<ModelStreamEvent>) -> Self {
        Self {
            events: std::sync::Mutex::new(Some(events)),
        }
    }
}

#[async_trait]
impl Model for ProgressAdapter {
    fn id(&self) -> std::borrow::Cow<'static, str> {
        "failure-progress".into()
    }

    fn capabilities(&self, _model: &ModelRef) -> anyhow::Result<ModelCapabilities> {
        Ok(ModelCapabilities::empty())
    }

    async fn stream(&self, _request: CanonicalModelRequest) -> Result<ModelEventStream> {
        let events = self.events.lock().unwrap().take().unwrap();
        Ok(Box::pin(stream::iter(events.into_iter().map(Ok))))
    }
}

fn completed(text: &str, phase: MessagePhase) -> CanonicalMessage {
    CanonicalMessage::text(MessageRole::Assistant, text).with_phase(phase)
}

fn recording_model(
    events: Vec<ModelStreamEvent>,
) -> (BoundModel, Arc<CollectingExecutionRecorder>) {
    let recorder = Arc::new(CollectingExecutionRecorder::default());
    let binding = ModelExecutionBinding::with_recorder(
        ExecutionScope::fresh(CancellationToken::new()),
        recorder.clone(),
    );
    let service = Arc::new(ModelService::new(Arc::new(ProgressAdapter::new(events))));
    (BoundModel::new(service, binding, 0), recorder)
}

#[tokio::test]
async fn presentation_keeps_only_turn_attribution_and_preserves_recorded_stream() {
    struct UnusedConversation;
    #[async_trait]
    impl crate::contracts::ConversationReader for UnusedConversation {
        async fn read(&self) -> Result<crate::contracts::ConversationSnapshot> {
            panic!("presentation must not read conversation state");
        }
    }

    for (turn_scoped, suppress) in [(false, false), (true, true), (true, false)] {
        let sink = Arc::new(CollectingSink::default());
        let recorder = Arc::new(CollectingExecutionRecorder::default());
        let scope = ExecutionScope::fresh(CancellationToken::new());
        let binding = if turn_scoped {
            ModelExecutionBinding::for_turn(
                scope,
                Arc::new(EventEmitter::new(sink.clone())),
                new_session_id(),
                new_thread_id(),
                new_turn_id(),
                recorder.clone(),
            )
        } else {
            ModelExecutionBinding::with_recorder(scope, recorder.clone())
        };
        let conversation = Arc::new(UnusedConversation);
        let witness = Arc::downgrade(&conversation);
        let answer = completed("да 🦀", MessagePhase::FinalAnswer);
        let adapter = ProgressAdapter::new(vec![
            ModelStreamEvent::TextDelta {
                message_id: answer.id,
                phase: answer.phase,
                text: "да ".into(),
            },
            ModelStreamEvent::TextDelta {
                message_id: answer.id,
                phase: answer.phase,
                text: "🦀".into(),
            },
            ModelStreamEvent::MessageCompleted {
                message: answer.clone(),
            },
            ModelStreamEvent::Response {
                response: CanonicalModelResponse::new(answer.clone(), vec![], FinishReason::Stop),
            },
        ]);
        let model = BoundModel::new(
            Arc::new(ModelService::new(Arc::new(adapter))),
            binding.with_conversation(conversation),
            0,
        );
        let request = request("failure-progress", "visible projection")
            .with_metadata(serde_json::json!({"suppress_stream_deltas": suppress}));
        let items = model.stream(request).await.unwrap();
        drop(model);
        assert!(
            witness.upgrade().is_none(),
            "the stream kept an unused conversation reader"
        );
        let items = items.collect::<Vec<_>>().await;
        assert!(matches!(
            &items[..],
            [
                Ok(ModelStreamEvent::TextDelta { text: first, .. }),
                Ok(ModelStreamEvent::TextDelta { text: second, .. }),
                Ok(ModelStreamEvent::MessageCompleted { message }),
                Ok(ModelStreamEvent::Response { response }),
            ] if first == "да " && second == "🦀" && message == &answer && response.messages == [answer.clone()]
        ));
        let facts = recorder.facts.lock().await;
        assert!(facts.errors.is_empty());
        assert_eq!(facts.requests.len(), 1);
        assert_eq!(facts.responses.len(), 1);
        assert_eq!(facts.requests[0].0, facts.responses[0].0);
        assert_eq!(facts.responses[0].1.messages, [answer.clone()]);

        let events = sink.events.lock().await;
        if turn_scoped && !suppress {
            assert!(matches!(
                &events.iter().map(|envelope| &envelope.event).collect::<Vec<_>>()[..],
                [
                    Event::AssistantTextDelta { offset: 0, text: first, .. },
                    Event::AssistantTextDelta { offset, text: second, .. },
                    Event::AssistantMessageCompleted { message_id, text, .. },
                ] if first == "да " && *offset == "да ".len() && second == "🦀"
                  && *message_id == answer.id && text == "да 🦀"
            ));
        } else {
            assert!(events.is_empty());
        }
    }
}

#[tokio::test]
async fn terminal_output_cannot_revise_or_omit_an_accepted_completed_item() {
    let accepted = completed("authoritative item", MessagePhase::Commentary);
    for changed in [false, true] {
        let terminal = if changed {
            let mut message = accepted.clone();
            message.parts[0].payload = ContentPart::Text {
                text: "revised item".into(),
            };
            message
        } else {
            completed("different item", MessagePhase::FinalAnswer)
        };
        let (model, recorder) = recording_model(vec![
            ModelStreamEvent::MessageCompleted {
                message: accepted.clone(),
            },
            ModelStreamEvent::Response {
                response: CanonicalModelResponse::new(terminal, vec![], FinishReason::Stop),
            },
        ]);
        let error = model
            .complete(request("failure-progress", "terminal validation"))
            .await
            .unwrap_err();
        let failure = ModelFailure::from_error(&error);
        assert!(
            failure
                .message
                .contains("terminal response changed completed model message")
        );
        assert_eq!(failure.completed_messages, [accepted.clone()]);
        assert!(recorder.facts.lock().await.responses.is_empty());
    }
    let mut terminal = accepted.clone();
    terminal.parts[0].part_id = new_part_id();
    let (model, _) = recording_model(vec![
        ModelStreamEvent::MessageCompleted {
            message: accepted.clone(),
        },
        ModelStreamEvent::MessageCompleted {
            message: terminal.clone(),
        },
        ModelStreamEvent::Response {
            response: CanonicalModelResponse::new(terminal, vec![], FinishReason::Stop),
        },
    ]);
    let events = model
        .stream(request("failure-progress", "stable identity"))
        .await
        .unwrap()
        .collect::<Vec<_>>()
        .await;
    assert_eq!(
        events.len(),
        2,
        "duplicate completion is not delivered twice"
    );
    let Ok(ModelStreamEvent::Response { response }) = &events[1] else {
        panic!("missing response");
    };
    assert_eq!(response.messages, [accepted]);
}

#[tokio::test]
async fn completed_messages_are_attached_on_eof_even_when_deltas_are_suppressed() {
    let message = completed("durable before EOF", MessagePhase::Commentary);
    let (model, recorder) = recording_model(vec![
        ModelStreamEvent::MessageCompleted {
            message: message.clone(),
        },
        ModelStreamEvent::TextDelta {
            message_id: crate::domain::new_message_id(),
            phase: Some(MessagePhase::Commentary),
            text: "unfinished".to_owned(),
        },
    ]);
    let request = request("failure-progress", "eof").with_metadata(serde_json::json!({
        "suppress_stream_deltas": true,
    }));

    let error = model.complete(request).await.unwrap_err();
    let failure = ModelFailure::from_error(&error);
    assert_eq!(failure.completed_messages, [message.clone()]);
    let facts = recorder.facts.lock().await;
    assert_eq!(facts.errors.len(), 1);
    assert_eq!(facts.errors[0].2, [message]);
    assert!(facts.responses.is_empty());
}

#[tokio::test]
async fn embedded_failure_progress_merges_without_comparing_generated_part_ids() {
    let first = completed("first", MessagePhase::Commentary);
    let mut duplicate = first.clone();
    for part in &mut duplicate.parts {
        part.part_id = new_part_id();
    }
    let second = completed("second", MessagePhase::FinalAnswer);
    let kind = crate::model_standard::ModelFailureKind::Retryable {
        retry_delay_ms: Some(17),
    };
    let failure = ModelFailure::new(kind, "provider stopped")
        .with_completed_messages(vec![duplicate, second.clone()]);
    let (model, recorder) = recording_model(vec![
        ModelStreamEvent::MessageCompleted {
            message: first.clone(),
        },
        ModelStreamEvent::Error { failure },
    ]);

    let error = model
        .complete(request("failure-progress", "embedded"))
        .await
        .unwrap_err();
    let failure = ModelFailure::from_error(&error);
    assert_eq!(failure.kind, kind);
    assert_eq!(failure.message, "provider stopped");
    assert_eq!(failure.completed_messages, [first.clone(), second.clone()]);
    assert_eq!(recorder.facts.lock().await.errors[0].2, [first, second]);
}

#[tokio::test]
async fn start_failure_progress_is_validated_and_recorded() {
    let message = completed(
        "accepted by provider before start error",
        MessagePhase::Commentary,
    );
    let recorder = Arc::new(CollectingExecutionRecorder::default());
    let binding = ModelExecutionBinding::with_recorder(
        ExecutionScope::fresh(CancellationToken::new()),
        recorder.clone(),
    );
    let adapter = StartFailureAdapter {
        failure: ModelFailure::other("request failed")
            .with_completed_messages(vec![message.clone()]),
    };
    let model = BoundModel::new(Arc::new(ModelService::new(Arc::new(adapter))), binding, 0);

    let error = model
        .complete(request("start-failure-progress", "start"))
        .await
        .unwrap_err();
    assert_eq!(
        ModelFailure::from_error(&error).completed_messages,
        [message.clone()]
    );
    assert_eq!(recorder.facts.lock().await.errors[0].2, [message]);
}

#[tokio::test]
async fn invalid_embedded_progress_records_protocol_failure_with_prior_progress() {
    let first = completed("valid progress", MessagePhase::Commentary);
    let invalid_role = CanonicalMessage::text(MessageRole::User, "invalid role");
    let mut invalid_scope = completed("request-scoped progress", MessagePhase::Commentary);
    invalid_scope.parts[0].scope = PartScope::Request;
    let mut reused_part = completed("reused part id", MessagePhase::Commentary);
    reused_part.parts[0].part_id = first.parts[0].part_id;
    let mut duplicate_part = completed("duplicate part id", MessagePhase::Commentary);
    duplicate_part.parts.push(duplicate_part.parts[0].clone());
    let current_request = request("failure-progress", "invalid embedded");
    let mut request_part = completed("request part id", MessagePhase::Commentary);
    request_part.parts[0].part_id = current_request.messages[0].parts[0].part_id;
    for invalid in [
        invalid_role,
        invalid_scope,
        reused_part,
        duplicate_part,
        request_part,
    ] {
        let failure = ModelFailure::new(
            crate::model_standard::ModelFailureKind::StreamDisconnected,
            "provider stopped",
        )
        .with_completed_messages(vec![
            completed("valid but uncommitted suffix", MessagePhase::FinalAnswer),
            invalid,
        ]);
        let (model, recorder) = recording_model(vec![
            ModelStreamEvent::MessageCompleted {
                message: first.clone(),
            },
            ModelStreamEvent::Error { failure },
        ]);

        let error = model.complete(current_request.clone()).await.unwrap_err();
        let failure = ModelFailure::from_error(&error);
        assert!(failure.message.contains("model protocol error"));
        assert_eq!(failure.kind, crate::model_standard::ModelFailureKind::Other);
        assert_eq!(failure.completed_messages, [first.clone()]);
        let facts = recorder.facts.lock().await;
        assert_eq!(facts.errors.len(), 1);
        assert_eq!(facts.errors[0].2, [first.clone()]);
    }
}

#[tokio::test]
async fn stream_deadline_records_completed_progress() {
    let message = completed("finished before deadline", MessagePhase::Commentary);
    let recorder = Arc::new(CollectingExecutionRecorder::default());
    let binding = ModelExecutionBinding::with_recorder(
        ExecutionScope::fresh(CancellationToken::new()),
        recorder.clone(),
    );
    let model = BoundModel::new(
        Arc::new(ModelService::new(Arc::new(CompletedThenPendingAdapter {
            message: message.clone(),
        }))),
        binding,
        30,
    );

    let error = model
        .complete(request("completed-then-pending", "deadline"))
        .await
        .unwrap_err();
    let failure = ModelFailure::from_error(&error);
    assert_eq!(failure.message, "model request timed out after 30ms");
    assert_eq!(failure.completed_messages, [message.clone()]);
    assert_eq!(recorder.facts.lock().await.errors[0].2, [message]);
}

#[tokio::test]
async fn completed_progress_rejects_request_ids_and_tool_results() {
    let request = request("failure-progress", "invalid");
    let mut reused = completed("bad id", MessagePhase::Commentary);
    reused.id = request.messages[0].id;
    let mut progress = super::super::progress::CompletedMessageProgress::new(&request);
    let error = progress.accept(reused).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("conflicts with the request history")
    );

    let tool_message = CanonicalMessage::from_parts(
        MessageRole::Assistant,
        vec![CanonicalPart::new(
            PartProvenance::Model,
            PartScope::Conversation,
            ContentPart::ToolResult {
                result: crate::domain::ToolResult::ok("forged_result".into(), "not executed"),
            },
        )],
    );
    let error = progress.accept(tool_message).unwrap_err();
    assert!(error.to_string().contains("cannot contain a tool result"));
}

#[test]
fn completed_tool_calls_validate_surfaces_and_identity_before_acceptance() {
    use crate::domain::{ToolCallSurface, ToolSafety, ToolSurface};

    let call = ToolCall::new(
        "complete_call",
        "apply_patch",
        serde_json::json!({"input": "patch"}),
    )
    .with_surface(ToolCallSurface::Freeform);
    let message = |call: ToolCall| {
        CanonicalMessage::new(MessageRole::Assistant, vec![ContentPart::ToolCall { call }])
    };
    let mut request = request("failure-progress", "completed tool").with_tools(vec![
        ToolSpec::new(
            "apply_patch",
            "Patch",
            serde_json::json!({}),
            ToolSafety::WritesFiles,
        )
        .with_surface(ToolSurface::freeform_lark("start: /.+/")),
    ]);
    let accepted = message(call.clone());
    let mut progress = super::super::progress::CompletedMessageProgress::new(&request);
    let error = progress
        .accept(message(
            call.clone().with_surface(ToolCallSurface::Function),
        ))
        .unwrap_err();
    assert!(error.to_string().contains("declared freeform surface"));
    progress.accept(accepted.clone()).unwrap();
    progress
        .accept(accepted.clone())
        .expect("same completed item is idempotent");
    assert!(
        progress
            .accept(message(call.clone()))
            .unwrap_err()
            .to_string()
            .contains("reused tool call id")
    );
    assert_eq!(
        progress
            .attach_to_failure(ModelFailure::other("EOF"))
            .completed_messages,
        [accepted.clone()]
    );

    request.messages.push(accepted);
    let mut progress = super::super::progress::CompletedMessageProgress::new(&request);
    assert!(
        progress
            .accept(message(call))
            .unwrap_err()
            .to_string()
            .contains("reused tool call id")
    );
    assert!(
        progress
            .attach_to_failure(ModelFailure::other("EOF"))
            .completed_messages
            .is_empty()
    );
}

#[path = "terminal_suffix.rs"]
mod terminal_suffix;

#[tokio::test]
async fn recorded_prefix_keeps_late_reasoning_and_terminal_only_text() {
    let answer = CanonicalMessage::new(
        MessageRole::Assistant,
        vec![
            ContentPart::Reasoning {
                text: "noted".into(),
                signature: Some("unused".into()),
            },
            ContentPart::Text { text: "one".into() },
            ContentPart::Text { text: "  ".into() },
            ContentPart::Text { text: "two".into() },
        ],
    )
    .with_phase(MessagePhase::Commentary);
    let late = completed("terminal only", MessagePhase::FinalAnswer);
    let mut response = CanonicalModelResponse::new(answer.clone(), vec![], FinishReason::Stop);
    response.messages[0].parts[0].part_id = new_part_id();
    response.messages.push(late.clone());
    let adapter = ProgressAdapter::new(vec![
        ModelStreamEvent::ReasoningSummaryDelta {
            text: "unattributed".into(),
        },
        ModelStreamEvent::MessageCompleted {
            message: answer.clone(),
        },
        ModelStreamEvent::ReasoningDelta {
            message_id: answer.id,
            text: "noted".into(),
        },
        ModelStreamEvent::Response { response },
    ]);
    let sink = Arc::new(CollectingSink::default());
    let model = BoundModel::new(
        Arc::new(ModelService::new(Arc::new(adapter))),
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
    let response = model
        .complete(request("failure-progress", "visible completion"))
        .await
        .unwrap();
    assert_eq!(response.messages, [answer.clone(), late.clone()]);
    let events = sink.events.lock().await;
    assert!(matches!(
        &events.iter().map(|envelope| &envelope.event).collect::<Vec<_>>()[..],
        [
            Event::AssistantReasoningDelta { text: first },
            Event::AssistantMessageCompleted { message_id: first_id, phase: Some(MessagePhase::Commentary), text: first_text },
            Event::AssistantReasoningTextDelta { message_id: reasoning_id, offset: 0, text: delta },
            Event::AssistantReasoningMessageCompleted { message_id, text: reasoning },
            Event::AssistantMessageCompleted { message_id: last_id, phase: Some(MessagePhase::FinalAnswer), text: last_text },
        ] if first == "unattributed" && *first_id == answer.id && first_text == "one\ntwo" &&
             *reasoning_id == answer.id && delta == "noted" && *message_id == answer.id &&
             reasoning == "noted" && *last_id == late.id && last_text == "terminal only"
    ));
}
