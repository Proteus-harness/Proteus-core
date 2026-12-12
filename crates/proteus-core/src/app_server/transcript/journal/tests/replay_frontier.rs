//! Compare every validated prefix with the unchanged from-zero replay path.
use super::*;
use crate::{
    domain::{Citation, HostedToolActivity, HostedToolStatus, ImageRef, WebSearchAction},
    model_standard::CanonicalPart,
};

struct Fixture {
    session: crate::domain::SessionId,
    thread: ThreadId,
    turn: TurnId,
    execution: crate::domain::ExecutionId,
    records: Vec<JournalRecord>,
}

impl Fixture {
    fn new() -> Self {
        Self {
            session: new_session_id(),
            thread: new_thread_id(),
            turn: new_turn_id(),
            execution: new_execution_id(),
            records: Vec::new(),
        }
    }

    fn projection(&self) -> JournalProjection {
        JournalProjection::build(self.session, self.records.clone()).unwrap()
    }

    fn push(&mut self, entry: JournalEntry, execution: bool, turn: bool) {
        let mut item = record(
            self.session,
            execution.then_some(self.execution),
            self.thread,
            self.turn,
            self.records.len() as u64 + 1,
            entry,
        );
        item.turn_id = turn.then_some(self.turn);
        self.records.push(item);
    }

    fn open(&mut self) {
        let base_history_revision = self.projection().history_revision;
        self.push(
            JournalEntry::TurnOpened(TurnOpened {
                intent: None,
                task: AgentTask::new("frontier", "/tmp/workspace".into()),
                base_history_revision,
                module_epoch: 0,
                config_snapshot: json!({}),
            }),
            true,
            true,
        );
    }

    fn history(
        &mut self,
        mutation: HistoryMutationKind,
        messages: Vec<CanonicalMessage>,
        compacted: bool,
        turn: bool,
    ) {
        let previous_revision = self.projection().history_revision;
        let mut compaction = crate::domain::HistoryCompactionReport::unchanged(0, None);
        compaction.changed = true;
        self.push(
            JournalEntry::HistoryMutated(HistoryMutated {
                previous_revision,
                new_revision: previous_revision + 1,
                mutation,
                messages,
                compaction: compacted.then_some(compaction),
                tool_results: vec![],
            }),
            false,
            turn,
        );
    }

    fn assert_prefixes(&self, live_turns: &[Option<TurnId>]) {
        for end in 0..=self.records.len() {
            let projection =
                JournalProjection::build(self.session, self.records[..end].to_vec()).unwrap();
            for &live in live_turns {
                assert_eq!(
                    serde_json::to_value(journal_transcript_messages(
                        projection.records.clone(),
                        live
                    ))
                    .unwrap(),
                    serde_json::to_value(replay_transcript(&projection, live, 0)).unwrap(),
                    "prefix {end}, live {live:?}, frontier {}",
                    replay_start(&projection.records, live),
                );
            }
        }
    }
}

fn image(id: &str) -> ImageRef {
    ImageRef {
        id: id.into(),
        name: format!("{id}.png"),
        mime_type: "image/png".into(),
        path: format!("/session/images/{id}").into(),
    }
}

