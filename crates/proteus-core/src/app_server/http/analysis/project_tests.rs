use super::*;
use crate::{
    contracts::{ExecutionAttribution, OperationOwner},
    domain::{
        AgentOutput, AgentTask, SessionId, ThreadId, ToolCall, ToolCallResolution, ToolResult,
    },
};
use proteus_contracts::storage::journal::{
    JOURNAL_SCHEMA_VERSION, ToolCallRecorded, ToolResultRecorded, TurnOpened, TurnSettled,
};
use proteus_session_semantics::JournalValidationState;

pub(super) struct Page {
    pub(super) session: SessionId,
    pub(super) records: Vec<JournalRecord>,
}

impl Page {
    pub(super) fn new() -> Self {
        Self {
            session: SessionId::from_u128(1),
            records: Vec::new(),
        }
    }

    pub(super) fn push(
        &mut self,
        turn: TurnId,
        thread: ThreadId,
        execution: Option<ExecutionId>,
        entry: JournalEntry,
    ) {
        let seq = self.records.len() as u64 + 1;
        self.records.push(JournalRecord {
            schema_version: JOURNAL_SCHEMA_VERSION,
            record_id: crate::domain::RecordId::from_u128(u128::from(seq)),
            session_seq: seq,
            timestamp_ms: seq as i64 * 11,
            session_id: self.session,
            execution_id: execution,
            thread_id: Some(thread),
            turn_id: Some(turn),
            entry,
        });
    }

    pub(super) fn turn(&mut self, identity: u128, text: &str) -> (TurnId, ThreadId, ExecutionId) {
        let turn = TurnId::from_u128(identity);
        let thread = ThreadId::from_u128(1);
        let execution = ExecutionId::from_uuid(uuid::Uuid::from_u128(identity));
        self.push(
            turn,
            thread,
            Some(execution),
            JournalEntry::TurnOpened(TurnOpened {
                task: AgentTask::new(text, ".".into()),
                intent: None,
                base_history_revision: 0,
                module_epoch: 1,
                config_snapshot: serde_json::json!({"profile":"fixture"}),
            }),
        );
        (turn, thread, execution)
    }

    pub(super) fn tool(
        &mut self,
        owner: (TurnId, ThreadId, ExecutionId),
        name: &str,
        output: &str,
        final_output: Option<&str>,
    ) {
        let (turn, thread, execution) = owner;
        let call = ToolCall::new(name, "read_file", serde_json::json!({"path":"fixture.rs"}));
        self.push(
            turn,
            thread,
            Some(execution),
            JournalEntry::ToolCallRecorded(ToolCallRecorded {
                call: call.clone(),
                phase: ToolCallRecordPhase::Requested {
                    owner: OperationOwner::Workflow,
                },
            }),
        );
        self.push(
            turn,
            thread,
            Some(execution),
            JournalEntry::ToolCallRecorded(ToolCallRecorded {
                call,
                phase: ToolCallRecordPhase::Resolved {
                    resolution: ToolCallResolution::Allowed,
                },
            }),
        );
        self.push(
            turn,
            thread,
            Some(execution),
            JournalEntry::ToolEffectRecorded(ToolResultRecorded {
                result: ToolResult::ok(name.to_owned(), output),
            }),
        );
        if let Some(output) = final_output {
            self.push(
                turn,
                thread,
                Some(execution),
                JournalEntry::ToolResultRecorded(ToolResultRecorded {
                    result: ToolResult::ok(name.to_owned(), output),
                }),
            );
        }
    }

    pub(super) fn settle(&mut self, owner: (TurnId, ThreadId, ExecutionId)) {
        self.push(
            owner.0,
            owner.1,
            None,
            JournalEntry::TurnSettled(TurnSettled {
                status: TurnSettlementStatus::Success,
                output: Some(AgentOutput::text("settled")),
                error: None,
            }),
        );
    }

    pub(super) fn project(self, selected: Option<TurnId>) -> Result<AppSessionAnalysis> {
        project(self.session, selected, |consume| {
            let mut validator = JournalValidationState::default();
            let mut next = 1;
            for record in self.records {
                validator.apply_sequenced(self.session, &record, &mut next)?;
                consume(record);
            }
            Ok(())
        })
    }
}

