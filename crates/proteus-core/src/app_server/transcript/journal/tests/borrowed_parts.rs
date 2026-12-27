use super::*;
use crate::model_standard::{CanonicalPart, MessagePhase};

fn image(id: &str) -> crate::domain::ImageRef {
    crate::domain::ImageRef {
        id: id.into(),
        name: format!("{id}.png"),
        mime_type: "image/png".into(),
        path: format!("/session/images/{id}").into(),
    }
}

#[test]
fn filtered_parts_preserve_text_groups_tool_updates_and_image_attachment() {
    let call = ToolCall::new("call-1", "probe", json!({"query": "value"}));
    let images = vec![image("first"), image("last")];
    let mut message = CanonicalMessage::new(
        MessageRole::Assistant,
        vec![
            ContentPart::Text {
                text: "before".into(),
            },
            ContentPart::Image {
                image: images[0].clone(),
            },
            ContentPart::Text {
                text: "same group".into(),
            },
            ContentPart::ToolCall { call: call.clone() },
            ContentPart::Text {
                text: "between".into(),
            },
            ContentPart::ToolResult {
                result: ToolResult::ok(call.id.clone(), "finished")
                    .with_metadata(json!({"source": "canonical"})),
            },
            ContentPart::Text {
                text: "after".into(),
            },
            ContentPart::Image {
                image: images[1].clone(),
            },
        ],
    );
    message.phase = Some(MessagePhase::FinalAnswer);
    message.parts.insert(
        1,
        CanonicalPart::new(
            PartProvenance::ContextBuilder,
            PartScope::Request,
            ContentPart::Image {
                image: image("hidden"),
            },
        ),
    );
    let original = message.clone();
    let mut state = TranscriptProjectionState::default();
    state.append_message(&message, false);

    assert_eq!(
        message, original,
        "projection must not mutate canonical data"
    );
    assert_eq!(state.transcript.rows.len(), 4);
    assert_eq!(state.transcript.rows[0].text, "before\nsame group");
    assert_eq!(state.transcript.rows[2].text, "between");
    assert_eq!(state.transcript.rows[3].text, "after");
    assert!(
        state.transcript.rows[..3]
            .iter()
            .all(|row| row.images.is_empty())
    );
    assert_eq!(state.transcript.rows[3].images, images);
    for index in [0, 2, 3] {
        assert_eq!(state.transcript.rows[index].message_id, Some(message.id));
        assert_eq!(state.transcript.rows[index].phase, message.phase);
        assert_eq!(state.transcript.rows[index].role, "assistant");
    }
    let tool = state.transcript.rows[1].tool.as_ref().unwrap();
    assert_eq!(tool.call_id, call.id);
    assert_eq!(tool.status, "done");
    assert_eq!(tool.result.as_deref(), Some("finished"));
    assert_eq!(tool.metadata["source"], "canonical");

    let previous = serde_json::to_value(&state.transcript.rows).unwrap();
    state.append_message(&message, false);
    assert_eq!(
        serde_json::to_value(&state.transcript.rows).unwrap(),
        previous
    );
    assert_eq!(state.seen_parts.len(), message.parts.len());
    assert_eq!(state.seen_calls.len(), 1);
    assert_eq!(state.seen_results.len(), 1);
}

#[test]
fn all_filtered_parts_still_consume_identities_until_reset() {
    let call = ToolCall::new("hidden-call", "probe", json!({}));
    let mut hidden = CanonicalMessage::new(
        MessageRole::Assistant,
        vec![
            ContentPart::Text {
                text: "summary".into(),
            },
            ContentPart::ToolCall { call: call.clone() },
            ContentPart::Image {
                image: image("request"),
            },
        ],
    );
    hidden.parts[0].provenance = PartProvenance::Compactor;
    hidden.parts[1].scope = PartScope::Trace;
    hidden.parts[2].scope = PartScope::Request;
    let mut state = TranscriptProjectionState::default();
    state.append_message(&hidden, true);
    assert!(state.transcript.rows.is_empty());
    assert_eq!(state.seen_parts.len(), hidden.parts.len());
    assert!(state.seen_calls.is_empty());

    // A later non-compaction visit must not reveal an already-seen part.
    state.append_message(&hidden, false);
    assert!(state.transcript.rows.is_empty());
    state.reset();
    state.append_message(&hidden, false);
    assert_eq!(state.transcript.rows.len(), 1);
    assert_eq!(state.transcript.rows[0].text, "summary");

    // Filtering a trace-only call did not consume the call ID itself.
    let visible =
        CanonicalMessage::new(MessageRole::Assistant, vec![ContentPart::ToolCall { call }]);
    state.append_message(&visible, false);
    assert_eq!(state.transcript.rows.len(), 2);
    assert_eq!(
        state.transcript.rows[1].tool.as_ref().unwrap().call_id,
        "hidden-call"
    );
}

