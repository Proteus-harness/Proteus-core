use super::super::types::{
    HistoryMutated, ModelRequestRecorded, ToolCallRecorded, ToolResultRecorded, TurnOpened,
    TurnSettled, TurnSettlementStatus,
};
use super::*;
use crate::{
    contracts::{ModelCallOrigin, OperationOwner, WorkflowToolResultBinding},
    domain::{
        AgentTask, ModelRef, SubagentSessionBinding, ToolCall, ToolCallResolution, ToolResult,
        new_exchange_id, new_execution_id, new_record_id, new_session_id, new_thread_id,
        new_turn_id,
    },
    model_standard::{CanonicalModelRequest, ContentPart, MessageRole},
};
use serde_json::json;

struct Fixture {
    state: JournalValidationState,
    session: SessionId,
    execution: ExecutionId,
    thread: ThreadId,
    turn: TurnId,
    bindings: Vec<WorkflowToolResultBinding>,
}

impl Fixture {
    fn new() -> Self {
        Self::with_tools(&["first", "second"])
    }

    fn with_tools(ids: &[&str]) -> Self {
        let mut fixture = Self {
            state: JournalValidationState::default(),
            session: new_session_id(),
            execution: new_execution_id(),
            thread: new_thread_id(),
            turn: new_turn_id(),
            bindings: ids
                .iter()
                .copied()
                .map(|id| WorkflowToolResultBinding::new(ToolCall::new(id, "probe", json!({}))))
                .collect(),
        };
        fixture.apply(JournalEntry::TurnOpened(TurnOpened {
            task: AgentTask::new("capture", std::path::PathBuf::from("/tmp/workspace")),
            intent: None,
            base_history_revision: 0,
            module_epoch: 0,
            config_snapshot: json!({}),
        }));
        let history = vec![
            CanonicalMessage::text(MessageRole::User, "unchanged prefix".repeat(1024)),
            CanonicalMessage::new(
                MessageRole::Assistant,
                fixture
                    .bindings
                    .iter()
                    .map(|binding| ContentPart::ToolCall {
                        call: binding.execution_call.clone(),
                    })
                    .collect(),
            ),
        ];
        fixture.apply(JournalEntry::HistoryMutated(HistoryMutated {
            previous_revision: 0,
            new_revision: 1,
            mutation: HistoryMutationKind::Checkpoint,
            messages: history,
            compaction: None,
            tool_results: fixture.bindings.clone(),
        }));
        for binding in fixture.bindings.clone() {
            fixture.apply(JournalEntry::ToolCallRecorded(ToolCallRecorded {
                call: binding.execution_call.clone(),
                phase: ToolCallRecordPhase::Requested {
                    owner: OperationOwner::Workflow,
                },
            }));
            fixture.apply(JournalEntry::ToolCallRecorded(ToolCallRecorded {
                call: binding.execution_call,
                phase: ToolCallRecordPhase::Resolved {
                    resolution: ToolCallResolution::Allowed,
                },
            }));
        }
        fixture
    }

    fn record(&self, entry: JournalEntry) -> JournalRecord {
        let execution_id = match &entry {
            JournalEntry::HistoryMutated(_) | JournalEntry::TurnSettled(_) => None,
            _ => Some(self.execution),
        };
        JournalRecord {
            schema_version: JOURNAL_SCHEMA_VERSION,
            record_id: new_record_id(),
            session_seq: self.state.record_ids.len() as u64 + 1,
            timestamp_ms: 0,
            session_id: self.session,
            execution_id,
            thread_id: Some(self.thread),
            turn_id: Some(self.turn),
            entry,
        }
    }

    fn apply(&mut self, entry: JournalEntry) {
        let record = self.record(entry);
        self.state.apply(&record).unwrap();
    }

