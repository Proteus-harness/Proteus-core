use std::{
    collections::VecDeque,
    sync::{Arc, Mutex as StdMutex},
};

use anyhow::Result;
use async_trait::async_trait;

use super::*;
use crate::{
    contracts::{
        CancellationToken, EventSink, Model, ModelEventStream, Workflow, WorkflowFailure,
        WorkflowHistoryUpdate, WorkflowOutput,
    },
    domain::{
        AgentOutput, AgentTask, Event, EventEnvelope, ModelRef, SteeringDeliveryKind, ToolCall,
        ToolResult,
    },
    model_standard::{
        CanonicalMessage, CanonicalModelRequest, CanonicalModelResponse, ContentPart, FinishReason,
        MessageRole, ModelCapabilities, ModelStreamEvent,
    },
};

#[path = "steering_review.rs"]
mod review;

struct TwoRoundSteeringWorkflow {
    first_response_received: Arc<tokio::sync::Notify>,
    continue_second_request: Arc<tokio::sync::Notify>,
}

struct AuxiliaryBoundarySteeringWorkflow {
    first_response_received: Arc<tokio::sync::Notify>,
    continue_after_queue: Arc<tokio::sync::Notify>,
}

struct BlockingFollowupWorkflow {
    first_started: Arc<tokio::sync::Notify>,
    continue_first: Arc<tokio::sync::Notify>,
    tasks: Arc<tokio::sync::Mutex<Vec<String>>>,
    execution_ids: Arc<tokio::sync::Mutex<Vec<ExecutionId>>>,
    options: Arc<tokio::sync::Mutex<Vec<crate::domain::RunOptions>>>,
}

struct ScriptedModel {
    requests: StdMutex<Vec<CanonicalModelRequest>>,
    responses: StdMutex<VecDeque<CanonicalModelResponse>>,
}

impl ScriptedModel {
    fn new(responses: Vec<CanonicalModelResponse>) -> Self {
        Self {
            requests: StdMutex::new(Vec::new()),
            responses: StdMutex::new(responses.into()),
        }
    }
}

#[async_trait]
impl Model for ScriptedModel {
    fn id(&self) -> std::borrow::Cow<'static, str> {
        "scripted-steering".into()
    }

    fn capabilities(&self, _model: &ModelRef) -> anyhow::Result<ModelCapabilities> {
        let mut capabilities = ModelCapabilities::empty();
        capabilities.supports_image_input = true;
        Ok(capabilities)
    }

    async fn stream(&self, request: CanonicalModelRequest) -> Result<ModelEventStream> {
        self.requests.lock().expect("requests lock").push(request);
        let response = self
            .responses
            .lock()
            .expect("responses lock")
            .pop_front()
            .ok_or_else(|| anyhow::anyhow!("scripted response exhausted"))?;
        Ok(Box::pin(futures_util::stream::iter([Ok(
            ModelStreamEvent::Response { response },
        )])))
    }
}

#[derive(Default)]
struct RuntimeEventSink {
    events: tokio::sync::Mutex<Vec<EventEnvelope>>,
}

#[async_trait]
impl EventSink for RuntimeEventSink {
    async fn append(&self, envelope: EventEnvelope) -> Result<()> {
        self.events.lock().await.push(envelope);
        Ok(())
    }
}

#[tokio::test]
async fn applied_queue_changes_are_acknowledged_when_the_event_sink_fails() {
    struct FailingSink;

    #[async_trait]
    impl EventSink for FailingSink {
        async fn append(&self, _: EventEnvelope) -> Result<()> {
            anyhow::bail!("test event sink failure");
        }
    }

    let cwd = tempfile::tempdir().unwrap();
    let runtime = AgentRuntime::builder(AppConfig::default(), cwd.path().to_owned())
        .with_module_catalog(test_catalog())
        .with_event_sink(Arc::new(FailingSink))
        .build()
        .unwrap();
    runtime
        .reserve_user_message("initial".into())
        .await
        .unwrap();
    let UserMessageReservation::Queued(receipt) =
        runtime.reserve_user_message("queued".into()).await.unwrap()
    else {
        panic!("expected queued input");
    };

    runtime
        .edit_queued_user_message(receipt.message_id, "edited".into())
        .await
        .unwrap();
    assert_eq!(
        runtime.queued_user_messages().await,
        vec![(receipt.message_id, "edited".into())]
    );
    runtime
        .delete_queued_user_message(receipt.message_id)
        .await
        .unwrap();
    assert!(runtime.queued_user_messages().await.is_empty());
}

