use super::*;
use crate::{
    contracts::{
        ExecutionAttribution, HookEvent, HookInput, HookResponse, HookStep, HookStepOutcome,
        HookTrace, apply_hook_response,
    },
    core::{JournalEntry, SessionStore},
    domain::{ToolCall, ToolSafety, ToolSpec, new_execution_id, new_session_id},
};
use serde_json::json;

#[tokio::test]
#[ignore = "exercises the production journal limit with a 38 MiB synthetic conversation"]
async fn large_compaction_commits_and_reopens_with_the_accepted_hook_decision() {
    use crate::{
        contracts::{ContextPreparationInput, ContextPreparationOutput, ExecutionRecorder},
        core::{AppConfig, configured_session_storage},
        domain::{HistoryCompactionReport, new_thread_id},
        model_standard::{CanonicalMessage, MessageRole},
    };

    let config_dir = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let mut config = AppConfig::default();
    config.modules.session_storage = Some("conversation".into());
    config.components.insert(
        "storage".into(),
        serde_json::from_value(json!({
            "command": std::env::var("PROTEUS_TEST_SESSION_STORAGE_MODULE").unwrap(),
            "exports": {"session_storage": {"conversation": {}}},
            "transport": {"max_frame_bytes": 134217728}
        }))
        .unwrap(),
    );
    let storage = || configured_session_storage(&config, workspace.path()).unwrap();
    let store = SessionStore::new(
        storage(),
        config_dir.path(),
        workspace.path(),
        new_session_id(),
    )
    .unwrap();
    let path = store.session_dir().to_owned();
    let thread = new_thread_id();
    let question = CanonicalMessage::text(MessageRole::User, "next question");
    let history = vec![
        CanonicalMessage::text(MessageRole::Assistant, "x".repeat(38 * 1024 * 1024)),
        question.clone(),
    ];
    store.append_history(thread, None, &history).await.unwrap();
    let prepared = ContextPreparationOutput::changed(vec![question], Some("summary".into()));
    let source = ContextPreparationInput::new(history, None).with_reason("manual");
    let report = HistoryCompactionReport::from_context_preparation_output(&source, &prepared);
    let execution_id = new_execution_id();
    let input = HookInput {
        attribution: ExecutionAttribution::detached(execution_id),
        cwd: workspace.path().into(),
        conversation: None,
        event: HookEvent::BeforeContext {
            output: ContextPreparationOutput::unchanged(source.messages.clone()),
            input: source,
            model_capabilities: None,
            target: None,
        },
    };
    let response = HookResponse::ContextPreparation {
        output: prepared.clone(),
    };
    let trace = HookTrace {
        owner: crate::contracts::OperationOwner::Workflow,
        output: Some(apply_hook_response(&input.event, &response).unwrap()),
        input,
        steps: vec![HookStep {
            invocation_id: uuid::Uuid::new_v4(),
            module_id: "working_context".into(),
            outcome: HookStepOutcome::Accepted { response },
        }],
    };
    SessionExecutionRecorder::detached(store.clone(), execution_id)
        .hook_recorded(&trace)
        .await
        .unwrap();
    let steps = trace.steps;
    drop((trace.input, trace.output));
    store
        .replace_history(thread, None, &prepared.messages, Some(report))
        .await
        .unwrap();
    drop(store);
    let reopened = SessionStore::open(storage(), path).unwrap();
    let cold = reopened.load_projection().unwrap();
    assert_eq!(cold.history, prepared.messages);
    let JournalEntry::HookInvoked(recorded) = &cold.records[1].entry else {
        panic!()
    };
    assert_eq!(recorded.steps, steps);
    let Some(HookEvent::BeforeContext { output, .. }) = &recorded.output else {
        panic!()
    };
    assert_eq!(output, &prepared);
}