#[test]
fn turn_lifecycles_replay_in_two_passes_until_a_visible_hard_reset() {
    let mut fixture = Fixture::new();
    let first = fixture.turn;
    fixture.open();
    let old = CanonicalMessage::text(MessageRole::User, "before");
    fixture.history(HistoryMutationKind::Append, vec![old.clone()], false, true);
    fixture.records.last_mut().unwrap().timestamp_ms = 42;
    fixture.push(
        JournalEntry::TurnSettled(TurnSettled {
            status: TurnSettlementStatus::Error,
            output: None,
            error: Some("first failed".into()),
        }),
        false,
        true,
    );
    fixture.turn = new_turn_id();
    fixture.thread = new_thread_id();
    fixture.execution = new_execution_id();
    fixture.open();
    let mut next = CanonicalMessage::text(MessageRole::Assistant, "follow-up");
    next.parts.push(old.parts[0].clone());
    fixture.history(HistoryMutationKind::Replace, vec![next.clone()], true, true);
    fixture.records.last_mut().unwrap().timestamp_ms = 15;
    let reset = fixture.records.len();
    fixture.history(HistoryMutationKind::Replace, vec![next], false, true);
    fixture.push(
        JournalEntry::TurnSettled(TurnSettled {
            status: TurnSettlementStatus::Canceled,
            output: None,
            error: None,
        }),
        false,
        true,
    );

    for end in 0..=fixture.records.len() {
        let projection = JournalProjection::build(fixture.session, fixture.records[..end].to_vec())
            .expect("valid prefix");
        for live in [None, Some(first), Some(fixture.turn)] {
            let mut passes = 0;
            let rows = source::transcript_from_scan(
                |visit| {
                    passes += 1;
                    projection.records.iter().cloned().try_for_each(visit)
                },
                live,
                &[],
            )
            .unwrap();
            assert_eq!(
                serde_json::to_value(&rows).unwrap(),
                serde_json::to_value(replay_transcript(&projection, live, 0)).unwrap(),
                "prefix {end}, live {live:?}"
            );
            assert_eq!(
                passes,
                if end > reset && live != Some(fixture.turn) {
                    4
                } else {
                    2
                }
            );
            if end == reset && live.is_none() {
                assert_eq!(rows.len(), 4);
                assert_eq!(rows[1].text, "AppServer error: first failed");
                assert_eq!(rows[1].timestamp_ms, Some(3));
                assert_eq!(rows[2].text, "follow-up");
                assert_eq!(rows[2].timestamp_ms, Some(42));
                assert_eq!(rows[3].text, "Контекст автоматически сжат");
                assert_eq!(rows[3].timestamp_ms, Some(15));
            }
        }
    }
}

#[test]
fn reset_frontier_skips_discarded_rows_but_not_first_part_dates() {
    let mut fixture = Fixture::new();
    let old = CanonicalMessage::text(MessageRole::User, "retained part");
    fixture.history(HistoryMutationKind::Append, vec![old.clone()], false, false);
    fixture.records.last_mut().unwrap().timestamp_ms = 100;
    for index in 0..32 {
        fixture.history(
            HistoryMutationKind::Append,
            vec![CanonicalMessage::text(
                MessageRole::Assistant,
                format!("discard {index}"),
            )],
            false,
            false,
        );
    }
    let mut rehosted = CanonicalMessage::text(MessageRole::Assistant, "new part");
    rehosted.parts.insert(0, old.parts[0].clone());
    let reset = fixture.records.len();
    fixture.history(HistoryMutationKind::Replace, vec![rehosted], false, false);
    fixture.records.last_mut().unwrap().timestamp_ms = 50;
    fixture.assert_prefixes(&[None, Some(fixture.turn)]);

    let projection = fixture.projection();
    assert_eq!(replay_start(&projection.records, None), reset);
    assert_eq!(projection.records[reset..].len(), 1);
    let rows = journal_transcript_messages(projection.records.clone(), None);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].text, "retained part\nnew part");
    assert_eq!(rows[0].timestamp_ms, Some(100));
}

#[test]
fn a_live_replace_is_not_a_render_barrier() {
    let mut fixture = Fixture::new();
    fixture.history(
        HistoryMutationKind::Append,
        vec![CanonicalMessage::text(MessageRole::User, "before")],
        false,
        false,
    );
    let settled_reset = fixture.records.len();
    fixture.history(
        HistoryMutationKind::Replace,
        vec![CanonicalMessage::text(MessageRole::User, "settled")],
        false,
        false,
    );
    fixture.open();
    let live_reset = fixture.records.len();
    fixture.history(
        HistoryMutationKind::Replace,
        vec![CanonicalMessage::text(
            MessageRole::User,
            "live replacement",
        )],
        false,
        true,
    );
    fixture.assert_prefixes(&[None, Some(fixture.turn), Some(new_turn_id())]);
    let projection = fixture.projection();
    assert_eq!(
        replay_start(&projection.records, Some(fixture.turn)),
        settled_reset
    );
    assert_eq!(replay_start(&projection.records, None), live_reset);
    assert_eq!(
        journal_transcript_messages(projection.records.clone(), Some(fixture.turn))[0].text,
        "settled"
    );
}

