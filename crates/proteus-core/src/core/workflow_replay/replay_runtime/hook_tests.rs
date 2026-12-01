use super::super::super::fixture::RecordedToolInvocation;
use super::*;
use crate::{
    contracts::{
        ExecutionAttribution, HookStep, HookTrace, OperationOwner, ToolExecutionRecorder,
        apply_hook_response,
    },
    domain::{
        AgentTask, ReasoningConfig, ToolCall, ToolCallResolution, ToolResult, new_execution_id,
        new_message_id,
    },
};

fn input(event: HookEvent) -> HookInput {
    HookInput {
        conversation: None,
        event,
        attribution: ExecutionAttribution::detached(new_execution_id()),
        cwd: ".".into(),
    }
}
fn state(hooks: Vec<HookTrace>, tools: Vec<RecordedToolInvocation>) -> Arc<ReplayState> {
    Arc::new(ReplayState::new(
        vec![],
        hooks,
        tools,
        vec![],
        vec![],
        &ReasoningConfig::default(),
        new_message_id(),
    ))
}

#[test]
fn replay_preserves_opaque_in_hook_responses_while_rebinding_real_call_references() {
    use crate::{
        contracts::ContextPreparationOutput,
        model_standard::{CanonicalMessage, ContentPart, MessageRole},
    };
    let old = "recorded-call";
    let new = "actual-call";
    let opaque = ContentPart::Opaque {
        format: old.into(),
        data: serde_json::json!({"encrypted_content":old,"id":old,"nested":[old,{"call_id":old}]}),
    };
    let call = ToolCall::new(
        old,
        "fixture",
        serde_json::json!({"reference":old,"Opaque":{"id":old}}),
    );
    let message = CanonicalMessage::new(
        MessageRole::Assistant,
        vec![opaque.clone(), ContentPart::ToolCall { call }],
    );
    let result = CanonicalMessage::new(
        MessageRole::Tool,
        vec![ContentPart::ToolResult {
            result: crate::domain::ToolResult::ok(old.into(), old),
        }],
    )
    .with_tool_call_id(old.into());
    let messages = vec![message, result];
    let ids = HashMap::from([(old.into(), new.into())]);
    for response in [
        HookResponse::ModelContext {
            messages: messages.clone(),
            instructions: vec![],
        },
        HookResponse::ContextPreparation {
            output: ContextPreparationOutput::changed(messages, None),
        },
    ] {
        let rewritten = rewrite_response(&response, &ids).unwrap();
        let messages = match rewritten {
            HookResponse::ModelContext { messages, .. } => messages,
            HookResponse::ContextPreparation { output } => output.messages,
            _ => panic!("canonical response"),
        };
        assert_eq!(messages[0].parts[0].payload, opaque);
        let ContentPart::ToolCall { call } = &messages[0].parts[1].payload else {
            panic!()
        };
        assert_eq!(call.id, new);
        assert_eq!(
            call.args,
            serde_json::json!({"reference":new,"Opaque":{"id":new}})
        );
        let ContentPart::ToolResult { result } = &messages[1].parts[0].payload else {
            panic!()
        };
        assert_eq!(result.call_id, new);
        assert_eq!(result.output, new);
        assert_eq!(messages[1].tool_call_id.as_deref(), Some(new));
    }
}