    fn completion(&mut self, result: ToolResult, settle: bool) -> JournalRecord {
        if settle {
            self.apply(JournalEntry::ToolEffectRecorded(ToolResultRecorded {
                result,
            }));
            self.record(JournalEntry::TurnSettled(TurnSettled {
                status: TurnSettlementStatus::Canceled,
                output: None,
                error: Some("canceled after effect".into()),
            }))
        } else {
            self.record(JournalEntry::ToolResultRecorded(ToolResultRecorded {
                result,
            }))
        }
    }

    fn append(&mut self, message: CanonicalMessage) {
        let revision = self.state.history_revision;
        self.apply(JournalEntry::HistoryMutated(HistoryMutated {
            previous_revision: revision,
            new_revision: revision + 1,
            mutation: HistoryMutationKind::Append,
            messages: vec![message],
            compaction: None,
            tool_results: vec![],
        }));
    }
}

#[test]
fn single_tool_checkpoint_replays_the_same_reserved_result_after_reload() {
    let mut fixture = Fixture::with_tools(&["only"]);
    let checkpoint = serde_json::to_vec(&fixture.state).unwrap();
    let mut restored: JournalValidationState = serde_json::from_slice(&checkpoint).unwrap();
    let binding = fixture.bindings[0].clone();
    let result = ToolResult::ok(binding.call_id.clone(), "persisted fixture result");
    let record = fixture.completion(result.clone(), false);
    let persisted = serde_json::to_vec(&record).unwrap();
    let replay: JournalRecord = serde_json::from_slice(&persisted).unwrap();
    restored.apply(&replay).unwrap();
    fixture.state.apply(&record).unwrap();

    assert_eq!(restored.history(), fixture.state.history());
    assert_eq!(restored.history().last(), Some(&binding.message(result)));
    assert_eq!(
        restored.history_revision(),
        fixture.state.history_revision()
    );
    assert_eq!(
        restored.explicit_history_prefix_len(),
        fixture.state.explicit_history_prefix_len()
    );
    let duplicate = fixture.record(record.entry);
    assert!(restored.apply(&duplicate).is_err());
}

#[test]
fn completed_arguments_are_released_across_old_and_new_checkpoints() {
    let mut fixture = Fixture::new();
    let args = json!({"code": "x".repeat(64 * 1024)});
    let call = ToolCall::new("nested", "probe", args.clone())
        .with_surface(crate::domain::ToolCallSurface::Freeform)
        .with_raw_arguments(args.to_string());
    let request = JournalEntry::ToolCallRecorded(ToolCallRecorded {
        call: call.clone(),
        phase: ToolCallRecordPhase::Requested {
            owner: OperationOwner::Tool {
                call_id: "first".into(),
            },
        },
    });
    let resolve = |call| {
        JournalEntry::ToolCallRecorded(ToolCallRecorded {
            call,
            phase: ToolCallRecordPhase::Resolved {
                resolution: ToolCallResolution::Allowed,
            },
        })
    };
    fixture.apply(request.clone());
    let pending = serde_json::to_vec(&fixture.state).unwrap();
    fixture.state = serde_json::from_slice(&pending).unwrap();
    let mut changed = call.clone();
    changed.raw_arguments = None;
    let invalid = fixture.record(resolve(changed));
    assert!(fixture.state.clone().apply(&invalid).is_err());
    fixture.apply(resolve(call.clone()));
    let before = fixture.state.clone();
    fixture.apply(JournalEntry::ToolResultRecorded(ToolResultRecorded {
        result: ToolResult::ok(call.id.clone(), "done"),
    }));
    assert_eq!(before.tool_calls["nested"].requested(), Some(&call));
    let current = serde_json::to_value(&fixture.state).unwrap();
    let mut legacy = current.clone();
    legacy["tool_calls"]["nested"]["call"] = json!(call);
    let compact = serde_json::to_vec(&current).unwrap().len();
    assert!(serde_json::to_vec(&legacy).unwrap().len() > compact + 128 * 1024);
    for snapshot in [legacy, current] {
        let state: JournalValidationState = serde_json::from_value(snapshot).unwrap();
        assert!(state.tool_calls["nested"].requested().is_none());
        let wire = serde_json::to_value(&state.tool_calls["nested"].call).unwrap();
        let saved = serde_json::from_value::<ToolCall>(wire).unwrap();
        assert_eq!(
            saved,
            ToolCall::new("nested", "probe", serde_json::Value::Null).with_surface(call.surface)
        );
        assert_eq!(state.history(), before.history());
        for duplicate in [request.clone(), resolve(call.clone())] {
            assert!(state.clone().apply(&fixture.record(duplicate)).is_err());
        }
    }
}

