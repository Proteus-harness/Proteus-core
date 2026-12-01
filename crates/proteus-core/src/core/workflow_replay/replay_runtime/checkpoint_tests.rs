use super::*;
use crate::{
    contracts::{
        WorkflowHistoryCheckpoint, WorkflowHistoryRecorder, WorkflowHistoryUpdate,
        WorkflowToolResultBinding,
    },
    domain::{ReasoningConfig, ToolCall},
    model_standard::{CanonicalMessage, ContentPart, MessageRole},
};
use serde_json::json;

#[tokio::test]
async fn replay_preserves_opaque_in_checkpoint_ack_while_rebinding_actual_calls() {
    let old = "recorded-call";
    let new = "actual-call";
    let user = CanonicalMessage::text(MessageRole::User, "continue");
    let opaque = CanonicalMessage::new(
        MessageRole::Assistant,
        vec![ContentPart::Opaque {
            format: old.into(),
            data: json!({"encrypted_content":old,"id":old,"nested":[old]}),
        }],
    );
    let original = ToolCall::new(old, "fixture", json!({"reference":old,"Opaque":{"id":old}}));
    let actual = ToolCall::new(new, "fixture", json!({"reference":new,"Opaque":{"id":new}}));
    let message =
        |call| CanonicalMessage::new(MessageRole::Assistant, vec![ContentPart::ToolCall { call }]);
    let original_message = message(original.clone());
    let state = std::sync::Arc::new(ReplayState::new(
        vec![],
        vec![],
        vec![],
        vec![],
        vec![],
        &ReasoningConfig::default(),
        user.id,
    ));
    let history = vec![user, opaque.clone()];
    let mut expected_messages = history.clone();
    expected_messages.push(original_message);
    let recorder = ReplayCheckpointRecorder::new(
        state.clone(),
        history,
        vec![RecordedCheckpoint {
            previous_revision: 0,
            revision: 1,
            ack_messages: expected_messages.clone(),
            messages: expected_messages,
            bindings: vec![],
            calls: vec![original],
            position: (0, 0, 0),
        }],
    );
    let ack = recorder
        .checkpoint(WorkflowHistoryCheckpoint {
            preparation_target: None,
            history: WorkflowHistoryUpdate::new(vec![message(actual.clone())]),
            tool_results: vec![WorkflowToolResultBinding::new(actual.clone())],
        })
        .await
        .unwrap();
    assert_eq!(ack.messages[1], opaque);
    let ContentPart::ToolCall { call } = &ack.messages[2].parts[0].payload else {
        panic!()
    };
    assert_eq!(call, &actual);
    recorder.finish();
    assert!(state.lock().issues.is_empty());
}

#[tokio::test]
async fn checkpoint_compares_execution_before_any_tool_is_requested() {
    for changed in [false, true] {
        let original = ToolCall::new("source-id", "original-tool", json!({"source": 1}));
        let execution = ToolCall::new("source-id", "target-tool", json!({"target": 2}));
        let user = CanonicalMessage::text(MessageRole::User, "prepare operation");
        let source_message = CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::ToolCall {
                call: original.clone(),
            }],
        );
        let state = std::sync::Arc::new(ReplayState::new(
            vec![],
            vec![],
            vec![],
            vec![],
            vec![],
            &ReasoningConfig::default(),
            user.id,
        ));
        let recorder = ReplayCheckpointRecorder::new(
            state.clone(),
            vec![user.clone()],
            vec![RecordedCheckpoint {
                previous_revision: 0,
                revision: 1,
                ack_messages: vec![user.clone(), source_message.clone()],
                bindings: vec![],
                messages: vec![user, source_message],
                calls: vec![execution.clone()],
                position: (0, 0, 0),
            }],
        );
        // Replay ids may change, but the operation itself may not. There are
        // deliberately no model/tool exchanges to catch a changed declaration.
        let mut replay_original = original;
        replay_original.id = "replay-id".into();
        let mut replay_execution = execution;
        replay_execution.id = "replay-id".into();
        if changed {
            replay_execution.args = json!({"target": 3});
        }
        let checkpoint = WorkflowHistoryCheckpoint {
            preparation_target: None,
            history: WorkflowHistoryUpdate::new(vec![CanonicalMessage::new(
                MessageRole::Assistant,
                vec![ContentPart::ToolCall {
                    call: replay_original,
                }],
            )]),
            tool_results: vec![WorkflowToolResultBinding::new(replay_execution)],
        };
        let result = recorder.checkpoint(checkpoint).await;
        if changed {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("checkpoint changed a tool execution binding")
            );
            assert!(!state.lock().issues.is_empty());
        } else {
            result.unwrap();
            recorder.finish();
            assert!(state.lock().issues.is_empty());
        }
    }
}

