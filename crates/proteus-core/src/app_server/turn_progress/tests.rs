use serde_json::json;

use super::*;
use crate::domain::{
    EventContext, SteeringDeliveryKind, ThreadId, ToolResult, new_session_id, new_thread_id,
    new_turn_id,
};

fn envelope(thread_id: ThreadId, event: Event) -> EventEnvelope {
    EventEnvelope::new(
        EventContext::new(new_session_id(), thread_id, Some(new_turn_id())),
        1,
        event,
    )
}

fn root_thread_id() -> ThreadId {
    ThreadId::parse_str("00000000-0000-0000-0000-000000000001").expect("root thread id")
}

fn child_thread_id() -> ThreadId {
    ThreadId::parse_str("00000000-0000-0000-0000-000000000002").expect("child thread id")
}

fn apply(progress: &mut TurnProgress, event: Event) {
    progress.apply(&envelope(root_thread_id(), event));
}

fn delta_at(message_id: u128, offset: usize, text: &str) -> Event {
    Event::AssistantTextDelta {
        offset,
        message_id: uuid::Uuid::from_u128(message_id),
        phase: None,
        text: text.to_owned(),
    }
}

fn delta_for(message_id: u128, text: &str) -> Event {
    delta_at(message_id, 0, text)
}

fn delta(text: &str) -> Event {
    delta_for(1, text)
}

#[test]
fn finished_turn_keeps_ordinary_row_storage_but_releases_an_outlier() {
    let limit = MAX_IDLE_TURN_ROW_BYTES / size_of::<AppTranscriptMessage>();
    for capacity in [0, 4, limit, limit + 1] {
        let mut progress = TurnProgress {
            messages: Vec::with_capacity(capacity),
            ..Default::default()
        };
        if capacity != 0 {
            apply(&mut progress, delta("row"));
        }
        let before = progress.messages.capacity();
        progress.finish_started_turn();
        assert!(progress.messages.is_empty());
        assert_eq!(
            progress.messages.capacity(),
            if before > limit { 0 } else { before }
        );
    }
}

#[test]
fn compaction_progress_only_shows_changes_in_the_active_root_turn() {
    let mut progress = TurnProgress::default();
    let session = new_session_id();
    let root = root_thread_id();
    let turn = new_turn_id();
    let next_turn = new_turn_id();
    let envelope = |thread, turn, seq, event| {
        let mut item = EventEnvelope::new(EventContext::new(session, thread, turn), seq, event);
        item.timestamp_ms = i64::try_from(seq).unwrap();
        item
    };
    let start = |turn, seq| {
        envelope(
            root,
            Some(turn),
            seq,
            Event::TurnStarted {
                session_id: session,
                thread_id: root,
                turn_id: turn,
            },
        )
    };
    let report = |changed| {
        let mut report =
            crate::domain::HistoryCompactionReport::unchanged(4, Some("manual".into()));
        report.changed = changed;
        Event::HistoryCompactionCompleted { report }
    };

    progress.apply(&envelope(root, Some(turn), 1, report(true)));
    assert!(progress.snapshot().is_empty());
    progress.apply(&start(turn, 2));
    progress.apply(&envelope(root, Some(turn), 3, report(false)));
    progress.apply(&envelope(child_thread_id(), Some(turn), 4, report(true)));
    progress.apply(&envelope(root, None, 5, report(true)));
    assert!(progress.snapshot().is_empty());
    progress.apply(&envelope(root, Some(turn), 6, report(true)));
    let rows = progress.snapshot();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].role, "system");
    assert_eq!(rows[0].text, "Контекст сжат");
    assert_eq!(rows[0].timestamp_ms, Some(6));
    let mut explicit = crate::domain::HistoryCompactionReport::unchanged(4, None);
    explicit.changed = true;
    explicit.metadata = serde_json::json!({"checkpoint":"opaque"});
    explicit.summary = Some("Сводка\n  • готово".into());
    progress.apply(&envelope(
        root,
        Some(turn),
        7,
        Event::HistoryCompactionCompleted { report: explicit },
    ));
    let rows = progress.snapshot();
    assert_eq!(
        rows[1].text,
        "Контекст автоматически сжат\nСводка\n  • готово"
    );

    progress.apply(&start(next_turn, 7));
    progress.apply(&envelope(root, Some(turn), 8, report(true)));
    assert!(progress.snapshot().is_empty());
    progress.apply(&envelope(root, Some(next_turn), 9, report(true)));
    assert_eq!(progress.snapshot().len(), 1);
    progress.finish_started_turn();
    assert_eq!(progress.thread_id(), Some(root));

    progress.apply(&envelope(root, Some(next_turn), 10, report(true)));
    assert!(progress.snapshot().is_empty());
}

#[test]
fn session_binding_updates_only_the_exact_existing_child_row() {
    let mut progress = TurnProgress::default();
    let child = child_thread_id();
    let other = new_thread_id();
    for id in [child, other] {
        apply(
            &mut progress,
            Event::SubagentStarted {
                role: "helper".into(),
                description: None,
                child_thread_id: id,
            },
        );
    }
    assert!(
        progress.messages.iter().all(|message| message
            .subagent
            .as_ref()
            .unwrap()
            .session
            .is_none())
    );
    let session_id = new_session_id();
    let session_dir = std::path::PathBuf::from("/sessions/exact-child");
    apply(
        &mut progress,
        Event::SubagentSessionBound {
            child_thread_id: child,
            session_id,
            session_dir: session_dir.clone(),
        },
    );
    assert_eq!(progress.messages.len(), 2);
    assert_eq!(
        progress.messages[0]
            .subagent
            .as_ref()
            .unwrap()
            .session
            .as_ref()
            .unwrap(),
        &proteus_contracts::app_protocol::AppSubagentSession {
            session_id,
            session_dir
        }
    );
    assert!(
        progress.messages[1]
            .subagent
            .as_ref()
            .unwrap()
            .session
            .is_none()
    );
}