#[test]
fn compaction_is_not_a_barrier_and_citations_and_images_still_rewrite_rows() {
    let mut fixture = Fixture::new();
    fixture.history(
        HistoryMutationKind::Append,
        vec![CanonicalMessage::text(MessageRole::User, "discarded")],
        false,
        false,
    );
    let hosted = CanonicalMessage::new(
        MessageRole::Assistant,
        vec![ContentPart::HostedToolActivity {
            activity: HostedToolActivity::WebSearch {
                id: "hosted".into(),
                status: HostedToolStatus::Completed,
                action: WebSearchAction::Search {
                    queries: vec!["docs".into()],
                    sources: vec![],
                },
            },
        }],
    );
    let mut illustrated = CanonicalMessage::new(
        MessageRole::Assistant,
        vec![
            ContentPart::Text {
                text: "illustrated".into(),
            },
            ContentPart::Image {
                image: image("old"),
            },
        ],
    );
    let reset = fixture.records.len();
    fixture.history(
        HistoryMutationKind::Replace,
        vec![hosted.clone(), illustrated.clone()],
        false,
        false,
    );
    illustrated.parts.push(CanonicalPart::new(
        PartProvenance::Model,
        PartScope::Conversation,
        ContentPart::Image {
            image: image("new"),
        },
    ));
    let mut summary = CanonicalMessage::text(MessageRole::Assistant, "hidden compacted summary");
    summary.parts[0].provenance = PartProvenance::Compactor;
    fixture.history(
        HistoryMutationKind::Replace,
        vec![hosted, illustrated, summary],
        true,
        false,
    );
    fixture.history(
        HistoryMutationKind::Append,
        vec![CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::Citation {
                citation: Citation::Url {
                    start_index: 0,
                    end_index: 1,
                    title: "docs".into(),
                    url: "https://example.com/docs".into(),
                },
            }],
        )],
        false,
        false,
    );
    fixture.assert_prefixes(&[None]);
    let projection = fixture.projection();
    assert_eq!(replay_start(&projection.records, None), reset);
    let rows = journal_transcript_messages(projection.records.clone(), None);
    assert_eq!(rows.len(), 3);
    assert_eq!(
        rows[0].tool.as_ref().unwrap().metadata["citations"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    // Only the newly admitted image part is rendered; the existing helper
    // replaces the last matching row's image list rather than adding a row.
    assert_eq!(rows[1].images, vec![image("new")]);
    assert_eq!(rows[1].text, "illustrated");
    assert_eq!(rows[2].text, "Контекст автоматически сжат");
}

#[test]
fn roots_lifecycle_dates_and_final_results_survive_the_render_frontier() {
    let mut fixture = Fixture::new();
    fixture.open();
    let call = ToolCall::new("before-reset", "probe", json!({}));
    fixture.push(
        JournalEntry::ToolCallRecorded(ToolCallRecorded {
            call: call.clone(),
            phase: ToolCallRecordPhase::Requested {
                owner: crate::contracts::OperationOwner::Workflow,
            },
        }),
        true,
        true,
    );
    let first_call_date = fixture.records.last().unwrap().timestamp_ms;
    fixture.push(
        JournalEntry::ToolCallRecorded(ToolCallRecorded {
            call: call.clone(),
            phase: ToolCallRecordPhase::Resolved {
                resolution: ToolCallResolution::Allowed,
            },
        }),
        true,
        true,
    );
    let reset = fixture.records.len();
    fixture.history(HistoryMutationKind::Replace, vec![], false, false);
    let effect =
        ToolResult::ok(call.id.clone(), "effect").with_metadata(json!({"stage": "effect"}));
    fixture.push(
        JournalEntry::ToolEffectRecorded(ToolResultRecorded {
            result: effect.clone(),
        }),
        true,
        true,
    );
    let mut final_result = effect;
    final_result.output = "final".into();
    final_result.metadata = json!({"stage": "final"});
    fixture.push(
        JournalEntry::ToolResultRecorded(ToolResultRecorded {
            result: final_result,
        }),
        true,
        true,
    );
    fixture.push(
        JournalEntry::TurnSettled(TurnSettled {
            status: TurnSettlementStatus::Timeout,
            output: None,
            error: None,
        }),
        false,
        true,
    );
    fixture.assert_prefixes(&[None, Some(fixture.turn)]);
    let projection = fixture.projection();
    assert_eq!(replay_start(&projection.records, None), reset);
    let rows = journal_transcript_messages(projection.records.clone(), None);
    assert_eq!(rows.len(), 2);
    let tool = rows[0].tool.as_ref().unwrap();
    assert_eq!(tool.call_id, call.id);
    assert_eq!(tool.metadata["stage"], "final");
    assert_eq!(rows[0].timestamp_ms, Some(first_call_date));
    assert_eq!(rows[1].text, "AppServer timeout: turn timed out");
}

#[test]
fn a_skipped_history_part_can_still_make_a_later_response_visible() {
    let mut fixture = Fixture::new();
    fixture.open();
    let message = CanonicalMessage::text(MessageRole::Assistant, "old committed identity");
    fixture.history(
        HistoryMutationKind::Append,
        vec![message.clone()],
        false,
        false,
    );
    let first_date = fixture.records.last().unwrap().timestamp_ms;
    let reset = fixture.records.len();
    fixture.history(HistoryMutationKind::Replace, vec![], false, false);
    let exchange = new_exchange_id();
    fixture.push(
        JournalEntry::ModelRequestRecorded(ModelRequestRecorded {
            exchange_id: exchange,
            origin: ModelCallOrigin::Direct,
            owner: crate::contracts::OperationOwner::Workflow,
            request: CanonicalModelRequest::new(ModelRef::new("fake", "model"), vec![]),
        }),
        true,
        true,
    );
    fixture.push(
        JournalEntry::ModelResponseRecorded(ModelResponseRecorded {
            exchange_id: exchange,
            outcome: ModelResponseOutcome::Response {
                response: CanonicalModelResponse::new(message, vec![], FinishReason::Stop),
            },
        }),
        true,
        true,
    );
    fixture.assert_prefixes(&[None, Some(fixture.turn)]);
    let projection = fixture.projection();
    assert_eq!(replay_start(&projection.records, None), reset);
    let rows = journal_transcript_messages(projection.records.clone(), None);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].text, "old committed identity");
    assert_eq!(rows[0].timestamp_ms, Some(first_date));
}