#[tokio::test]
async fn only_declared_in_flight_lifecycles_may_cross_a_checkpoint() {
    use super::super::RecordedToolInvocation;
    use crate::domain::{ToolCallResolution, ToolResult};

    for unrelated_crosses in [false, true] {
        // Identical operations deliberately have different outcomes. Their
        // checkpoint identities must survive reverse dispatch during replay.
        let source =
            ["source-a", "source-b", "unbound"].map(|id| ToolCall::new(id, "read", json!({})));
        let actual =
            ["replay-a", "replay-b", "unbound"].map(|id| ToolCall::new(id, "read", json!({})));
        let tools = source
            .iter()
            .map(|call| RecordedToolInvocation {
                owner: crate::contracts::OperationOwner::Workflow,
                call: call.clone(),
                approval_reason: None,
                resolution: ToolCallResolution::Allowed,
                result: ToolResult::ok(call.id.clone(), &call.id),
                raw_result: None,
            })
            .collect();
        let user = CanonicalMessage::text(MessageRole::User, "read concurrently");
        let state = Arc::new(ReplayState::new(
            vec![],
            vec![],
            tools,
            vec![],
            vec![],
            &ReasoningConfig::default(),
            user.id,
        ));
        let message = |calls: &[ToolCall]| {
            CanonicalMessage::new(
                MessageRole::Assistant,
                calls
                    .iter()
                    .cloned()
                    .map(|call| ContentPart::ToolCall { call })
                    .collect(),
            )
        };
        let prefix = vec![user.clone(), message(&source[..2])];
        let source_bindings = source[..2]
            .iter()
            .cloned()
            .map(WorkflowToolResultBinding::new)
            .collect::<Vec<_>>();
        let expected = RecordedCheckpoint {
            previous_revision: 0,
            revision: 1,
            ack_messages: prefix.clone(),
            bindings: source_bindings.clone(),
            messages: prefix.clone(),
            calls: source[..2].to_vec(),
            position: (0, 0, 0),
        };
        let mut second = expected.clone();
        // Source acknowledgement exposes only A. Both stubbed results may
        // already have settled, but B must not leak into this oracle boundary.
        second
            .ack_messages
            .push(source_bindings[0].message(ToolResult::ok(source[0].id.clone(), &source[0].id)));
        let recorder =
            ReplayCheckpointRecorder::new(state.clone(), vec![user], vec![expected, second]);
        let checkpoint = WorkflowHistoryCheckpoint {
            preparation_target: None,
            history: WorkflowHistoryUpdate::new(vec![message(&actual[..2])]),
            tool_results: actual[..2]
                .iter()
                .cloned()
                .map(WorkflowToolResultBinding::new)
                .collect(),
        };
        recorder.checkpoint(checkpoint.clone()).await.unwrap();
        for index in [1, 0] {
            state
                .record_tool_requested(&OperationOwner::Workflow, &actual[index])
                .unwrap();
            state
                .record_tool_resolved(&actual[index], &ToolCallResolution::Allowed)
                .unwrap();
            let result = ToolResult::ok(actual[index].id.clone(), &source[index].id);
            recorder
                .tool_result_recorded(
                    ExecutionAttribution::detached(crate::domain::new_execution_id()),
                    &result,
                )
                .await
                .unwrap();
        }
        if unrelated_crosses {
            state
                .record_tool_requested(&OperationOwner::Workflow, &actual[2])
                .unwrap();
        }
        let result = recorder.checkpoint(checkpoint.clone()).await;
        if unrelated_crosses {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("checkpoint moved across a model/tool boundary")
            );
        } else {
            let ack = result.unwrap();
            assert_eq!(
                ack.messages.len(),
                3,
                "recorded ACK includes A and defers B despite both stubs finishing"
            );
            let result_part = &ack.messages[2].parts[0];
            assert_eq!(ack.messages[2].id, checkpoint.tool_results[0].message_id);
            assert_eq!(result_part.part_id, checkpoint.tool_results[0].part_id);
            assert_eq!(
                recorder.committed_history().len(),
                4,
                "both actual effects remain durably held internally"
            );
            recorder.finish();
            assert!(state.lock().issues.is_empty());
            // Normalizing scheduling never excuses an omitted tool lifecycle.
            assert!(
                state
                    .summary()
                    .issues
                    .iter()
                    .any(|issue| issue.contains("unbound"))
            );
        }
    }
}