fn trace(schema: serde_json::Value, args: serde_json::Value) -> HookTrace {
    let mut spec = ToolSpec::new("fixture", "fixture", schema, ToolSafety::ReadOnly);
    spec.metadata = json!({"password": "spec-secret"});
    let input = HookInput {
        conversation: None,
        event: HookEvent::BeforeTool {
            call: ToolCall::new("fixture-call", "fixture", args.clone()),
            spec: Some(spec),
            blocked: None,
        },
        attribution: ExecutionAttribution::detached(new_execution_id()),
        cwd: "/tmp".into(),
    };
    let response = HookResponse::ToolArguments { args };
    let output = apply_hook_response(&input.event, &response).expect("live rewrite accepted");
    HookTrace {
        owner: crate::contracts::OperationOwner::Workflow,
        input,
        steps: vec![HookStep {
            invocation_id: uuid::Uuid::new_v4(),
            module_id: "rewrite".into(),
            outcome: HookStepOutcome::Accepted { response },
        }],
        output: Some(output),
    }
}

#[tokio::test]
async fn strict_secret_schema_survives_hook_journal_while_values_are_redacted() {
    for (property, secret) in [
        (json!({"type":"string"}), json!("string-secret")),
        (json!({"type":"number"}), json!(12345)),
        (json!({"const":"constant-secret"}), json!("constant-secret")),
        (
            json!({"type":"string", "pattern":"^pattern-secret$"}),
            json!("pattern-secret"),
        ),
    ] {
        let config = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let store = SessionStore::new(
            crate::test_support::storage(std::path::Path::new(".")),
            config.path(),
            workspace.path(),
            new_session_id(),
        )
        .unwrap();
        let schema = json!({"type":"object", "properties":{"password":property, "other":{"type":"integer"}}, "required":["password","other"], "additionalProperties":false});
        let trace = trace(schema.clone(), json!({"password":secret, "other":42}));
        let HookEvent::BeforeTool { call, .. } = &trace.input.event else {
            unreachable!()
        };
        store
            .append_execution_journal_entry(
                trace.input.attribution,
                JournalEntry::ToolCallRecorded(crate::core::ToolCallRecorded {
                    call: call.clone(),
                    phase: crate::core::ToolCallRecordPhase::Requested {
                        owner: crate::contracts::OperationOwner::Workflow,
                    },
                }),
            )
            .await
            .expect("requested call");
        store
            .append_execution_journal_entry(
                trace.input.attribution,
                JournalEntry::HookInvoked(trace),
            )
            .await
            .expect("append accepted live trace");
        let cold = store.load_projection().expect("cold trace validates");
        let JournalEntry::HookInvoked(stored) = &cold.records[1].entry else {
            panic!("hook trace")
        };
        let HookEvent::BeforeTool {
            call,
            spec: Some(spec),
            ..
        } = &stored.input.event
        else {
            panic!("input")
        };
        assert_eq!(spec.input_schema, schema);
        assert_eq!(spec.metadata["password"], "[REDACTED]");
        assert_eq!(call.args["password"], "[REDACTED]");
        let HookEvent::BeforeTool {
            call,
            spec: Some(spec),
            ..
        } = stored.output.as_ref().unwrap()
        else {
            panic!("output")
        };
        assert_eq!(spec.input_schema, schema);
        assert_eq!(call.args["password"], "[REDACTED]");
        let HookStepOutcome::Accepted {
            response: HookResponse::ToolArguments { args },
        } = &stored.steps[0].outcome
        else {
            panic!("accepted")
        };
        assert_eq!(args["password"], "[REDACTED]");
    }
}