async fn replace_model_for_test(runtime: &AgentRuntime, model: Arc<dyn Model>) {
    let mut state = runtime.services.execution_state.write().await;
    state.registry_mut().replace_model_for_test(model);
}

#[async_trait]
impl Workflow for TwoRoundSteeringWorkflow {
    async fn run(
        &self,
        _task: AgentTask,
        history: Vec<CanonicalMessage>,
        ctx: crate::contracts::WorkflowInvocationContext,
    ) -> Result<WorkflowOutput> {
        let ctx = ctx.into_agent()?;
        let first = ctx
            .execution
            .require_model()?
            .complete(CanonicalModelRequest::new(
                ctx.model_ref.clone().expect("model selection"),
                history.clone(),
            ))
            .await?;
        let call = first
            .tool_calls
            .first()
            .cloned()
            .expect("first response tool call");
        let tool_message = CanonicalMessage::new(
            MessageRole::Tool,
            vec![ContentPart::ToolResult {
                result: ToolResult::ok(call.id.clone(), "tool output"),
            }],
        )
        .with_tool_call_id(call.id);

        self.first_response_received.notify_one();
        self.continue_second_request.notified().await;
        assert!(ctx.queued_user_messages() > 0);

        let mut second_messages = history;
        second_messages.extend(first.messages.iter().cloned());
        second_messages.push(tool_message.clone());
        let mut new_messages = first.messages;
        new_messages.push(tool_message);
        let second = ctx
            .execution
            .require_model()?
            .complete(CanonicalModelRequest::new(
                ctx.model_ref.clone().expect("model selection"),
                second_messages,
            ))
            .await
            .map_err(|error| {
                WorkflowFailure::new(format!("{error:#}"))
                    .with_history(WorkflowHistoryUpdate::new(new_messages.clone()))
            })?;
        new_messages.extend(second.messages);
        Ok(WorkflowOutput::new(
            AgentOutput::text("steered"),
            new_messages,
        ))
    }
}

#[async_trait]
impl Workflow for AuxiliaryBoundarySteeringWorkflow {
    async fn run(
        &self,
        _task: AgentTask,
        history: Vec<CanonicalMessage>,
        ctx: crate::contracts::WorkflowInvocationContext,
    ) -> Result<WorkflowOutput> {
        let ctx = ctx.into_agent()?;
        let first = ctx
            .execution
            .require_model()?
            .complete(CanonicalModelRequest::new(
                ctx.model_ref.clone().expect("model selection"),
                history.clone(),
            ))
            .await?;
        let call = first
            .tool_calls
            .first()
            .cloned()
            .expect("first response tool call");
        let tool_message = CanonicalMessage::new(
            MessageRole::Tool,
            vec![ContentPart::ToolResult {
                result: ToolResult::ok(call.id.clone(), "tool output"),
            }],
        )
        .with_tool_call_id(call.id);

        self.first_response_received.notify_one();
        self.continue_after_queue.notified().await;

        let auxiliary_host = ctx.execution.operations.as_ref().expect("bound operations");
        let summary = auxiliary_host
            .complete_model(CanonicalModelRequest::new(
                ctx.model_ref.clone().expect("model selection"),
                vec![CanonicalMessage::text(MessageRole::User, "summarize")],
            ))
            .await?;
        assert_eq!(message_text_for_test(&summary.messages[0]), "summary");

        let mut second_messages = history;
        second_messages.extend(first.messages.iter().cloned());
        second_messages.push(tool_message.clone());
        let second = ctx
            .execution
            .require_model()?
            .complete(CanonicalModelRequest::new(
                ctx.model_ref.clone().expect("model selection"),
                second_messages,
            ))
            .await?;
        let mut new_messages = first.messages;
        new_messages.push(tool_message);
        new_messages.extend(second.messages);
        Ok(WorkflowOutput::new(
            AgentOutput::text("steered after compaction"),
            new_messages,
        ))
    }
}