#[test]
fn selected_turn_uses_the_final_tool_revision_and_keeps_an_unmatched_effect() {
    let mut page = Page::new();
    let original = page.turn(1, "first");
    page.tool(original, "changed", "raw output", Some("prepared output"));
    page.tool(
        (original.0, ThreadId::from_u128(2), original.2),
        "effect",
        "child bytes",
        None,
    );
    page.settle(original);
    let latest = page.turn(2, "later");
    page.tool(latest, "later", "later output", None);
    let revision = page.records.last().unwrap().session_seq;

    let previous = Page {
        session: page.session,
        records: page.records.clone(),
    }
    .project(Some(original.0))
    .unwrap();
    assert_eq!(previous.revision, revision);
    let selected = previous.selected.unwrap();
    assert_eq!(selected.turn_id, original.0);
    for (step, (seq, end, thread, output)) in selected.steps.iter().zip([
        (2, 5, original.1, "prepared output"),
        (6, 8, ThreadId::from_u128(2), "child bytes"),
    ]) {
        assert_eq!(
            (step.sequence, step.finished_at_ms, step.thread_id),
            (seq, Some(end * 11), Some(thread))
        );
        assert!(
            matches!(&step.data, AppAnalysisStepData::Tool { result: Some(result), .. }
                         if result.output == output)
        );
    }
    assert_eq!(selected.steps.len(), 2);

    let latest = page.project(None).unwrap();
    assert_eq!(latest.turns.len(), 2);
    assert_eq!(latest.selected.unwrap().task.text, "later");
}

#[test]
fn selected_turn_is_not_published_before_trailing_records_are_validated() {
    let mut page = Page::new();
    let selected = page.turn(1, "first");
    page.tool(selected, "changed", "initial", Some("visible"));
    page.settle(selected);
    let _ = page.turn(2, "trailing");
    page.records.last_mut().unwrap().session_seq += 1;
    assert!(page.project(Some(selected.0)).is_err());
}

#[test]
fn interleaved_model_steps_keep_their_order_messages_and_terminal_outcome() {
    use crate::contracts::ModelCallOrigin;
    use crate::domain::ModelRef;
    use crate::model_standard::{CanonicalMessage, MessageRole, ModelFailure};
    use proteus_contracts::storage::journal::{
        ModelMessageRecorded, ModelRequestRecorded, ModelRequestSummaryRecorded,
        ModelResponseRecorded,
    };

    let mut page = Page::new();
    let (turn, thread, execution) = page.turn(1, "model");
    let mut add = |entry| page.push(turn, thread, Some(execution), entry);
    let summary_id = uuid::Uuid::from_u128(100);
    let full_id = uuid::Uuid::from_u128(200);
    let request = CanonicalModelRequest::new(ModelRef::new("fixture", "model"), vec![]);
    add(JournalEntry::ModelRequestSummaryRecorded(
        ModelRequestSummaryRecorded {
            exchange_id: summary_id,
            origin: ModelCallOrigin::Direct,
            owner: OperationOwner::Workflow,
            model: request.model.clone(),
            operation: request.operation,
            limits: request.limits.clone(),
            reasoning: request.reasoning.clone(),
            message_count: 51,
            tool_count: 3,
            encoded_request_bytes: 19_581,
        },
    ));
    add(JournalEntry::ModelRequestRecorded(ModelRequestRecorded {
        exchange_id: full_id,
        origin: ModelCallOrigin::Auxiliary,
        owner: OperationOwner::Workflow,
        request,
    }));
    let temporary = CanonicalMessage::text(MessageRole::Assistant, "recorded message");
    add(JournalEntry::ModelMessageRecorded(ModelMessageRecorded {
        exchange_id: summary_id,
        message: temporary.clone(),
    }));
    add(JournalEntry::ModelResponseRecorded(ModelResponseRecorded {
        exchange_id: full_id,
        outcome: ModelResponseOutcome::Error {
            failure: ModelFailure::other("stored error"),
        },
    }));
    let steps = page.project(Some(turn)).unwrap().selected.unwrap().steps;
    assert_eq!(steps.len(), 2);
    assert_eq!((steps[0].sequence, steps[0].finished_at_ms), (2, None));
    assert_eq!((steps[1].sequence, steps[1].finished_at_ms), (3, Some(55)));
    assert!(
        matches!(&steps[0].data, AppAnalysisStepData::Model { exchange_id, request, messages, .. }
                     if *exchange_id == summary_id && messages == &[temporary] && request.metadata["proteus/model_request_summary"]["message_count"] == 51)
    );
    assert!(
        matches!(&steps[1].data, AppAnalysisStepData::Model { exchange_id, failure: Some(failure), .. }
                     if *exchange_id == full_id && failure.message == "stored error")
    );
}