#[tokio::test]
async fn preparation_replay_uses_the_recorded_host_model_capability_without_describing_a_provider()
{
    use crate::{
        contracts::{ContextPreparationInput, ContextPreparationOutput},
        domain::ModelRef,
        model_standard::{CanonicalModelRequest, ModelCapabilities},
    };
    let request = CanonicalModelRequest::new(ModelRef::new("fixture", "native"), vec![]);
    let preparation = ContextPreparationInput::new(vec![], Some(request));
    let event = HookEvent::BeforeContext {
        input: preparation.clone(),
        model_capabilities: Some(ModelCapabilities::empty().with_compaction(true)),
        output: ContextPreparationOutput::unchanged(vec![]),
        target: None,
    };
    let state = state(
        vec![HookTrace {
            owner: crate::contracts::OperationOwner::Workflow,
            input: input(event.clone()),
            steps: vec![HookStep {
                invocation_id: uuid::Uuid::new_v4(),
                module_id: "fixture".into(),
                outcome: HookStepOutcome::Accepted {
                    response: HookResponse::Continue,
                },
            }],
            output: Some(event.clone()),
        }],
        vec![],
    );
    assert!(state.capabilities().supports_compaction);
    let result = state
        .prepare(preparation, vec!["fixture".into()])
        .await
        .unwrap();
    assert!(!result.output.changed);
    assert!(state.lock().hooks[0].1);
    let mut changed = event.clone();
    let HookEvent::BeforeContext {
        model_capabilities, ..
    } = &mut changed
    else {
        panic!()
    };
    *model_capabilities = Some(ModelCapabilities::empty());
    assert!(!events_equal(&changed, &event, &HashMap::new()));
    assert!(
        diagnostics::preparation_difference(&changed, &event, &HashMap::new())
            .contains("model_capabilities")
    );
}

#[tokio::test]
async fn recorded_hook_replay_preserves_strict_schema_after_sensitive_arguments_redaction() {
    let call = ToolCall::new(
        "redacted-call",
        "fixture",
        serde_json::json!({"password":"[REDACTED]"}),
    );
    let spec = crate::domain::ToolSpec::new(
        "fixture",
        "fixture",
        serde_json::json!({"type":"object", "properties":{"password":{"type":"number","const":12345}},"required":["password"]}),
        crate::domain::ToolSafety::ReadOnly,
    );
    let before = input(HookEvent::BeforeTool {
        call,
        spec: Some(spec.clone()),
        blocked: None,
    });
    let response = HookResponse::ToolArguments {
        args: serde_json::json!({"password":"[REDACTED]"}),
    };
    assert!(
        apply_hook_response(&before.event, &response).is_err(),
        "live schema remains strict"
    );
    let output = apply_recorded_hook_response(&before.event, &response).unwrap();
    let replay = ReplayHooks::new(
        state(
            vec![HookTrace {
                owner: crate::contracts::OperationOwner::Workflow,
                input: before.clone(),
                steps: vec![HookStep {
                    invocation_id: uuid::Uuid::new_v4(),
                    module_id: "rewrite".into(),
                    outcome: HookStepOutcome::Accepted { response },
                }],
                output: Some(output),
            }],
            vec![],
        ),
        vec!["rewrite".into()],
    );
    let HookEvent::BeforeTool {
        call,
        spec: Some(recorded_spec),
        ..
    } = replay.apply(before).await.unwrap()
    else {
        panic!("before tool")
    };
    assert_eq!(recorded_spec, spec);
    assert_eq!(call.args["password"], "[REDACTED]");
}

#[tokio::test]
async fn tool_replay_matches_regenerated_calls_within_their_owner() {
    let calls = [
        (OperationOwner::Workflow, "parent", "run_script"),
        (
            OperationOwner::Tool {
                call_id: "parent".into(),
            },
            "nested",
            "read_file",
        ),
        (OperationOwner::Workflow, "root", "read_file"),
    ];
    let state = state(
        vec![],
        calls
            .into_iter()
            .map(|(owner, id, name)| RecordedToolInvocation {
                owner,
                call: ToolCall::new(id, name, serde_json::json!({})),
                approval_reason: None,
                resolution: ToolCallResolution::Allowed,
                result: ToolResult::ok(id.into(), id),
                raw_result: None,
            })
            .collect(),
    );
    let actual = ToolCall::new("replay-root", "read_file", serde_json::json!({}));
    state
        .tool_call_requested(
            ExecutionAttribution::detached(new_execution_id()),
            OperationOwner::Workflow,
            &actual,
        )
        .await
        .unwrap();
    assert_eq!(state.replay_tool_result(&actual.id).unwrap().output, "root");
    assert!(!state.lock().tools[1].requested);
}

