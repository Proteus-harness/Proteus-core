use super::*;
use proteus_contracts::{
    contracts::WorkflowHistoryUpdate,
    domain::{ModelRef, ToolSafety},
    model_standard::{CanonicalMessage, ContentPart, MessageRole, ModelFailure, ModelFailureKind},
};

fn old_request(value: &(impl serde::Serialize + ?Sized)) -> Value {
    serde_json::from_str(&serde_json::to_string(value).unwrap()).unwrap()
}

fn assert_request_wire(value: &(impl serde::Serialize + ?Sized)) {
    let before = old_request(value);
    let after = workflow_value(value).unwrap();
    assert_eq!(
        serde_json::to_vec(&after).unwrap(),
        serde_json::to_vec(&before).unwrap()
    );
}

#[test]
fn typed_workflow_requests_preserve_wire_for_all_callback_payloads() {
    let task = AgentTask::new("quoted \" task\nЖ 🦀", "/workspace".into());
    let call = ToolCall::new("call", "read", json!({"path":"a\\b", "limit":u64::MAX}))
        .with_raw_arguments("{\"path\":\"a\\\\b\",\"limit\":18446744073709551615}");
    let message = CanonicalMessage::new(
        MessageRole::Assistant,
        vec![ContentPart::ToolCall { call: call.clone() }],
    );
    let mut request =
        CanonicalModelRequest::new(ModelRef::new("fixture", "fixture"), vec![message.clone()]);
    request.tools.push(ToolSpec::new(
        "read",
        "schema",
        json!({"type":"object"}),
        ToolSafety::ReadOnly,
    ));
    request.metadata = json!({"signed":i64::MIN, "unsigned":u64::MAX, "float":1.2345678901234567});
    let checkpoint = WorkflowHistoryCheckpoint {
        history: WorkflowHistoryUpdate::new(vec![message]),
        tool_results: Vec::new(),
        preparation_target: None,
    };
    assert_request_wire(&task);
    assert_request_wire(&call);
    assert_request_wire(&[call]);
    assert_request_wire(&request);
    assert_request_wire(&ContextPreparationInput::from_request(request));
    assert_request_wire(&checkpoint);
    assert_request_wire(&ToolSelectionRequest::new(task.clone()).with_phase("plan"));
    assert_request_wire(&Event::TaskReceived { task });
    assert_request_wire(&WorkflowModelStreamCursor {
        stream_id: proteus_contracts::domain::new_message_id(),
    });
}

#[test]
fn request_float_extremes_and_subnormals_keep_exact_wire_bytes() {
    // The contracts graph enables serde_json/float_roundtrip through jsonschema.
    // Keep this regression if that dependency changes: an extra JSON parse used
    // to sit on each callback request before the actual transport writer.
    let mut seed = 0x9e3779b97f4a7c15u64;
    for number in [
        0.0,
        -0.0,
        f64::MAX,
        f64::MIN,
        f64::MIN_POSITIVE,
        f64::from_bits(1),
    ]
    .into_iter()
    .chain((0..2048).map(|_| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        f64::from_bits(seed)
    }))
    .filter(|number| number.is_finite())
    {
        assert_request_wire(&json!({"metadata":{"number":number}}));
    }
}

#[test]
fn callback_envelopes_move_already_encoded_payloads_without_another_value_copy() {
    let task = json!({"text":"large task ".repeat(4096)});
    let call = json!({"args":{"patch":"large patch ".repeat(8192)}});
    let expected = json!({"task":task,"call":call});
    let task_pointer = task["text"].as_str().unwrap().as_ptr();
    let call_pointer = call["args"]["patch"].as_str().unwrap().as_ptr();
    let actual = two_params(("task", task), ("call", call));
    assert_eq!(actual, expected);
    assert_eq!(
        actual["task"]["text"].as_str().unwrap().as_ptr(),
        task_pointer
    );
    assert_eq!(
        actual["call"]["args"]["patch"].as_str().unwrap().as_ptr(),
        call_pointer
    );
    let nested = actual["call"]["args"]["patch"].as_str().unwrap().as_ptr();
    let wrapped = single_param("input", actual);
    assert_eq!(
        wrapped["input"]["call"]["args"]["patch"]
            .as_str()
            .unwrap()
            .as_ptr(),
        nested
    );
}

#[test]
fn actual_wire_depth_limit_precedes_the_removed_request_parse() {
    for depth in [0, 1, 64, 110, 118, 120, 128] {
        let mut metadata = json!("leaf");
        for _ in 0..depth {
            metadata = json!([metadata]);
        }
        let request = json!({"messages":[{"parts":[{"payload":{"metadata":metadata}}]}]});
        let frame = json!({
            "jsonrpc":"2.0", "id":"request", "method":"run",
            "params":{"export":{"slot":"workflow","module_id":"fixture"},"params":request},
        });
        match serde_json::from_str::<Value>(&frame.to_string()) {
            Ok(decoded) => assert_request_wire(&decoded["params"]["params"]),
            Err(error) => assert!(error.to_string().contains("recursion limit")),
        }
    }
}

#[test]
fn response_decoder_preserves_metadata_numbers_depth_and_errors() {
    let mut value = serde_json::to_value(ToolResult::ok("call".into(), "quoted \" Ж")).unwrap();
    value["metadata"] = json!({"float":f64::MAX, "tiny":f64::from_bits(1), "negative_zero":-0.0});
    let before: ToolResult = serde_json::from_str(&value.to_string()).unwrap();
    assert_eq!(
        workflow_response::<ToolResult>(value.clone()).unwrap(),
        before
    );
    value.as_object_mut().unwrap().remove("call_id");
    let expected = serde_json::from_str::<ToolResult>(&value.to_string())
        .unwrap_err()
        .to_string();
    assert_eq!(
        workflow_response::<ToolResult>(value).unwrap_err().message,
        expected
    );
    let mut deep = json!("leaf");
    for _ in 0..130 {
        deep = json!([deep]);
    }
    let value =
        serde_json::to_value(ToolResult::ok("call".into(), "output").with_metadata(deep)).unwrap();
    let expected = serde_json::from_str::<ToolResult>(&value.to_string())
        .unwrap_err()
        .to_string();
    assert!(expected.contains("recursion limit"));
    assert_eq!(
        workflow_response::<ToolResult>(value).unwrap_err().message,
        expected
    );
}

#[test]
fn workflow_callback_failure_retains_typed_cause_and_completed_messages() {
    let failure = ModelFailure::new(
        ModelFailureKind::Retryable {
            retry_delay_ms: Some(17),
        },
        "provider busy",
    )
    .with_completed_messages(vec![CanonicalMessage::text(
        MessageRole::Assistant,
        "accepted progress",
    )]);
    let data = serde_json::to_value(&failure).unwrap();
    let text = data["completed_messages"][0]["parts"][0]["payload"]["Text"]["text"]
        .as_str()
        .unwrap()
        .as_ptr();
    let error =
        proteus_module_protocol::ProcessModuleRpcError::new(-32000, "wrapped").with_data(data);
    let actual = model_callback_error(anyhow::Error::new(error).context("remote callback"));
    assert_eq!(actual, ProcessModuleError::from_model_failure(failure));
    let saved = actual.model_failure.unwrap();
    let ContentPart::Text { text: completed } = &saved.completed_messages[0].parts[0].payload
    else {
        panic!("expected completed text")
    };
    assert_eq!(completed.as_ptr(), text);
}
