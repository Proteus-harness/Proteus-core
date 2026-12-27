use super::*;

#[test]
fn readable_reasoning_keeps_item_identity_separate_from_answer_and_reconciles_completion() {
    let mut progress = TurnProgress::default();
    let id = uuid::Uuid::from_u128(7);
    apply(
        &mut progress,
        Event::TurnStarted {
            session_id: new_session_id(),
            thread_id: root_thread_id(),
            turn_id: new_turn_id(),
        },
    );
    let delta = |offset, text: &str| Event::AssistantReasoningTextDelta {
        message_id: id,
        offset,
        text: text.into(),
    };
    apply(&mut progress, delta(0, "Мы"));
    apply(&mut progress, delta(0, "Мы"));
    apply(&mut progress, delta("Мы".len(), "сль"));
    progress.apply(&envelope(child_thread_id(), delta("Мысль".len(), "чужая")));
    apply(
        &mut progress,
        Event::AssistantTextDelta {
            message_id: id,
            phase: None,
            offset: 0,
            text: "answer".into(),
        },
    );
    let rows = progress.snapshot();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        (&rows[0].role, rows[0].text.as_str()),
        (&"reasoning".to_owned(), "Мысль")
    );
    assert_eq!(rows[1].text, "answer");
    assert_eq!(rows[0].message_id, rows[1].message_id);
    let at = rows[0].timestamp_ms;
    apply(
        &mut progress,
        Event::AssistantReasoningMessageCompleted {
            message_id: id,
            text: "Полная мысль".into(),
        },
    );
    apply(
        &mut progress,
        Event::AssistantReasoningMessageCompleted {
            message_id: id,
            text: "Полная мысль".into(),
        },
    );
    apply(
        &mut progress,
        Event::AssistantMessageCompleted {
            message_id: id,
            phase: None,
            text: "answer final".into(),
        },
    );
    let rows = progress.snapshot();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].text, "Полная мысль");
    assert_eq!(rows[0].timestamp_ms, at);
    assert!(!rows[0].streaming);
    assert_eq!(rows[1].text, "answer final");
    apply(
        &mut progress,
        Event::AssistantReasoningTextDelta {
            message_id: uuid::Uuid::from_u128(8),
            offset: 0,
            text: "next request".into(),
        },
    );
    assert_eq!(progress.snapshot().len(), 3);
    progress.finish_parent_turn();
    assert!(progress.snapshot().is_empty());
}

#[test]
fn replayed_reasoning_delta_does_not_reopen_a_completed_row() {
    let mut progress = TurnProgress::default();
    let id = uuid::Uuid::from_u128(23);
    let delta = |offset, text: &str| Event::AssistantReasoningTextDelta {
        message_id: id,
        offset,
        text: text.into(),
    };
    apply(&mut progress, delta(0, "Мы"));
    apply(&mut progress, delta("М".len(), "ысль"));
    assert_eq!(progress.snapshot()[0].text, "Мысль");
    assert!(progress.snapshot()[0].streaming);
    apply(
        &mut progress,
        Event::AssistantReasoningMessageCompleted {
            message_id: id,
            text: "Мысль".into(),
        },
    );
    let completed = progress.snapshot();
    assert!(!completed[0].streaming);
    for event in [
        delta(0, "Мы"),
        delta("Мы".len(), "сль"),
        delta("Мысль".len(), ""),
    ] {
        apply(&mut progress, event);
        assert_eq!(
            serde_json::to_value(progress.snapshot()).unwrap(),
            serde_json::to_value(&completed).unwrap(),
        );
    }
}

#[test]
fn completed_reasoning_without_live_deltas_precedes_answer_and_empty_completion_removes_it() {
    let mut progress = TurnProgress::default();
    let id = uuid::Uuid::from_u128(1);
    apply(&mut progress, delta_for(1, "answer"));
    apply(
        &mut progress,
        Event::AssistantReasoningMessageCompleted {
            message_id: id,
            text: "readable".into(),
        },
    );
    assert_eq!(progress.snapshot()[0].role, "reasoning");
    apply(
        &mut progress,
        Event::AssistantReasoningMessageCompleted {
            message_id: id,
            text: "   ".into(),
        },
    );
    assert_eq!(progress.snapshot().len(), 1);
    assert_eq!(progress.snapshot()[0].role, "assistant");
}