#[test]
fn filtered_citations_update_prior_hosted_card_without_moving_images() {
    use crate::domain::{Citation, HostedToolActivity, HostedToolStatus, WebSearchAction};

    let first = CanonicalMessage::new(
        MessageRole::Assistant,
        vec![
            ContentPart::HostedToolActivity {
                activity: HostedToolActivity::WebSearch {
                    id: "hosted".into(),
                    status: HostedToolStatus::Completed,
                    action: WebSearchAction::Search {
                        queries: vec!["docs".into()],
                        sources: vec![],
                    },
                },
            },
            ContentPart::Image {
                image: image("first"),
            },
        ],
    );
    let citation = Citation::Url {
        start_index: 0,
        end_index: 1,
        title: "docs".into(),
        url: "https://example.com/docs".into(),
    };
    let mut second = CanonicalMessage::new(
        MessageRole::Assistant,
        vec![
            ContentPart::Citation {
                citation: citation.clone(),
            },
            ContentPart::Citation { citation },
            ContentPart::Image {
                image: image("second"),
            },
        ],
    );
    second.parts[1].scope = PartScope::Trace;
    let mut state = TranscriptProjectionState::default();
    state.append_message(&first, false);
    state.append_message(&second, false);
    state.append_message(&second, false);

    assert_eq!(state.transcript.rows.len(), 3);
    let hosted = state.transcript.rows[0].tool.as_ref().unwrap();
    assert_eq!(hosted.metadata["citations"].as_array().unwrap().len(), 1);
    assert_eq!(hosted.metadata["citations"][0]["type"], "url");
    assert!(state.transcript.rows[0].images.is_empty());
    assert_eq!(state.transcript.rows[1].message_id, Some(first.id));
    assert_eq!(state.transcript.rows[1].images, vec![image("first")]);
    assert_eq!(state.transcript.rows[2].message_id, Some(second.id));
    assert_eq!(state.transcript.rows[2].images, vec![image("second")]);
}

#[test]
fn filtered_out_old_part_still_dates_a_rehosted_message() {
    let session_id = new_session_id();
    let thread_id = new_thread_id();
    let turn_id = new_turn_id();
    let old = CanonicalMessage::text(MessageRole::User, "retained");
    let mut rehosted = CanonicalMessage::text(MessageRole::Assistant, "new text");
    rehosted.parts.insert(0, old.parts[0].clone());
    let mut records = Vec::new();
    for (index, message) in [old.clone(), rehosted.clone()].into_iter().enumerate() {
        let sequence = index as u64 + 1;
        let mut item = record(
            session_id,
            None,
            thread_id,
            turn_id,
            sequence,
            JournalEntry::HistoryMutated(HistoryMutated {
                previous_revision: sequence - 1,
                new_revision: sequence,
                mutation: if index == 0 {
                    HistoryMutationKind::Append
                } else {
                    HistoryMutationKind::Replace
                },
                messages: vec![message],
                compaction: None,
                tool_results: vec![],
            }),
        );
        item.turn_id = None;
        item.timestamp_ms = if index == 0 { 100 } else { 50 };
        records.push(item);
    }
    let projection = JournalProjection::build(session_id, records).unwrap();
    let mut state = TranscriptProjectionState {
        timestamps: TranscriptTimestamps::from_projection(&projection),
        ..Default::default()
    };
    state.append_message(&old, false);
    state.append_message(&rehosted, false);
    assert_eq!(state.transcript.rows.len(), 2);
    assert_eq!(state.transcript.rows[1].text, "new text");
    assert_eq!(state.transcript.rows[1].timestamp_ms, Some(100));
    assert_eq!(state.transcript.rows[1].message_id, Some(rehosted.id));
}