#[test]
fn context_diagnostic_projection_is_only_done_for_the_final_selected_turn() {
    use crate::contracts::{
        ContextPreparationInput, ContextPreparationOutput, HookEvent, HookInput, HookResponse,
        HookStep, HookStepOutcome, HookTrace, apply_hook_response,
    };
    use crate::model_standard::{CanonicalMessage, MessageRole};

    let mut page = Page::new();
    let (turn, thread, execution) = page.turn(1, "first");
    let rows = vec![CanonicalMessage::text(MessageRole::User, "original")];
    let output = ContextPreparationOutput::unchanged(rows.clone());
    let event = HookEvent::BeforeContext {
        input: ContextPreparationInput::new(rows.clone(), None),
        model_capabilities: None,
        output: output.clone(),
        target: None,
    };
    let mut diagnostics = output.diagnostics();
    diagnostics.token_estimate = Some(17);
    let response = HookResponse::ContextPreparationDiagnostics { diagnostics };
    let accepted = apply_hook_response(&event, &response).unwrap();
    page.push(
        turn,
        thread,
        Some(execution),
        JournalEntry::HookInvoked(HookTrace {
            owner: OperationOwner::Workflow,
            input: HookInput {
                event: event.clone(),
                attribution: ExecutionAttribution::for_turn(execution, page.session, thread, turn),
                cwd: ".".into(),
                conversation: None,
            },
            steps: vec![HookStep {
                invocation_id: uuid::Uuid::from_u128(1),
                module_id: "fixture".into(),
                outcome: HookStepOutcome::Accepted { response },
            }],
            output: Some(accepted),
        }),
    );
    page.settle((turn, thread, execution));
    let latest = page.turn(2, "latest");

    let selected = Page {
        session: page.session,
        records: page.records.clone(),
    }
    .project(Some(turn))
    .unwrap()
    .selected
    .unwrap();
    let AppAnalysisStepData::Hook { trace } = &selected.steps[0].data else {
        panic!("hook step")
    };
    assert_eq!(trace.input.event, event);
    let HookStepOutcome::Accepted {
        response: HookResponse::ContextPreparation { output },
    } = &trace.steps[0].outcome
    else {
        panic!("selected diagnostics were not materialized")
    };
    assert_eq!(output.messages, rows);
    assert_eq!(output.token_estimate, Some(17));

    let selected = page.project(None).unwrap().selected.unwrap();
    assert_eq!(selected.turn_id, latest.0);
    assert!(selected.steps.is_empty());
}

#[test]
fn analysis_tracks_newest_unsettled_turn_without_losing_older_openings() {
    let mut page = Page::new();
    let first = page.turn(1, "oldest pending");
    let second = page.turn(2, "middle pending");
    page.settle(first);
    let third = page.turn(3, "newest while middle stays pending");
    page.settle(third);
    let _ = page.turn(4, "still open after newest settles");
    page.settle(second);

    let analysis = page.project(Some(second.0)).unwrap();
    assert_eq!(
        analysis
            .turns
            .iter()
            .map(|turn| (turn.turn_id, turn.finished_at_ms))
            .collect::<Vec<_>>(),
        vec![
            (first.0, Some(33)),
            (second.0, Some(77)),
            (third.0, Some(55)),
            (TurnId::from_u128(4), None)
        ],
    );
    assert_eq!(analysis.turns[0].status, AppAnalysisTurnStatus::Success);
    assert_eq!(analysis.turns[1].status, AppAnalysisTurnStatus::Success);
    assert_eq!(analysis.turns[2].status, AppAnalysisTurnStatus::Success);
    assert_eq!(analysis.turns[3].status, AppAnalysisTurnStatus::Unsettled);
    assert_eq!(analysis.selected.unwrap().task.text, "middle pending");
}

#[test]
fn analysis_prompt_preview_keeps_the_exact_unicode_scalar_limit() {
    for raw in [
        String::new(),
        "a".repeat(179),
        "a".repeat(180),
        format!("{}a🦀", "a".repeat(179)),
        format!("{}🦀suffix", "a".repeat(179)),
        format!("{}Україна", "a".repeat(180)),
        format!("{}α", "🦀".repeat(180)),
        "e\u{0301}\0\r\n".repeat(128),
    ] {
        let expected: String = raw.chars().take(180).collect();
        for selected in [true, false] {
            let mut text = raw.clone();
            assert_eq!(prompt_preview(&mut text, selected), expected);
            if selected {
                assert_eq!(text, raw);
            }
        }
    }
}