#[test]
fn root_child_cards_follow_reasoning_insert_and_remove_and_turn_reset() {
    let mut progress = TurnProgress::default();
    let root = root_thread_id();
    let child = child_thread_id();
    let sibling = new_thread_id();
    let start = || Event::TurnStarted {
        session_id: new_session_id(),
        thread_id: root,
        turn_id: new_turn_id(),
    };
    apply(&mut progress, start());
    apply(&mut progress, delta_for(42, "answer before child cards"));
    let spawn = |thread| Event::SubagentStarted {
        role: "inline".into(),
        description: None,
        child_thread_id: thread,
    };
    let tool_request = || Event::ToolCallRequested {
        parent_call_id: None,
        call: ToolCall::new("same", "read_file", json!({})),
    };
    let finish = |output: &str| Event::ToolFinished {
        result: ToolResult::ok("same".to_owned(), output),
    };
    for thread in [child, sibling, child] {
        apply(&mut progress, spawn(thread));
        progress.apply(&envelope(thread, tool_request()));
    }
    let reasoning = |text: &str| Event::AssistantReasoningMessageCompleted {
        message_id: uuid::Uuid::from_u128(42),
        text: text.to_owned(),
    };
    apply(&mut progress, reasoning("late reasoning"));
    assert_eq!(progress.snapshot()[0].role, "reasoning");
    let session_id = new_session_id();
    apply(
        &mut progress,
        Event::SubagentSessionBound {
            child_thread_id: child,
            session_id,
            session_dir: "/sessions/sparse-child".into(),
        },
    );
    progress.apply(&envelope(child, finish("latest child only")));
    apply(&mut progress, reasoning(""));
    let rows = progress.snapshot();
    assert_eq!(rows.len(), 4);
    for (position, result, expected_session) in [
        (1, None, Some(session_id)),
        (2, None, None),
        (3, Some("latest child only"), Some(session_id)),
    ] {
        let card = rows[position].subagent.as_ref().unwrap();
        assert_eq!(card.tools[0].result.as_deref(), result);
        assert_eq!(
            card.session.as_ref().map(|bound| bound.session_id),
            expected_session
        );
    }
    progress.apply(&envelope(sibling, finish("still follows the shifted row")));
    let rows = progress.take_completed_rows();
    assert_eq!(
        rows[2].subagent.as_ref().unwrap().tools[0]
            .result
            .as_deref(),
        Some("still follows the shifted row")
    );
    apply(&mut progress, start());
    apply(&mut progress, tool_request());
    progress.apply(&envelope(child, finish("old child")));
    assert_eq!(progress.snapshot()[0].tool.as_ref().unwrap().result, None);
    apply(&mut progress, finish("root"));
    assert_eq!(
        progress.snapshot()[0]
            .tool
            .as_ref()
            .unwrap()
            .result
            .as_deref(),
        Some("root")
    );
}

#[test]
fn accumulates_text_segments_around_tool_calls() {
    let mut progress = TurnProgress::default();
    apply(&mut progress, delta("Сначала "));
    apply(
        &mut progress,
        delta_at(1, "Сначала ".len(), "посмотрю файл."),
    );
    apply(
        &mut progress,
        Event::ToolCallRequested {
            parent_call_id: None,
            call: ToolCall::new("call-1", "read_file", json!({ "path": "src/lib.rs" })),
        },
    );
    apply(
        &mut progress,
        Event::ToolCallResolved {
            call: ToolCall::new("call-1", "read_file", json!({ "path": "src/effective.rs" })),
        },
    );
    apply(
        &mut progress,
        Event::ToolFinished {
            result: ToolResult::ok("call-1".to_owned(), "contents"),
        },
    );
    apply(&mut progress, delta_for(2, "Теперь answer."));

    let snapshot = progress.snapshot();
    assert_eq!(snapshot.len(), 3);
    assert_eq!(snapshot[0].text, "Сначала посмотрю файл.");
    assert!(!snapshot[0].streaming);
    let tool = snapshot[1].tool.as_ref().expect("tool entry");
    assert_eq!(tool.status, "done");
    assert_eq!(tool.result.as_deref(), Some("contents"));
    assert_eq!(tool.args["path"], "src/lib.rs");
    assert_eq!(
        tool.effective_args.as_ref().unwrap()["path"],
        "src/effective.rs"
    );
    // Последний текстовый сегмент — живой, клиент достримит в него.
    assert_eq!(snapshot[2].text, "Теперь answer.");
    assert!(snapshot[2].streaming);
}

#[test]
fn trailing_tool_is_not_marked_streaming() {
    let mut progress = TurnProgress::default();
    apply(&mut progress, delta("Запускаю."));
    apply(
        &mut progress,
        Event::ToolCallRequested {
            parent_call_id: None,
            call: ToolCall::new("call-1", "shell", json!({})),
        },
    );

    let snapshot = progress.snapshot();
    assert_eq!(snapshot.len(), 2);
    assert!(!snapshot[1].streaming);
    assert_eq!(
        snapshot[1].tool.as_ref().map(|tool| tool.status.as_str()),
        Some("running")
    );
}

#[test]
fn child_thread_text_deltas_do_not_pollute_parent_progress() {
    let mut progress = TurnProgress::default();
    apply(
        &mut progress,
        Event::TurnStarted {
            session_id: new_session_id(),
            thread_id: root_thread_id(),
            turn_id: new_turn_id(),
        },
    );
    apply(&mut progress, delta("родительский текст"));
    // Стрим дочернего цикла под child thread не должен доклеиваться к
    // родительскому сегменту (и не должен создавать свой).
    progress.apply(&envelope(
        child_thread_id(),
        Event::AssistantTextDelta {
            offset: 0,
            message_id: proteus_contracts::domain::new_message_id(),
            phase: None,
            text: "детский стрим".to_owned(),
        },
    ));

    let snapshot = progress.snapshot();
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].text, "родительский текст");
}