#[async_trait]
impl Workflow for BlockingFollowupWorkflow {
    async fn run(
        &self,
        task: AgentTask,
        history: Vec<CanonicalMessage>,
        ctx: crate::contracts::WorkflowInvocationContext,
    ) -> Result<WorkflowOutput> {
        let ctx = ctx.into_agent()?;
        self.tasks.lock().await.push(task.text.clone());
        self.options.lock().await.push(crate::domain::RunOptions {
            intent: ctx.intent.clone(),
            permission_mode: Some(ctx.permission_mode),
        });
        self.execution_ids
            .lock()
            .await
            .push(ctx.execution.scope.execution_id);
        if task.text == "initial" {
            self.first_started.notify_one();
            self.continue_first.notified().await;
        }
        Ok(successful_messages(
            history,
            task.clone(),
            format!("answer: {}", task.text),
        ))
    }
}

#[tokio::test]
async fn queued_messages_share_the_next_model_call_after_tool_boundary() {
    let cwd = tempfile::tempdir().expect("temp dir");
    let event_sink = Arc::new(RuntimeEventSink::default());
    let runtime = Arc::new(
        AgentRuntime::builder(AppConfig::default(), cwd.path().to_path_buf())
            .with_module_catalog(test_catalog())
            .with_event_sink(event_sink.clone())
            .build()
            .expect("runtime"),
    );
    let workflow = Arc::new(TwoRoundSteeringWorkflow {
        first_response_received: Arc::new(tokio::sync::Notify::new()),
        continue_second_request: Arc::new(tokio::sync::Notify::new()),
    });
    replace_workflow_for_test(&runtime, workflow.clone()).await;

    let call = ToolCall::new("call-steer", "probe", serde_json::json!({}));
    let first_response = CanonicalModelResponse::new(
        CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::ToolCall { call: call.clone() }],
        ),
        vec![call],
        FinishReason::ToolCalls,
    );
    let second_response = CanonicalModelResponse::new(
        CanonicalMessage::text(MessageRole::Assistant, "final answer"),
        Vec::new(),
        FinishReason::Stop,
    );
    let model = Arc::new(ScriptedModel::new(vec![first_response, second_response]));
    replace_model_for_test(&runtime, model.clone()).await;

    let reserved = match runtime
        .reserve_user_message("initial".to_owned())
        .await
        .expect("reserve initial")
    {
        UserMessageReservation::Start(reserved) => reserved,
        UserMessageReservation::Queued(_) => panic!("idle runtime must start"),
    };
    let initial_turn_id = reserved.turn_id;
    let running_runtime = runtime.clone();
    let running = tokio::spawn(async move {
        running_runtime
            .run_reserved_with_cancellation(reserved, CancellationToken::new())
            .await
    });
    workflow.first_response_received.notified().await;

    let queued_image = crate::domain::ImageRef {
        id: "queued-image".into(),
        name: "queued.png".into(),
        mime_type: "image/png".into(),
        path: cwd.path().join("queued.png"),
    };
    let receipt = match runtime
        .session
        .steering
        .reserve_message_with_options(
            CanonicalMessage::new(
                MessageRole::User,
                vec![
                    ContentPart::Image {
                        image: queued_image.clone(),
                    },
                    ContentPart::Text {
                        text: "before edit".into(),
                    },
                ],
            ),
            crate::domain::RunOptions::default(),
        )
        .await
        .expect("queue steering")
    {
        UserMessageReservation::Queued(receipt) => receipt,
        UserMessageReservation::Start(_) => panic!("active runtime must queue"),
    };
    assert_eq!(receipt.active_turn_id, initial_turn_id);
    assert_eq!(receipt.queued_count, 1);
    let removed = match runtime
        .reserve_user_message("discard this".into())
        .await
        .unwrap()
    {
        UserMessageReservation::Queued(receipt) => receipt,
        _ => panic!("active runtime must queue"),
    };
    runtime
        .edit_queued_user_message(receipt.message_id, "steer now".into())
        .await
        .unwrap();
    runtime
        .delete_queued_user_message(removed.message_id)
        .await
        .unwrap();
    assert_eq!(
        runtime.queued_user_messages().await,
        vec![(receipt.message_id, "steer now".into())]
    );
    let UserMessageReservation::Queued(extra) = runtime
        .reserve_user_message("second supplement".into())
        .await
        .unwrap()
    else {
        panic!("expected a second queued input");
    };
    workflow.continue_second_request.notify_one();

    let output = running.await.expect("join").expect("turn output");
    assert_eq!(output.text, "steered");
    {
        let requests = model.requests.lock().expect("requests lock");
        assert_eq!(requests.len(), 2);
        let second_text = requests[1]
            .messages
            .iter()
            .map(message_text_for_test)
            .collect::<Vec<_>>();
        assert_eq!(
            &second_text[second_text.len() - 2..],
            ["steer now", "second supplement"]
        );
        assert_eq!(requests[1].messages.last().unwrap().id, extra.message_id);
        assert_eq!(
            requests[1]
                .messages
                .iter()
                .rev()
                .nth(1)
                .unwrap()
                .image_refs()
                .collect::<Vec<_>>(),
            vec![&queued_image]
        );
    }

    let history = runtime.history().await.unwrap();
    assert_eq!(
        history
            .iter()
            .map(|message| &message.role)
            .collect::<Vec<_>>(),
        vec![
            &MessageRole::User,
            &MessageRole::Assistant,
            &MessageRole::Tool,
            &MessageRole::User,
            &MessageRole::User,
            &MessageRole::Assistant,
        ]
    );
    assert_eq!(message_text_for_test(&history[3]), "steer now");
    assert_eq!(history[3].id, receipt.message_id);
    assert_eq!(history[4].id, extra.message_id);
    assert!(runtime.queued_user_messages().await.is_empty());
    assert!(
        runtime
            .edit_queued_user_message(receipt.message_id, "too late".into())
            .await
            .is_err()
    );
    assert!(
        runtime
            .delete_queued_user_message(receipt.message_id)
            .await
            .is_err()
    );

    let events = event_sink.events.lock().await;
    let queued = events
        .iter()
        .find(|envelope| matches!(envelope.event, Event::SteeringQueued { .. }))
        .expect("queued event");
    let delivered = events
        .iter()
        .find(|envelope| {
            matches!(
                envelope.event,
                Event::SteeringDelivered {
                    kind: SteeringDeliveryKind::Steering,
                    ..
                }
            )
        })
        .expect("delivered event");
    assert_eq!(queued.turn_id, Some(initial_turn_id));
    assert_eq!(delivered.turn_id, Some(initial_turn_id));
    let Event::SteeringDelivered { images, .. } = &delivered.event else {
        unreachable!()
    };
    assert_eq!(images, &vec![queued_image]);
    assert!(queued.seq < delivered.seq);
    let batch = events
        .iter()
        .filter_map(|e| match &e.event {
            Event::SteeringDelivered {
                message_id,
                queued_count,
                ..
            } => Some((*message_id, *queued_count)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(batch, [(receipt.message_id, 0), (extra.message_id, 0)]);
    assert!(events.iter().any(|event| matches!(&event.event, Event::SteeringEdited { message_id, text, .. } if *message_id == receipt.message_id && text == "steer now")));
    assert!(events.iter().any(|event| matches!(&event.event, Event::SteeringRemoved { message_id, .. } if *message_id == removed.message_id)));
}

#[tokio::test]
async fn delivered_message_and_completed_work_survive_model_failure_in_history_and_session_store() {
    let config_root = tempfile::tempdir().expect("config root");
    let workspace = tempfile::tempdir().expect("workspace");
    let config_path = config_root.path().join("configs").join("config.toml");
    let runtime = Arc::new(
        AgentRuntime::builder(AppConfig::default(), workspace.path().to_path_buf())
            .with_session_storage(crate::test_support::storage(std::path::Path::new(".")))
            .with_config_path(Some(&config_path))
            .with_module_catalog(test_catalog())
            .build()
            .expect("runtime"),
    );
    let workflow = Arc::new(TwoRoundSteeringWorkflow {
        first_response_received: Arc::new(tokio::sync::Notify::new()),
        continue_second_request: Arc::new(tokio::sync::Notify::new()),
    });
    replace_workflow_for_test(&runtime, workflow.clone()).await;

    let call = ToolCall::new("call-before-error", "probe", serde_json::json!({}));
    let first_response = CanonicalModelResponse::new(
        CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::ToolCall { call: call.clone() }],
        ),
        vec![call],
        FinishReason::ToolCalls,
    );
    let model = Arc::new(ScriptedModel::new(vec![first_response]));
    replace_model_for_test(&runtime, model).await;

    let reserved = match runtime
        .reserve_user_message("initial".to_owned())
        .await
        .expect("reserve initial")
    {
        UserMessageReservation::Start(reserved) => reserved,
        UserMessageReservation::Queued(_) => panic!("idle runtime must start"),
    };
    let running_runtime = runtime.clone();
    let running = tokio::spawn(async move {
        running_runtime
            .run_reserved_with_cancellation(reserved, CancellationToken::new())
            .await
    });
    workflow.first_response_received.notified().await;
    assert!(matches!(
        runtime
            .reserve_user_message("keep this instruction".to_owned())
            .await
            .expect("queue steering"),
        UserMessageReservation::Queued(_)
    ));
    runtime
        .reserve_user_message("keep this too".into())
        .await
        .unwrap();
    workflow.continue_second_request.notify_one();

    let error = running
        .await
        .expect("join")
        .expect_err("second model request must fail");
    assert!(error.to_string().contains("scripted response exhausted"));
    let history = runtime.history().await.unwrap();
    assert_eq!(
        history
            .iter()
            .map(|message| message.role.clone())
            .collect::<Vec<_>>(),
        [
            MessageRole::User,
            MessageRole::Assistant,
            MessageRole::Tool,
            MessageRole::User,
            MessageRole::User
        ]
    );
    assert_eq!(message_text_for_test(&history[0]), "initial");
    assert_eq!(message_text_for_test(&history[3]), "keep this instruction");
    assert_eq!(message_text_for_test(&history[4]), "keep this too");
    let stored = runtime
        .session
        .session_store
        .as_ref()
        .expect("session store")
        .load_messages()
        .expect("load messages");
    assert_eq!(stored, history);
}

