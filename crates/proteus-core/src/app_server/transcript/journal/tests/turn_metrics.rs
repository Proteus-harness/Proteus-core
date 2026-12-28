use super::*;
use crate::{
    contracts::OperationOwner,
    core::{DisplayRecords, StagedRenderRecord, is_display_kind},
    domain::{ExecutionId, SessionId},
    model_standard::TokenUsage,
};
use proteus_contracts::app_protocol::AppTurnMetrics;
use proteus_session_semantics::UsageProjection;

use super::super::source::{render_causal, transcript_from_scan};

struct JournalFixture {
    session: SessionId,
    root: ThreadId,
    turn: TurnId,
    execution: ExecutionId,
    revision: u64,
    records: Vec<JournalRecord>,
}

impl JournalFixture {
    fn new() -> Self {
        Self {
            session: new_session_id(),
            root: new_thread_id(),
            turn: new_turn_id(),
            execution: new_execution_id(),
            revision: 0,
            records: Vec::new(),
        }
    }

    fn push(&mut self, thread: ThreadId, at: i64, entry: JournalEntry) {
        let execution = match &entry {
            JournalEntry::HistoryMutated(_) | JournalEntry::TurnSettled(_) => None,
            _ => Some(self.execution),
        };
        let mut item = record(
            self.session,
            execution,
            thread,
            self.turn,
            self.records.len() as u64 + 1,
            entry,
        );
        item.timestamp_ms = at;
        self.records.push(item);
    }

    fn open(&mut self, at: i64, prompt: &str) {
        self.turn = new_turn_id();
        self.execution = new_execution_id();
        self.push(
            self.root,
            at,
            JournalEntry::TurnOpened(TurnOpened {
                intent: None,
                task: AgentTask::new(prompt, "/workspace".into()),
                base_history_revision: self.revision,
                module_epoch: 0,
                config_snapshot: json!({}),
            }),
        );
        self.append(at, CanonicalMessage::text(MessageRole::User, prompt));
    }

    fn append(&mut self, at: i64, message: CanonicalMessage) {
        let previous_revision = self.revision;
        self.revision += 1;
        self.push(
            self.root,
            at,
            JournalEntry::HistoryMutated(HistoryMutated {
                previous_revision,
                new_revision: self.revision,
                tool_results: Vec::new(),
                mutation: HistoryMutationKind::Append,
                messages: vec![message],
                compaction: None,
            }),
        );
    }

    fn exchange(
        &mut self,
        thread: ThreadId,
        origin: ModelCallOrigin,
        model: &ModelRef,
        time: (i64, i64),
        output_tokens: Option<u32>,
        text: &str,
    ) -> CanonicalMessage {
        let exchange_id = new_exchange_id();
        self.push(
            thread,
            time.0,
            JournalEntry::ModelRequestRecorded(ModelRequestRecorded {
                exchange_id,
                origin,
                owner: OperationOwner::Workflow,
                request: CanonicalModelRequest::new(model.clone(), vec![]),
            }),
        );
        let message = CanonicalMessage::text(MessageRole::Assistant, text);
        let mut response = CanonicalModelResponse::new(message.clone(), vec![], FinishReason::Stop);
        response.usage = output_tokens.map(|tokens| TokenUsage::new(100, tokens));
        self.push(
            thread,
            time.1,
            JournalEntry::ModelResponseRecorded(ModelResponseRecorded {
                exchange_id,
                outcome: ModelResponseOutcome::Response { response },
            }),
        );
        message
    }

    fn settle(&mut self, at: i64) {
        self.push(
            self.root,
            at,
            JournalEntry::TurnSettled(TurnSettled {
                status: TurnSettlementStatus::Success,
                output: None,
                error: None,
            }),
        );
    }

    fn render(&self, compare_staged: bool) -> Vec<AppTranscriptMessage> {
        let projection = JournalProjection::build(self.session, self.records.clone()).unwrap();
        let mut usage = UsageProjection::default();
        for record in &projection.records {
            usage.apply(record);
        }
        let usage = usage.into_snapshot(self.session);
        let display: Vec<_> = projection
            .records
            .into_iter()
            .filter(|record| is_display_kind(record.entry.kind()))
            .collect();
        let (mut staged, roots) = DisplayRecords::stage_for_test(&display);
        let rows = transcript_from_scan(|visit| staged.scan(visit), None, &usage.requests).unwrap();
        if compare_staged {
            let causal = render_causal(
                &mut |visit| staged.scan(|record| visit(StagedRenderRecord::Journal(record))),
                None,
                false,
                true,
                TranscriptVisibility {
                    root_threads: roots.expect("committed text responses admit the causal stage"),
                    certified_text_responses: true,
                    ..Default::default()
                },
                &usage.requests,
                &[],
            )
            .unwrap()
            .into_full()
            .unwrap();
            assert_eq!(
                serde_json::to_value(&causal).unwrap(),
                serde_json::to_value(&rows).unwrap()
            );
        }
        rows
    }
}