#[test]
fn owned_compaction_keeps_the_visible_text_buffer_but_not_the_summary_row() {
    let body = "x".repeat(4_096).into_boxed_str().into_string();
    let donor = body.as_ptr();
    let retained = CanonicalMessage::text(MessageRole::Assistant, body);
    let mut summary = CanonicalMessage::text(MessageRole::Assistant, "private summary");
    summary.parts[0].provenance = PartProvenance::Compactor;
    let mut report = crate::domain::HistoryCompactionReport::unchanged(2, Some("manual".into()));
    report.changed = true;
    report.summary = Some("public report".into());
    let mut item = record(
        new_session_id(),
        None,
        new_thread_id(),
        new_turn_id(),
        1,
        JournalEntry::HistoryMutated(HistoryMutated {
            previous_revision: 0,
            new_revision: 1,
            mutation: HistoryMutationKind::Replace,
            messages: vec![summary, retained],
            compaction: Some(report),
            tool_results: vec![],
        }),
    );
    let mut replay = TranscriptReplay::new(std::slice::from_ref(&item), 0);
    replay.render_final_record(&mut item, None);
    let rows = replay.finish();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].text.as_ptr(), donor);
    assert_eq!(rows[0].text.len(), 4_096);
    assert_eq!(rows[0].timestamp_ms, Some(1));
    assert_eq!(rows[1].role, "system");
    assert_eq!(rows[1].text, "Контекст сжат\npublic report");
}

#[test]
fn owned_multipart_reply_keeps_the_large_answer_buffer_and_projection() {
    let answer = "  Résumé 🦀\n".repeat(8_192);
    let mut message = CanonicalMessage::new(
        MessageRole::Assistant,
        vec![
            ContentPart::ReasoningSummary {
                text: "summary".into(),
            },
            ContentPart::Text { text: answer },
            ContentPart::Image {
                image: image("attachment"),
            },
        ],
    )
    .with_phase(MessagePhase::FinalAnswer);
    let ContentPart::Text { text } = &message.parts[1].payload else {
        unreachable!()
    };
    let original = text.as_ptr();
    let mut expected = TranscriptProjectionState::default();
    expected.append_message(&message, false);
    let mut state = TranscriptProjectionState::default();
    state.append_owned_message(&mut message, false);
    assert_eq!(
        serde_json::to_vec(&state.transcript.rows).unwrap(),
        serde_json::to_vec(&expected.transcript.rows).unwrap(),
    );
    assert_eq!(
        state.transcript.rows.last().unwrap().text.as_ptr(),
        original
    );
}

#[test]
fn donated_text_uses_the_same_grouping_and_id_filters() {
    let text = "📌".repeat(16_384);
    let call = ToolCall::new("probe", "read_file", json!({"path": "manual.txt"}));
    let initial = CanonicalMessage::new(
        MessageRole::Assistant,
        vec![
            ContentPart::Text { text },
            ContentPart::Text {
                text: " detail ".into(),
            },
            ContentPart::ToolCall { call: call.clone() },
            ContentPart::Text {
                text: "tail".into(),
            },
            ContentPart::ToolResult {
                result: ToolResult::ok(call.id, "done"),
            },
        ],
    );
    let mut joined = TranscriptProjectionState::default();
    let mut joined_input = initial.clone();
    joined.append_owned_message(&mut joined_input, false);
    let mut borrowed = TranscriptProjectionState::default();
    borrowed.append_message(&initial, false);
    assert_eq!(
        serde_json::to_vec(&joined.transcript.rows).unwrap(),
        serde_json::to_vec(&borrowed.transcript.rows).unwrap(),
    );

    let mut changed = initial.clone();
    changed.parts[0].provenance = PartProvenance::Compactor;
    changed.parts[1].part_id = initial.parts[0].part_id;
    let mut expected = TranscriptProjectionState::default();
    let mut state = TranscriptProjectionState::default();
    for (mut input, hidden) in [(changed, true), (initial.clone(), false), (initial, false)] {
        expected.append_message(&input, hidden);
        state.append_owned_message(&mut input, hidden);
        assert_eq!(
            serde_json::to_vec(&state.transcript.rows).unwrap(),
            serde_json::to_vec(&expected.transcript.rows).unwrap(),
        );
        assert_eq!(state.seen_parts, expected.seen_parts);
        assert_eq!(state.seen_calls, expected.seen_calls);
        assert_eq!(state.seen_results, expected.seen_results);
    }
}