#[tokio::test]
async fn tool_replay_uses_raw_outcome_then_applies_recorded_output_once() {
    let call = ToolCall::new("recorded".to_owned(), "read_file", serde_json::json!({}));
    let raw = ToolResult::ok(call.id.clone(), "raw");
    let before = input(HookEvent::AfterTool {
        call: call.clone(),
        result: raw.clone(),
    });
    let response = HookResponse::ToolOutput {
        output: "shaped".into(),
    };
    let output = apply_hook_response(&before.event, &response).unwrap();
    let state = state(
        vec![HookTrace {
            owner: crate::contracts::OperationOwner::Workflow,
            input: before,
            steps: vec![HookStep {
                invocation_id: uuid::Uuid::new_v4(),
                module_id: "budget".into(),
                outcome: HookStepOutcome::Accepted { response },
            }],
            output: Some(output),
        }],
        vec![RecordedToolInvocation {
            owner: crate::contracts::OperationOwner::Workflow,
            call: call.clone(),
            approval_reason: None,
            resolution: ToolCallResolution::Allowed,
            result: ToolResult::ok(call.id.clone(), "shaped"),
            raw_result: Some(raw),
        }],
    );
    let mut actual = call;
    actual.id = "actual".into();
    state
        .record_tool_requested(&OperationOwner::Workflow, &actual)
        .unwrap();
    let result = state.replay_tool_result(&actual.id).unwrap();
    assert_eq!(result.output, "raw");
    assert_eq!(result.call_id, "actual");
    let replay = ReplayHooks::new(state.clone(), vec!["budget".into()]);
    let output = replay
        .apply(input(HookEvent::AfterTool {
            call: actual.clone(),
            result,
        }))
        .await
        .unwrap();
    let HookEvent::AfterTool { result, .. } = output else {
        panic!("tool output")
    };
    assert_eq!(result.output, "shaped");
    assert_eq!(result.call_id, "actual");
    state
        .record_tool_resolved(&actual, &ToolCallResolution::Allowed)
        .unwrap();
    state.record_tool_result(&result).unwrap();
    assert!(state.summary().issues.is_empty());
}

#[tokio::test]
async fn recorded_failure_is_returned_without_executing_any_handler() {
    let failure = crate::model_standard::ModelFailure::new(
        crate::model_standard::ModelFailureKind::ContextWindowExceeded,
        "recorded handler failure",
    );
    let call = ToolCall::new("recorded".to_owned(), "read_file", serde_json::json!({}));
    let before = input(HookEvent::BeforeTool {
        call,
        spec: None,
        blocked: None,
    });
    let state = state(
        vec![HookTrace {
            owner: crate::contracts::OperationOwner::Workflow,
            input: before.clone(),
            steps: vec![HookStep {
                invocation_id: uuid::Uuid::new_v4(),
                module_id: "guard".into(),
                outcome: HookStepOutcome::Failed {
                    model_failure: Some(failure.clone()),
                    message: "recorded handler failure".into(),
                },
            }],
            output: None,
        }],
        vec![],
    );
    let replay = ReplayHooks::new(state.clone(), vec!["guard".into()]);
    let error = replay.apply(before).await.unwrap_err();
    assert_eq!(error.to_string(), "recorded handler failure");
    assert_eq!(
        error.downcast_ref::<crate::model_standard::ModelFailure>(),
        Some(&failure)
    );
    assert!(state.summary().issues.is_empty());
}