#[tokio::test]
async fn auxiliary_model_call_does_not_consume_steering_boundary() {
    let cwd = tempfile::tempdir().expect("temp dir");
    let runtime = Arc::new(
        AgentRuntime::builder(AppConfig::default(), cwd.path().to_path_buf())
            .with_module_catalog(test_catalog())
            .build()
            .expect("runtime"),
    );
    let workflow = Arc::new(AuxiliaryBoundarySteeringWorkflow {
        first_response_received: Arc::new(tokio::sync::Notify::new()),
        continue_after_queue: Arc::new(tokio::sync::Notify::new()),
    });
    replace_workflow_for_test(&runtime, workflow.clone()).await;

    let call = ToolCall::new("call-before-compact", "probe", serde_json::json!({}));
    let first_response = CanonicalModelResponse::new(
        CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::ToolCall { call: call.clone() }],
        ),
        vec![call],
        FinishReason::ToolCalls,
    );
    let summary_response = CanonicalModelResponse::new(
        CanonicalMessage::text(MessageRole::Assistant, "summary"),
        Vec::new(),
        FinishReason::Stop,
    );
    let final_response = CanonicalModelResponse::new(
        CanonicalMessage::text(MessageRole::Assistant, "final answer"),
        Vec::new(),
        FinishReason::Stop,
    );
    let model = Arc::new(ScriptedModel::new(vec![
        first_response,
        summary_response,
        final_response,
    ]));
    replace_model_for_test(&runtime, model.clone()).await;

    let reserved = match runtime
        .reserve_user_message("initial".to_owned())
        .await
        .expect("reserve initial")
    {
        UserMessageReservation::Start(reserved) => reserved,
        UserMessageReservation::Queued(_) => panic!("idle runtime must start"),
    };
    let running_runtime = runtime.clone();
    let running = tokio::spawn(async move {
        running_runtime
            .run_reserved_with_cancellation(reserved, CancellationToken::new())
            .await
    });
    workflow.first_response_received.notified().await;
    match runtime
        .reserve_user_message("steer after compact".to_owned())
        .await
        .expect("queue steering")
    {
        UserMessageReservation::Queued(_) => {}
        UserMessageReservation::Start(_) => panic!("active runtime must queue"),
    }
    workflow.continue_after_queue.notify_one();

    let output = running.await.expect("join").expect("turn output");
    assert_eq!(output.text, "steered after compaction");
    let requests = model.requests.lock().expect("requests lock");
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[1]
            .messages
            .iter()
            .map(message_text_for_test)
            .collect::<Vec<_>>(),
        ["summarize"]
    );
    assert_eq!(
        requests[2]
            .messages
            .last()
            .map(message_text_for_test)
            .as_deref(),
        Some("steer after compact")
    );
}