#[test]
fn checkpoint_suffix_preserves_captured_history_and_rebases_pending_results() {
    let mut fixture = Fixture::new();
    let prefix_len = fixture.state.history.len();
    fixture.apply(JournalEntry::ToolResultRecorded(ToolResultRecorded {
        result: ToolResult::ok("first".into(), "already captured"),
    }));
    assert_eq!(fixture.state.explicit_history_prefix_len(), prefix_len);
    let staged = serde_json::to_value(&fixture.state).unwrap();
    let restored = serde_json::from_value::<JournalValidationState>(staged.clone()).unwrap();
    assert_eq!(restored.explicit_history_prefix_len(), prefix_len);
    let mut old_checkpoint = staged;
    old_checkpoint
        .as_object_mut()
        .unwrap()
        .remove("explicit_history_prefix_len");
    let restored = serde_json::from_value::<JournalValidationState>(old_checkpoint).unwrap();
    assert_eq!(restored.explicit_history_prefix_len(), 0);
    let added = WorkflowToolResultBinding::new(ToolCall::new("third", "probe", json!({})));
    let assistant = CanonicalMessage::new(
        MessageRole::Assistant,
        vec![ContentPart::ToolCall {
            call: added.execution_call.clone(),
        }],
    );
    let mut messages = fixture.state.history.to_vec();
    messages.push(assistant);
    let previous_revision = fixture.state.history_revision;
    let mut checkpoint = HistoryMutated {
        previous_revision,
        new_revision: previous_revision + 1,
        mutation: HistoryMutationKind::Checkpoint,
        messages,
        compaction: None,
        tool_results: vec![fixture.bindings[1].clone(), added],
    };
    let full = fixture.record(JournalEntry::HistoryMutated(checkpoint.clone()));
    let mut expected = fixture.state.clone();
    expected.apply(&full).unwrap();

    checkpoint.mutation = HistoryMutationKind::CheckpointSuffix { prefix_len };
    checkpoint.messages.drain(..prefix_len);
    let mut malformed = checkpoint.clone();
    malformed.messages.remove(0);
    let missing_result = fixture.record(JournalEntry::HistoryMutated(malformed));
    assert!(fixture.state.clone().apply(&missing_result).is_err());
    let mut elided = checkpoint.clone();
    elided.mutation = HistoryMutationKind::CheckpointSuffix {
        prefix_len: prefix_len + 1,
    };
    elided.messages.remove(0);
    let elided_result = fixture.record(JournalEntry::HistoryMutated(elided));
    assert!(fixture.state.clone().apply(&elided_result).is_err());

    let mut suffix = fixture.record(JournalEntry::HistoryMutated(checkpoint));
    suffix.record_id = full.record_id;
    fixture.state.apply(&suffix).unwrap();
    assert_eq!(fixture.state.history, expected.history);
    assert_eq!(fixture.state.history_revision, expected.history_revision);
    assert_eq!(
        fixture.state.explicit_history_prefix_len(),
        fixture.state.history.len()
    );

    let pending = fixture.record(JournalEntry::ToolResultRecorded(ToolResultRecorded {
        result: ToolResult::ok("second".into(), "accepted after checkpoint"),
    }));
    fixture.state.apply(&pending).unwrap();
    expected.apply(&pending).unwrap();
    assert_eq!(fixture.state.history, expected.history);
    assert_eq!(fixture.state.history_revision, expected.history_revision);
}