#[tokio::test]
async fn notification_failure_is_best_effort_and_missing_boundaries_are_reported() {
    let before = input(HookEvent::TurnStarted {
        task: AgentTask::new("task", ".".into()),
        history: vec![],
    });
    let trace = HookTrace {
        owner: crate::contracts::OperationOwner::Workflow,
        input: before.clone(),
        steps: vec![HookStep {
            invocation_id: uuid::Uuid::new_v4(),
            module_id: "observer".into(),
            outcome: HookStepOutcome::Failed {
                model_failure: None,
                message: "unavailable".into(),
            },
        }],
        output: Some(before.event.clone()),
    };
    let state = state(vec![trace], vec![]);
    let replay = ReplayHooks::new(state.clone(), vec!["observer".into()]);
    assert_eq!(replay.apply(before.clone()).await.unwrap(), before.event);
    assert!(state.summary().issues.is_empty());
    assert!(replay.apply(before).await.is_err());
    assert!(!state.summary().issues.is_empty());
}

#[tokio::test]
async fn recorded_order_must_match_the_snapshot_even_without_workers() {
    let before = input(HookEvent::TurnStarted {
        task: AgentTask::new("task", ".".into()),
        history: vec![],
    });
    let trace = HookTrace {
        owner: crate::contracts::OperationOwner::Workflow,
        input: before.clone(),
        steps: vec![HookStep {
            invocation_id: uuid::Uuid::new_v4(),
            module_id: "different".into(),
            outcome: HookStepOutcome::Accepted {
                response: HookResponse::Continue,
            },
        }],
        output: Some(before.event.clone()),
    };
    let state = state(vec![trace], vec![]);
    let replay = ReplayHooks::new(state.clone(), vec!["configured".into()]);
    assert!(
        replay
            .apply(before)
            .await
            .unwrap_err()
            .to_string()
            .contains("order differs")
    );
    assert!(!state.summary().issues.is_empty());
}

#[tokio::test]
async fn exact_selection_replays_without_a_following_model_request() {
    use crate::contracts::{ToolSelectionInput, ToolSelectionOutput, ToolSelectionRequest};
    let spec = crate::domain::ToolSpec::new(
        "fixture",
        "fixture",
        serde_json::json!({"type":"object"}),
        crate::domain::ToolSafety::ReadOnly,
    );
    let before = input(HookEvent::BeforeToolSelection {
        input: ToolSelectionInput::new(
            ToolSelectionRequest::new(AgentTask::new("task", ".".into())).with_phase("review"),
            vec![spec.clone()],
        ),
        output: ToolSelectionOutput::new(vec![spec.clone()]),
    });
    let mut selected = ToolSelectionOutput::new(vec![]);
    selected.metadata = serde_json::json!({"selected":0});
    let response = HookResponse::ToolSelection {
        output: selected.clone(),
    };
    let accepted = crate::contracts::apply_hook_response(&before.event, &response).unwrap();
    let trace = HookTrace {
        owner: crate::contracts::OperationOwner::Workflow,
        input: before.clone(),
        steps: vec![HookStep {
            invocation_id: uuid::Uuid::new_v4(),
            module_id: "selector".into(),
            outcome: HookStepOutcome::Accepted { response },
        }],
        output: Some(accepted.clone()),
    };
    let state = state(vec![trace], vec![]);
    let subscriptions =
        serde_json::from_value(serde_json::json!({"compactor":["before_context"]})).unwrap();
    let replay = ReplayHooks::new(state.clone(), vec!["compactor".into(), "selector".into()])
        .with_subscriptions(subscriptions);
    assert_eq!(replay.apply(before.clone()).await.unwrap(), accepted);
    assert!(state.summary().issues.is_empty());
    assert!(replay.apply(before).await.is_err());
}