#[test]
fn turn_boundaries_clear_progress() {
    let mut progress = TurnProgress::default();
    apply(&mut progress, delta("старый ход"));
    apply(
        &mut progress,
        Event::TurnStarted {
            session_id: new_session_id(),
            thread_id: new_thread_id(),
            turn_id: new_turn_id(),
        },
    );
    assert!(progress.snapshot().is_empty());

    apply(&mut progress, delta("новый ход"));
    apply(
        &mut progress,
        Event::Error {
            message: "boom".to_owned(),
        },
    );
    assert_eq!(
        progress.snapshot()[0].text,
        "новый ход",
        "runtime error alone is not durable settlement"
    );
    progress.finish_parent_turn();
    assert!(progress.snapshot().is_empty());
}

#[test]
fn snapshots_subagent_card_and_nested_child_tools() {
    let mut progress = TurnProgress::default();
    let child_thread_id = child_thread_id();

    apply(
        &mut progress,
        Event::SubagentStarted {
            role: "reviewer".to_owned(),
            description: Some("check patch".to_owned()),
            child_thread_id,
        },
    );
    progress.apply(&envelope(
        child_thread_id,
        Event::ToolCallRequested {
            parent_call_id: None,
            call: ToolCall::new("call-child", "read_file", json!({ "path": "src/lib.rs" })),
        },
    ));
    progress.apply(&envelope(
        child_thread_id,
        Event::ToolFinished {
            result: ToolResult::ok("call-child".to_owned(), "contents"),
        },
    ));
    apply(
        &mut progress,
        Event::SubagentFinished {
            role: "reviewer".to_owned(),
            status: "completed".to_owned(),
            iterations: 2,
            child_thread_id,
        },
    );

    let snapshot = progress.snapshot();
    assert_eq!(snapshot.len(), 1);
    assert!(!snapshot[0].streaming);
    assert!(snapshot[0].tool.is_none());
    let subagent = snapshot[0].subagent.as_ref().expect("subagent");
    assert_eq!(subagent.role, "reviewer");
    assert_eq!(subagent.description.as_deref(), Some("check patch"));
    assert_eq!(subagent.child_thread_id, child_thread_id.to_string());
    assert_eq!(subagent.status, "completed");
    assert_eq!(subagent.iterations, Some(2));
    assert_eq!(subagent.tools.len(), 1);
    assert_eq!(subagent.tools[0].call_id, "call-child");
    assert_eq!(subagent.tools[0].status, "done");
    assert_eq!(subagent.tools[0].result.as_deref(), Some("contents"));

    let long_result = "a".repeat(MAX_SUBAGENT_TOOL_RESULT_BYTES - 1) + &"я".repeat(100_000);
    progress.apply(&envelope(
        child_thread_id,
        Event::ToolFinished {
            result: ToolResult::ok("call-child".to_owned(), long_result.clone()),
        },
    ));
    // Inspect the retained string, not snapshot()'s length-sized clone.
    let retained = progress.messages[0].subagent.as_ref().unwrap().tools[0]
        .result
        .as_ref()
        .unwrap();
    assert_eq!(retained, &long_result[..MAX_SUBAGENT_TOOL_RESULT_BYTES - 1]);
    assert!(retained.capacity() < long_result.len());
}

#[test]
fn tool_finish_borrows_direct_text_before_truncating_at_a_scalar_boundary() {
    let call_id = "bounded-preview";
    let error_prefix = "e".repeat(MAX_SUBAGENT_TOOL_RESULT_BYTES - 1);
    let output_prefix = "o".repeat(MAX_SUBAGENT_TOOL_RESULT_BYTES - 2);
    let tail = "z".repeat(256 * 1024);
    let output = format!("{output_prefix}🦀{tail}");
    let content = vec![crate::domain::ToolContent::Text {
        text: "structured fallback".to_owned(),
    }];
    for (error, output, expected) in [
        (
            Some(format!("{error_prefix}🦀{tail}")),
            output.clone(),
            error_prefix.as_str(),
        ),
        (Some(String::new()), output.clone(), output_prefix.as_str()),
        (Some(" ".to_owned()), output, " "),
    ] {
        let result = ToolResult::new(
            call_id.to_owned(),
            false,
            output,
            content.clone(),
            error,
            serde_json::Value::Null,
        );
        let source = result
            .error
            .as_deref()
            .filter(|text| !text.is_empty())
            .unwrap_or(&result.output);
        let text = tool_result_text(&result);
        assert!(matches!(&text, Cow::Borrowed(_)));
        assert_eq!(text.as_ptr(), source.as_ptr());
        assert_eq!(
            truncate_utf8(&result.text_or_status(), MAX_SUBAGENT_TOOL_RESULT_BYTES),
            expected,
        );
        drop(text);

        let mut progress = TurnProgress::default();
        apply(
            &mut progress,
            Event::ToolCallRequested {
                parent_call_id: None,
                call: ToolCall::new(call_id, "synthetic", json!({})),
            },
        );
        apply(&mut progress, Event::ToolFinished { result });
        let tool = progress.messages[0].tool.as_ref().unwrap();
        assert_eq!(tool.status, "failed");
        assert_eq!(tool.result.as_deref(), Some(expected));
    }
    let structured = ToolResult::ok(call_id.to_owned(), "").with_content(content);
    assert_eq!(
        tool_result_text(&structured).as_ref(),
        structured.text_or_status(),
    );
}