#[test]
fn owned_durable_reasoning_moves_only_visible_tight_text_and_preserves_projection() {
    for (role, scope, hidden, slack, joined, assistant_text, summary) in [
        (
            MessageRole::Assistant,
            PartScope::Conversation,
            false,
            false,
            false,
            None,
            false,
        ),
        (
            MessageRole::Assistant,
            PartScope::Conversation,
            false,
            false,
            false,
            Some("answer".to_owned()),
            true,
        ),
        (
            MessageRole::Assistant,
            PartScope::Conversation,
            false,
            false,
            true,
            Some("answer".to_owned()),
            false,
        ),
        (
            MessageRole::Assistant,
            PartScope::Trace,
            false,
            false,
            false,
            Some("answer".to_owned()),
            true,
        ),
        (
            MessageRole::Assistant,
            PartScope::Conversation,
            true,
            false,
            false,
            Some("answer".to_owned()),
            false,
        ),
        (
            MessageRole::Assistant,
            PartScope::Conversation,
            false,
            true,
            false,
            None,
            true,
        ),
        (
            MessageRole::User,
            PartScope::Conversation,
            false,
            false,
            false,
            Some("input".to_owned()),
            false,
        ),
    ] {
        let mut text = "   решение 🦀 \n\"".repeat(3_072);
        text.shrink_to_fit();
        if slack {
            text.reserve(16 * 1024);
        }
        let ptr = text.as_ptr();
        let bytes = text.clone();
        let payload = if summary {
            ContentPart::ReasoningSummary { text }
        } else {
            ContentPart::Reasoning {
                text,
                signature: Some("opaque".to_owned()),
            }
        };
        let mut payloads = vec![payload];
        if let Some(text) = assistant_text {
            payloads.push(ContentPart::Text { text });
        }
        if joined {
            payloads.push(ContentPart::ReasoningSummary {
                text: "other details".to_owned(),
            });
        }
        let visible = role == MessageRole::Assistant && scope == PartScope::Conversation && !hidden;
        let mut message = CanonicalMessage::new(role, payloads);
        message.parts[0].scope = scope;
        if hidden {
            message.parts[0].provenance = PartProvenance::Compactor;
        }
        let mut borrowed = TranscriptProjectionState::default();
        borrowed.append_message(&message, hidden);
        let mut owned = TranscriptProjectionState::default();
        owned.append_owned_message(&mut message, hidden);
        assert_eq!(
            serde_json::to_vec(&owned.transcript.rows).unwrap(),
            serde_json::to_vec(&borrowed.transcript.rows).unwrap()
        );
        assert_eq!(owned.seen_parts, borrowed.seen_parts);
        assert_eq!(owned.seen_calls, borrowed.seen_calls);
        assert_eq!(owned.seen_results, borrowed.seen_results);
        let reason = owned
            .transcript
            .rows
            .iter()
            .find(|row| row.role == "reasoning");
        assert_eq!(reason.is_some(), visible);
        if visible && !joined && !slack {
            let reason = reason.unwrap();
            assert_eq!(reason.text, bytes);
            assert_eq!(reason.text.as_ptr(), ptr);
            assert_eq!(reason.text.capacity(), reason.text.len());
        }
        if visible && slack {
            let reason = reason.unwrap();
            assert_eq!(reason.text, bytes);
            assert_eq!(reason.text.capacity(), reason.text.len());
            assert_ne!(reason.text.as_ptr(), ptr);
        }
        if let ContentPart::Reasoning { signature, .. } = &message.parts[0].payload {
            assert_eq!(signature.as_deref(), Some("opaque"));
        }
    }
}
