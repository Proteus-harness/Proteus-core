use super::super::*;
use serde_json::json;

fn hosted(id: &str) -> HostedToolActivity {
    HostedToolActivity::WebSearch {
        id: id.into(),
        status: HostedToolStatus::Completed,
        action: crate::domain::WebSearchAction::Search {
            queries: vec![],
            sources: vec![],
        },
    }
}

fn cite(rows: &mut TranscriptRows) {
    append_citation_metadata(
        rows,
        &Citation::Url {
            start_index: 0,
            end_index: 1,
            title: "source".into(),
            url: "https://example.com".into(),
        },
    );
}

#[test]
fn delayed_results_update_their_cards_across_interleaved_text() {
    let mut rows = TranscriptRows::default();
    for index in 0..128 {
        rows.push(requested_tool_row(
            &ToolCall::new(format!("call-{index}"), "probe", json!({"index": index})),
            None,
            None,
        ));
        rows.rows.last_mut().unwrap().timestamp_ms = Some(index);
        append_transcript_message(
            &mut rows,
            &CanonicalMessage::text(MessageRole::Assistant, format!("between {index}")),
        );
    }
    for index in 0..128 {
        append_transcript_tool_result(
            &mut rows,
            &ToolResult::ok(format!("call-{index}"), format!("result {index}")),
            None,
        );
    }
    assert_eq!(rows.rows.len(), 256);
    for index in 0..128 {
        let card = &rows.rows[index * 2];
        assert_eq!(card.timestamp_ms, Some(index as i64));
        let tool = card.tool.as_ref().unwrap();
        assert_eq!(tool.call_id, format!("call-{index}"));
        assert_eq!(tool.result, Some(format!("result {index}")));
        assert_eq!(tool.status, "done");
        assert_eq!(rows.rows[index * 2 + 1].text, format!("between {index}"));
    }
}