#[test]
fn a_late_commit_reveals_sibling_output_only_until_the_next_reset() {
    let mut fixture = Fixture::new();
    fixture.history(HistoryMutationKind::Replace, vec![], false, false);
    fixture.open();
    let exchange_id = new_exchange_id();
    let commit = CanonicalMessage::text(MessageRole::Assistant, "committed");
    let sibling = CanonicalMessage::text(MessageRole::Assistant, "only in response");
    fixture.push(
        JournalEntry::ModelRequestRecorded(ModelRequestRecorded {
            exchange_id,
            origin: ModelCallOrigin::Direct,
            owner: crate::contracts::OperationOwner::Workflow,
            request: CanonicalModelRequest::new(ModelRef::new("fake", "model"), vec![]),
        }),
        true,
        true,
    );
    fixture.push(
        JournalEntry::ModelResponseRecorded(ModelResponseRecorded {
            exchange_id,
            outcome: ModelResponseOutcome::Response {
                response: CanonicalModelResponse::from_messages(
                    vec![sibling, commit.clone()],
                    vec![],
                    FinishReason::Stop,
                ),
            },
        }),
        true,
        true,
    );
    assert!(
        source::from_records(&fixture.projection().records, None)
            .unwrap()
            .is_empty()
    );
    fixture.history(HistoryMutationKind::Append, vec![commit], false, false);
    let rows = source::from_records(&fixture.projection().records, None).unwrap();
    assert_eq!(
        rows.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(),
        ["only in response", "committed"]
    );
    fixture.history(HistoryMutationKind::Replace, vec![], false, false);
    assert!(
        source::from_records(&fixture.projection().records, None)
            .unwrap()
            .is_empty()
    );
    fixture.assert_prefixes(&[None, Some(fixture.turn)]);
}