#[test]
fn streamed_item_before_an_early_result_replays_like_a_full_checkpoint() {
    let mut fixture = Fixture::new();
    let prefix_len = fixture.state.history.len();
    // The second call finishes first, while the model is emitting a third.
    fixture.apply(JournalEntry::ToolResultRecorded(ToolResultRecorded {
        result: ToolResult::ok("second".into(), "early"),
    }));
    let third = WorkflowToolResultBinding::new(ToolCall::new("third", "probe", json!({})));
    let item = CanonicalMessage::new(
        MessageRole::Assistant,
        vec![ContentPart::ToolCall {
            call: third.execution_call.clone(),
        }],
    );
    let revision = fixture.state.history_revision;
    let mut bindings = fixture.bindings.clone();
    bindings.push(third);
    let delta = HistoryMutated {
        previous_revision: revision,
        new_revision: revision + 1,
        mutation: HistoryMutationKind::CheckpointRebase { prefix_len },
        messages: vec![item],
        compaction: None,
        tool_results: bindings,
    };
    let mut expected = fixture.state.clone();
    let mut full = delta.clone();
    full.mutation = HistoryMutationKind::Checkpoint;
    full.messages = [&fixture.state.history[..prefix_len], &full.messages].concat();
    expected
        .apply(&fixture.record(JournalEntry::HistoryMutated(full)))
        .unwrap();

    let rejected = |change| {
        assert!(
            fixture
                .state
                .clone()
                .apply(&fixture.record(JournalEntry::HistoryMutated(change)))
                .is_err()
        );
    };
    let mut bad = delta.clone();
    bad.mutation = HistoryMutationKind::CheckpointRebase {
        prefix_len: prefix_len + 1,
    };
    rejected(bad);
    let mut bad = delta.clone();
    bad.tool_results.remove(1);
    rejected(bad);
    let mut bad = delta.clone();
    bad.tool_results[1].part_id = crate::domain::new_part_id();
    rejected(bad);
    let mut bad = delta.clone();
    bad.mutation = HistoryMutationKind::CheckpointSuffix { prefix_len };
    rejected(bad);
    let mut changed_result = fixture.state.history[prefix_len].clone();
    changed_result.metadata = json!({"changed":true}).into();
    let mut bad = delta.clone();
    bad.tool_results.remove(1);
    bad.messages.push(changed_result);
    rejected(bad);
    fixture.apply(JournalEntry::HistoryMutated(delta));
    assert_eq!(fixture.state.history, expected.history);
    assert_eq!(fixture.state.explicit_history_prefix_len(), prefix_len + 1);
    let later = fixture.completion(ToolResult::ok("first".into(), "late"), false);
    fixture.state.apply(&later).unwrap();
    expected.apply(&later).unwrap();
    assert_eq!(fixture.state.history, expected.history);
    assert_eq!(fixture.state.history_revision, expected.history_revision);
}

#[test]
fn capture_reports_the_inserted_index_not_the_last_message() {
    let fixture = Fixture::new();
    let mut capture = fixture.state.capture.as_ref().clone();
    let mut history = fixture.state.history.as_ref().clone();
    let first = ToolResult::ok("first".into(), "first result");
    let second = ToolResult::ok("second".into(), "second result");
    assert_eq!(capture.record_at(&mut history, &second).unwrap(), Some(2));
    assert_eq!(capture.record_at(&mut history, &first).unwrap(), Some(2));
    assert_eq!(history[2], fixture.bindings[0].message(first.clone()));
    assert_eq!(history[3], fixture.bindings[1].message(second));
    let expected = history.clone();
    let undeclared = ToolResult::ok("undeclared".into(), "ignored");
    assert_eq!(capture.record_at(&mut history, &undeclared).unwrap(), None);
    assert!(!capture.record(&mut history, &undeclared).unwrap());
    assert!(capture.record(&mut history, &first).is_err());
    assert_eq!(history, expected);
}

