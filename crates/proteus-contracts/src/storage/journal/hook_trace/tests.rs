use super::*;
use crate::{
    contracts::{
        ContextPreparationInput, ContextPreparationOutput, ExecutionAttribution, HookEvent,
        HookInput, HookResponse, HookStep, HookStepOutcome, OperationOwner,
    },
    domain::new_execution_id,
    model_standard::{CanonicalMessage, MessageRole},
    storage::journal::{JournalEntry, JournalKind},
};

fn trace() -> HookTrace {
    let messages = vec![CanonicalMessage::text(
        MessageRole::User,
        "large history ".repeat(2000),
    )];
    let output = ContextPreparationOutput::unchanged(messages.clone());
    let event = HookEvent::BeforeContext {
        input: ContextPreparationInput::new(messages, None),
        output: output.clone(),
        model_capabilities: None,
        target: None,
    };
    HookTrace {
        owner: OperationOwner::Workflow,
        input: HookInput {
            event: event.clone(),
            attribution: ExecutionAttribution::detached(new_execution_id()),
            cwd: ".".into(),
            conversation: None,
        },
        steps: vec![HookStep {
            invocation_id: uuid::Uuid::new_v4(),
            module_id: "context".into(),
            outcome: HookStepOutcome::Accepted {
                response: HookResponse::ContextPreparation { output },
            },
        }],
        output: Some(event),
    }
}

#[test]
fn journal_roundtrip_shares_equal_arrays_and_output_without_changing_live_trace_wire() {
    let trace = trace();
    let plain = serde_json::to_value(&trace).unwrap();
    assert!(plain.get("encoding").is_none());
    assert!(plain["input"]["event"]["input"]["messages"].is_array());
    let entry = JournalEntry::HookInvoked(trace.clone());
    assert_eq!(entry.payload_value().unwrap(), plain);
    assert!(
        serde_json::to_value(&entry).unwrap()["payload"]
            .get("encoding")
            .is_none()
    );
    let compact = entry.stored_payload_value().unwrap();
    assert_eq!(compact["encoding"], ENCODING);
    assert!(
        JournalEntry::from_kind_and_payload(JournalKind::HookInvoked, compact.clone()).is_err()
    );
    assert_eq!(compact["messages"].as_array().unwrap().len(), 1);
    assert!(
        serde_json::to_vec(&compact).unwrap().len() < serde_json::to_vec(&plain).unwrap().len() / 3
    );
    assert_eq!(
        JournalEntry::from_stored_kind_and_payload(JournalKind::HookInvoked, compact.clone())
            .unwrap(),
        entry
    );
    assert_eq!(
        JournalEntry::from_stored_kind_and_bytes(
            JournalKind::HookInvoked,
            &serde_json::to_vec(&compact).unwrap()
        )
        .unwrap(),
        entry
    );
    assert_eq!(
        serde_json::from_value::<JournalEntry>(serde_json::to_value(&entry).unwrap()).unwrap(),
        entry
    );
    assert_eq!(
        JournalEntry::from_stored_kind_and_payload(JournalKind::HookInvoked, plain).unwrap(),
        entry
    );
}

#[test]
fn changed_outputs_and_failed_traces_keep_their_complete_evidence() {
    let mut trace = trace();
    if let Some(HookEvent::BeforeContext { output, .. }) = &mut trace.output {
        output.summary = Some("changed result".into());
    }
    let entry = JournalEntry::HookInvoked(trace.clone());
    let value = entry.stored_payload_value().unwrap();
    assert_eq!(value["unchanged_output"], false);
    assert_eq!(value["encoding"], SHARED_INPUT_ENCODING);
    assert_eq!(value.pointer("/trace/output/input"), Some(&Value::Null));
    assert_eq!(
        JournalEntry::from_stored_kind_and_payload(JournalKind::HookInvoked, value).unwrap(),
        entry
    );
    trace.output = None;
    trace.steps.push(HookStep {
        invocation_id: uuid::Uuid::new_v4(),
        module_id: "failed".into(),
        outcome: HookStepOutcome::Failed {
            message: "recorded failure".into(),
            model_failure: None,
        },
    });
    let entry = JournalEntry::HookInvoked(trace);
    assert_eq!(
        JournalEntry::from_stored_kind_and_payload(
            JournalKind::HookInvoked,
            entry.stored_payload_value().unwrap()
        )
        .unwrap(),
        entry
    );
}

#[test]
fn shared_context_input_keeps_pooled_request_messages_in_both_events() {
    let mut trace = trace();
    let HookEvent::BeforeContext { input, .. } = &mut trace.input.event else {
        unreachable!();
    };
    input.request = Some(crate::model_standard::CanonicalModelRequest::new(
        crate::domain::ModelRef::new("fixture", "fixture"),
        input.messages.clone(),
    ));
    trace.input.conversation = Some(crate::contracts::ConversationSnapshot {
        revision: 1,
        messages: input.messages.clone(),
        model_context: Vec::new(),
    });
    let mut event = trace.input.event.clone();
    let HookEvent::BeforeContext { output, .. } = &mut event else {
        unreachable!();
    };
    output.summary = Some("prepared".into());
    trace.output = Some(event);

    let compact = to_value(&trace).unwrap();
    assert_eq!(compact["encoding"], SHARED_INPUT_ENCODING);
    assert!(
        compact["references"]
            .as_array()
            .unwrap()
            .iter()
            .any(|reference| { reference["path"] == "/input/event/input/request/messages" })
    );
    let decoded = from_value(compact).unwrap();
    assert_eq!(
        serde_json::to_vec(&decoded).unwrap(),
        serde_json::to_vec(&trace).unwrap()
    );
}