#[tokio::test]
async fn no_hook_selection_still_consumes_exact_candidates() {
    use crate::contracts::{
        ConversationSnapshot, ToolSelectionInput, ToolSelectionOutput, ToolSelectionRequest,
    };
    let before = input(HookEvent::BeforeToolSelection {
        input: ToolSelectionInput::new(
            ToolSelectionRequest::new(AgentTask::new("task", ".".into())),
            vec![],
        ),
        output: ToolSelectionOutput::new(vec![]),
    });
    let legacy_conversation = ConversationSnapshot {
        revision: 1,
        messages: vec![crate::model_standard::CanonicalMessage::text(
            crate::model_standard::MessageRole::User,
            "legacy history",
        )],
        model_context: vec![],
    };
    for conversation in [None, Some(legacy_conversation)] {
        let trace = HookTrace {
            owner: crate::contracts::OperationOwner::Workflow,
            input: HookInput {
                conversation,
                ..before.clone()
            },
            steps: vec![],
            output: Some(before.event.clone()),
        };
        let state = state(vec![trace], vec![]);
        let replay = ReplayHooks::new(state, vec![]);
        let mut changed = before.clone();
        let HookEvent::BeforeToolSelection { input, .. } = &mut changed.event else {
            unreachable!()
        };
        input.request.phase = Some("different".into());
        assert!(replay.apply(changed).await.is_err());
        assert_eq!(replay.apply(before.clone()).await.unwrap(), before.event);
        assert!(replay.apply(before.clone()).await.is_err());
    }
}

#[tokio::test]
async fn recorded_nested_auxiliary_and_tool_hooks_are_injected_without_calls() {
    use crate::{
        contracts::{ContextPreparationInput, ContextPreparationOutput, OperationOwner},
        core::ModelResponseOutcome,
        model_standard::{CanonicalModelRequest, ModelFailure},
    };
    let invocation = uuid::Uuid::new_v4();
    let call = ToolCall::new("nested", "fixture", serde_json::json!({}));
    let tool_result = ToolResult::ok(call.id.clone(), "recorded nested result");
    let source = crate::model_standard::CanonicalMessage::text(
        crate::model_standard::MessageRole::User,
        "source material",
    );
    let prepared = input(HookEvent::BeforeContext {
        model_capabilities: None,
        input: ContextPreparationInput::new(vec![source.clone()], None),
        output: ContextPreparationOutput::unchanged(vec![source.clone()]),
        target: None,
    });
    let trace = |owner, event: HookEvent, id| HookTrace {
        owner,
        input: input(event.clone()),
        steps: vec![HookStep {
            invocation_id: id,
            module_id: "fixture".into(),
            outcome: HookStepOutcome::Accepted {
                response: HookResponse::Continue,
            },
        }],
        output: Some(event),
    };
    let owner = OperationOwner::Tool {
        call_id: call.id.clone(),
    };
    let state = state(
        vec![
            trace(
                owner.clone(),
                HookEvent::BeforeTool {
                    call: call.clone(),
                    spec: None,
                    blocked: None,
                },
                uuid::Uuid::new_v4(),
            ),
            trace(
                owner,
                HookEvent::AfterTool {
                    call: call.clone(),
                    result: tool_result.clone(),
                },
                uuid::Uuid::new_v4(),
            ),
            HookTrace {
                owner: OperationOwner::Workflow,
                input: prepared.clone(),
                steps: vec![HookStep {
                    invocation_id: invocation,
                    module_id: "fixture".into(),
                    outcome: HookStepOutcome::Accepted {
                        response: HookResponse::ContextPreparation {
                            output: ContextPreparationOutput::unchanged(vec![source.clone()]),
                        },
                    },
                }],
                output: Some(prepared.event.clone()),
            },
        ],
        vec![RecordedToolInvocation {
            owner: OperationOwner::Hook {
                invocation_id: invocation,
            },
            call: call.clone(),
            approval_reason: None,
            resolution: ToolCallResolution::Allowed,
            result: tool_result,
            raw_result: None,
        }],
    );
    state.set_auxiliary(vec![super::super::super::fixture::RecordedModelExchange {
        owner: OperationOwner::Hook {
            invocation_id: invocation,
        },
        completed_messages: vec![],
        exchange_id: uuid::Uuid::new_v4(),
        request: CanonicalModelRequest::new(crate::domain::ModelRef::new("fake", "fake"), vec![]),
        outcome: ModelResponseOutcome::Error {
            failure: ModelFailure::other("caught auxiliary failure"),
        },
    }]);
    let mut actual = prepared;
    let HookEvent::BeforeContext { input, output, .. } = &mut actual.event else {
        panic!()
    };
    input.messages[0].id = uuid::Uuid::new_v4();
    input.messages[0].parts[0].part_id = uuid::Uuid::new_v4();
    output.messages = input.messages.clone();
    let event = ReplayHooks::new(state.clone(), vec!["fixture".into()])
        .apply(actual.clone())
        .await
        .unwrap();
    assert_eq!(
        event, actual.event,
        "unchanged proposal retains refreshed canonical identities"
    );
    let summary = state.summary();
    assert_eq!(summary.model_exchanges, 0);
    assert_eq!(summary.tool_calls, 1);
    assert!(summary.issues.is_empty(), "{:?}", summary.issues);
}