#[test]
fn uncaptured_result_preserves_shared_history_then_bound_results_keep_order() {
    let mut fixture = Fixture::new();
    let call = ToolCall::new("auxiliary", "probe", json!({}));
    for phase in [
        ToolCallRecordPhase::Requested {
            owner: OperationOwner::Workflow,
        },
        ToolCallRecordPhase::Resolved {
            resolution: ToolCallResolution::Allowed,
        },
    ] {
        fixture.apply(JournalEntry::ToolCallRecorded(ToolCallRecorded {
            call: call.clone(),
            phase,
        }));
    }
    let retained_history = Arc::clone(&fixture.state.history);
    let retained_capture = Arc::clone(&fixture.state.capture);
    let auxiliary = fixture.completion(ToolResult::ok(call.id, "not captured"), false);
    fixture.state.apply(&auxiliary).unwrap();
    assert!(Arc::ptr_eq(&retained_history, &fixture.state.history));
    assert!(Arc::ptr_eq(&retained_capture, &fixture.state.capture));
    assert_eq!(fixture.state.history_revision, 1);

    let first = ToolResult::ok("first".into(), "first result");
    let second = ToolResult::ok("second".into(), "second result");
    for result in [&second, &first] {
        let completion = fixture.completion(result.clone(), false);
        fixture.state.apply(&completion).unwrap();
    }
    assert_eq!(retained_history.len(), 2);
    assert_eq!(fixture.state.history_revision, 3);
    assert_eq!(fixture.state.history[2], fixture.bindings[0].message(first));
    assert_eq!(
        fixture.state.history[3],
        fixture.bindings[1].message(second)
    );
}

#[test]
fn root_settlement_releases_its_effect_without_discarding_a_child_effect() {
    let mut fixture = Fixture::new();
    let child = new_thread_id();
    let child_call = ToolCall::new("child", "probe", json!({}));
    let child_effect = ToolResult::ok(child_call.id.clone(), "child result");
    for entry in [
        JournalEntry::ToolCallRecorded(ToolCallRecorded {
            call: child_call.clone(),
            phase: ToolCallRecordPhase::Requested {
                owner: OperationOwner::Workflow,
            },
        }),
        JournalEntry::ToolCallRecorded(ToolCallRecorded {
            call: child_call,
            phase: ToolCallRecordPhase::Resolved {
                resolution: ToolCallResolution::Allowed,
            },
        }),
        JournalEntry::ToolEffectRecorded(ToolResultRecorded {
            result: child_effect.clone(),
        }),
    ] {
        let mut record = fixture.record(entry);
        record.thread_id = Some(child);
        fixture.state.apply(&record).unwrap();
    }
    let binding = SubagentSessionBinding {
        source_call_id: "first".into(),
        child_thread_id: child,
        session_id: new_session_id(),
        session_dir: std::env::current_dir().unwrap().join("child-session"),
    };
    let mut result = ToolResult::ok(binding.source_call_id.clone(), "large effect ".repeat(8192));
    result.metadata = json!({
        "subagent_session": { "session_id": binding.session_id, "session_dir": binding.session_dir },
        "child_thread_id": child,
    });
    let settlement = fixture.completion(result.clone(), true);
    let before_settlement = fixture.state.clone();
    fixture.state.apply(&settlement).unwrap();
    assert_eq!(
        fixture.state.history.last(),
        Some(&fixture.bindings[0].message(result))
    );

    let revision = fixture.state.history_revision;
    let mut clear = fixture.record(JournalEntry::HistoryMutated(HistoryMutated {
        previous_revision: revision,
        new_revision: revision + 1,
        mutation: HistoryMutationKind::Replace,
        messages: vec![],
        compaction: None,
        tool_results: vec![],
    }));
    clear.turn_id = None;
    clear.thread_id = None;
    fixture.state.apply(&clear).unwrap();
    assert!(fixture.state.history().is_empty());
    assert_eq!(before_settlement.pending_tool_effects.len(), 2);
    assert_eq!(fixture.state.pending_tool_effects.len(), 1);
    let calls = &fixture.state.tool_calls;
    assert!(calls["first"].requested().is_none());
    let saved = serde_json::to_value(&calls["first"].call).unwrap();
    assert_eq!(saved["id"], "first");
    assert!(saved["args"].is_null());
    assert_eq!(calls["second"].requested().unwrap().args, json!({}));
    assert_eq!(
        JournalProjection::from_validated(vec![], fixture.state.clone()).unresolved_tool_calls,
        ["second"],
    );
    let mut wrong_binding = binding.clone();
    wrong_binding.session_id = new_session_id();
    let conflicting = fixture.record(JournalEntry::SubagentSessionBoundRecorded(wrong_binding));
    assert!(fixture.state.clone().apply(&conflicting).is_err());
    fixture.apply(JournalEntry::SubagentSessionBoundRecorded(binding));

    let mut late_result = fixture.record(JournalEntry::ToolResultRecorded(ToolResultRecorded {
        result: child_effect,
    }));
    late_result.thread_id = Some(child);
    fixture.state.apply(&late_result).unwrap();
    assert!(fixture.state.pending_tool_effects.is_empty());
}