#[test]
fn selection_restores_the_original_catalog_then_its_unchanged_output() {
    use crate::{
        contracts::{ToolSelectionInput, ToolSelectionOutput, ToolSelectionRequest},
        domain::{AgentTask, ToolSafety, ToolSpec},
    };
    let mut trace = trace();
    let tools = vec![ToolSpec::new(
        "read",
        "schema ".repeat(1500),
        serde_json::json!({}),
        ToolSafety::ReadOnly,
    )];
    let event = HookEvent::BeforeToolSelection {
        input: ToolSelectionInput::new(
            ToolSelectionRequest::new(AgentTask::new("task", ".".into())),
            tools.clone(),
        ),
        output: ToolSelectionOutput::new(tools),
    };
    trace.input.event = event.clone();
    trace.output = Some(event);
    trace.steps.clear();
    let value = to_value(&trace).unwrap();
    assert_eq!(value["encoding"], SHARED_INPUT_ENCODING);
    assert_eq!(
        value.pointer("/trace/input/event/output/tools"),
        Some(&Value::Null)
    );
    assert!(
        serde_json::to_vec(&value).unwrap().len() < serde_json::to_vec(&trace).unwrap().len() / 3
    );
    assert_eq!(from_value(value.clone()).unwrap(), trace);
    let mut malformed = value.clone();
    malformed["trace"]["input"]["event"]["output"]["tools"] = serde_json::json!([]);
    assert!(from_value(malformed).is_err());
    let mut missing = value;
    missing["trace"]["input"]["event"]["input"]["candidates"] = Value::Null;
    assert!(from_value(missing).is_err());

    if let HookEvent::BeforeToolSelection { input, output } = &mut trace.input.event {
        input.candidates[0].metadata = serde_json::json!({"score":0.0});
        output.tools[0].metadata = serde_json::json!({"score":-0.0});
    }
    trace.output = Some(trace.input.event.clone());
    let restored = from_value(to_value(&trace).unwrap()).unwrap();
    assert_eq!(
        serde_json::to_vec(&restored).unwrap(),
        serde_json::to_vec(&trace).unwrap()
    );
    if let Some(HookEvent::BeforeToolSelection { output, .. }) = &mut trace.output {
        output.tools[0].metadata = serde_json::json!({"score":0.0});
    }
    let restored = from_value(to_value(&trace).unwrap()).unwrap();
    assert_eq!(
        serde_json::to_vec(&restored).unwrap(),
        serde_json::to_vec(&trace).unwrap()
    );

    if let HookEvent::BeforeToolSelection { output, .. } = &mut trace.input.event {
        output.tools.clear();
    }
    assert_eq!(from_value(to_value(&trace).unwrap()).unwrap(), trace);
}

#[test]
fn sharing_respects_the_json_maps_order_in_the_current_serializer() {
    let left: Value = serde_json::from_str(r#"{"a":1,"b":2}"#).unwrap();
    let right: Value = serde_json::from_str(r#"{"b":2,"a":1}"#).unwrap();
    assert_eq!(left, right);
    assert_eq!(
        matching_json_bytes(&left, &right).unwrap().is_some(),
        serde_json::to_vec(&left).unwrap() == serde_json::to_vec(&right).unwrap()
    );
}

#[test]
fn restored_subtrees_count_towards_the_expanded_limit_before_copying() {
    let mut value = serde_json::json!({"source":"abcdefghij","target":null});
    assert!(restore_field(&mut value, "/source", "/target", &mut Some(MAX_BYTES - 1)).is_err());
    assert!(value["target"].is_null());
}

#[test]
fn compact_envelope_still_requires_its_trace_and_message_pool() {
    let value = to_value(&trace()).unwrap();
    for key in ["trace", "messages"] {
        let mut missing = value.clone();
        missing.as_object_mut().unwrap().remove(key);
        assert!(from_value(missing).is_err());
    }
    let mut invalid = value;
    invalid["messages"] = Value::Null;
    assert!(from_value(invalid).is_err());
}

#[test]
fn references_reject_out_of_bounds_duplicate_and_non_message_paths() {
    let value = JournalEntry::HookInvoked(trace())
        .stored_payload_value()
        .unwrap();
    let mut invalid = value.clone();
    invalid["references"][0]["index"] = serde_json::json!(9999);
    assert!(JournalEntry::from_stored_kind_and_payload(JournalKind::HookInvoked, invalid).is_err());
    let mut invalid = value.clone();
    let first = invalid["references"][0].clone();
    invalid["references"].as_array_mut().unwrap().push(first);
    assert!(JournalEntry::from_stored_kind_and_payload(JournalKind::HookInvoked, invalid).is_err());
    let mut invalid = value;
    invalid["references"][0]["path"] = serde_json::json!("/input/conversation");
    assert!(JournalEntry::from_stored_kind_and_payload(JournalKind::HookInvoked, invalid).is_err());
}

#[test]
fn hook_count_matches_compact_json_at_the_byte_boundary() {
    let value = serde_json::json!({
        "escaped": "\u{0000} \n \t \" \\",
        "unicode": "🙂 кириллица",
        "numbers": [0, -0.0, 1e-15, u64::MAX],
        "nested": [{"x": null}, [], true],
    });
    let expanded = serde_json::to_value(trace()).unwrap();
    let compact = JournalEntry::HookInvoked(trace())
        .stored_payload_value()
        .unwrap();
    for item in [&value, &expanded, &compact] {
        assert_eq!(
            encoded_len(item).unwrap(),
            serde_json::to_vec(item).unwrap().len()
        );
    }
}