#[tokio::test]
async fn terminal_completion_holds_next_reservation_until_transport_publishes() {
    let cwd = tempfile::tempdir().expect("temp dir");
    let runtime = Arc::new(
        AgentRuntime::builder(AppConfig::default(), cwd.path().to_path_buf())
            .with_module_catalog(test_catalog())
            .build()
            .expect("runtime"),
    );
    replace_workflow_for_test(&runtime, Arc::new(DelayedWorkflow)).await;
    let reserved = match runtime
        .reserve_user_message("initial".to_owned())
        .await
        .expect("reserve initial")
    {
        UserMessageReservation::Start(reserved) => reserved,
        UserMessageReservation::Queued(_) => panic!("idle runtime must start"),
    };
    let completion = runtime
        .run_reserved_completion(reserved, CancellationToken::new(), false)
        .await
        .expect("completion");
    assert!(completion.output().is_some());

    let next_runtime = runtime.clone();
    let next_reservation =
        tokio::spawn(async move { next_runtime.reserve_user_message("next".to_owned()).await });
    tokio::task::yield_now().await;
    assert!(!next_reservation.is_finished());

    drop(completion);
    assert!(matches!(
        next_reservation
            .await
            .expect("reservation task")
            .expect("next reservation"),
        UserMessageReservation::Start(_)
    ));
}