#[tokio::test]
async fn raw_trace_rejects_invalid_unrelated_field_even_with_secret_redaction_marker() {
    let config = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let store = SessionStore::new(
        crate::test_support::storage(std::path::Path::new(".")),
        config.path(),
        workspace.path(),
        new_session_id(),
    )
    .unwrap();
    let schema = json!({"type":"object", "properties":{"password":{"type":"string"}, "other":{"type":"integer"}}, "required":["other"]});
    let mut trace = trace(schema, json!({"password":"[REDACTED]", "other":42}));
    let invalid = json!({"password":"[REDACTED]", "other":"invalid"});
    let HookStepOutcome::Accepted {
        response: HookResponse::ToolArguments { args },
    } = &mut trace.steps[0].outcome
    else {
        unreachable!()
    };
    *args = invalid.clone();
    let HookEvent::BeforeTool { call, .. } = trace.output.as_mut().unwrap() else {
        unreachable!()
    };
    call.args = invalid;
    let error = store
        .append_execution_journal_entry(trace.input.attribution, JournalEntry::HookInvoked(trace))
        .await
        .expect_err("raw validation must remain strict");
    assert!(
        format!("{error:#}").contains("invalid hook tool arguments"),
        "{error:#}"
    );
    assert!(store.load_records().unwrap().is_empty());
}

#[test]
fn spec_metadata_marker_does_not_disable_persisted_argument_validation() {
    let mut trace = trace(
        json!({"type":"object", "properties":{"other":{"type":"integer"}}}),
        json!({"other":42}),
    );
    let HookEvent::BeforeTool {
        spec: Some(spec), ..
    } = &mut trace.input.event
    else {
        unreachable!()
    };
    spec.metadata = json!({"password":"[REDACTED]"});
    let HookStepOutcome::Accepted {
        response: HookResponse::ToolArguments { args },
    } = &mut trace.steps[0].outcome
    else {
        unreachable!()
    };
    *args = json!({"other":"invalid"});
    let record = JournalRecord {
        schema_version: crate::core::JOURNAL_SCHEMA_VERSION,
        record_id: crate::domain::new_record_id(),
        session_seq: 1,
        timestamp_ms: 0,
        session_id: new_session_id(),
        execution_id: Some(trace.input.attribution.execution_id),
        thread_id: None,
        turn_id: None,
        entry: JournalEntry::HookInvoked(trace.clone()),
    };
    assert!(JournalProjection::build(record.session_id, vec![record]).is_err());
}

#[tokio::test]
async fn selection_journal_requires_full_candidate_seed_even_without_hook_handlers() {
    use crate::contracts::{ToolSelectionInput, ToolSelectionOutput, ToolSelectionRequest};
    let config = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let store = SessionStore::new(
        crate::test_support::storage(std::path::Path::new(".")),
        config.path(),
        workspace.path(),
        new_session_id(),
    )
    .unwrap();
    let spec = ToolSpec::new(
        "unused",
        "never called",
        json!({"type":"object"}),
        ToolSafety::ReadOnly,
    );
    let input = HookInput {
        conversation: None,
        attribution: ExecutionAttribution::detached(new_execution_id()),
        cwd: workspace.path().into(),
        event: HookEvent::BeforeToolSelection {
            input: ToolSelectionInput::new(
                ToolSelectionRequest::new(crate::domain::AgentTask::new(
                    "select",
                    workspace.path().into(),
                )),
                vec![spec.clone()],
            ),
            output: ToolSelectionOutput::new(vec![spec]),
        },
    };
    let trace = HookTrace {
        owner: crate::contracts::OperationOwner::Workflow,
        input: input.clone(),
        steps: vec![],
        output: Some(input.event),
    };
    store
        .append_execution_journal_entry(
            trace.input.attribution,
            JournalEntry::HookInvoked(trace.clone()),
        )
        .await
        .unwrap();
    assert_eq!(store.load_projection().unwrap().records.len(), 1);
    let mut changed = trace;
    let HookEvent::BeforeToolSelection { output, .. } = &mut changed.input.event else {
        unreachable!()
    };
    output.tools.clear();
    changed.output = Some(changed.input.event.clone());
    let error = store
        .append_execution_journal_entry(
            changed.input.attribution,
            JournalEntry::HookInvoked(changed),
        )
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("all bound candidates"),
        "{error:#}"
    );
    assert_eq!(store.load_records().unwrap().len(), 1);
}