#[test]
fn settled_root_turn_metrics_use_its_direct_exchanges_from_the_journal_ledger() {
    use ModelCallOrigin::{Auxiliary, Direct};

    let mut fixture = JournalFixture::new();
    let prior = ModelRef::new("fixture", "prior");
    let next = ModelRef::new("fixture", "next");
    let excluded = ModelRef::new("fixture", "excluded");
    fixture.open(1, "first prompt");
    let draft = fixture.exchange(fixture.root, Direct, &prior, (100, 300), Some(12), "draft");
    fixture.append(301, draft);
    fixture.exchange(
        fixture.root,
        Auxiliary,
        &excluded,
        (500, 600),
        Some(900),
        "auxiliary",
    );
    fixture.exchange(
        new_thread_id(),
        Direct,
        &excluded,
        (700, 900),
        Some(800),
        "child",
    );
    let answer = fixture.exchange(
        fixture.root,
        Direct,
        &prior,
        (1000, 1800),
        Some(18),
        "first answer",
    );
    fixture.append(1801, answer);
    let unfinished = fixture.render(false);
    assert_eq!(unfinished.last().unwrap().text, "first answer");
    assert!(unfinished.iter().all(|row| row.turn_metrics.is_none()));
    fixture.settle(3000);

    fixture.open(4000, "second prompt");
    let answer = fixture.exchange(
        fixture.root,
        Direct,
        &next,
        (4100, 4200),
        None,
        "second answer",
    );
    fixture.append(4201, answer);
    fixture.settle(4300);

    let rows = fixture.render(false);
    let footers: Vec<_> = rows
        .iter()
        .filter_map(|row| {
            row.turn_metrics
                .as_deref()
                .map(|metrics| (row.text.as_str(), metrics.clone()))
        })
        .collect();
    assert_eq!(
        footers,
        [
            (
                "first answer",
                AppTurnMetrics {
                    models: vec![prior],
                    input_tokens: Some(200),
                    cached_input_tokens: None,
                    output_tokens: Some(30),
                    elapsed_ms: Some(1000),
                }
            ),
            (
                "second answer",
                AppTurnMetrics {
                    models: vec![next],
                    input_tokens: None,
                    cached_input_tokens: None,
                    output_tokens: None,
                    elapsed_ms: Some(100),
                }
            ),
        ]
    );
}

#[test]
fn a_late_steering_user_does_not_steal_the_completed_answer_metrics() {
    let mut fixture = JournalFixture::new();
    fixture.open(1, "initial");
    let model = ModelRef::new("fixture", "steered");
    let response = fixture.exchange(
        fixture.root,
        ModelCallOrigin::Direct,
        &model,
        (10, 100),
        Some(5),
        "final answer",
    );
    fixture.append(110, CanonicalMessage::text(MessageRole::User, "steering"));
    fixture.append(120, response);
    fixture.settle(130);
    let rows = fixture.render(true);
    let metrics: Vec<_> = rows
        .iter()
        .filter_map(|row| {
            row.turn_metrics
                .as_ref()
                .map(|info| (row.text.as_str(), info.output_tokens))
        })
        .collect();
    assert_eq!(metrics, [("final answer", Some(5))]);
}

#[test]
fn staged_causal_metrics_follow_the_last_committed_row() {
    let mut fixture = JournalFixture::new();
    fixture.open(1, "prompt");
    let model = ModelRef::new("fixture", "model");
    let response = fixture.exchange(
        fixture.root,
        ModelCallOrigin::Direct,
        &model,
        (10, 210),
        Some(15),
        "provider response",
    );
    fixture.append(220, response);
    fixture.append(
        230,
        CanonicalMessage::text(MessageRole::Assistant, "final history row"),
    );
    fixture.settle(240);

    let rows = fixture.render(true);
    let (last, prior) = rows.split_last().unwrap();
    assert!(prior.iter().all(|row| row.turn_metrics.is_none()));
    assert_eq!(last.text, "final history row");
    assert_eq!(
        last.turn_metrics.as_deref(),
        Some(&AppTurnMetrics {
            models: vec![model],
            input_tokens: Some(100),
            cached_input_tokens: None,
            output_tokens: Some(15),
            elapsed_ms: Some(200),
        })
    );
}

#[test]
fn cache_totals_are_weighted_by_actual_input_and_do_not_require_a_clock() {
    for (cached, expected) in [(Some(50), Some(140)), (None, None), (Some(101), None)] {
        let mut fixture = JournalFixture::new();
        fixture.open(1, "prompt");
        let model = ModelRef::new("fixture", "model");
        for (start, hit) in [(10, Some(90)), (100, cached)] {
            let response = fixture.exchange(
                fixture.root,
                ModelCallOrigin::Direct,
                &model,
                (start, start),
                Some(17),
                "text",
            );
            let JournalEntry::ModelResponseRecorded(ModelResponseRecorded {
                outcome: ModelResponseOutcome::Response { response: body },
                ..
            }) = &mut fixture.records.last_mut().unwrap().entry
            else {
                panic!()
            };
            body.usage.as_mut().unwrap().cached_input_tokens = hit;
            fixture.append(start + 1, response);
        }
        fixture.settle(200);
        let rows = fixture.render(true);
        let footer = rows.last().unwrap().turn_metrics.as_ref().unwrap();
        assert_eq!(
            (
                footer.cached_input_tokens,
                footer.input_tokens,
                footer.output_tokens,
                footer.elapsed_ms
            ),
            (expected, Some(200), Some(34), None)
        );
    }
}