#[test]
fn an_invalid_prefix_is_not_made_valid_by_a_later_reset() {
    let mut fixture = Fixture::new();
    fixture.history(
        HistoryMutationKind::Append,
        vec![CanonicalMessage::text(MessageRole::User, "old")],
        false,
        false,
    );
    fixture.history(HistoryMutationKind::Replace, vec![], false, false);
    fixture.records[0].session_seq = 10;
    assert!(JournalProjection::build(fixture.session, fixture.records).is_err());
}

#[test]
fn a_late_commit_does_not_resurrect_a_response_before_the_reset() {
    let mut fixture = Fixture::new();
    fixture.open();
    let message = CanonicalMessage::text(MessageRole::Assistant, "late committed text");
    let exchange = new_exchange_id();
    fixture.push(
        JournalEntry::ModelRequestRecorded(ModelRequestRecorded {
            exchange_id: exchange,
            origin: ModelCallOrigin::Direct,
            owner: crate::contracts::OperationOwner::Workflow,
            request: CanonicalModelRequest::new(ModelRef::new("fake", "model"), vec![]),
        }),
        true,
        true,
    );
    fixture.push(
        JournalEntry::ModelResponseRecorded(ModelResponseRecorded {
            exchange_id: exchange,
            outcome: ModelResponseOutcome::Response {
                response: CanonicalModelResponse::new(message.clone(), vec![], FinishReason::Stop),
            },
        }),
        true,
        true,
    );
    let first_date = fixture.records.last().unwrap().timestamp_ms;
    let reset = fixture.records.len();
    fixture.history(HistoryMutationKind::Replace, vec![], false, false);
    fixture.history(HistoryMutationKind::Append, vec![message], false, false);
    fixture.assert_prefixes(&[None, Some(fixture.turn)]);
    let projection = fixture.projection();
    assert_eq!(replay_start(&projection.records, None), reset);
    let rows = journal_transcript_messages(projection.records.clone(), None);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].text, "late committed text");
    assert_eq!(rows[0].timestamp_ms, Some(first_date));
}

#[test]
fn reset_does_not_allow_reusing_an_exchange_identity() {
    let mut fixture = Fixture::new();
    fixture.open();
    let exchange = new_exchange_id();
    fixture.push(
        JournalEntry::ModelRequestRecorded(ModelRequestRecorded {
            exchange_id: exchange,
            origin: ModelCallOrigin::Direct,
            owner: crate::contracts::OperationOwner::Workflow,
            request: CanonicalModelRequest::new(ModelRef::new("fake", "model"), vec![]),
        }),
        true,
        true,
    );
    let response = JournalEntry::ModelResponseRecorded(ModelResponseRecorded {
        exchange_id: exchange,
        outcome: ModelResponseOutcome::Response {
            response: CanonicalModelResponse::new(
                CanonicalMessage::text(MessageRole::Assistant, "first response"),
                vec![],
                FinishReason::Stop,
            ),
        },
    });
    fixture.push(response.clone(), true, true);
    fixture.history(HistoryMutationKind::Replace, vec![], false, false);
    fixture.assert_prefixes(&[None, Some(fixture.turn)]);
    fixture.push(response, true, true);
    let error = JournalProjection::build(fixture.session, fixture.records)
        .expect_err("a display reset does not reset exchange validation");
    assert!(
        error
            .to_string()
            .contains("duplicate model exchange response")
    );
}