#[tokio::test]
async fn queued_message_without_tool_boundary_runs_as_followup_turn() {
    let cwd = tempfile::tempdir().expect("temp dir");
    let config_root = tempfile::tempdir().expect("config root");
    let config_path = config_root.path().join("configs/config.toml");
    let mut config = crate::test_model::config();
    crate::test_support::select_test_modules(&mut config, "coding.single_loop");
    let event_sink = Arc::new(RuntimeEventSink::default());
    let runtime = Arc::new(
        AgentRuntime::builder(config, cwd.path().to_path_buf())
            .with_session_storage(crate::test_support::storage(std::path::Path::new(".")))
            .with_config_path(Some(&config_path))
            .with_module_catalog(test_catalog())
            .with_event_sink(event_sink.clone())
            .build()
            .expect("runtime"),
    );
    let workflow = Arc::new(BlockingFollowupWorkflow {
        first_started: Arc::new(tokio::sync::Notify::new()),
        continue_first: Arc::new(tokio::sync::Notify::new()),
        tasks: Arc::new(tokio::sync::Mutex::new(Vec::new())),
        execution_ids: Arc::new(tokio::sync::Mutex::new(Vec::new())),
        options: Default::default(),
    });
    replace_workflow_for_test(&runtime, workflow.clone()).await;

    let reserved = match runtime
        .reserve_user_message_with_options(
            "initial".to_owned(),
            crate::domain::RunOptions {
                intent: Some("custom.plan".into()),
                permission_mode: Some(crate::domain::PermissionMode::Plan),
            },
        )
        .await
        .expect("reserve initial")
    {
        UserMessageReservation::Start(reserved) => reserved,
        UserMessageReservation::Queued(_) => panic!("idle runtime must start"),
    };
    let first_turn_id = reserved.turn_id;
    let running_runtime = runtime.clone();
    let running = tokio::spawn(async move {
        running_runtime
            .run_reserved_with_cancellation(reserved, CancellationToken::new())
            .await
    });
    workflow.first_started.notified().await;
    let receipt = match runtime
        .reserve_user_message("before edit".to_owned())
        .await
        .expect("queue follow-up")
    {
        UserMessageReservation::Queued(receipt) => receipt,
        UserMessageReservation::Start(_) => panic!("active runtime must queue"),
    };
    assert_eq!(receipt.active_turn_id, first_turn_id);
    assert_eq!(runtime.queued_user_messages().await.len(), 1);
    runtime
        .edit_queued_user_message(receipt.message_id, "later".into())
        .await
        .unwrap();
    runtime
        .set_permission_mode(crate::domain::PermissionMode::Auto)
        .await;
    workflow.continue_first.notify_one();

    running.await.expect("join").expect("turn chain");
    assert_eq!(workflow.tasks.lock().await.as_slice(), ["initial", "later"]);
    let options = workflow.options.lock().await.clone();
    assert_eq!(options.len(), 2);
    assert_eq!(options[0], options[1]);
    assert_eq!(options[1].intent.as_deref(), Some("custom.plan"));
    assert_eq!(
        options[1].permission_mode,
        Some(crate::domain::PermissionMode::Plan)
    );
    let execution_ids = workflow.execution_ids.lock().await.clone();
    assert_eq!(execution_ids.len(), 2);
    assert_ne!(execution_ids[0], execution_ids[1]);
    assert!(runtime.queued_user_messages().await.is_empty());
    let history = runtime.history().await.unwrap();
    assert_eq!(history.len(), 4);
    assert_eq!(message_text_for_test(&history[0]), "initial");
    assert_eq!(message_text_for_test(&history[1]), "answer: initial");
    assert_eq!(message_text_for_test(&history[2]), "later");
    assert_eq!(message_text_for_test(&history[3]), "answer: later");

    let events = event_sink.events.lock().await;
    let delivered = events
        .iter()
        .find(|envelope| {
            matches!(
                envelope.event,
                Event::SteeringDelivered {
                    kind: SteeringDeliveryKind::FollowUp,
                    ..
                }
            )
        })
        .expect("follow-up delivery event");
    assert_ne!(delivered.turn_id, Some(first_turn_id));
    assert_eq!(delivered.thread_id, runtime.session.thread_id);
    let followup_turn_id = delivered.turn_id.expect("follow-up turn identity");
    assert!(
        matches!(&delivered.event, Event::SteeringDelivered { message_id, text, .. }
        if *message_id == receipt.message_id && text == "later")
    );
    drop(events);

    let session_dir = runtime.session_dir().expect("recorded session").to_owned();
    drop(runtime);
    let journal = session_dir.join(crate::core::JOURNAL_FILE);
    let original_bytes = std::fs::read(&journal).unwrap();
    let cold = crate::core::SessionStore::open(
        crate::test_support::storage(std::path::Path::new(".")),
        session_dir,
    )
    .unwrap()
    .load_projection()
    .unwrap();
    assert_eq!(cold.history, history);
    assert!(cold.unsettled_turns.is_empty());
    use crate::core::{JournalEntry, TurnSettlementStatus};
    let turns = cold
        .records
        .iter()
        .filter(|record| {
            matches!(
                &record.entry,
                JournalEntry::TurnOpened(_) | JournalEntry::TurnSettled(_)
            )
        })
        .collect::<Vec<_>>();
    let [opened, settled, followup_opened, followup_settled] = turns.as_slice() else {
        panic!("the original and follow-up must each open and settle once");
    };
    for (opening, settlement, turn_id, execution_id, input) in [
        (opened, settled, first_turn_id, execution_ids[0], "initial"),
        (
            followup_opened,
            followup_settled,
            followup_turn_id,
            execution_ids[1],
            "later",
        ),
    ] {
        assert_eq!(opening.turn_id, Some(turn_id));
        assert_eq!(opening.execution_id, Some(execution_id));
        assert_eq!(settlement.turn_id, Some(turn_id));
        assert!(opening.session_seq < settlement.session_seq);
        let JournalEntry::TurnOpened(turn) = &opening.entry else {
            unreachable!()
        };
        assert_eq!(turn.task.text, input);
        assert_eq!(turn.intent.as_deref(), Some("custom.plan"));
        let JournalEntry::TurnSettled(turn) = &settlement.entry else {
            unreachable!()
        };
        assert_eq!(turn.status, TurnSettlementStatus::Success);
        assert_eq!(turn.output.as_ref().unwrap().text, "done");
        assert!(turn.error.is_none());
    }
    assert_eq!(std::fs::read(journal).unwrap(), original_bytes);
}
