use super::*;
use crate::contracts::HookResponse;
use crate::{
    contracts::{Model, ModelCallOrigin, ModelEventStream, NoopExecutionRecorder},
    domain::{ModelRef, ToolCall, new_call_id, new_execution_id},
    model_standard::{CanonicalModelRequest, InstructionBlock, InstructionKind, ModelCapabilities},
};
use std::sync::Mutex;

#[path = "execution_hooks/indexed_tests.rs"]
mod indexed;
struct MockModel;
#[async_trait]
impl Model for MockModel {
    fn id(&self) -> std::borrow::Cow<'static, str> {
        "mock".into()
    }
    fn capabilities(&self, _: &ModelRef) -> anyhow::Result<ModelCapabilities> {
        Ok(ModelCapabilities::empty())
    }
    async fn stream(&self, _: CanonicalModelRequest) -> Result<ModelEventStream> {
        panic!("hooks must not invoke provider")
    }
}
struct Handler {
    name: &'static str,
    calls: Arc<Mutex<Vec<String>>>,
    fail: bool,
    block: bool,
}
#[async_trait]
impl HookHandler for Handler {
    async fn invoke(
        &self,
        input: HookInput,
        cancellation: Arc<dyn crate::contracts::HookHost>,
    ) -> Result<HookResponse> {
        assert!(!cancellation.is_cancelled());
        self.calls.lock().unwrap().push(self.name.into());
        if self.fail {
            anyhow::bail!("handler failed")
        }
        if self.block {
            return Ok(HookResponse::BlockTool {
                reason: "owner block".into(),
            });
        }
        match input.event {
            HookEvent::BeforeModel { request, .. } => {
                let mut instructions = request.instructions;
                instructions.push(InstructionBlock::new(
                    InstructionKind::Developer,
                    self.name,
                    10,
                ));
                Ok(HookResponse::ModelContext {
                    instructions,
                    messages: request.messages,
                })
            }
            _ => Ok(HookResponse::Continue),
        }
    }
}
fn chain(
    names: &[(&'static str, bool, bool)],
    token: CancellationToken,
) -> (RuntimeHookChain, Arc<Mutex<Vec<String>>>) {
    let calls = Arc::new(Mutex::new(vec![]));
    let handlers = names
        .iter()
        .map(|(name, fail, block)| {
            (
                (*name).into(),
                Arc::new(Handler {
                    name,
                    calls: calls.clone(),
                    fail: *fail,
                    block: *block,
                }) as Arc<dyn HookHandler>,
            )
        })
        .collect();
    (
        RuntimeHookChain::new(
            handlers,
            ExecutionScope::fresh(token),
            Arc::new(NoopExecutionRecorder),
            Some(Arc::new(ModelService::new(Arc::new(MockModel)))),
        ),
        calls,
    )
}
fn input(event: HookEvent) -> HookInput {
    HookInput {
        conversation: None,
        event,
        attribution: crate::contracts::ExecutionAttribution::detached(new_execution_id()),
        cwd: "/tmp".into(),
    }
}
fn bound_input(chain: &RuntimeHookChain, event: HookEvent) -> HookInput {
    let mut input = input(event);
    input.attribution.execution_id = chain.scope.execution_id;
    input
}
fn model_event() -> HookEvent {
    HookEvent::BeforeModel {
        origin: ModelCallOrigin::Direct,
        request: CanonicalModelRequest::new(ModelRef::new("mock", "x"), vec![]),
    }
}
#[tokio::test]
async fn ordering_changes_the_accepted_model_context() {
    for names in [
        [("A", false, false), ("B", false, false)],
        [("B", false, false), ("A", false, false)],
    ] {
        let (chain, calls) = chain(&names, CancellationToken::new());
        let HookEvent::BeforeModel { request, .. } = chain
            .apply(bound_input(&chain, model_event()))
            .await
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(
            *calls.lock().unwrap(),
            names.iter().map(|n| n.0.to_string()).collect::<Vec<_>>()
        );
        assert_eq!(
            request
                .instructions
                .iter()
                .map(|i| i.text.as_str())
                .collect::<Vec<_>>(),
            names.iter().map(|n| n.0).collect::<Vec<_>>()
        );
    }
}
#[tokio::test]
async fn failure_and_tool_block_stop_later_handlers() {
    let (failed, calls) = chain(
        &[("A", true, false), ("B", false, false)],
        CancellationToken::new(),
    );
    assert!(
        failed
            .apply(bound_input(&failed, model_event()))
            .await
            .is_err()
    );
    assert_eq!(*calls.lock().unwrap(), vec!["A"]);
    let (blocked, calls) = chain(
        &[("A", false, true), ("B", false, false)],
        CancellationToken::new(),
    );
    let event = HookEvent::BeforeTool {
        call: ToolCall::new(new_call_id(), "read", serde_json::json!({})),
        spec: None,
        blocked: None,
    };
    assert!(matches!(
        blocked.apply(bound_input(&blocked, event)).await.unwrap(),
        HookEvent::BeforeTool {
            blocked: Some(_),
            ..
        }
    ));
    assert_eq!(*calls.lock().unwrap(), vec!["A"]);
}
#[tokio::test]
async fn canceled_execution_still_delivers_settled_cleanup_and_notifications_continue() {
    let token = CancellationToken::new();
    token.cancel();
    let (canceled, calls) = chain(&[("A", false, false)], token);
    assert!(
        canceled
            .apply(bound_input(&canceled, model_event()))
            .await
            .is_err()
    );
    assert!(calls.lock().unwrap().is_empty());
    let settled = HookEvent::TurnSettled {
        status: crate::contracts::HookTurnStatus::Canceled,
        output: None,
        error: Some("canceled".into()),
    };
    canceled
        .apply(bound_input(&canceled, settled.clone()))
        .await
        .unwrap();
    assert_eq!(*calls.lock().unwrap(), vec!["A"]);
    let (notifications, calls) = chain(
        &[("A", true, false), ("B", false, false)],
        CancellationToken::new(),
    );
    assert_eq!(
        notifications
            .apply(bound_input(&notifications, settled.clone()))
            .await
            .unwrap(),
        settled
    );
    assert_eq!(*calls.lock().unwrap(), vec!["A", "B"]);
}

struct InvalidContext;
#[async_trait]
impl HookHandler for InvalidContext {
    async fn invoke(
        &self,
        _: HookInput,
        _: Arc<dyn crate::contracts::HookHost>,
    ) -> Result<HookResponse> {
        let message = crate::model_standard::CanonicalMessage::text(
            crate::model_standard::MessageRole::User,
            "duplicate",
        );
        Ok(HookResponse::ModelContext {
            messages: vec![message.clone(), message],
            instructions: vec![],
        })
    }
}
#[tokio::test]
async fn invalid_context_and_foreign_attribution_are_rejected_before_later_handlers() {
    let (mut chain, calls) = chain(&[("later", false, false)], CancellationToken::new());
    assert!(chain.apply(input(model_event())).await.is_err());
    assert!(calls.lock().unwrap().is_empty());
    chain
        .handlers
        .insert(0, ("invalid".into(), Arc::new(InvalidContext)));
    assert!(
        chain
            .apply(bound_input(&chain, model_event()))
            .await
            .unwrap_err()
            .to_string()
            .contains("duplicate message")
    );
    assert!(calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn continuing_before_model_still_shapes_the_accepted_request() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct ContinueHandler;
    #[async_trait]
    impl HookHandler for ContinueHandler {
        async fn invoke(
            &self,
            _: HookInput,
            _: Arc<dyn crate::contracts::HookHost>,
        ) -> Result<HookResponse> {
            Ok(HookResponse::Continue)
        }
    }
    struct CountDescriptions(Arc<AtomicUsize>);
    #[async_trait]
    impl Model for CountDescriptions {
        fn id(&self) -> std::borrow::Cow<'static, str> {
            "mock".into()
        }
        fn capabilities(&self, _: &ModelRef) -> Result<ModelCapabilities> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(ModelCapabilities::empty())
        }
        async fn stream(&self, _: CanonicalModelRequest) -> Result<ModelEventStream> {
            panic!("shaping must not invoke provider")
        }
    }
    let descriptions = Arc::new(AtomicUsize::new(0));
    let chain = RuntimeHookChain::new(
        vec![("continue".into(), Arc::new(ContinueHandler))],
        ExecutionScope::fresh(CancellationToken::new()),
        Arc::new(NoopExecutionRecorder),
        Some(Arc::new(ModelService::new(Arc::new(CountDescriptions(
            descriptions.clone(),
        ))))),
    );
    let event = model_event();
    let mut shaped = event.clone();
    let HookEvent::BeforeModel { request, .. } = &mut shaped else {
        unreachable!()
    };
    // Empty capabilities remove automatic tool choice from a tool-free request.
    request.tool_choice = crate::domain::ToolChoice::None;
    assert_eq!(
        chain.apply(bound_input(&chain, event)).await.unwrap(),
        shaped
    );
    assert_eq!(descriptions.load(Ordering::SeqCst), 1);
}

#[derive(Default)]
struct RecordedHooks(Mutex<Vec<HookTrace>>);

#[async_trait]
impl ExecutionRecorder for RecordedHooks {
    async fn hook_recorded(&self, trace: &HookTrace) -> Result<()> {
        self.0.lock().unwrap().push(trace.clone());
        Ok(())
    }

    async fn model_request_recorded(
        &self,
        _: crate::domain::ExchangeId,
        _: ModelCallOrigin,
        _: crate::contracts::OperationOwner,
        _: &CanonicalModelRequest,
    ) -> Result<()> {
        Ok(())
    }

    async fn model_response_recorded(
        &self,
        _: crate::domain::ExchangeId,
        _: &crate::model_standard::CanonicalModelResponse,
    ) -> Result<()> {
        Ok(())
    }

    async fn model_error_recorded(
        &self,
        _: crate::domain::ExchangeId,
        _: &crate::model_standard::ModelFailure,
    ) -> Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn unchanged_context_hook_preserves_accepted_compaction_and_original_trace() {
    use crate::{
        contracts::{ContextPreparationInput, ContextPreparationOutput, HookHost},
        model_standard::{CanonicalMessage, MessageRole},
    };

    struct Prepare(ContextPreparationOutput, ContextPreparationOutput);
    #[async_trait]
    impl HookHandler for Prepare {
        async fn invoke(&self, input: HookInput, _: Arc<dyn HookHost>) -> Result<HookResponse> {
            let HookEvent::BeforeContext { output, .. } = input.event else {
                panic!("expected context preparation");
            };
            assert_eq!(output, self.0);
            Ok(HookResponse::ContextPreparation {
                output: self.1.clone(),
            })
        }
    }

    let last = CanonicalMessage::text(MessageRole::User, "next question");
    let messages = vec![
        CanonicalMessage::text(MessageRole::Assistant, "old answer"),
        last.clone(),
    ];
    let original = ContextPreparationOutput::unchanged(messages.clone());
    let compacted =
        ContextPreparationOutput::changed(vec![last.clone()], Some("earlier answer".into()));
    let unchanged = ContextPreparationOutput::unchanged(vec![last]);
    let recorder = Arc::new(RecordedHooks::default());
    let chain = RuntimeHookChain::new(
        vec![
            (
                "compact".into(),
                Arc::new(Prepare(original.clone(), compacted.clone())),
            ),
            (
                "retain".into(),
                Arc::new(Prepare(compacted.clone(), unchanged)),
            ),
        ],
        ExecutionScope::fresh(CancellationToken::new()),
        recorder.clone(),
        None,
    );
    let event = HookEvent::BeforeContext {
        input: ContextPreparationInput::new(messages, None),
        output: original,
        model_capabilities: None,
        target: None,
    };
    let result = chain
        .apply(bound_input(&chain, event.clone()))
        .await
        .unwrap();
    let HookEvent::BeforeContext { output, .. } = &result else {
        panic!()
    };
    assert_eq!(*output, compacted);
    let traces = recorder.0.lock().unwrap();
    assert_eq!(traces.len(), 1);
    assert_eq!(traces[0].input.event, event);
    assert_eq!(traces[0].steps.len(), 2);
    assert_eq!(traces[0].output.as_ref(), Some(&result));
}

fn selection_event() -> HookEvent {
    use crate::{
        contracts::{ToolSelectionInput, ToolSelectionOutput, ToolSelectionRequest},
        domain::{AgentTask, ToolSafety, ToolSpec},
    };
    let candidates = vec![ToolSpec::new(
        "read",
        "Read a requested file",
        serde_json::json!({
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"],
            "additionalProperties": false
        }),
        ToolSafety::ReadOnly,
    )];
    HookEvent::BeforeToolSelection {
        input: ToolSelectionInput::new(
            ToolSelectionRequest::new(AgentTask::new("read a file", "/tmp".into())),
            candidates.clone(),
        ),
        output: ToolSelectionOutput::new(candidates),
    }
}

#[test]
fn settlement_interest_uses_only_selected_handlers_and_preserves_wildcards() {
    let subscriptions: HookSubscriptions = serde_json::from_value(serde_json::json!({
        "context": ["before_context"],
        "settled": ["turn_settled"],
        "off": []
    }))
    .unwrap();
    for (names, expected) in [
        (vec![], false),
        (vec!["context", "off"], false),
        (vec!["context", "settled"], true),
        (vec!["wildcard"], true),
    ] {
        let names: Vec<_> = names.into_iter().map(|id| (id, false, false)).collect();
        let (mut chain, _) = chain(&names, CancellationToken::new());
        chain.subscriptions = Some(Arc::new(subscriptions.clone()));
        assert_eq!(chain.is_active_for(HookEventKind::TurnSettled), expected);
    }
}

#[tokio::test]
async fn selection_without_subscribers_keeps_event_and_scope_without_journal_writes() {
    for configured in [false, true] {
        let names = if configured {
            vec![("context_only", false, false)]
        } else {
            vec![]
        };
        let (mut chain, calls) = chain(&names, CancellationToken::new());
        chain = chain.with_subscriptions(Arc::new(
            serde_json::from_value(serde_json::json!({
                "context_only": ["before_context"]
            }))
            .unwrap(),
        ));
        let recorded = Arc::new(RecordedHooks::default());
        chain.recorder = recorded.clone();
        let event = selection_event();
        assert_eq!(
            chain
                .apply(bound_input(&chain, event.clone()))
                .await
                .unwrap(),
            event
        );
        let error = chain.apply(input(event)).await.unwrap_err();
        assert!(error.to_string().contains("bound execution scope"));
        assert!(calls.lock().unwrap().is_empty());
        assert!(recorded.0.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn subscribed_unchanged_selection_records_only_in_full_trace_mode() {
    let (mut chain, calls) = chain(&[("selection", false, false)], CancellationToken::new());
    let recorded = Arc::new(RecordedHooks::default());
    chain.recorder = recorded.clone();
    chain.full_trace = false;
    let event = selection_event();
    let mut input = bound_input(&chain, event.clone());
    input.conversation = Some(crate::contracts::ConversationSnapshot {
        revision: 42,
        messages: vec![],
        model_context: vec![],
    });
    assert_eq!(chain.apply(input.clone()).await.unwrap(), event);
    assert_eq!(*calls.lock().unwrap(), ["selection"]);
    assert!(recorded.0.lock().unwrap().is_empty());
    chain.full_trace = true;
    assert_eq!(chain.apply(input.clone()).await.unwrap(), event);
    let recorded = recorded.0.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].input, input);
    assert_eq!(recorded[0].output.as_ref(), Some(&event));
    assert_eq!(recorded[0].steps.len(), 1);
    assert!(matches!(
        recorded[0].steps[0].outcome,
        HookStepOutcome::Accepted {
            response: HookResponse::Continue
        }
    ));
}

#[tokio::test]
async fn context_diagnostics_are_applied_without_storing_the_conversation() {
    struct Diagnostics;
    #[async_trait]
    impl HookHandler for Diagnostics {
        async fn invoke(
            &self,
            input: HookInput,
            _: Arc<dyn crate::contracts::HookHost>,
        ) -> Result<HookResponse> {
            let HookEvent::BeforeContext { mut output, .. } = input.event else {
                panic!("expected context preparation");
            };
            output.token_estimate = Some(42);
            Ok(HookResponse::ContextPreparationDiagnostics {
                diagnostics: output.diagnostics(),
            })
        }
    }
    let recorder = Arc::new(RecordedHooks::default());
    let mut chain = RuntimeHookChain::new(
        vec![("measure".into(), Arc::new(Diagnostics))],
        ExecutionScope::fresh(CancellationToken::new()),
        recorder.clone(),
        None,
    );
    chain.full_trace = false;
    let messages = vec![crate::model_standard::CanonicalMessage::text(
        crate::model_standard::MessageRole::User,
        "recent context",
    )];
    let candidate = crate::contracts::ContextPreparationOutput::unchanged(messages.clone());
    let buffer = candidate.messages.as_ptr();
    let event = HookEvent::BeforeContext {
        input: crate::contracts::ContextPreparationInput::new(messages.clone(), None),
        model_capabilities: None,
        output: candidate,
        target: None,
    };
    let HookEvent::BeforeContext { output, .. } =
        chain.apply(bound_input(&chain, event)).await.unwrap()
    else {
        panic!("expected context preparation");
    };
    assert_eq!(output.messages, messages);
    assert_eq!(
        output.messages.as_ptr(),
        buffer,
        "diagnostics copied the history"
    );
    assert_eq!(output.token_estimate, Some(42));
    assert!(recorder.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn selection_without_subscribers_still_requires_a_live_weak_binding() {
    let (chain, _) = chain(&[], CancellationToken::new());
    let input = bound_input(&chain, selection_event());
    let chain: Arc<dyn ExecutionHooks> = Arc::new(chain);
    let weak = crate::core::extension_operations::WeakExecutionHooks(Arc::downgrade(&chain));
    assert_eq!(weak.apply(input.clone()).await.unwrap(), input.event);
    drop(chain);
    let error = weak.apply(input).await.unwrap_err();
    assert!(error.to_string().contains("binding has expired"));
}

#[tokio::test]
async fn shared_subscriptions_keep_wildcard_empty_and_ordered_handlers_distinct() {
    let subscriptions = Arc::new(
        serde_json::from_value(serde_json::json!({
            "disabled": [],
            "limited": ["before_context"],
            "selected": ["before_model"]
        }))
        .unwrap(),
    );
    let names = &[
        ("unlisted", false, false),
        ("disabled", false, false),
        ("limited", false, false),
        ("selected", false, false),
    ];
    let (first, first_calls) = chain(names, CancellationToken::new());
    let first = first.with_subscriptions(Arc::clone(&subscriptions));
    let (second, second_calls) = chain(names, CancellationToken::new());
    let second = second.with_subscriptions(Arc::clone(&subscriptions));
    assert!(Arc::ptr_eq(
        first.subscriptions.as_ref().unwrap(),
        second.subscriptions.as_ref().unwrap()
    ));

    for (chain, calls) in [(&first, first_calls), (&second, second_calls)] {
        chain
            .apply(bound_input(chain, model_event()))
            .await
            .unwrap();
        assert_eq!(calls.lock().unwrap().as_slice(), ["unlisted", "selected"]);
    }
}

#[tokio::test]
async fn only_a_successful_single_request_projection_can_use_the_model_record() {
    use crate::model_standard::{CanonicalMessage, ContentPart, MessageRole};
    struct Projection {
        enabled: bool,
        fail: bool,
        edit: bool,
    }
    #[async_trait]
    impl HookHandler for Projection {
        fn projects_model_context(&self) -> bool {
            self.enabled
        }
        async fn invoke(
            &self,
            input: HookInput,
            _: Arc<dyn crate::contracts::HookHost>,
        ) -> Result<HookResponse> {
            if self.fail {
                anyhow::bail!("projection failed")
            }
            let HookEvent::BeforeModel { mut request, .. } = input.event else {
                unreachable!()
            };
            assert_eq!(
                request.metadata["proteus/per_result_projection_v1"] == true,
                self.enabled
            );
            if self.enabled {
                // The ordinary recorder has no private response index; a forged
                // workflow hint must not be mistaken for an authenticated one.
                assert!(
                    request
                        .metadata
                        .get(crate::contracts::MODEL_STEPS_KEY)
                        .is_none()
                );
            }
            request.messages.remove(0);
            request.messages.push(CanonicalMessage::new(
                MessageRole::User,
                vec![ContentPart::Context {
                    chunk: crate::domain::ContextChunk::new("test", "meter"),
                }],
            ));
            if self.edit {
                request.instructions.push(InstructionBlock::new(
                    InstructionKind::Developer,
                    "modified",
                    1,
                ));
            }
            Ok(HookResponse::ModelContext {
                messages: request.messages,
                instructions: request.instructions,
            })
        }
    }
    for (enabled, full, fail, edit, expected) in [
        (true, false, false, false, 0),
        (false, false, false, false, 1),
        (true, true, false, false, 1),
        (true, false, true, false, 1),
        (true, false, false, true, 1),
    ] {
        let (mut chain, _) = chain(&[], CancellationToken::new());
        let recorded = Arc::new(RecordedHooks::default());
        chain.recorder = recorded.clone();
        chain.full_trace = full;
        chain.handlers = vec![(
            "projection".into(),
            Arc::new(Projection {
                enabled,
                fail,
                edit,
            }),
        )];
        let mut event = model_event();
        let HookEvent::BeforeModel { request, .. } = &mut event else {
            unreachable!()
        };
        request.messages = vec![
            CanonicalMessage::text(MessageRole::User, "old"),
            CanonicalMessage::text(MessageRole::User, "x".repeat(128 * 1024)),
        ];
        request.metadata[crate::contracts::MODEL_STEPS_KEY] = serde_json::json!({"forged": true});
        let keep = request.messages[1].clone();
        let mut invocation = bound_input(&chain, event.clone());
        invocation.attribution.agent = Some(crate::contracts::AgentTurnAttribution::new(
            crate::domain::new_session_id(),
            crate::domain::new_thread_id(),
            crate::domain::new_turn_id(),
        ));
        let result = chain.apply(invocation).await;
        assert_eq!(result.is_err(), fail);
        let traces = recorded.0.lock().unwrap();
        assert_eq!(traces.len(), expected);
        if let Some(trace) = traces.first() {
            assert_eq!(trace.input.event, event);
            assert_eq!(trace.output.as_ref(), result.as_ref().ok());
        }
        if let Ok(HookEvent::BeforeModel { request, .. }) = result {
            assert!(
                request
                    .metadata
                    .get("proteus/per_result_projection_v1")
                    .is_none()
            );
            assert_eq!(request.messages.len(), 2);
            assert_eq!(request.messages[0], keep);
            assert!(matches!(
                request.messages[1].parts[0].payload,
                ContentPart::Context { .. }
            ));
        }
    }
}

#[test]
fn projection_does_not_hide_edits_or_reordering() {
    use crate::model_standard::{CanonicalMessage, MessageRole};
    let mut event = model_event();
    let HookEvent::BeforeModel { request, .. } = &mut event else {
        unreachable!()
    };
    let a = CanonicalMessage::text(MessageRole::User, "question");
    let b = CanonicalMessage::text(MessageRole::Assistant, "answer");
    request.messages = vec![a.clone(), b.clone()];
    let eligible = |messages| {
        request_projection(
            &event,
            &HookResponse::ModelContext {
                messages,
                instructions: vec![],
            },
        )
    };
    let marker = || {
        CanonicalMessage::new(
            MessageRole::User,
            vec![crate::model_standard::ContentPart::Context {
                chunk: crate::domain::ContextChunk::new("test", "annotation"),
            }],
        )
    };
    assert!(eligible(vec![
        marker(),
        a.clone(),
        marker(),
        b.clone(),
        marker()
    ]));
    assert!(!eligible(vec![marker(), marker(), marker(), marker()]));
    let duplicate = marker();
    assert!(!eligible(vec![duplicate.clone(), duplicate]));
    assert!(!eligible(vec![marker().with_id(a.id)]));
    let mut durable = marker();
    durable.parts[0].scope = crate::model_standard::PartScope::Conversation;
    assert!(!eligible(vec![durable]));
    assert!(eligible(vec![b.clone()]));
    assert!(!eligible(vec![b, a]));
    assert!(!eligible(vec![CanonicalMessage::text(
        MessageRole::User,
        "injected"
    )]));
}

#[test]
fn per_result_meter_markers_still_use_the_single_request_record() {
    use crate::model_standard::{CanonicalMessage, ContentPart, MessageRole};
    let mut event = model_event();
    let HookEvent::BeforeModel { request, .. } = &mut event else {
        unreachable!()
    };
    let mark = || {
        CanonicalMessage::new(
            MessageRole::User,
            vec![ContentPart::Context {
                chunk: crate::domain::ContextChunk::new("OCM", "step"),
            }],
        )
    };
    let original = mark();
    request.messages = vec![original.clone()];
    let mut projected = vec![original, mark(), mark()];
    for i in 0..50 {
        let result = CanonicalMessage::new(
            MessageRole::Tool,
            vec![ContentPart::ToolResult {
                result: crate::domain::ToolResult::ok(format!("t{i}"), "ok"),
            }],
        );
        request.messages.push(result.clone());
        projected.extend([result, mark()]);
    }
    projected.push(mark());
    let eligible = |messages| {
        request_projection(
            &event,
            &HookResponse::ModelContext {
                messages,
                instructions: vec![],
            },
        )
    };
    assert!(eligible(projected.clone()));
    let mut repeated = projected.clone();
    repeated[4] = repeated[6].clone();
    assert!(!eligible(repeated));
    let mut reused = projected.clone();
    reused[4].id = projected[5].id;
    assert!(!eligible(reused));
    projected.push(mark());
    assert!(!eligible(projected));
}

#[tokio::test]
async fn terminal_hint_is_scoped_to_history_and_rejects_workflow_supplied_ids() {
    use crate::contracts::{
        ContextPreparationInput, ContextPreparationOutput, ToolTerminalController,
        ToolTerminalDescriptor, ToolTerminalHost, ToolTerminalRef,
    };
    use crate::domain::ToolResult;
    use crate::model_standard::{CanonicalMessage, ContentPart, MessageRole};
    use serde_json::json;
    use uuid::Uuid;
    struct Registry(Uuid);
    #[async_trait]
    impl ToolTerminalHost for Registry {
        async fn registered_terminal_ids(&self) -> Option<Vec<Uuid>> {
            Some(vec![self.0, Uuid::new_v4()])
        }
        async fn publish(
            &self,
            _: ToolTerminalDescriptor,
            _: Arc<dyn ToolTerminalController>,
        ) -> Result<ToolTerminalRef> {
            unreachable!()
        }
    }
    let registry = Registry(Uuid::new_v4());
    let old = Uuid::new_v4();
    let row = |id, exited| {
        CanonicalMessage::new(
            MessageRole::Tool,
            vec![ContentPart::ToolResult {
                result: ToolResult::ok("call".into(), "sample")
                    .with_metadata(json!({"tool_terminal":{"id":id},"exited":exited})),
            }],
        )
    };
    let mut request = CanonicalModelRequest::new(
        ModelRef::new("test", "test"),
        vec![
            row(old, false),
            row(registry.0, false),
            row(Uuid::new_v4(), true),
        ],
    );
    let key = "proteus/unbound_terminals_v1";
    request.metadata = json!({(key): [registry.0],"other":42});
    let mut event = HookEvent::BeforeModel {
        origin: ModelCallOrigin::Direct,
        request: request.clone(),
    };
    terminal_hint(&mut event, None).await;
    let HookEvent::BeforeModel { request: clean, .. } = &event else {
        panic!()
    };
    assert_eq!(clean.metadata, json!({"other":42}));
    terminal_hint(&mut event, Some(&registry)).await;
    let HookEvent::BeforeModel {
        request: hinted, ..
    } = event
    else {
        panic!()
    };
    assert_eq!(hinted.metadata, json!({"other":42,(key):[old]}));
    let mut event = HookEvent::BeforeContext {
        output: ContextPreparationOutput::unchanged(request.messages.clone()),
        input: ContextPreparationInput::from_request(request),
        model_capabilities: None,
        target: None,
    };
    terminal_hint(&mut event, Some(&registry)).await;
    let HookEvent::BeforeContext { input, .. } = event else {
        panic!()
    };
    assert_eq!(input.request.unwrap().metadata, hinted.metadata);
}