#[test]
fn denied_tool_lifecycle_and_uncommitted_response_match_at_every_prefix() {
    let mut fixture = Fixture::new();
    fixture.history(
        HistoryMutationKind::Append,
        vec![CanonicalMessage::text(
            MessageRole::User,
            "discarded before frontier",
        )],
        false,
        false,
    );
    fixture.open();
    fixture.history(HistoryMutationKind::Replace, vec![], false, false);
    let exchange_id = new_exchange_id();
    let call = ToolCall::new("denied", "probe", json!({"query": "value"}));
    fixture.push(
        JournalEntry::ModelRequestRecorded(ModelRequestRecorded {
            exchange_id,
            origin: ModelCallOrigin::Direct,
            owner: crate::contracts::OperationOwner::Workflow,
            request: CanonicalModelRequest::new(ModelRef::new("fake", "model"), vec![]),
        }),
        true,
        true,
    );
    fixture.push(
        JournalEntry::ModelResponseRecorded(ModelResponseRecorded {
            exchange_id,
            outcome: ModelResponseOutcome::Response {
                response: CanonicalModelResponse::new(
                    CanonicalMessage::new(
                        MessageRole::Assistant,
                        vec![
                            ContentPart::Text {
                                text: "requesting a tool".into(),
                            },
                            ContentPart::ToolCall { call: call.clone() },
                        ],
                    ),
                    vec![call.clone()],
                    FinishReason::ToolCalls,
                ),
            },
        }),
        true,
        true,
    );
    // No committed message parts: only a later root lifecycle makes the
    // response eligible. Before this record the response remains invisible.
    fixture.push(
        JournalEntry::ToolCallRecorded(ToolCallRecorded {
            call: call.clone(),
            phase: ToolCallRecordPhase::Requested {
                owner: crate::contracts::OperationOwner::Workflow,
            },
        }),
        true,
        true,
    );
    let hook_event = crate::contracts::HookEvent::BeforeTool {
        call: call.clone(),
        spec: None,
        blocked: None,
    };
    fixture.push(
        JournalEntry::HookInvoked(crate::contracts::HookTrace {
            owner: crate::contracts::OperationOwner::Workflow,
            input: crate::contracts::HookInput {
                conversation: None,
                event: hook_event.clone(),
                attribution: crate::contracts::ExecutionAttribution::for_turn(
                    fixture.execution,
                    fixture.session,
                    fixture.thread,
                    fixture.turn,
                ),
                cwd: "/tmp/workspace".into(),
            },
            steps: vec![],
            output: Some(hook_event),
        }),
        true,
        true,
    );
    fixture.push(
        JournalEntry::ToolCallRecorded(ToolCallRecorded {
            call,
            phase: ToolCallRecordPhase::Resolved {
                resolution: ToolCallResolution::PolicyDenied {
                    reason: "denied by policy".into(),
                },
            },
        }),
        true,
        true,
    );
    // Selected scans omit both the model request and hook, retaining durable
    // sequence gaps on both sides of the response/lifecycle records.
    assert!(
        fixture
            .records
            .iter()
            .any(|record| matches!(record.entry, JournalEntry::HookInvoked(_)))
    );
    assert!(
        fixture
            .records
            .iter()
            .any(|record| matches!(record.entry, JournalEntry::ModelRequestRecorded(_)))
    );
    fixture.assert_prefixes(&[None, Some(fixture.turn), Some(new_turn_id())]);
    let rows = journal_transcript_messages(fixture.records, None);
    assert_eq!(rows[0].text, "requesting a tool");
    let tool = rows[1].tool.as_ref().unwrap();
    assert_eq!(tool.status, "failed");
    assert_eq!(tool.result.as_deref(), Some("denied by policy"));
}