#[test]
fn tool_finish_bounds_structured_json_without_splitting_utf8() {
    let call_id = "bounded-structured-preview";
    // The leading quote and the ASCII prefix leave two bytes for the crab.
    let text = "a".repeat(MAX_SUBAGENT_TOOL_RESULT_BYTES - 3);
    let result = ToolResult::ok(call_id.to_owned(), "").with_content(vec![
        crate::domain::ToolContent::Json {
            value: json!(format!("{text}🦀\n{}", "b".repeat(256 * 1024))),
        },
        crate::domain::ToolContent::Text {
            text: "unretained tail".to_owned(),
        },
    ]);
    let expected = format!("\"{text}");
    assert_eq!(
        truncate_utf8(&result.text_or_status(), MAX_SUBAGENT_TOOL_RESULT_BYTES),
        expected,
    );

    let mut progress = TurnProgress::default();
    apply(
        &mut progress,
        Event::ToolCallRequested {
            parent_call_id: None,
            call: ToolCall::new(call_id, "synthetic", json!({})),
        },
    );
    apply(&mut progress, Event::ToolFinished { result });
    let tool = progress.messages[0].tool.as_ref().unwrap();
    assert_eq!(tool.result.as_deref(), Some(expected.as_str()));
}

#[test]
fn preview_prefix_respects_utf8_byte_boundaries() {
    for (text, limit, expected) in [
        ("", 0, ""),
        ("я😀z", 0, ""),
        ("я😀z", 1, ""),
        ("я😀z", 2, "я"),
        ("я😀z", 5, "я"),
        ("я😀z", 6, "я😀"),
        ("я😀z", 7, "я😀z"),
        ("я😀z", 8, "я😀z"),
    ] {
        assert_eq!(truncate_utf8(text, limit), expected);
    }
}

#[test]
fn compact_tool_json_keeps_the_escaped_prefix_or_the_original_value() {
    for value in [
        json!(""),
        json!("\0\u{1f}"),
        json!("я😀\n\""),
        json!({"nested": [null, "я😀\n\""]}),
    ] {
        let encoded = value.to_string();
        for limit in 0..=encoded.len() + 1 {
            let expected = if limit < encoded.len() {
                json!({"truncated": true, "preview": truncate_utf8(&encoded, limit)})
            } else {
                value.clone()
            };
            assert_eq!(compact_json(&value, limit), expected, "limit={limit}");
        }
    }
}

#[test]
fn only_background_cards_preview_large_resolved_arguments() {
    let large = json!({"body": "я".repeat(MAX_BACKGROUND_TOOL_JSON_BYTES / 2)});
    let small = json!({"body": "edited"});
    let preview = json!({
        "truncated": true,
        "preview": truncate_utf8(&large.to_string(), MAX_BACKGROUND_TOOL_JSON_BYTES),
    });
    for parent in ["task", "spawn_agent"] {
        let mut progress = TurnProgress::default();
        let request = |id, name| Event::ToolCallRequested {
            parent_call_id: None,
            call: ToolCall::new(id, name, json!({})),
        };
        apply(&mut progress, request("parent", parent));
        apply(
            &mut progress,
            Event::ToolCallResolved {
                call: ToolCall::new("parent", parent, large.clone()),
            },
        );
        let child = child_thread_id();
        apply(
            &mut progress,
            Event::SubagentStarted {
                role: "explore".into(),
                description: None,
                child_thread_id: child,
            },
        );
        for (id, args) in [("small", &small), ("large", &large)] {
            progress.apply(&envelope(child, request(id, "write_file")));
            progress.apply(&envelope(
                child,
                Event::ToolCallResolved {
                    call: ToolCall::new(id, "write_file", args.clone()),
                },
            ));
        }
        let rows = progress.snapshot();
        let root = rows[0].tool.as_ref().unwrap();
        let tools = &rows[1].subagent.as_ref().unwrap().tools;
        assert_eq!(root.effective_args.as_ref(), Some(&large));
        assert_eq!(tools[0].effective_args.as_ref(), Some(&small));
        assert_eq!(tools[1].args, json!({}));
        let expected = if parent == "spawn_agent" {
            &preview
        } else {
            &large
        };
        assert_eq!(tools[1].effective_args.as_ref(), Some(expected));
    }
}