#[test]
fn final_results_and_settled_effects_validate_their_new_parts_in_binding_order() {
    let mut fixture = Fixture::new();
    let prefix = fixture.state.history.as_ref().clone();
    let first = ToolResult::ok("first".into(), "first result");
    let second = ToolResult::ok("second".into(), "second result");
    fixture.apply(JournalEntry::ToolResultRecorded(ToolResultRecorded {
        result: second.clone(),
    }));
    let completion = fixture.completion(first.clone(), true);
    fixture.state.apply(&completion).unwrap();
    assert_eq!(&fixture.state.history[..2], prefix.as_slice());
    assert_eq!(
        &fixture.state.history[2..],
        &[
            fixture.bindings[0].message(first),
            fixture.bindings[1].message(second),
        ]
    );
    assert_eq!(fixture.state.history_revision, 3);
    for message in fixture.state.history.iter() {
        for part in &message.parts {
            assert!(
                fixture
                    .state
                    .known_parts
                    .get(&part.part_id)
                    .unwrap()
                    .matches(part)
            );
        }
    }
    assert_eq!(fixture.state.capture_owner, None);
    assert_eq!(fixture.state.interrupted_turns.len(), 1);
    assert_eq!(
        fixture.state.interrupted_turns[0].after_message_id,
        fixture.state.history[3].id
    );
}

#[test]
fn trace_only_identity_conflicts_reject_both_paths_without_mutating_committed_state() {
    for settle in [false, true] {
        let mut fixture = Fixture::new();
        let result = ToolResult::ok("first".into(), "actual result");
        let mut trace = fixture.bindings[0].message(result.clone());
        trace.parts[0].payload = ContentPart::Text {
            text: "conflicting model trace".into(),
        };
        fixture.apply(JournalEntry::ModelRequestRecorded(ModelRequestRecorded {
            exchange_id: new_exchange_id(),
            origin: ModelCallOrigin::Direct,
            owner: OperationOwner::Workflow,
            request: CanonicalModelRequest::new(ModelRef::new("fake", "model"), vec![trace]),
        }));
        let completion = fixture.completion(result, settle);
        let committed = fixture.state.clone();
        let mut candidate = fixture.state.clone();
        let error = candidate.apply(&completion).unwrap_err().to_string();
        assert_eq!(
            error,
            format!(
                "canonical part {} changed after it was recorded",
                fixture.bindings[0].part_id
            )
        );
        assert_eq!(fixture.state.history, committed.history);
        assert_eq!(fixture.state.history_revision, committed.history_revision);
        assert_eq!(fixture.state.known_parts, committed.known_parts);
        assert!(!fixture.state.record_ids.contains(&completion.record_id));
        assert!(fixture.state.capture.contains_call("first"));
        assert!(!fixture.state.tool_calls.get("first").unwrap().completed);
        // Failed COW mutation must not mark the committed binding as recorded.
        let mut capture = fixture.state.capture.as_ref().clone();
        let mut history = fixture.state.history.as_ref().clone();
        assert!(
            capture
                .record(&mut history, &ToolResult::ok("first".into(), "retry"))
                .unwrap()
        );
    }
}