#[test]
fn replay_rebinds_retained_opaque_estimate_ids_with_the_hook_proposal() {
    use crate::{
        contracts::{ContextPreparationInput, ContextPreparationOutput},
        model_standard::{
            CanonicalMessage, ContentPart, MessageRole, ModelInputEstimate, ModelPartTokenEstimate,
        },
    };
    let old = CanonicalMessage::new(
        MessageRole::Assistant,
        vec![ContentPart::Opaque {
            format: "fixture/checkpoint".into(),
            data: serde_json::json!({"id":"provider-owned"}),
        }],
    );
    let actual = CanonicalMessage::new(MessageRole::Assistant, vec![old.parts[0].payload.clone()]);
    let event = |message: CanonicalMessage| HookEvent::BeforeContext {
        input: ContextPreparationInput::new(vec![message.clone()], None),
        output: ContextPreparationOutput::unchanged(vec![message]),
        target: None,
        model_capabilities: None,
    };
    let expected = event(old.clone());
    let current = event(actual.clone());
    let mut output = ContextPreparationOutput::unchanged(vec![old.clone()]);
    ModelInputEstimate {
        parts: vec![ModelPartTokenEstimate {
            part_id: old.parts[0].part_id,
            tokens: 13,
        }],
    }
    .write_metadata(&mut output.metadata);
    for mut response in [
        HookResponse::ContextPreparationDiagnostics {
            diagnostics: output.diagnostics(),
        },
        HookResponse::ContextPreparation { output },
    ] {
        rewrite_preparation_identities(&mut response, &expected, &current).unwrap();
        let HookEvent::BeforeContext { output, .. } =
            apply_hook_response(&current, &response).unwrap()
        else {
            panic!()
        };
        assert_eq!(
            ModelInputEstimate::from_metadata(&output.metadata)
                .unwrap()
                .tokens_for(&actual.parts[0]),
            Some(13)
        );
        assert_eq!(output.messages[0], actual);
    }
}

#[test]
fn preparation_diagnostics_rebind_metadata_without_replacing_messages() {
    use crate::{
        contracts::{ContextPreparationInput, ContextPreparationOutput},
        model_standard::{CanonicalMessage, MessageRole},
    };
    let message = CanonicalMessage::text(MessageRole::User, "retained canonical content");
    let mut output = ContextPreparationOutput::unchanged(vec![message.clone()]);
    output.token_estimate = Some(7);
    output.metadata = serde_json::json!({"call_id":"recorded-call"});
    let response = HookResponse::ContextPreparationDiagnostics {
        diagnostics: output.diagnostics(),
    };
    let rewritten = rewrite_response(
        &response,
        &HashMap::from([("recorded-call".into(), "actual-call".into())]),
    )
    .unwrap();
    let event = HookEvent::BeforeContext {
        input: ContextPreparationInput::new(vec![message.clone()], None),
        output: ContextPreparationOutput::unchanged(vec![message.clone()]),
        model_capabilities: None,
        target: None,
    };
    let HookEvent::BeforeContext { output, .. } = apply_hook_response(&event, &rewritten).unwrap()
    else {
        panic!()
    };
    assert_eq!(output.messages, vec![message]);
    assert_eq!(output.metadata["call_id"], "actual-call");
    assert_eq!(output.token_estimate, Some(7));
}