#[test]
fn collaboration_subagent_survives_parent_turn_and_keeps_late_tools_nested() {
    let mut progress = TurnProgress::default();
    let child_thread_id = child_thread_id();

    apply(
        &mut progress,
        Event::ToolCallRequested {
            parent_call_id: None,
            call: ToolCall::new(
                "spawn-1",
                "spawn_agent",
                json!({
                    "task_name": "scan",
                    "message": "inspect",
                    "agent_type": "explore"
                }),
            ),
        },
    );
    apply(
        &mut progress,
        Event::SubagentStarted {
            role: "explore".to_owned(),
            description: Some("scan".to_owned()),
            child_thread_id,
        },
    );
    apply(
        &mut progress,
        Event::ToolFinished {
            result: ToolResult::ok("spawn-1".to_owned(), "started"),
        },
    );
    apply(
        &mut progress,
        Event::TurnFinished {
            output: crate::domain::AgentOutput::text("spawned"),
        },
    );
    progress.finish_parent_turn();

    progress.apply(&envelope(
        child_thread_id,
        Event::ToolCallRequested {
            parent_call_id: None,
            call: ToolCall::new("child-1", "read_file", json!({ "path": "src/lib.rs" })),
        },
    ));
    let effective =
        json!({"path": "src/effective.rs", "text": "λ\n".repeat(MAX_BACKGROUND_TOOL_JSON_BYTES)});
    let encoded = effective.to_string();
    let expected = json!({
        "truncated": true,
        "preview": truncate_utf8(&encoded, MAX_BACKGROUND_TOOL_JSON_BYTES),
    });
    assert!(
        progress.snapshot()[0].subagent.as_ref().unwrap().tools[0]
            .effective_args
            .is_none()
    );
    let short = json!({"path": "src/resolved.rs"});
    for (args, projected) in [
        (short.clone(), short),
        (serde_json::Value::Null, serde_json::Value::Null),
        (effective, expected.clone()),
    ] {
        let event = envelope(
            child_thread_id,
            Event::ToolCallResolved {
                call: ToolCall::new("child-1", "read_file", args.clone()),
            },
        );
        progress.apply(&event);
        let Event::ToolCallResolved { call } = &event.event else {
            unreachable!()
        };
        assert_eq!(call.args, args);
        let snapshot = progress.snapshot();
        assert_eq!(
            snapshot[0].subagent.as_ref().unwrap().tools[0]
                .effective_args
                .as_ref(),
            Some(&projected)
        );
    }
    progress.apply(&envelope(
        child_thread_id,
        Event::ToolFinished {
            result: ToolResult::ok("child-1".to_owned(), "contents"),
        },
    ));

    let snapshot = progress.snapshot();
    assert_eq!(
        snapshot.len(),
        1,
        "late child tool must not become flat progress"
    );
    let subagent = snapshot[0].subagent.as_ref().expect("background subagent");
    assert_eq!(subagent.status, "running");
    assert_eq!(subagent.tools.len(), 1);
    assert_eq!(subagent.tools[0].status, "done");
    assert_eq!(subagent.tools[0].effective_args.as_ref(), Some(&expected));

    apply(
        &mut progress,
        Event::TurnStarted {
            session_id: new_session_id(),
            thread_id: root_thread_id(),
            turn_id: new_turn_id(),
        },
    );
    apply(&mut progress, delta("new parent turn"));
    let snapshot = progress.snapshot();
    assert_eq!(snapshot.len(), 2, "next turn retains card");
    assert!(
        snapshot[0].streaming,
        "background card must not hide stream tail"
    );
    assert!(snapshot[1].subagent.is_some());

    apply(
        &mut progress,
        Event::SubagentFinished {
            role: "explore".to_owned(),
            status: "completed".to_owned(),
            iterations: 2,
            child_thread_id,
        },
    );
    let snapshot = progress.snapshot();
    assert_eq!(
        snapshot[1]
            .subagent
            .as_ref()
            .map(|subagent| subagent.status.as_str()),
        Some("completed")
    );
}

#[test]
fn collaboration_followup_owns_a_background_card() {
    let mut progress = TurnProgress::default();
    let child_thread_id = child_thread_id();

    apply(
        &mut progress,
        Event::ToolCallRequested {
            parent_call_id: None,
            call: ToolCall::new(
                "followup-1",
                "followup_task",
                json!({ "target": "/root/scan", "message": "continue" }),
            ),
        },
    );
    apply(
        &mut progress,
        Event::SubagentStarted {
            role: "explore".to_owned(),
            description: Some("scan".to_owned()),
            child_thread_id,
        },
    );
    apply(
        &mut progress,
        Event::ToolFinished {
            result: ToolResult::ok("followup-1".to_owned(), "resumed"),
        },
    );
    apply(
        &mut progress,
        Event::TurnFinished {
            output: crate::domain::AgentOutput::text("follow-up started"),
        },
    );
    progress.finish_parent_turn();
    progress.apply(&envelope(
        child_thread_id,
        Event::ToolCallRequested {
            parent_call_id: None,
            call: ToolCall::new("child-late", "grep", json!({ "pattern": "mailbox" })),
        },
    ));

    let snapshot = progress.snapshot();
    assert_eq!(snapshot.len(), 1);
    let subagent = snapshot[0].subagent.as_ref().expect("follow-up child");
    assert_eq!(subagent.status, "running");
    assert_eq!(subagent.tools.len(), 1);
    assert_eq!(subagent.tools[0].call_id, "child-late");
}

#[test]
fn steering_user_message_splits_assistant_stream_segments() {
    let mut progress = TurnProgress::default();
    apply(
        &mut progress,
        Event::TurnStarted {
            session_id: new_session_id(),
            thread_id: root_thread_id(),
            turn_id: new_turn_id(),
        },
    );
    apply(&mut progress, delta("before steering"));
    apply(
        &mut progress,
        Event::SteeringDelivered {
            message_id: crate::domain::new_message_id(),
            text: "change direction".to_owned(),
            images: vec![crate::domain::ImageRef {
                id: "queued-image".to_owned(),
                name: "queued.png".to_owned(),
                mime_type: "image/png".to_owned(),
                path: "images/queued.png".into(),
            }],
            kind: SteeringDeliveryKind::Steering,
            queued_count: 0,
        },
    );
    apply(&mut progress, delta_for(2, "after steering"));

    let snapshot = progress.snapshot();
    assert_eq!(snapshot.len(), 3);
    assert_eq!(snapshot[0].role, "assistant");
    assert_eq!(snapshot[0].text, "before steering");
    assert_eq!(snapshot[1].role, "user");
    assert_eq!(snapshot[1].text, "change direction");
    assert_eq!(snapshot[1].images[0].id, "queued-image");
    assert!(snapshot[1].message_id.is_some());
    assert_eq!(snapshot[2].role, "assistant");
    assert_eq!(snapshot[2].text, "after steering");
    assert!(snapshot[2].streaming);
}

#[test]
fn followup_images_are_visible_after_turn_started_before_settlement() {
    let mut progress = TurnProgress::default();
    let turn_id = new_turn_id();
    let message_id = crate::domain::new_message_id();
    apply(
        &mut progress,
        Event::TurnStarted {
            session_id: new_session_id(),
            thread_id: root_thread_id(),
            turn_id,
        },
    );
    apply(
        &mut progress,
        Event::SteeringDelivered {
            message_id,
            text: String::new(),
            kind: SteeringDeliveryKind::FollowUp,
            queued_count: 0,
            images: vec![crate::domain::ImageRef {
                id: "followup-image".into(),
                name: "followup.png".into(),
                mime_type: "image/png".into(),
                path: "images/followup.png".into(),
            }],
        },
    );
    let snapshot = progress.snapshot();
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].message_id, Some(message_id));
    assert_eq!(snapshot[0].images[0].id, "followup-image");
}