#[test]
fn later_append_id_collisions_keep_active_id_error_precedence() {
    for settle in [false, true] {
        for message_collision in [false, true] {
            let mut fixture = Fixture::new();
            let mut appended = CanonicalMessage::text(MessageRole::User, "later append");
            if message_collision {
                appended.id = fixture.bindings[0].message_id;
            }
            appended.parts[0].part_id = fixture.bindings[0].part_id;
            let appended_id = appended.id;
            fixture.append(appended);
            let completion = fixture.completion(ToolResult::ok("first".into(), "result"), settle);
            let error = fixture
                .state
                .clone()
                .apply(&completion)
                .unwrap_err()
                .to_string();
            let expected = if message_collision {
                format!("active history contains duplicate message id {appended_id}")
            } else {
                format!(
                    "active history contains duplicate part id {} at message {appended_id}",
                    fixture.bindings[0].part_id
                )
            };
            assert_eq!(error, expected);
        }
    }
}

#[test]
fn owned_replacement_keeps_exact_compaction_debt_and_clears_capture() {
    for compacted in [false, true] {
        let mut fixture = Fixture::new();
        let prior = fixture.state.history[0].clone();
        let previous_interruption = crate::contracts::WorkflowHistoryInterruption {
            turn_id: new_turn_id(),
            after_message_id: prior.id,
        };
        Arc::make_mut(&mut fixture.state.interrupted_turns).push(previous_interruption);
        let before_compactions = fixture
            .state
            .committed_history(fixture.thread, fixture.turn)
            .1;
        let mut replacement = vec![prior, CanonicalMessage::text(MessageRole::User, "next")];
        let replacement_ptr = replacement.as_ptr();
        let parts_ptr = replacement[1].parts.as_ptr();
        let report = compacted.then(|| {
            let mut report = crate::domain::HistoryCompactionReport::unchanged(2, None);
            report.changed = true;
            report
        });
        let record = fixture.record(JournalEntry::HistoryMutated(HistoryMutated {
            previous_revision: fixture.state.history_revision(),
            new_revision: fixture.state.history_revision() + 1,
            mutation: HistoryMutationKind::Replace,
            messages: std::mem::take(&mut replacement),
            compaction: report,
            tool_results: Vec::new(),
        }));
        let completion =
            fixture.completion(ToolResult::ok("first".into(), "do not reinsert"), false);
        let mut stock = fixture.state.clone();
        let mut owned = fixture.state;
        let old_history = Arc::downgrade(&owned.history);
        let (mut stock_seq, mut owned_seq) = (record.session_seq, record.session_seq);
        stock
            .apply_sequenced(record.session_id, &record, &mut stock_seq)
            .unwrap();
        let mut observed = false;
        owned
            .apply_sequenced_for_read(record.session_id, record, &mut owned_seq, |original| {
                let JournalEntry::HistoryMutated(mutation) = &original.entry else {
                    panic!("expected replacement");
                };
                assert_eq!(mutation.messages.as_ptr(), replacement_ptr);
                assert!(
                    old_history.upgrade().is_none(),
                    "obsolete history must not reach staging"
                );
                observed = true;
            })
            .unwrap();
        assert!(observed);
        assert_eq!(owned_seq, stock_seq);
        assert_eq!(owned.capture_owner, None);
        assert!(!owned.capture.contains_call("first"));
        assert_eq!(owned.history().as_ptr(), replacement_ptr);
        assert_eq!(owned.history()[1].parts.as_ptr(), parts_ptr);
        assert_eq!(owned.history(), stock.history());
        assert_eq!(owned.interrupted_turns(), stock.interrupted_turns());
        assert_eq!(owned.interrupted_turns().len(), usize::from(!compacted));
        assert_eq!(
            owned.committed_history(fixture.thread, fixture.turn).1,
            before_compactions + usize::from(compacted)
        );
        stock.apply(&completion).unwrap();
        owned.apply(&completion).unwrap();
        assert_eq!(owned.history_revision(), stock.history_revision());
        assert_eq!(
            owned.history().len(),
            2,
            "replace detached the old pending capture"
        );
        assert_eq!(owned.history(), stock.history());
    }
}