#[test]
fn late_text_and_reasoning_keep_their_original_rows_behind_the_live_tail() {
    let mut progress = TurnProgress::default();
    let first = uuid::Uuid::from_u128(1);
    let last = uuid::Uuid::from_u128(2);
    let reasoning = |message_id, offset, text: &str| Event::AssistantReasoningTextDelta {
        message_id,
        offset,
        text: text.into(),
    };
    apply(&mut progress, delta_for(1, "earlier answer"));
    apply(&mut progress, reasoning(first, 0, "мысль"));
    apply(
        &mut progress,
        Event::ToolCallRequested {
            parent_call_id: None,
            call: ToolCall::new("fixture-call", "display_fixture", json!({})),
        },
    );
    apply(&mut progress, delta_for(2, "current answer"));
    apply(&mut progress, reasoning(last, 0, "current reasoning"));
    apply(
        &mut progress,
        delta_at(2, "current answer".len(), " continues"),
    );
    apply(&mut progress, reasoning(first, "мысль".len(), " ещё"));
    apply(
        &mut progress,
        Event::AssistantMessageCompleted {
            message_id: first,
            phase: None,
            text: "earlier final".into(),
        },
    );
    let rows = progress.snapshot();
    let shape: Vec<_> = rows
        .iter()
        .map(|row| (row.message_id, row.role.as_str(), row.text.as_str()))
        .collect();
    assert_eq!(
        shape,
        [
            (Some(first), "reasoning", "мысль ещё"),
            (Some(first), "assistant", "earlier final"),
            (None, "system", ""),
            (Some(last), "reasoning", "current reasoning"),
            (Some(last), "assistant", "current answer continues"),
        ]
    );
}

#[test]
fn removing_earlier_reasoning_and_appending_a_tool_closes_every_live_row() {
    let mut progress = TurnProgress::default();
    let reasoning = uuid::Uuid::from_u128(1);
    apply(
        &mut progress,
        Event::AssistantReasoningTextDelta {
            message_id: reasoning,
            offset: 0,
            text: "thought".into(),
        },
    );
    apply(&mut progress, delta_for(2, "first"));
    apply(&mut progress, delta_for(3, "second"));
    apply(&mut progress, delta_at(2, "first".len(), " late"));
    assert_eq!(
        progress
            .snapshot()
            .iter()
            .filter(|row| row.streaming)
            .count(),
        2
    );
    apply(
        &mut progress,
        Event::AssistantReasoningMessageCompleted {
            message_id: reasoning,
            text: " ".into(),
        },
    );
    apply(
        &mut progress,
        Event::ToolCallRequested {
            parent_call_id: None,
            call: ToolCall::new("one", "synthetic_probe", json!({})),
        },
    );
    let rows = progress.snapshot();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].text, "first late");
    assert_eq!(rows[1].text, "second");
    assert!(rows.iter().all(|row| !row.streaming));
    apply(&mut progress, delta_for(4, "still running"));
    assert!(progress.snapshot().last().unwrap().streaming);
    progress.finish_parent_turn();
    apply(
        &mut progress,
        Event::ToolCallRequested {
            parent_call_id: None,
            call: ToolCall::new("two", "synthetic_probe", json!({})),
        },
    );
    assert_eq!(progress.snapshot().len(), 1);
    assert!(!progress.snapshot()[0].streaming);
}

#[test]
fn invalid_first_reasoning_leaves_the_answer_streaming() {
    let mut progress = TurnProgress::default();
    apply(&mut progress, delta("still live"));
    let id = uuid::Uuid::from_u128(1);
    for (offset, text) in [(Some(1), "gap"), (Some(0), ""), (None, "   ")] {
        progress.update_reasoning(id, offset, text, 1);
        assert_eq!(progress.messages.len(), 1);
        assert!(progress.messages[0].streaming);
    }
}