#[test]
fn creation_dates_do_not_follow_text_deltas_completion_or_tool_finish() {
    let mut progress = TurnProgress::default();
    let events = [
        delta("first"),
        delta_at(1, "first".len(), " second"),
        Event::AssistantMessageCompleted {
            message_id: uuid::Uuid::from_u128(1),
            phase: None,
            text: "complete".into(),
        },
        Event::ToolCallRequested {
            parent_call_id: None,
            call: ToolCall::new("dated", "probe", json!({})),
        },
        Event::ToolFinished {
            result: ToolResult::ok("dated".into(), "done"),
        },
    ];
    for (index, event) in events.into_iter().enumerate() {
        let mut item = envelope(root_thread_id(), event);
        item.timestamp_ms = 10 + index as i64;
        progress.apply(&item);
    }
    let rows = progress.snapshot();
    assert_eq!(rows[0].timestamp_ms, Some(10));
    assert_eq!(rows[0].text, "complete");
    assert_eq!(rows[1].timestamp_ms, Some(13));
    assert_eq!(rows[1].tool.as_ref().unwrap().status, "done");
}

#[test]
fn terminal_button_is_bound_before_tool_result_and_survives_final_metadata() {
    let mut progress = TurnProgress::default();
    let call =
        crate::domain::ToolCall::new("terminal-call", "exec_command", json!({"cmd":"synthetic"}));
    apply(
        &mut progress,
        Event::ToolCallRequested {
            call: call.clone(),
            parent_call_id: None,
        },
    );
    let terminal = crate::contracts::ToolTerminalRef {
        id: uuid::Uuid::new_v4(),
        title: "synthetic".into(),
        tty: true,
    };
    apply(
        &mut progress,
        Event::ToolTerminalBound {
            call_id: call.id.clone(),
            terminal: terminal.clone(),
        },
    );
    assert_eq!(
        progress.messages[0]
            .tool
            .as_ref()
            .unwrap()
            .terminal
            .as_ref(),
        Some(&terminal)
    );
    let mut result = ToolResult::ok(call.id, "finished");
    result.metadata = json!({"tool_terminal":terminal});
    apply(&mut progress, Event::ToolFinished { result });
    let tool = progress.messages[0].tool.as_ref().unwrap();
    assert_eq!(tool.status, "done");
    assert_eq!(tool.terminal, Some(terminal));
}

#[path = "tests/reasoning.rs"]
mod reasoning;
mod usage;

#[test]
fn live_history_routes_same_tool_call_id_to_its_owning_thread() {
    let root = root_thread_id();
    let child = child_thread_id();
    for order in [[root, child], [child, root]] {
        let mut progress = TurnProgress::default();
        apply(
            &mut progress,
            Event::TurnStarted {
                session_id: new_session_id(),
                thread_id: root,
                turn_id: new_turn_id(),
            },
        );
        let request = |name| Event::ToolCallRequested {
            parent_call_id: None,
            call: ToolCall::new("same", name, json!({})),
        };
        apply(&mut progress, request("root_read"));
        apply(
            &mut progress,
            Event::SubagentStarted {
                role: "reviewer".into(),
                description: None,
                child_thread_id: child,
            },
        );
        progress.apply(&envelope(child, request("child_read")));
        apply(
            &mut progress,
            Event::ToolCallResolved {
                call: ToolCall::new("same", "root_read", json!({"owner": "root"})),
            },
        );
        for thread in order {
            let value = if thread == root { "root" } else { "child" };
            progress.apply(&envelope(
                thread,
                Event::ToolFinished {
                    result: ToolResult::ok("same".to_owned(), value),
                },
            ));
        }
        let rows = progress.snapshot();
        let root_row = rows[0].tool.as_ref().unwrap();
        let child_row = &rows[1].subagent.as_ref().unwrap().tools[0];
        assert_eq!(root_row.result.as_deref(), Some("root"));
        assert_eq!(child_row.result.as_deref(), Some("child"));
        assert_eq!(root_row.effective_args, Some(json!({"owner": "root"})));
        assert_eq!(child_row.effective_args, None);
    }
}

#[test]
fn long_turn_preserves_text_indexes_across_reasoning_insert_remove_and_next_turn() {
    let mut progress = TurnProgress::default();
    let ids: Vec<_> = (1..=256).map(uuid::Uuid::from_u128).collect();
    for &id in &ids {
        apply(
            &mut progress,
            Event::AssistantMessageCompleted {
                message_id: id,
                phase: None,
                text: "answer".into(),
            },
        );
    }
    assert!(progress.text_slots.is_some());
    let early = ids[50];
    apply(
        &mut progress,
        Event::AssistantReasoningTextDelta {
            message_id: early,
            offset: 0,
            text: "early thought".into(),
        },
    );
    assert_eq!(progress.messages[50].role, "reasoning");
    assert_eq!(progress.messages[51].role, "assistant");
    let later = ids[240];
    apply(
        &mut progress,
        Event::AssistantMessageCompleted {
            message_id: later,
            phase: None,
            text: "later updated".into(),
        },
    );
    assert_eq!(progress.messages[241].text, "later updated");
    apply(
        &mut progress,
        Event::AssistantReasoningMessageCompleted {
            message_id: early,
            text: String::new(),
        },
    );
    assert_eq!(progress.messages[50].role, "assistant");
    assert_eq!(progress.messages[240].text, "later updated");
    progress.finish_started_turn();
    assert!(progress.text_slots.is_none());
    apply(
        &mut progress,
        Event::AssistantMessageCompleted {
            message_id: later,
            phase: None,
            text: "next turn".into(),
        },
    );
    assert_eq!(progress.messages.len(), 1);
    assert_eq!(progress.messages[0].text, "next turn");
}