#[test]
fn owned_replacement_rejects_invalid_compaction_before_active_collisions() {
    for changed in [false, true] {
        let fixture = Fixture::new();
        let same = fixture.state.history[0].clone();
        let mut report = crate::domain::HistoryCompactionReport::unchanged(2, None);
        report.changed = changed;
        let record = fixture.record(JournalEntry::HistoryMutated(HistoryMutated {
            previous_revision: fixture.state.history_revision(),
            new_revision: fixture.state.history_revision() + 1,
            mutation: HistoryMutationKind::Replace,
            messages: vec![same.clone(), same],
            compaction: Some(report),
            tool_results: Vec::new(),
        }));
        let (mut stock, mut owned) = (fixture.state.clone(), fixture.state);
        let (mut stock_seq, mut owned_seq) = (record.session_seq, record.session_seq);
        let error = stock
            .apply_sequenced(record.session_id, &record, &mut stock_seq)
            .unwrap_err();
        assert!(error.to_string().contains(if changed {
            "duplicate message id"
        } else {
            "changed=true"
        }));
        let actual = owned
            .apply_sequenced_for_read(record.session_id, record, &mut owned_seq, |_| {
                panic!("a rejected replacement cannot be staged");
            })
            .unwrap_err();
        assert_eq!(error.to_string(), actual.to_string());
        assert_eq!(owned_seq, stock_seq);
    }
}

#[test]
fn restored_tool_call_map_preserves_legacy_duplicate_and_invalid_input_behavior() {
    let mut pending = ToolLifecycle::default();
    pending.call = Some(ToolCall::new("same", "search", json!({"query":"page"})).into());
    let mut completed = pending.clone();
    completed.completed = true;
    let pending = serde_json::to_string(&pending).unwrap();
    let completed = serde_json::to_string(&completed).unwrap();
    for wire in [
        format!(r#"{{"same":{pending},"same":{completed}}}"#),
        format!(r#"{{"same":{completed},"same":{pending}}}"#),
        format!(r#"{{"same":null,"same":{pending}}}"#),
        "[]".to_owned(),
    ] {
        let old = serde_json::from_str::<IndexMap<CallId, ToolLifecycle>>(&wire).map(|calls| {
            calls
                .into_iter()
                .map(|(id, mut lifecycle)| {
                    if lifecycle.completed {
                        lifecycle.complete();
                    }
                    (id, Arc::new(lifecycle))
                })
                .collect::<IndexMap<CallId, Arc<ToolLifecycle>>>()
        });
        let new = restore_tool_calls(&mut serde_json::Deserializer::from_str(&wire));
        assert_eq!(
            new.map(|calls| serde_json::to_value(calls).unwrap())
                .map_err(|error| error.to_string()),
            old.map(|calls| serde_json::to_value(calls).unwrap())
                .map_err(|error| error.to_string())
        );
    }
}