#[test]
fn duplicate_hosted_ids_target_the_last_card_and_metadata_still_controls_citations() {
    let mut rows = TranscriptRows::default();
    append_hosted_tool_activity(&mut rows, &hosted("old"), None);
    rows.push(requested_tool_row(
        &ToolCall::new("same", "probe", json!({})),
        None,
        None,
    ));
    append_hosted_tool_activity(&mut rows, &hosted("same"), None);
    append_transcript_tool_result(
        &mut rows,
        &ToolResult::ok("same".into(), "latest")
            .with_metadata(json!({"provider_hosted": true, "citations": []})),
        None,
    );
    cite(&mut rows);
    assert_eq!(rows.rows[1].tool.as_ref().unwrap().status, "running");
    assert_eq!(
        rows.rows[2].tool.as_ref().unwrap().result.as_deref(),
        Some("latest")
    );
    assert_eq!(
        rows.rows[2].tool.as_ref().unwrap().metadata["citations"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // A matching last hosted card without an array consumes the search; do not
    // retry an older card. Result metadata replaces, rather than merges.
    append_transcript_tool_result(
        &mut rows,
        &ToolResult::ok("same".into(), "no array")
            .with_metadata(json!({"provider_hosted": true, "citations": null})),
        None,
    );
    cite(&mut rows);
    assert_eq!(
        rows.rows[0].tool.as_ref().unwrap().metadata["citations"],
        json!([])
    );
    assert_eq!(
        rows.rows[2].tool.as_ref().unwrap().metadata["citations"],
        Value::Null
    );

    append_transcript_tool_result(
        &mut rows,
        &ToolResult::ok("same".into(), "not hosted"),
        None,
    );
    cite(&mut rows);
    assert_eq!(
        rows.rows[0].tool.as_ref().unwrap().metadata["citations"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(rows.rows[2].tool.as_ref().unwrap().metadata, Value::Null);

    let mut same_cards = 0;
    let rows = rows.into_finalized_rows(|tool| {
        if tool.call_id == "same" {
            same_cards += 1;
        }
    });
    assert_eq!(same_cards, 2);
    assert_eq!(rows[1].tool.as_ref().unwrap().status, "interrupted");
    assert_eq!(rows[2].tool.as_ref().unwrap().status, "done");
}

#[test]
fn reset_discards_lookup_and_standalone_results_become_indexed() {
    let mut rows = TranscriptRows::default();
    rows.push(requested_tool_row(
        &ToolCall::new("erased", "probe", json!({})),
        None,
        None,
    ));
    rows.clear();
    append_transcript_message(
        &mut rows,
        &CanonicalMessage::text(MessageRole::User, "retained"),
    );
    append_transcript_tool_result(&mut rows, &ToolResult::ok("erased".into(), "first"), None);
    append_transcript_tool_result(&mut rows, &ToolResult::ok("erased".into(), "second"), None);
    assert_eq!(rows.rows.len(), 2);
    assert_eq!(rows.rows[0].text, "retained");
    let tool = rows.rows[1].tool.as_ref().unwrap();
    assert_eq!(tool.name, "tool");
    assert_eq!(tool.result.as_deref(), Some("second"));
}

#[test]
fn late_reasoning_precedes_answer_and_keeps_shifted_tool_and_reasoning_indexes_valid() {
    let mut rows = TranscriptRows::default();
    let first = CanonicalMessage::text(MessageRole::Assistant, "first answer");
    let second = CanonicalMessage::text(MessageRole::Assistant, "second answer");
    for (index, message) in [&first, &second].into_iter().enumerate() {
        append_transcript_message(&mut rows, message);
        rows.rows.last_mut().unwrap().timestamp_ms = Some((index as i64 + 1) * 100);
        rows.push(requested_tool_row(
            &ToolCall::new(format!("call-{index}"), "probe", json!({})),
            None,
            None,
        ));
    }
    rows.append_reasoning(second.id, "second thought", None);
    rows.append_reasoning(first.id, "first thought", None);
    rows.append_reasoning(second.id, "second tail", None);
    for index in 0..2 {
        append_transcript_tool_result(
            &mut rows,
            &ToolResult::ok(format!("call-{index}"), format!("result {index}")),
            None,
        );
    }
    assert_eq!(rows.rows.len(), 6);
    for (base, thought, answer, timestamp) in [
        (0, "first thought", "first answer", 100),
        (3, "second thought\nsecond tail", "second answer", 200),
    ] {
        assert_eq!(rows.rows[base].role, "reasoning");
        assert_eq!(rows.rows[base].text, thought);
        assert_eq!(rows.rows[base].timestamp_ms, Some(timestamp));
        assert_eq!(rows.rows[base + 1].text, answer);
        assert_eq!(rows.rows[base].message_id, rows.rows[base + 1].message_id);
        assert_eq!(rows.rows[base + 2].tool.as_ref().unwrap().status, "done");
        assert_eq!(
            rows.rows[base + 2].tool.as_ref().unwrap().result.as_deref(),
            Some(format!("result {}", base / 3).as_str())
        );
    }
}

#[test]
fn late_reasoning_inherits_unknown_answer_date_without_redating_either_row() {
    let mut rows = TranscriptRows::default();
    let first = CanonicalMessage::text(MessageRole::Assistant, "undated");
    append_transcript_message(&mut rows, &first);
    let second = CanonicalMessage::text(MessageRole::Assistant, "dated");
    rows.push(content_row(&second, "dated".into(), Some(200)));
    rows.append_reasoning(first.id, "late", Some(300));
    assert_eq!(
        rows.rows
            .iter()
            .map(|row| row.timestamp_ms)
            .collect::<Vec<_>>(),
        [None, None, Some(200)]
    );
}

#[test]
fn tool_prefix_follows_late_reasoning_and_resets() {
    let mut rows = TranscriptRows::default();
    let answer = CanonicalMessage::text(MessageRole::Assistant, "an answer");
    append_transcript_message(&mut rows, &answer);
    append_hosted_tool_activity(&mut rows, &hosted("source"), None);
    append_transcript_message(
        &mut rows,
        &CanonicalMessage::text(MessageRole::Assistant, "text after the card"),
    );

    rows.append_reasoning(answer.id, "late reasoning", Some(25));
    cite(&mut rows);
    let tool = rows.rows[2].tool.as_ref().unwrap();
    assert_eq!(tool.metadata["citations"].as_array().unwrap().len(), 1);
    assert_eq!(rows.rows[3].text, "text after the card");

    rows.clear();
    append_transcript_message(&mut rows, &answer);
    cite(&mut rows);
    assert!(rows.rows[0].tool.is_none());
}

#[test]
fn finalizing_a_short_replacement_releases_the_old_display_row_slots() {
    let mut transcript = TranscriptRows::default();
    for _ in 0..16_384 {
        transcript.push(message_row("assistant", "old".to_owned(), Some(20)));
    }
    let old_capacity = transcript.rows.capacity();
    // Clear runs for a full journal replacement; only the new history remains.
    transcript.clear();
    transcript.push(message_row("user", "replacement".to_owned(), Some(21)));
    let rows = transcript.into_finalized_rows(|_| panic!("no tool card expected"));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].text, "replacement");
    assert_eq!(rows[0].timestamp_ms, Some(21));
    eprintln!(
        "final display row capacity: {old_capacity} -> {}",
        rows.capacity()
    );
    assert!(rows.capacity() <= old_capacity / 4);
}

#[test]
fn replacing_a_long_transcript_releases_its_lookup_storage_before_replaying() {
    use crate::domain::new_message_id;

    let answer = |text: &str| AppTranscriptMessage {
        message_id: Some(new_message_id()),
        ..message_row("assistant", text.to_owned(), None)
    };
    let mut rows = TranscriptRows::default();
    rows.append_reasoning(crate::domain::new_message_id(), "old reasoning", None);
    for index in 0..8_192 {
        rows.push(answer("old answer"));
        rows.push(requested_tool_row(
            &ToolCall::new(format!("old-{index}"), "probe", json!({})),
            None,
            None,
        ));
    }
    let capacities = |rows: &TranscriptRows| {
        [
            rows.message_rows.capacity(),
            rows.latest_tools.capacity(),
            rows.tool_positions.capacity(),
        ]
    };
    assert!(
        capacities(&rows)
            .into_iter()
            .all(|capacity| capacity >= 8_192)
    );
    rows.clear();
    let new_answer = answer("new answer");
    let id = new_answer.message_id.unwrap();
    rows.push(new_answer);
    rows.push(requested_tool_row(
        &ToolCall::new("old-0", "replacement", json!({})),
        None,
        None,
    ));
    rows.append_reasoning(id, "new reasoning", None);
    rows.tool_mut("old-0").unwrap().result = Some("new result".into());
    assert_eq!(rows.rows.len(), 3);
    assert_eq!(rows.rows[0].text, "new reasoning");
    assert_eq!(rows.rows[1].text, "new answer");
    let tool = rows.rows[2].tool.as_ref().unwrap();
    assert_eq!(tool.name, "replacement");
    assert_eq!(tool.result.as_deref(), Some("new result"));
    let actual = capacities(&rows);
    eprintln!("lookup slots after reset and replacement: {actual:?}");
    assert!(actual.into_iter().all(|capacity| capacity < 4_096));
}

#[test]
fn late_reasoning_in_a_wide_turn_preserves_duplicate_and_sparse_tool_positions() {
    let mut rows = TranscriptRows::default();
    for index in 0..640 {
        append_transcript_message(
            &mut rows,
            &CanonicalMessage::text(MessageRole::Assistant, "older"),
        );
        rows.push(requested_tool_row(
            &ToolCall::new(format!("old-{index}"), "probe", json!({})),
            None,
            None,
        ));
    }
    let answer = CanonicalMessage::text(MessageRole::Assistant, "answer");
    let later = CanonicalMessage::text(MessageRole::Assistant, "later");
    append_transcript_message(&mut rows, &answer);
    for _ in 0..32 {
        rows.push(message_row("user", "unindexed row".into(), None));
    }
    for _ in 0..2 {
        rows.push(requested_tool_row(
            &ToolCall::new("same", "probe", json!({})),
            None,
            None,
        ));
        append_transcript_message(&mut rows, &later);
    }
    rows.append_reasoning(answer.id, "late thought", None);
    rows.append_reasoning(later.id, "later thought", None);
    rows.append_reasoning(later.id, "continuation", None);
    rows.tool_mut("same").unwrap().status = "done".into();

    assert_eq!(rows.rows[1280].text, "late thought");
    assert_eq!(rows.rows[1281].text, "answer");
    assert_eq!(rows.rows[1315].text, "later thought\ncontinuation");
    let mut duplicate_cards = rows.tool_cards_mut().filter(|tool| tool.call_id == "same");
    assert_eq!(duplicate_cards.next().unwrap().status, "running");
    assert_eq!(duplicate_cards.next_back().unwrap().status, "done");
    assert!(duplicate_cards.next().is_none());
}

#[test]
fn hosted_citations_follow_late_reasoning_reset_and_exact_metadata_marker() {
    let mut rows = TranscriptRows::default();
    let answer = CanonicalMessage::text(MessageRole::Assistant, "answer");
    append_transcript_message(&mut rows, &answer);
    append_hosted_tool_activity(&mut rows, &hosted("old"), None);
    for index in 0..2048 {
        rows.push(requested_tool_row(
            &ToolCall::new(format!("other-{index}"), "read", json!({})),
            None,
            None,
        ));
    }
    let promoted = "new";
    rows.push(requested_tool_row(
        &ToolCall::new(promoted, "web_search", json!({})),
        None,
        None,
    ));
    let complete = |rows: &mut TranscriptRows, id: &str, marker| {
        let result = ToolResult::ok(id.into(), "").with_metadata(json!({
            "provider_hosted": marker,
            "citations": [],
        }));
        append_transcript_tool_result(rows, &result, None);
    };
    let n = |rows: &TranscriptRows, id: &str| {
        rows.rows
            .iter()
            .filter_map(|row| row.tool.as_ref())
            .find(|tool| tool.call_id == id)
            .unwrap()
            .metadata["citations"]
            .as_array()
            .unwrap()
            .len()
    };

    // Late reasoning shifts both hosted and ordinary cards. A string or
    // false must not qualify in place of the boolean true.
    rows.append_reasoning(answer.id, "late reasoning", None);
    complete(&mut rows, promoted, json!("true"));
    cite(&mut rows);
    assert_eq!(n(&rows, "old"), 1);
    assert_eq!(n(&rows, promoted), 0);
    complete(&mut rows, promoted, json!(true));
    cite(&mut rows);
    assert_eq!(n(&rows, promoted), 1);
    complete(&mut rows, "old", json!(true));
    cite(&mut rows);
    assert_eq!(n(&rows, "old"), 0);
    assert_eq!(n(&rows, promoted), 2);
    complete(&mut rows, promoted, json!(false));
    cite(&mut rows);
    assert_eq!(n(&rows, "old"), 1);
    assert_eq!(n(&rows, promoted), 0);

    rows.clear();
    rows.push(requested_tool_row(
        &ToolCall::new("unhosted", "web_search", json!({})),
        None,
        None,
    ));
    cite(&mut rows);
    assert!(rows.rows[0].tool.as_ref().unwrap().metadata.is_null());
    append_hosted_tool_activity(&mut rows, &hosted("after reset"), None);
    cite(&mut rows);
    assert_eq!(n(&rows, "after reset"), 1);
}

#[test]
fn plain_answers_do_not_allocate_an_index_until_a_nonempty_late_reasoning_part() {
    let mut rows = TranscriptRows::default();
    let repeated = CanonicalMessage::text(MessageRole::Assistant, "first answer");
    rows.push(content_row(&repeated, "first answer".into(), Some(7)));
    let later = CanonicalMessage::text(MessageRole::Assistant, "another old answer");
    rows.push(content_row(&later, "another old answer".into(), Some(8)));
    let last = CanonicalMessage::text(MessageRole::Assistant, "last old answer");
    rows.push(content_row(&last, "last old answer".into(), Some(8)));
    for _ in 0..5_120 {
        let other = CanonicalMessage::text(MessageRole::Assistant, "ordinary answer");
        rows.push(content_row(&other, "ordinary answer".into(), Some(8)));
    }
    rows.push(content_row(
        &repeated,
        "same identity later".into(),
        Some(9),
    ));
    rows.append_reasoning(repeated.id, "  ", Some(10));
    assert_eq!(rows.message_rows.capacity(), 0);
    rows.append_reasoning(repeated.id, "late thought", Some(11));
    assert_eq!(rows.rows[0].text, "late thought");
    assert_eq!(rows.rows[0].timestamp_ms, Some(7));
    assert_eq!(rows.rows[1].text, "first answer");
    assert_eq!(rows.rows.last().unwrap().text, "same identity later");
    rows.append_reasoning(repeated.id, "continuation", Some(12));
    assert_eq!(rows.rows[0].text, "late thought\ncontinuation");
    assert_eq!(rows.message_rows.len(), 1);
    rows.append_reasoning(later.id, "a separate thought", Some(13));
    assert_eq!(rows.rows[0].text, "late thought\ncontinuation");
    assert_eq!(rows.rows[2].text, "a separate thought");
    assert_eq!(rows.rows[2].timestamp_ms, Some(8));
    assert_eq!(rows.rows[3].text, "another old answer");
    assert_eq!(rows.message_rows.len(), 2);
    rows.append_reasoning(last.id, "a third thought", Some(14));
    assert_eq!(rows.rows[2].text, "a separate thought");
    assert_eq!(rows.rows[4].text, "a third thought");
    assert_eq!(rows.rows[4].timestamp_ms, Some(8));
    assert_eq!(rows.rows[5].text, "last old answer");
    assert!(rows.message_rows.len() > 5_120);
}