#[test]
fn delayed_root_tool_feedback_follows_reasoning_inserts_and_latest_duplicate() {
    let mut progress = TurnProgress::default();
    let request = |id, tag| Event::ToolCallRequested {
        call: ToolCall::new(id, "probe", json!({ "tag": tag })),
        parent_call_id: None,
    };
    let resolve = |id, tag| Event::ToolCallResolved {
        call: ToolCall::new(id, "probe", json!({"resolved":tag})),
    };
    apply(&mut progress, delta_for(1, "answer"));
    apply(&mut progress, request("original", 1));
    apply(&mut progress, request("duplicate", 2));
    for index in 2..1_500 {
        apply(&mut progress, delta_for(index, "more"));
    }
    apply(&mut progress, resolve("original", 17));
    apply(&mut progress, request("duplicate", 3));
    apply(
        &mut progress,
        Event::AssistantReasoningTextDelta {
            message_id: uuid::Uuid::from_u128(1),
            offset: 0,
            text: "late thought".into(),
        },
    );
    apply(&mut progress, resolve("duplicate", 19));
    apply(
        &mut progress,
        Event::AssistantReasoningMessageCompleted {
            message_id: uuid::Uuid::from_u128(1),
            text: String::new(),
        },
    );
    for _ in 0..128 {
        apply(&mut progress, resolve("original", 21));
    }
    let cards: Vec<_> = progress
        .messages
        .iter()
        .filter_map(|row| row.tool.as_ref())
        .collect();
    assert_eq!(cards[0].effective_args, Some(json!({"resolved":21})));
    assert_eq!(cards[1].effective_args, None);
    assert_eq!(cards[2].effective_args, Some(json!({"resolved":19})));
    progress.finish_started_turn();
    apply(&mut progress, request("duplicate", 4));
    apply(&mut progress, resolve("duplicate", 22));
    assert_eq!(
        progress.messages[0].tool.as_ref().unwrap().effective_args,
        Some(json!({"resolved":22}))
    );
}

#[test]
fn reasoning_shift_preserves_dense_and_sparse_root_tool_positions() {
    for (rows, cadence, keys) in [(512, 1, 512), (512, 23, 512), (512, 1, 4)] {
        let mut progress = TurnProgress::default();
        let key = |i| format!("call-{}", i % keys);
        for i in 0..rows {
            apply(&mut progress, delta_for(i as u128 + 1, "text"));
            if i % cadence == 0 {
                apply(
                    &mut progress,
                    Event::ToolCallRequested {
                        call: ToolCall::new(key(i), "read_file", json!({"n": i})),
                        parent_call_id: None,
                    },
                );
            }
        }
        apply(
            &mut progress,
            Event::ToolCallResolved {
                call: ToolCall::new(key(0), "read_file", json!({"primed": true})),
            },
        );
        let check = |p: &TurnProgress| {
            let mut expected = std::collections::HashMap::new();
            index_root_tools(&mut expected, &p.messages, 0);
            assert_eq!(p.root_tool_rows.as_ref(), Some(&expected));
        };
        check(&progress);
        for index in [8, rows - 2, 18, rows - 1] {
            let message_id = uuid::Uuid::from_u128(index as u128 + 1);
            apply(
                &mut progress,
                Event::AssistantReasoningTextDelta {
                    message_id,
                    offset: 0,
                    text: "late".into(),
                },
            );
            check(&progress);
            apply(
                &mut progress,
                Event::ToolCallResolved {
                    call: ToolCall::new(key(0), "read_file", json!({"updated": index})),
                },
            );
            let displayed = progress
                .messages
                .iter()
                .rfind(|row| row.tool.as_ref().is_some_and(|tool| tool.call_id == key(0)))
                .unwrap();
            assert_eq!(
                displayed.tool.as_ref().unwrap().effective_args,
                Some(json!({"updated": index}))
            );
            apply(
                &mut progress,
                Event::AssistantReasoningMessageCompleted {
                    message_id,
                    text: String::new(),
                },
            );
            check(&progress);
        }
    }
}

#[test]
fn single_late_stream_clears_without_changing_other_row_flags() {
    let mut progress = TurnProgress::default();
    for id in 1..=2_000 {
        apply(&mut progress, delta_for(id, "chunk"));
        apply(
            &mut progress,
            Event::AssistantMessageCompleted {
                message_id: uuid::Uuid::from_u128(id),
                phase: None,
                text: "done".into(),
            },
        );
    }
    for (suffix, id) in (2_001..=2_064).enumerate() {
        apply(&mut progress, delta_at(1, "done".len() + suffix, "+"));
        assert!(progress.messages[0].streaming);
        apply(&mut progress, delta_for(id, "latest"));
        assert!(!progress.messages[0].streaming);
        assert!(progress.messages.last().unwrap().streaming);
        apply(
            &mut progress,
            Event::AssistantMessageCompleted {
                message_id: uuid::Uuid::from_u128(id),
                phase: None,
                text: "last".into(),
            },
        );
    }
    // Two existing-row deltas can legitimately overlap until a new segment.
    apply(&mut progress, delta_at(1, "done".len() + 64, "+"));
    apply(&mut progress, delta_at(2, "done".len(), "+"));
    assert!(progress.messages[0].streaming && progress.messages[1].streaming);
    apply(&mut progress, delta_for(2_065, "next"));
    assert!(progress.messages[0..2].iter().all(|row| !row.streaming));
    assert!(progress.messages.last().unwrap().streaming);
    assert_eq!(progress.messages[0].text, format!("done{}", "+".repeat(65)));
}

