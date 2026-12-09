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
        append_transcript_tool_call(
            &mut rows,
            &ToolCall::new(format!("call-{index}"), "probe", json!({"index": index})),
            None,
        );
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
    append_transcript_tool_call(&mut rows, &ToolCall::new("same", "probe", json!({})), None);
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
    append_transcript_tool_call(
        &mut rows,
        &ToolCall::new("erased", "probe", json!({})),
        None,
    );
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
        append_transcript_tool_call(
            &mut rows,
            &ToolCall::new(format!("call-{index}"), "probe", json!({})),
            None,
        );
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
    push_transcript_text(&mut rows, "assistant", &second, "dated".into(), Some(200));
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
