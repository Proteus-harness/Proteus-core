use super::*;
use crate::{
    contracts::{ExecutionAttribution, ModelCallOrigin},
    core::{
        ModelRequestRecorded, ModelResponseRecorded, ToolCallRecorded, ToolResultRecorded,
        TurnOpened, TurnSettled,
    },
    domain::{
        AgentOutput, AgentTask, ModelRef, ToolCall, ToolCallResolution, ToolResult,
        new_exchange_id, new_execution_id, new_session_id, new_thread_id, new_turn_id,
    },
    model_standard::{CanonicalMessage, CanonicalModelRequest, MessageRole, ModelFailure},
};
use serde_json::json;

async fn read(query: Option<&str>) -> Result<AppSessionAnalysis> {
    let (session_dir, requested) = parse(query)?;
    let storage = crate::test_support::storage(std::path::Path::new("."));
    project_from_store(move || SessionStore::open(storage, session_dir), requested).await
}

async fn append(store: &SessionStore, owner: ExecutionAttribution, entry: JournalEntry) {
    if matches!(entry, JournalEntry::TurnSettled(_)) {
        let agent = owner.agent.unwrap();
        store
            .append_journal_entry(agent.thread_id, Some(agent.turn_id), entry)
            .await
            .unwrap();
    } else {
        store
            .append_execution_journal_entry(owner, entry)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn cold_analysis_preserves_historical_inputs_failures_and_unknown_effects() {
    let root = tempfile::tempdir().unwrap();
    let store = SessionStore::new(
        crate::test_support::storage(std::path::Path::new(".")),
        root.path(),
        root.path(),
        new_session_id(),
    )
    .unwrap();
    let first = new_turn_id();
    let owner = ExecutionAttribution::for_turn(
        new_execution_id(),
        store.session_id(),
        new_thread_id(),
        first,
    );
    let open = |text: &str, epoch| {
        JournalEntry::TurnOpened(TurnOpened {
            task: AgentTask::new(text, root.path().to_path_buf()),
            intent: None,
            base_history_revision: 0,
            module_epoch: epoch,
            config_snapshot: json!({"profile_name":text}),
        })
    };
    append(&store, owner, open("original", 3)).await;
    let exchange = new_exchange_id();
    let request = CanonicalModelRequest::new(
        ModelRef::new("fixture", "old-model"),
        vec![CanonicalMessage::text(MessageRole::User, "old context")],
    );
    append(
        &store,
        owner,
        JournalEntry::ModelRequestRecorded(ModelRequestRecorded {
            exchange_id: exchange,
            origin: ModelCallOrigin::Auxiliary,
            owner: crate::contracts::OperationOwner::Workflow,
            request: request.clone(),
        }),
    )
    .await;
    append(
        &store,
        owner,
        JournalEntry::ModelResponseRecorded(ModelResponseRecorded {
            exchange_id: exchange,
            outcome: ModelResponseOutcome::Error {
                failure: ModelFailure::other("summary failed"),
            },
        }),
    )
    .await;
    for id in ["finished", "unknown"] {
        let call = ToolCall::new(id, "shell", json!({"command":"append"}));
        for phase in [
            ToolCallRecordPhase::Requested {
                owner: crate::contracts::OperationOwner::Workflow,
            },
            ToolCallRecordPhase::ApprovalRequested {
                reason: "confirm append".into(),
            },
            ToolCallRecordPhase::Resolved {
                resolution: ToolCallResolution::Approved,
            },
        ] {
            append(
                &store,
                owner,
                JournalEntry::ToolCallRecorded(ToolCallRecorded {
                    call: call.clone(),
                    phase,
                }),
            )
            .await;
        }
        if id == "finished" {
            append(
                &store,
                owner,
                JournalEntry::ToolResultRecorded(ToolResultRecorded {
                    result: ToolResult::ok(id.into(), "effect recorded"),
                }),
            )
            .await;
        }
    }
    append(
        &store,
        owner,
        JournalEntry::TurnSettled(TurnSettled {
            status: TurnSettlementStatus::Error,
            output: None,
            error: Some("root failure".into()),
        }),
    )
    .await;
    let second = new_turn_id();
    let next_owner = ExecutionAttribution::for_turn(
        new_execution_id(),
        store.session_id(),
        new_thread_id(),
        second,
    );
    append(&store, next_owner, open("new config", 4)).await;
    append(
        &store,
        next_owner,
        JournalEntry::TurnSettled(TurnSettled {
            status: TurnSettlementStatus::Success,
            output: Some(AgentOutput::text("done")),
            error: None,
        }),
    )
    .await;
    let before = std::fs::read(store.journal_path()).unwrap();
    let query = format!(
        "session_dir={}&turn_id={first}",
        store.session_dir().display()
    );
    let report = read(Some(&query)).await.unwrap();
    assert_eq!(report.turns.len(), 2);
    assert_eq!(report.turns[0].prompt_preview, "original");
    assert_eq!(report.turns[1].prompt_preview, "new config");
    assert_eq!(report.turns[0].status, AppAnalysisTurnStatus::Error);
    assert_eq!(report.turns[1].status, AppAnalysisTurnStatus::Success);
    let selected = report.selected.unwrap();
    assert_eq!(selected.turn_id, first);
    assert_eq!(selected.task.text, "original");
    assert_eq!(selected.config_snapshot["profile_name"], "original");
    assert_eq!(selected.module_epoch, 3);
    assert_eq!(selected.error.as_deref(), Some("root failure"));
    assert_eq!(
        selected.steps.len(),
        3,
        "approval phases must stay with the tool"
    );
    match &selected.steps[0].data {
        AppAnalysisStepData::Model {
            request: actual,
            origin,
            failure,
            ..
        } => {
            assert_eq!(**actual, request);
            assert_eq!(*origin, ModelCallOrigin::Auxiliary);
            assert_eq!(failure.as_ref().unwrap().message, "summary failed");
        }
        _ => panic!("model step"),
    }
    assert!(matches!(
        &selected.steps[1].data,
        AppAnalysisStepData::Tool {
            result: Some(_),
            ..
        }
    ));
    assert!(matches!(
        &selected.steps[2].data,
        AppAnalysisStepData::Tool {
            result: None,
            resolution: Some(ToolCallResolution::Approved),
            ..
        }
    ));
    assert_eq!(selected.steps[2].finished_at_ms, None);
    let latest = read(Some(&format!(
        "session_dir={}",
        store.session_dir().display()
    )))
    .await
    .unwrap();
    let latest = latest.selected.unwrap();
    assert_eq!(latest.turn_id, second);
    assert_eq!(latest.task.text, "new config");
    assert!(
        read(Some(
            &query.replace(&first.to_string(), &new_turn_id().to_string())
        ))
        .await
        .is_err()
    );
    assert!(
        read(Some(&query.replace(&first.to_string(), "bad-id")))
            .await
            .is_err()
    );
    for invalid in [
        format!("{query}&turn_id={first}"),
        format!("session_dir={}&turn_id", store.session_dir().display()),
    ] {
        assert!(read(Some(&invalid)).await.is_err());
    }
    assert_eq!(std::fs::read(store.journal_path()).unwrap(), before);
}

#[tokio::test]
async fn cold_analysis_projects_each_diagnostic_from_the_accepted_hook_step() {
    use crate::contracts::{
        ContextPreparationInput, ContextPreparationOutput, HookEvent, HookInput, HookResponse,
        HookStep, HookStepOutcome, HookTrace, OperationOwner, apply_hook_response,
    };

    let root = tempfile::tempdir().unwrap();
    let store = SessionStore::new(
        crate::test_support::storage(std::path::Path::new(".")),
        root.path(),
        root.path(),
        new_session_id(),
    )
    .unwrap();
    let turn = new_turn_id();
    let owner = ExecutionAttribution::for_turn(
        new_execution_id(),
        store.session_id(),
        new_thread_id(),
        turn,
    );
    append(
        &store,
        owner,
        JournalEntry::TurnOpened(TurnOpened {
            task: AgentTask::new("fixture", root.path().into()),
            intent: None,
            base_history_revision: 0,
            module_epoch: 1,
            config_snapshot: json!({}),
        }),
    )
    .await;

    let messages = vec![CanonicalMessage::text(
        MessageRole::User,
        "Ж🦀".repeat(32_768),
    )];
    let output = ContextPreparationOutput::unchanged(messages.clone());
    let event = HookEvent::BeforeContext {
        input: ContextPreparationInput::new(messages.clone(), None),
        model_capabilities: None,
        output: output.clone(),
        target: None,
    };
    let diagnostic = |estimate, source: &str| {
        let mut diagnostics = output.diagnostics();
        diagnostics.token_estimate = Some(estimate);
        diagnostics.summary_source = Some(source.into());
        HookResponse::ContextPreparationDiagnostics { diagnostics }
    };
    let mut accepted = event.clone();
    let steps = [
        diagnostic(24, "first"),
        HookResponse::Continue,
        diagnostic(48, "last"),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, response)| {
        accepted = apply_hook_response(&accepted, &response).unwrap();
        HookStep {
            invocation_id: uuid::Uuid::new_v4(),
            module_id: format!("fixture-{index}"),
            outcome: HookStepOutcome::Accepted { response },
        }
    })
    .collect();
    append(
        &store,
        owner,
        JournalEntry::HookInvoked(HookTrace {
            owner: OperationOwner::Workflow,
            input: HookInput {
                event: event.clone(),
                attribution: owner,
                cwd: root.path().into(),
                conversation: None,
            },
            steps,
            output: Some(accepted.clone()),
        }),
    )
    .await;

    let before = std::fs::read(store.journal_path()).unwrap();
    let query = format!(
        "session_dir={}&turn_id={turn}",
        store.session_dir().display()
    );
    let selected = read(Some(&query)).await.unwrap().selected.unwrap();
    let AppAnalysisStepData::Hook { trace } = &selected.steps[0].data else {
        panic!("expected the hook step");
    };
    assert_eq!(trace.input.event, event);
    assert_eq!(trace.output, Some(accepted));
    assert_eq!(trace.steps.len(), 3);
    for (index, estimate, source) in [(0, 24, "first"), (2, 48, "last")] {
        let HookStepOutcome::Accepted {
            response: HookResponse::ContextPreparation { output },
        } = &trace.steps[index].outcome
        else {
            panic!("expected the public full-output shape");
        };
        assert_eq!(output.messages, messages);
        assert_eq!(output.token_estimate, Some(estimate));
        assert_eq!(output.summary_source.as_deref(), Some(source));
    }
    assert!(matches!(
        trace.steps[1].outcome,
        HookStepOutcome::Accepted {
            response: HookResponse::Continue
        }
    ));
    assert_eq!(std::fs::read(store.journal_path()).unwrap(), before);
}

#[tokio::test]
async fn cold_analysis_drops_unshown_context_and_history_but_reports_the_source_revision() {
    use crate::{
        contracts::ContextBuildOutcome,
        core::{
            ContextRequestRecorded, ContextResponseRecorded, HistoryMutated, HistoryMutationKind,
        },
        domain::{ContextBundle, ContextChunk, HistoryCompactionReport},
    };

    let root = tempfile::tempdir().unwrap();
    let store = SessionStore::new(
        crate::test_support::storage(std::path::Path::new(".")),
        root.path(),
        root.path(),
        new_session_id(),
    )
    .unwrap();
    let turn = new_turn_id();
    let owner = ExecutionAttribution::for_turn(
        new_execution_id(),
        store.session_id(),
        new_thread_id(),
        turn,
    );
    let mut report = HistoryCompactionReport::unchanged(0, Some("recorded compaction".into()));
    report.changed = true;
    report.output_messages = 1;
    let invocation_id = uuid::Uuid::new_v4();
    let entries = [
        JournalEntry::TurnOpened(TurnOpened {
            task: AgentTask::new("visible prompt", root.path().into()),
            intent: None,
            base_history_revision: 0,
            module_epoch: 5,
            config_snapshot: json!({}),
        }),
        JournalEntry::HistoryMutated(HistoryMutated {
            previous_revision: 0,
            new_revision: 1,
            mutation: HistoryMutationKind::Replace,
            messages: vec![CanonicalMessage::text(
                MessageRole::User,
                "only-in-the-model-history",
            )],
            compaction: Some(report.clone()),
            tool_results: Vec::new(),
        }),
        JournalEntry::ContextRequestRecorded(ContextRequestRecorded {
            invocation_id,
            task: AgentTask::new("context-only task", root.path().into()),
        }),
        JournalEntry::ContextResponseRecorded(ContextResponseRecorded {
            invocation_id,
            outcome: ContextBuildOutcome::Success {
                bundle: ContextBundle::new(vec![ContextChunk::new(
                    "fixture",
                    "context-only bytes".repeat(8_192),
                )]),
            },
        }),
        JournalEntry::HistoryMutated(HistoryMutated {
            previous_revision: 1,
            new_revision: 2,
            mutation: HistoryMutationKind::Append,
            messages: vec![CanonicalMessage::text(
                MessageRole::User,
                "history-only bytes".repeat(8_192),
            )],
            compaction: None,
            tool_results: Vec::new(),
        }),
    ];
    for entry in entries {
        if matches!(entry, JournalEntry::HistoryMutated(_)) {
            let agent = owner.agent.unwrap();
            store
                .append_journal_entry(agent.thread_id, Some(turn), entry)
                .await
                .unwrap();
        } else {
            append(&store, owner, entry).await;
        }
    }

    let before = std::fs::read(store.journal_path()).unwrap();
    let seq = store
        .load_validated_records()
        .unwrap()
        .last()
        .unwrap()
        .session_seq;
    let query = format!("session_dir={}", store.session_dir().display());
    let analysis = read(Some(&query)).await.unwrap();
    assert_eq!(analysis.revision, seq);
    assert_eq!(analysis.turns[0].prompt_preview, "visible prompt");
    let selected = analysis.selected.unwrap();
    assert_eq!(selected.turn_id, turn);
    assert_eq!(selected.steps.len(), 1);
    assert!(matches!(
        &selected.steps[0].data,
        AppAnalysisStepData::Compaction { report: actual, history_revision: 1 }
            if actual == &report
    ));
    assert_eq!(std::fs::read(store.journal_path()).unwrap(), before);
}

#[tokio::test]
async fn cold_analysis_can_select_either_turn_after_streaming_the_same_journal() {
    let root = tempfile::tempdir().unwrap();
    let store = SessionStore::new(
        crate::test_support::storage(std::path::Path::new(".")),
        root.path(),
        root.path(),
        new_session_id(),
    )
    .unwrap();
    let thread = new_thread_id();
    let first = new_turn_id();
    let second = new_turn_id();
    for (turn, prompt) in [(first, "first"), (second, "second")] {
        let owner =
            ExecutionAttribution::for_turn(new_execution_id(), store.session_id(), thread, turn);
        append(
            &store,
            owner,
            JournalEntry::TurnOpened(TurnOpened {
                task: AgentTask::new(prompt, root.path().into()),
                intent: None,
                base_history_revision: 0,
                module_epoch: 0,
                config_snapshot: serde_json::Value::Null,
            }),
        )
        .await;
    }
    let query = format!("session_dir={}", store.session_dir().display());
    let latest = read(Some(&query)).await.unwrap();
    let older = read(Some(&format!("{query}&turn_id={first}")))
        .await
        .unwrap();
    assert_eq!(latest.revision, 2);
    assert_eq!(older.revision, latest.revision);
    assert_eq!(
        serde_json::to_value(older.turns).unwrap(),
        serde_json::to_value(latest.turns).unwrap()
    );
    assert_eq!(older.selected.unwrap().task.text, "first");
    assert_eq!(latest.selected.unwrap().task.text, "second");
}