#[test]
fn answer_delta_uses_byte_offsets_without_reopening_on_replay() {
    use crate::model_standard::MessagePhase;

    let mut progress = TurnProgress::default();
    let message_id = uuid::Uuid::from_u128(1);
    let text = |offset, text: &str, phase| Event::AssistantTextDelta {
        message_id,
        offset,
        phase,
        text: text.into(),
    };
    apply(
        &mut progress,
        text(0, "Я🦀", Some(MessagePhase::Commentary)),
    );
    for ignored in [
        delta_at(2, 1, "missing prefix"),
        text(0, "Я🦀", Some(MessagePhase::FinalAnswer)),
        text(1, "not at a UTF-8 boundary", None),
        text(2, "conflicting overlap", None),
        text(7, "past the end", None),
    ] {
        apply(&mut progress, ignored);
    }
    assert_eq!(progress.messages.len(), 1);
    assert_eq!(progress.messages[0].text, "Я🦀");
    assert_eq!(progress.messages[0].phase, Some(MessagePhase::Commentary));
    assert!(progress.messages[0].streaming);

    apply(&mut progress, text("Я".len(), "🦀 дальше", None));
    assert_eq!(progress.messages[0].text, "Я🦀 дальше");

    apply(
        &mut progress,
        Event::AssistantMessageCompleted {
            message_id,
            phase: Some(MessagePhase::FinalAnswer),
            text: "Готово".into(),
        },
    );
    apply(
        &mut progress,
        text(0, "Готово", Some(MessagePhase::Commentary)),
    );
    assert_eq!(progress.messages[0].text, "Готово");
    assert_eq!(progress.messages[0].phase, Some(MessagePhase::FinalAnswer));
    assert!(!progress.messages[0].streaming);
}

#[test]
fn larger_completion_replaces_partial_answer_and_reasoning_in_place() {
    let mut progress = TurnProgress::default();
    let id = uuid::Uuid::from_u128(1);
    let partial = "🦀".repeat(64 * 1024);
    let final_text = format!("\t{} — replacement\n", "Ω".repeat(512 * 1024));
    apply(&mut progress, delta_for(1, &partial));
    apply(
        &mut progress,
        Event::AssistantReasoningTextDelta {
            message_id: id,
            offset: 0,
            text: partial,
        },
    );
    let initial = progress.messages.iter().map(|row| row.text.capacity());
    assert!(initial.into_iter().all(|cap| cap < final_text.len()));
    apply(
        &mut progress,
        Event::AssistantReasoningMessageCompleted {
            message_id: id,
            text: final_text.clone(),
        },
    );
    apply(
        &mut progress,
        Event::AssistantMessageCompleted {
            message_id: id,
            phase: Some(crate::model_standard::MessagePhase::FinalAnswer),
            text: final_text.clone(),
        },
    );
    assert_eq!(progress.messages.len(), 2);
    let [thought, answer] = progress.messages.as_slice() else {
        unreachable!()
    };
    assert_eq!(
        (thought.role.as_str(), answer.role.as_str()),
        ("reasoning", "assistant")
    );
    assert_eq!(
        answer.phase,
        Some(crate::model_standard::MessagePhase::FinalAnswer)
    );
    for row in [thought, answer] {
        assert_eq!(row.message_id, Some(id));
        assert!(!row.streaming);
        assert_eq!(row.text, final_text);
        assert_eq!(row.text.capacity(), final_text.len());
    }
}

#[test]
fn recent_tool_feedback_does_not_index_all_old_cards() {
    let mut progress = TurnProgress::default();
    let request = |id: String| Event::ToolCallRequested {
        call: ToolCall::new(id, "probe", json!({})),
        parent_call_id: None,
    };
    let finish = |id: String, text: &str| Event::ToolFinished {
        result: crate::domain::ToolResult::ok(id, text),
    };
    for batch in 0..64 {
        let ids = [0, 1, 2, 3].map(|offset| format!("call-{}", batch * 4 + offset));
        for id in &ids {
            apply(&mut progress, request(id.clone()));
        }
        for id in ids {
            apply(&mut progress, finish(id, "finished at the tail"));
        }
    }
    assert!(progress.root_tool_rows.is_none());
    assert!(progress.messages.iter().all(|row| {
        row.tool.as_ref().unwrap().result.as_deref() == Some("finished at the tail")
    }));

    apply(&mut progress, finish("call-0".into(), "late old feedback"));
    assert!(progress.root_tool_rows.is_some());
    assert_eq!(
        progress.messages[0]
            .tool
            .as_ref()
            .unwrap()
            .result
            .as_deref(),
        Some("late old feedback")
    );
}

#[test]
fn late_streaming_span_stays_bounded_through_reasoning_removal_and_tool_boundary() {
    let mut progress = TurnProgress::default();
    let id = uuid::Uuid::from_u128;
    for n in 1..=640 {
        progress.update_text(id(n), None, None, "base", 5);
    }
    progress.update_reasoning(id(1), None, "earlier note", 5);
    for n in [16, 11] {
        progress.update_text(id(n), None, Some(4), " live", 5);
    }
    assert_eq!(progress.streaming_rows.start, 11);
    assert_eq!(progress.streaming_rows.end, 17);
    progress.update_reasoning(id(1), None, " ", 5);
    assert_eq!(progress.streaming_rows.start, 10);
    assert_eq!(progress.streaming_rows.end, 16);
    assert!(progress.messages[10].streaming);
    assert!(progress.messages[15].streaming);
    assert_eq!(progress.messages.len(), 640);

    apply(
        &mut progress,
        Event::ToolCallRequested {
            call: ToolCall::new("after-late-text", "read_file", json!({})),
            parent_call_id: None,
        },
    );
    assert!(progress.messages.iter().all(|row| !row.streaming));
    assert_eq!(progress.streaming_rows.end, 0);
}