#[test]
fn steering_closes_only_the_completed_block_before_settlement() {
    let mut fixture = JournalFixture::new();
    fixture.open(1, "initial");
    let model = ModelRef::new("fixture", "first");
    let next = ModelRef::new("fixture", "next");
    for (start, tokens) in [(10, 7), (60, 3)] {
        let response = fixture.exchange(
            fixture.root,
            ModelCallOrigin::Direct,
            &model,
            (start, start + 30),
            Some(tokens),
            "working",
        );
        fixture.append(start + 31, response);
    }
    for prompt in ["steering", "also"] {
        fixture.append(100, CanonicalMessage::text(MessageRole::User, prompt));
    }
    let response = fixture.exchange(
        fixture.root,
        ModelCallOrigin::Direct,
        &next,
        (200, 270),
        Some(5),
        "answer",
    );
    fixture.append(280, response);
    let before = fixture.render(true);
    let measured = |rows: &[AppTranscriptMessage]| {
        rows.iter()
            .enumerate()
            .filter_map(|(i, row)| row.turn_metrics.as_deref().cloned().map(|m| (i, m)))
            .collect::<Vec<_>>()
    };
    let first = AppTurnMetrics {
        models: vec![model],
        input_tokens: Some(200),
        cached_input_tokens: None,
        output_tokens: Some(10),
        elapsed_ms: Some(60),
    };
    assert_eq!(measured(&before), [(2, first.clone())]);
    fixture.settle(300);
    assert_eq!(
        measured(&fixture.render(true)),
        [
            (2, first),
            (
                5,
                AppTurnMetrics {
                    models: vec![next],
                    input_tokens: Some(100),
                    cached_input_tokens: None,
                    output_tokens: Some(5),
                    elapsed_ms: Some(70),
                }
            )
        ]
    );
}

#[test]
fn tool_before_steering_gets_the_same_usage_in_live_and_replayed_blocks() {
    use crate::domain::{Event, EventContext, EventEnvelope, SteeringDeliveryKind};
    let mut fixture = JournalFixture::new();
    fixture.open(1, "prompt");
    let mut progress = crate::app_server::TurnProgress::default();
    let (session_id, thread_id, turn_id) = (fixture.session, fixture.root, fixture.turn);
    let event = |e| {
        EventEnvelope::new(
            EventContext::new(session_id, thread_id, Some(turn_id)),
            1,
            e,
        )
    };
    progress.submit_input("prompt".into(), vec![]);
    progress.apply(&event(Event::TurnStarted {
        session_id,
        thread_id,
        turn_id,
    }));
    let model = ModelRef::new("fixture", "live");
    let usage = std::sync::Arc::new(std::sync::Mutex::new(UsageProjection::default()));
    let mut applied = 0;
    for (at, id, tokens) in [(10, "one", Some(12)), (100, "two", None)] {
        let answer = fixture.exchange(
            thread_id,
            ModelCallOrigin::Direct,
            &model,
            (at, at + 20),
            tokens,
            "checking",
        );
        progress.apply(&event(Event::AssistantMessageCompleted {
            message_id: answer.id,
            phase: None,
            text: "checking".into(),
        }));
        fixture.append(at + 21, answer);
        let call = ToolCall::new(id, "read", json!({}));
        fixture.push(
            thread_id,
            at + 22,
            JournalEntry::ToolCallRecorded(ToolCallRecorded {
                call: call.clone(),
                phase: ToolCallRecordPhase::Requested {
                    owner: OperationOwner::Workflow,
                },
            }),
        );
        progress.apply(&event(Event::ToolCallRequested {
            call,
            parent_call_id: None,
        }));
        {
            let mut usage = usage.lock().unwrap();
            for record in &fixture.records[applied..] {
                usage.apply(record);
            }
        }
        applied = fixture.records.len();
        let user = CanonicalMessage::text(MessageRole::User, "steer");
        progress.close_steering_block(&usage);
        progress.apply(&event(Event::SteeringDelivered {
            message_id: user.id,
            text: "steer".into(),
            images: vec![],
            kind: SteeringDeliveryKind::Steering,
            queued_count: 0,
        }));
        fixture.append(at + 25, user);
    }
    let live = progress.snapshot();
    let history = fixture.render(false);
    for rows in [&live, &history] {
        let measured: Vec<_> = rows
            .iter()
            .filter_map(|row| {
                let m = row.turn_metrics.as_ref()?;
                Some((
                    row.tool.as_ref().unwrap().call_id.as_str(),
                    m.output_tokens,
                    m.elapsed_ms,
                ))
            })
            .collect();
        assert_eq!(
            measured,
            [("one", Some(12), Some(20)), ("two", None, Some(20))]
        );
    }
}
