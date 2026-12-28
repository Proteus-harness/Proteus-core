use std::borrow::Cow;

use crate::core::{TranscriptRowRef, transcript_role};

use serde_json::Value;

use crate::{
    domain::{Citation, HostedToolActivity, HostedToolStatus, ToolCall, ToolResult},
    model_standard::{CanonicalMessage, CanonicalPart, ContentPart, MessageRole},
};

mod journal;
pub(in crate::app_server) use journal::live_block_metrics;
mod rows;
use rows::{HostedSearch, TranscriptRows};

pub(crate) use journal::{
    journal_transcript_append_committed, journal_transcript_append_from_source,
    journal_transcript_for_startup, journal_transcript_for_view, journal_transcript_from_source,
    journal_transcript_preview,
};

pub use proteus_contracts::app_protocol::{
    AppTranscriptMessage, AppTranscriptSubagent, AppTranscriptTool,
};

/// Keep the system caption on the first line for existing plain-text clients.
/// Only explicit report text is displayable. A provider may have returned an
/// opaque compaction item instead: never infer a summary from history/metadata.
pub(super) fn compaction_row(
    report: &crate::domain::HistoryCompactionReport,
    timestamp_ms: i64,
) -> Option<AppTranscriptMessage> {
    let mut row = AppTranscriptMessage::compaction_notice(report, Some(timestamp_ms))?;
    if let Some(summary) = report.summary.as_deref().filter(|s| !s.trim().is_empty()) {
        row.text.push('\n');
        row.text.push_str(summary);
    }
    Some(row)
}

pub(super) fn preview_rows(rows: &[AppTranscriptMessage]) -> impl Iterator<Item = (bool, &str)> {
    rows.iter()
        .map(|row| TranscriptRowRef::Full(row).preview_input())
}

pub(super) fn transcript_messages(messages: &[CanonicalMessage]) -> Vec<AppTranscriptMessage> {
    let mut transcript = TranscriptRows::default();
    for message in messages {
        append_transcript_message(&mut transcript, message);
    }
    transcript.into_finalized_rows(|_| {})
}

// Preserve original whitespace on visible rows and don't retain donor capacity.
fn take_visible_text(text: &mut String) -> Option<String> {
    if text.trim_start().is_empty() {
        return None;
    }
    Some(if text.len() == text.capacity() {
        std::mem::take(text)
    } else {
        text.as_str().to_owned()
    })
}

fn append_transcript_message(transcript: &mut TranscriptRows, message: &CanonicalMessage) {
    if message.parts.is_cold() && message.parts.len() == 1 {
        // Decode a private body, then transfer the visible singleton as the
        // owned path did. Only the parts handle is cloned, not the message.
        let mut parts: Vec<CanonicalPart> = message.parts.clone().into();
        if let [part] = parts.as_mut_slice() {
            match &mut part.payload {
                ContentPart::ToolResult { result } => {
                    append_owned_transcript_tool_result(transcript, result, None);
                    return;
                }
                ContentPart::Text { text } => {
                    if let Some(text) = take_visible_text(text) {
                        transcript.push(content_row(message, text, None));
                    }
                    return;
                }
                _ => {}
            }
        }
        append_transcript_parts(transcript, message, borrowed_parts(&parts), None, |_| None);
        return;
    }
    message.parts.with_parts(|parts| {
        append_transcript_parts(transcript, message, borrowed_parts(parts), None, |_| None)
    });
}

fn borrowed_parts(
    parts: &[CanonicalPart],
) -> impl Iterator<Item = (&CanonicalPart, Option<String>)> {
    parts.iter().map(|part| (part, None))
}

fn append_transcript_parts<'a>(
    transcript: &mut TranscriptRows,
    message: &CanonicalMessage,
    parts: impl IntoIterator<Item = (&'a CanonicalPart, Option<String>)>,
    timestamp_ms: Option<i64>,
    call_timestamp_ms: impl Fn(&str) -> Option<i64>,
) {
    let tool_date = |id: &str| call_timestamp_ms(id).or(timestamp_ms);
    let mut text_parts = PendingText::default();
    let mut images = Vec::new();
    for (part, owned_text) in parts {
        match &part.payload {
            ContentPart::Reasoning { text, .. } | ContentPart::ReasoningSummary { text }
                if message.role == MessageRole::Assistant =>
            {
                transcript.append_reasoning(
                    message.id,
                    owned_text.map_or_else(|| Cow::Borrowed(text.as_str()), Cow::Owned),
                    timestamp_ms,
                );
            }
            ContentPart::Image { image } => images.push(image.clone()),
            ContentPart::Text { text } => {
                if let Some(text) = owned_text {
                    text_parts.push(Cow::Owned(text));
                } else if !text.trim_start().is_empty() {
                    text_parts.push(Cow::Borrowed(text));
                }
            }
            ContentPart::ToolCall { call } => {
                flush_transcript_text(transcript, message, &mut text_parts, timestamp_ms);
                transcript.push(requested_tool_row(call, None, tool_date(&call.id)));
            }
            ContentPart::ToolResult { result } => {
                flush_transcript_text(transcript, message, &mut text_parts, timestamp_ms);
                append_transcript_tool_result(transcript, result, tool_date(&result.call_id));
            }
            ContentPart::HostedToolActivity { activity } => {
                flush_transcript_text(transcript, message, &mut text_parts, timestamp_ms);
                append_hosted_tool_activity(transcript, activity, tool_date(activity.id()));
            }
            ContentPart::Citation { citation } => {
                append_citation_metadata(transcript, citation);
            }
            _ => {}
        }
    }
    flush_transcript_text(transcript, message, &mut text_parts, timestamp_ms);
    if !images.is_empty() {
        if let Some(item) = transcript.rows.last_mut().filter(|item| {
            item.message_id == Some(message.id) && item.role == transcript_role(&message.role)
        }) {
            item.images = images;
        } else {
            transcript.push(AppTranscriptMessage {
                images,
                ..content_row(message, String::new(), timestamp_ms)
            });
        }
    }
}

pub(super) fn requested_tool_row(
    call: &ToolCall,
    parent_call_id: Option<&str>,
    timestamp_ms: Option<i64>,
) -> AppTranscriptMessage {
    tool_row(
        requested_tool(call, parent_call_id, call.args.clone()),
        timestamp_ms,
    )
}

pub(super) fn requested_tool(
    call: &ToolCall,
    parent_call_id: Option<&str>,
    args: Value,
) -> AppTranscriptTool {
    AppTranscriptTool {
        parent_call_id: parent_call_id.map(str::to_owned),
        terminal: None,
        effective_args: None,
        call_id: call.id.clone(),
        name: call.name.clone(),
        args,
        status: "running".to_owned(),
        result: None,
        metadata: Value::Null,
    }
}

pub(super) fn message_row(
    role: &str,
    text: String,
    timestamp_ms: Option<i64>,
) -> AppTranscriptMessage {
    AppTranscriptMessage {
        message_id: None,
        timestamp_ms,
        phase: None,
        role: role.to_owned(),
        text,
        images: Vec::new(),
        tool: None,
        subagent: None,
        streaming: false,
        turn_metrics: None,
    }
}

fn tool_row(tool: AppTranscriptTool, timestamp_ms: Option<i64>) -> AppTranscriptMessage {
    AppTranscriptMessage {
        tool: Some(tool),
        ..message_row("system", String::new(), timestamp_ms)
    }
}

fn append_hosted_tool_activity(
    transcript: &mut TranscriptRows,
    activity: &HostedToolActivity,
    timestamp_ms: Option<i64>,
) {
    let hosted_status = activity.status();
    let status = match hosted_status {
        HostedToolStatus::Completed => "done",
        HostedToolStatus::Failed => "failed",
        HostedToolStatus::InProgress | HostedToolStatus::Searching => "running",
        // A provider status is not a local display status. Keep its raw
        // value in metadata.activity, not in the card's status label.
        _ => "unknown",
    };
    // The metadata already contains the serialized search action and file
    // queries. Avoid rebuilding the larger structured source lists.
    let metadata = serde_json::json!({
        "provider_hosted": true,
        "activity": activity,
        "citations": [],
    });
    let args = match activity {
        HostedToolActivity::WebSearch { action, .. } => {
            if matches!(action, crate::domain::WebSearchAction::Search { sources, .. } if sources.len() >= 4)
                && let Some(action) = metadata["activity"].get("action")
            {
                action.clone()
            } else {
                serde_json::to_value(action).unwrap_or(Value::Null)
            }
        }
        HostedToolActivity::FileSearch { results, .. } => Value::Object(
            [
                ("queries".into(), metadata["activity"]["queries"].clone()),
                ("result_count".into(), Value::from(results.len())),
            ]
            .into_iter()
            .collect(),
        ),
        _ => Value::Null,
    };
    // Page actions carry requested URL/pattern even on failure. They become
    // a successful result only when the provider confirms completion.
    let completed = matches!(hosted_status, HostedToolStatus::Completed);
    let result = match activity {
        HostedToolActivity::WebSearch { action, .. } => match action {
            crate::domain::WebSearchAction::Search { queries, sources } => Some(format!(
                "{} search quer{}; {} source{}",
                queries.len(),
                if queries.len() == 1 { "y" } else { "ies" },
                sources.len(),
                if sources.len() == 1 { "" } else { "s" }
            )),
            crate::domain::WebSearchAction::OpenPage { url } if completed => {
                Some(format!("opened {url}"))
            }
            crate::domain::WebSearchAction::FindInPage { url, pattern } if completed => {
                Some(format!("searched {url} for {pattern}"))
            }
            crate::domain::WebSearchAction::Unknown { name, .. } => {
                Some(format!("provider action: {name}"))
            }
            _ => None,
        },
        HostedToolActivity::FileSearch {
            queries, results, ..
        } => Some(format!(
            "{} quer{}; {} result{}",
            queries.len(),
            if queries.len() == 1 { "y" } else { "ies" },
            results.len(),
            if results.len() == 1 { "" } else { "s" }
        )),
        _ => None,
    };
    transcript.push(tool_row(
        AppTranscriptTool {
            parent_call_id: None,
            terminal: None,
            effective_args: None,
            call_id: activity.id().to_owned(),
            name: activity.kind().as_str().to_owned(),
            args,
            status: status.to_owned(),
            result,
            metadata,
        },
        timestamp_ms,
    ));
}

fn append_citation_metadata(transcript: &mut TranscriptRows, citation: &Citation) {
    let kind = match citation {
        Citation::Url { .. } => HostedSearch::Web,
        Citation::File { .. } => HostedSearch::File,
        _ => return,
    };
    let Some(citations) = transcript.hosted_citations_mut(kind) else {
        return;
    };
    if let Ok(citation) = serde_json::to_value(citation) {
        citations.push(citation);
    }
}

/// The common single-part segment needs no heap allocation before the final
/// row string. Keep the same joined allocation and reuse scratch for longer
/// segments within the same message.
#[derive(Default)]
struct PendingText<'a> {
    last: Option<Cow<'a, str>>,
    earlier: Vec<Cow<'a, str>>,
}

impl<'a> PendingText<'a> {
    fn push(&mut self, text: Cow<'a, str>) {
        if let Some(previous) = self.last.replace(text) {
            self.earlier.push(previous);
        }
    }

    fn take_joined(&mut self) -> Option<String> {
        let last = self.last.take()?;
        if self.earlier.is_empty() {
            return Some(last.into_owned());
        }
        // The archive projection can donate a leading, privately owned body.
        // Grow that body rather than holding it beside another complete copy.
        // Bound the sizing probe as well as the appended bytes.
        if self.earlier.len() <= 32
            && let Cow::Owned(first) = &self.earlier[0]
            && first.len() >= 64 * 1024
            && first.capacity() == first.len()
            && let Some(extra) = last.len().checked_add(1).and_then(|tail| {
                self.earlier[1..].iter().try_fold(tail, |len, part| {
                    len.checked_add(part.len())?.checked_add(1)
                })
            })
            && extra <= (first.len() / 4).min(32 * 1024)
        {
            let Cow::Owned(mut text) = std::mem::take(&mut self.earlier[0]) else {
                unreachable!("matched the owned prefix above");
            };
            text.reserve_exact(extra);
            for part in self.earlier[1..].iter().chain(std::iter::once(&last)) {
                text.push('\n');
                text.push_str(part);
            }
            self.earlier.clear();
            return Some(text);
        }
        self.earlier.push(last);
        let text = self.earlier.join("\n");
        self.earlier.clear();
        Some(text)
    }
}

fn flush_transcript_text(
    transcript: &mut TranscriptRows,
    message: &CanonicalMessage,
    text_parts: &mut PendingText<'_>,
    timestamp_ms: Option<i64>,
) {
    let Some(text) = text_parts.take_joined() else {
        return;
    };
    transcript.push(content_row(message, text, timestamp_ms));
}

fn content_row(
    message: &CanonicalMessage,
    text: String,
    timestamp_ms: Option<i64>,
) -> AppTranscriptMessage {
    AppTranscriptMessage {
        message_id: Some(message.id),
        phase: message.phase,
        ..message_row(transcript_role(&message.role), text, timestamp_ms)
    }
}

fn append_transcript_tool_result(
    transcript: &mut TranscriptRows,
    result: &ToolResult,
    timestamp_ms: Option<i64>,
) {
    apply_transcript_tool_result(
        transcript,
        &result.call_id,
        result.ok,
        result.text_or_status(),
        result.metadata.clone(),
        timestamp_ms,
    );
}

fn append_owned_transcript_tool_result(
    transcript: &mut TranscriptRows,
    result: &mut ToolResult,
    timestamp_ms: Option<i64>,
) {
    let selected = match &mut result.error {
        Some(error) if !error.is_empty() => Some(error),
        _ if !result.output.is_empty() => Some(&mut result.output),
        _ => match result.content.as_mut_slice() {
            // A single nonempty structured text item formats verbatim.
            [crate::domain::ToolContent::Text { text }] if !text.is_empty() => Some(text),
            _ => None,
        },
    };
    // Match the borrowed result's capacity as well as its contents.
    let result_text = match selected {
        Some(text) if text.len() == text.capacity() => std::mem::take(text),
        _ => result.text_or_status(),
    };
    let mut metadata = std::mem::take(&mut result.metadata);
    compact_transcript_value(&mut metadata);
    apply_transcript_tool_result(
        transcript,
        &result.call_id,
        result.ok,
        result_text,
        metadata,
        timestamp_ms,
    );
}

fn compact_transcript_value(value: &mut Value) {
    // The row outlives the decoded record. Reuse its payload, not the
    // spare capacity that a borrowed projection sheds when cloning.
    match value {
        Value::String(text) => text.shrink_to_fit(),
        Value::Array(items) => {
            items.shrink_to_fit();
            items.iter_mut().for_each(compact_transcript_value);
        }
        Value::Object(object) => object.values_mut().for_each(compact_transcript_value),
        _ => {}
    }
}

fn apply_transcript_tool_result(
    transcript: &mut TranscriptRows,
    call_id: &str,
    ok: bool,
    result_text: String,
    metadata: Value,
    timestamp_ms: Option<i64>,
) {
    let status = if ok { "done" } else { "failed" }.to_owned();
    let terminal = metadata
        .get("tool_terminal")
        .and_then(|value| serde::Deserialize::deserialize(value).ok());
    let metadata = match transcript.replace_tool_metadata(call_id, metadata) {
        Ok(tool) => {
            tool.terminal = terminal;
            tool.status = status;
            tool.result = Some(result_text);
            transcript.defer_matching_result(call_id);
            return;
        }
        Err(metadata) => metadata,
    };

    transcript.push(tool_row(
        AppTranscriptTool {
            parent_call_id: None,
            terminal,
            effective_args: None,
            call_id: call_id.to_owned(),
            name: "tool".to_owned(),
            args: Value::Null,
            status,
            result: Some(result_text),
            metadata,
        },
        timestamp_ms,
    ));
    transcript.defer_matching_result(call_id);
}

#[cfg(test)]
mod tests {
    #[test]
    fn image_only_user_message_has_a_durable_transcript_item() {
        use super::*;
        let image = crate::domain::ImageRef {
            id: "image-id".into(),
            name: "board.png".into(),
            mime_type: "image/png".into(),
            path: "/session/images/image-id".into(),
        };
        let message = CanonicalMessage::new(
            MessageRole::User,
            vec![ContentPart::Image {
                image: image.clone(),
            }],
        );
        let transcript = transcript_messages(&[message.clone()]);
        assert_eq!(transcript.len(), 1);
        assert_eq!(transcript[0].message_id, Some(message.id));
        assert_eq!(transcript[0].images, vec![image]);
        assert!(transcript[0].text.is_empty());
    }
    use serde_json::json;

    use super::*;
    use crate::domain::{FileSearchResult, ToolCall, WebSearchAction, WebSearchSource};

    #[test]
    fn reasoning_is_not_ordinary_assistant_text() {
        let reasoning = CanonicalMessage::new(
            MessageRole::Assistant,
            vec![
                ContentPart::ReasoningSummary {
                    text: "summary".to_owned(),
                },
                ContentPart::Reasoning {
                    text: "reasoning".to_owned(),
                    signature: None,
                },
            ],
        );
        let mut mixed = reasoning.clone();
        mixed.phase = Some(crate::model_standard::MessagePhase::FinalAnswer);
        mixed
            .parts
            .extend(CanonicalMessage::text(MessageRole::Assistant, "answer").parts);

        let reasoning_rows = transcript_messages(&[reasoning]);
        assert_eq!(reasoning_rows.len(), 1);
        assert_eq!(reasoning_rows[0].role, "reasoning");
        assert_eq!(reasoning_rows[0].text, "summary\nreasoning");
        mixed.parts.push(crate::model_standard::CanonicalPart::new(
            crate::model_standard::PartProvenance::Model,
            crate::model_standard::PartScope::Conversation,
            ContentPart::Opaque {
                format: "provider-hidden".into(),
                data: json!({"secret":"opaque"}),
            },
        ));
        let transcript = transcript_messages(&[mixed.clone()]);
        assert_eq!(transcript.len(), 2);
        assert_eq!(transcript[0].role, "reasoning");
        assert_eq!(transcript[0].text, "summary\nreasoning");
        assert_eq!(transcript[1].text, "answer");
        assert_eq!(transcript[0].message_id, Some(mixed.id));
        assert_eq!(transcript[1].message_id, Some(mixed.id));
        assert_eq!(transcript[1].phase, mixed.phase);
        assert_eq!(mixed.display_text(), "answer");
    }

    #[test]
    fn borrowed_transcript_preserves_visible_payloads_without_pinning_cold_bodies() {
        let body = "abc".repeat(1024 * 1024);
        let mut history = vec![
            CanonicalMessage::text(MessageRole::Assistant, body.clone()),
            CanonicalMessage::text(MessageRole::Assistant, "   "),
            CanonicalMessage::new(
                MessageRole::Assistant,
                vec![ContentPart::ToolCall {
                    call: ToolCall::new("cold-tool", "read", json!({"path": "note.txt"})),
                }],
            ),
            CanonicalMessage::new(
                MessageRole::Tool,
                vec![ContentPart::ToolResult {
                    result: ToolResult::ok("cold-tool".into(), body.clone()),
                }],
            ),
        ];
        crate::model_standard::HistoryPages::default()
            .evict(&mut history)
            .unwrap();
        assert!(history[0].parts.is_cold());
        assert!(history[3].parts.is_cold());

        let rows = transcript_messages(&history);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].text, body);
        let tool = rows[1].tool.as_ref().unwrap();
        assert_eq!(tool.status, "done");
        assert_eq!(tool.result.as_deref(), Some(body.as_str()));
        assert!(history[0].parts.is_cold());
        assert!(history[3].parts.is_cold());
    }

    #[test]
    fn joined_donated_text_matches_borrowed_segment_bytes_and_capacity() {
        let values = [
            ("x".repeat(65_536), "  é🦀\n tail  ".into(), 0, false),
            ("x".repeat(65_537), String::new(), 0, false),
            ("x".repeat(65_535), "tail".into(), 0, false),
            ("x".repeat(130_000), "tail".into(), 250_000, false),
            ("x".repeat(65_536), "z".repeat(24_000), 0, false),
            ("x".repeat(65_536), "tail".into(), 0, true),
        ];
        for (prefix, tail, slack, prefix_borrowed) in values {
            let next = Cow::Borrowed("  Ø\t");
            let mut parts = PendingText::default();
            if prefix_borrowed {
                parts.push(Cow::Borrowed(&prefix));
            } else {
                let mut owned = String::with_capacity(prefix.len() + slack);
                owned.push_str(&prefix);
                parts.push(Cow::Owned(owned));
            }
            parts.push(next);
            parts.push(Cow::Borrowed(&tail));
            let expected = [prefix.as_str(), "  Ø\t", tail.as_str()].join("\n");
            let actual = parts.take_joined().unwrap();
            assert_eq!(actual, expected);
            assert_eq!(actual.capacity(), expected.capacity());
            assert!(parts.take_joined().is_none());
            parts.push(Cow::Borrowed("after tool"));
            assert_eq!(parts.take_joined().as_deref(), Some("after tool"));
        }
    }

    #[test]
    fn visible_text_keeps_segments_between_tool_cards() {
        let text = |s: &str| ContentPart::Text { text: s.to_owned() };
        let call = |id: &str| ContentPart::ToolCall {
            call: ToolCall::new(id, "read", json!({})),
        };
        let message = CanonicalMessage::new(
            MessageRole::Assistant,
            vec![
                text(" first "),
                call("1"),
                text("\u{2002}"),
                text("two"),
                text("三"),
                call("2"),
                text("🌊 trailing "),
            ],
        );
        let rows = transcript_messages(&[message]);
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0].text, " first ");
        assert_eq!(rows[1].tool.as_ref().unwrap().call_id, "1");
        assert_eq!(rows[2].text, "two\n三");
        assert_eq!(rows[3].tool.as_ref().unwrap().call_id, "2");
        assert_eq!(rows[4].text, "🌊 trailing ");
    }

    #[test]
    fn committed_tool_call_without_result_becomes_interrupted() {
        // Закоммиченная история пишется в конце хода: вызов без результата —
        // прерванный, а не бегущий; "running" дал бы вечный спиннер в UI.
        let call = CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::ToolCall {
                call: ToolCall::new("call-1", "shell", json!({ "command": "ls" })),
            }],
        );

        let transcript = transcript_messages(&[call]);

        assert_eq!(transcript.len(), 1);
        let tool = transcript[0].tool.as_ref().expect("tool card");
        assert_eq!(tool.status, "interrupted");
    }

    #[test]
    fn tool_result_metadata_passes_through_to_transcript_card() {
        let call = CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::ToolCall {
                call: ToolCall::new("call-1", "task", json!({ "agent_type": "explore" })),
            }],
        );
        let result = CanonicalMessage::new(
            MessageRole::Tool,
            vec![ContentPart::ToolResult {
                result: ToolResult::ok("call-1".to_owned(), "summary").with_metadata(json!({
                    "status": "completed",
                    "child_thread_id": "child-thread",
                })),
            }],
        );

        let transcript = transcript_messages(&[call, result]);

        assert_eq!(transcript.len(), 1);
        let tool = transcript[0].tool.as_ref().expect("tool card");
        assert_eq!(tool.status, "done");
        // Metadata результата не теряется на границе /history: клиент строит
        // по ней карточку субагента, core имён tools не знает.
        assert_eq!(tool.metadata["child_thread_id"], "child-thread");
        assert_eq!(tool.metadata["status"], "completed");
    }

    #[test]
    fn terminal_metadata_is_projected_without_changing_the_raw_result() {
        let call = ToolCall::new("terminal-call", "fixture", json!({}));
        let terminal = crate::contracts::ToolTerminalRef {
            id: uuid::Uuid::from_u128(42),
            title: "terminal 🌱".into(),
            tty: true,
        };
        let valid = json!(terminal);
        let mut unknown_field = valid.clone();
        unknown_field["extra"] = json!({"ignored": [1,2,3]});
        let mut bad_id = valid.clone();
        bad_id["id"] = json!("not a UUID");
        let mut missing_tty = valid.clone();
        missing_tty.as_object_mut().unwrap().remove("tty");
        let mut bad_title = valid.clone();
        bad_title["title"] = json!(["not a string"]);

        let cases = [
            Some(valid),
            Some(json!([terminal.id, terminal.title, terminal.tty])),
            Some(unknown_field),
            Some(bad_id),
            Some(missing_tty),
            Some(bad_title),
            Some(Value::Null),
            None,
        ];
        for preexisting in [false, true] {
            for value in &cases {
                let expected: Option<crate::contracts::ToolTerminalRef> = value
                    .as_ref()
                    .and_then(|value| serde_json::from_value(value.clone()).ok());
                let mut rows = TranscriptRows::default();
                if preexisting {
                    rows.push(requested_tool_row(&call, None, None));
                    // Invalid or absent metadata still clears an existing terminal.
                    rows.rows[0].tool.as_mut().unwrap().terminal = Some(terminal.clone());
                }
                let mut metadata = json!({"fixture": "keep"});
                if let Some(value) = value {
                    metadata["tool_terminal"] = value.clone();
                }
                let result =
                    ToolResult::ok(call.id.clone(), "synthetic").with_metadata(metadata.clone());
                append_transcript_tool_result(&mut rows, &result, None);
                assert_eq!(rows.rows.len(), 1);
                let tool = rows.rows[0].tool.as_ref().unwrap();
                assert_eq!(tool.terminal, expected);
                assert_eq!(tool.metadata, metadata);
                assert_eq!(tool.status, "done");
            }
        }
    }

    #[test]
    fn owned_final_metadata_matches_borrowed_rows_and_does_not_keep_spare_capacity() {
        let result =
            ToolResult::error("call-1".to_owned(), "synthetic failure").with_metadata(json!({
                "payload": ["fixture"],
                "tool_terminal": {"id": uuid::Uuid::from_u128(1), "title": "fixture", "tty": true},
            }));
        for has_call in [true, false] {
            let mut owned = TranscriptRows::default();
            let mut borrowed = TranscriptRows::default();
            if has_call {
                let call = ToolCall::new("call-1", "tool_fixture", Value::Null);
                owned.push(requested_tool_row(&call, None, None));
                borrowed.push(requested_tool_row(&call, None, None));
            }
            // Recreate a generously reserved input independently each time.
            let mut donor = result.clone();
            donor.metadata["payload"]
                .as_array_mut()
                .unwrap()
                .reserve(128);
            let Value::String(text) = &mut donor.metadata["payload"][0] else {
                unreachable!("fixture payload");
            };
            text.reserve(4096);
            append_transcript_tool_result(&mut borrowed, &result, None);
            append_owned_transcript_tool_result(&mut owned, &mut donor, None);
            assert_eq!(donor.call_id, result.call_id);
            assert!(donor.metadata.is_null());
            assert_eq!(
                serde_json::to_vec(&owned.rows).unwrap(),
                serde_json::to_vec(&borrowed.rows).unwrap(),
            );
            let output = owned.rows[0].tool.as_ref().unwrap().metadata["payload"]
                .as_array()
                .unwrap();
            assert_eq!(output.len(), output.capacity());
            let Value::String(text) = &output[0] else {
                unreachable!("fixture payload");
            };
            assert_eq!(text.len(), text.capacity());
        }
    }

    #[test]
    fn owned_tool_card_reuses_only_a_tight_singleton_text_body() {
        use crate::domain::ToolContent;

        let payload = " · Пример 🌱\n".repeat(12_000);
        for (kind, with_call) in (0..7).flat_map(|kind| [(kind, true), (kind, false)]) {
            let mut text = payload.clone();
            if kind == 1 {
                text.reserve(20_000);
            } else if kind == 2 {
                text.clear();
            }
            let original = text.as_ptr();
            let mut result = ToolResult::ok("structured".into(), "")
                .with_content(vec![ToolContent::Text { text }])
                .with_metadata(json!({"detail": "kept"}));
            match kind {
                3 => result.content.push(ToolContent::Text {
                    text: "tail".into(),
                }),
                4 => result.output = "override".to_owned(),
                5 => result.error = Some("failure overrides".to_owned()),
                6 => result.content.insert(
                    0,
                    ToolContent::Json {
                        value: json!({"a": 1}),
                    },
                ),
                _ => {}
            }
            let expected = result.text_or_status();
            let make = || {
                let mut rows = TranscriptRows::default();
                if with_call {
                    let call = ToolCall::new("structured", "read_file", Value::Null);
                    rows.push(requested_tool_row(&call, None, None));
                }
                rows
            };
            let mut borrowed = make();
            append_transcript_tool_result(&mut borrowed, &result, Some(5));
            let mut owned = make();
            append_owned_transcript_tool_result(&mut owned, &mut result, Some(5));
            assert_eq!(
                serde_json::to_vec(&borrowed.rows).unwrap(),
                serde_json::to_vec(&owned.rows).unwrap(),
            );
            let body = owned.rows[0]
                .tool
                .as_ref()
                .unwrap()
                .result
                .as_ref()
                .unwrap();
            assert_eq!(body, &expected);
            assert_eq!(body.capacity(), expected.capacity());
            assert_eq!(body.as_ptr() == original, kind == 0);
        }
    }

    #[test]
    fn hosted_page_actions_report_a_result_only_after_completion() {
        let url = "https://example.test/page";
        let actions = [
            (
                WebSearchAction::OpenPage { url: url.into() },
                "opened https://example.test/page",
            ),
            (
                WebSearchAction::FindInPage {
                    url: url.into(),
                    pattern: "fixture".into(),
                },
                "searched https://example.test/page for fixture",
            ),
        ];
        let statuses = [
            (HostedToolStatus::Completed, "done", true),
            (HostedToolStatus::Failed, "failed", false),
            (HostedToolStatus::InProgress, "interrupted", false),
            (HostedToolStatus::Searching, "interrupted", false),
            (HostedToolStatus::Unknown("done".into()), "unknown", false),
            (
                HostedToolStatus::Unknown("approved".into()),
                "unknown",
                false,
            ),
            (
                HostedToolStatus::Unknown("incomplete".into()),
                "unknown",
                false,
            ),
        ];
        for (action, completed_text) in &actions {
            for (status, expected_status, completed) in &statuses {
                let activity = HostedToolActivity::WebSearch {
                    id: "fixture-call".into(),
                    status: status.clone(),
                    action: action.clone(),
                };
                let mut transcript = TranscriptRows::default();
                append_hosted_tool_activity(&mut transcript, &activity, None);
                let rows = transcript.into_finalized_rows(|_| {});
                let [row] = rows.as_slice() else {
                    panic!("expected one tool row");
                };
                let tool = row.tool.as_ref().expect("web search card");
                assert_eq!(tool.status, *expected_status);
                assert_eq!(tool.result.as_deref(), completed.then_some(*completed_text));
                assert_eq!(tool.args, serde_json::to_value(action).unwrap());
                assert_eq!(
                    tool.metadata,
                    json!({"provider_hosted": true, "activity": activity, "citations": []}),
                );
            }
        }
    }

    #[test]
    fn web_search_card_args_match_the_exact_standalone_action_value() {
        use crate::domain::{WebSearchAction, WebSearchSource};
        let actions = [
            WebSearchAction::Search {
                queries: vec!["snow 🦀 city\nquoted".into(), String::new()],
                sources: vec![
                    WebSearchSource::new("https://example.test/weather", None, Some("map".into())),
                    WebSearchSource::new(
                        "https://example.test/station",
                        Some("метка".into()),
                        None,
                    ),
                    WebSearchSource::new("https://example.test/river", None, None),
                    WebSearchSource::new(
                        "https://example.test/tides",
                        Some("title".into()),
                        Some("agency".into()),
                    ),
                    WebSearchSource::new(
                        "https://example.test/snow",
                        None,
                        Some("measurement".into()),
                    ),
                ],
            },
            WebSearchAction::Search {
                queries: Vec::new(),
                sources: Vec::new(),
            },
            WebSearchAction::OpenPage { url: String::new() },
            WebSearchAction::FindInPage {
                url: "https://example.test/weather".into(),
                pattern: "a\0b 🦀".into(),
            },
            WebSearchAction::Unknown {
                name: "provider label".into(),
                raw: serde_json::json!({"z":[-0.0,null,"a"],"a":{"flag":true}}),
            },
        ];
        for action in actions {
            let expected = serde_json::to_vec(&serde_json::to_value(&action).unwrap()).unwrap();
            let activity = HostedToolActivity::WebSearch {
                id: "fixture".into(),
                status: HostedToolStatus::Completed,
                action,
            };
            let mut rows = TranscriptRows::default();
            append_hosted_tool_activity(&mut rows, &activity, Some(-9));
            let tool = rows.rows[0].tool.as_ref().unwrap();
            assert_eq!(serde_json::to_vec(&tool.args).unwrap(), expected);
            assert_eq!(
                serde_json::to_vec(&tool.metadata["activity"]["action"]).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn hosted_activity_and_citations_project_to_matching_tool_cards() {
        let message = CanonicalMessage::new(
            MessageRole::Assistant,
            vec![
                ContentPart::HostedToolActivity {
                    activity: HostedToolActivity::WebSearch {
                        id: "ws-1".to_owned(),
                        status: HostedToolStatus::Completed,
                        action: WebSearchAction::Search {
                            queries: vec!["current docs".to_owned()],
                            sources: vec![WebSearchSource::new(
                                "https://developers.openai.com",
                                Some("OpenAI docs".to_owned()),
                                Some("url".to_owned()),
                            )],
                        },
                    },
                },
                ContentPart::HostedToolActivity {
                    activity: HostedToolActivity::FileSearch {
                        id: "fs-1".to_owned(),
                        status: HostedToolStatus::Completed,
                        queries: vec!["architecture".to_owned()],
                        results: vec![FileSearchResult::new(
                            "file-1",
                            Some("architecture.pdf".to_owned()),
                            Some(0.9),
                            None,
                            Value::Null,
                        )],
                    },
                },
                ContentPart::Text {
                    text: "answer".to_owned(),
                },
                ContentPart::Citation {
                    citation: Citation::Url {
                        start_index: 0,
                        end_index: 3,
                        title: "OpenAI docs".to_owned(),
                        url: "https://developers.openai.com".to_owned(),
                    },
                },
                ContentPart::Citation {
                    citation: Citation::File {
                        index: 4,
                        file_id: "file-1".to_owned(),
                        filename: "architecture.pdf".to_owned(),
                    },
                },
            ],
        );

        let transcript = transcript_messages(&[message]);
        let web = transcript
            .iter()
            .filter_map(|message| message.tool.as_ref())
            .find(|tool| tool.name == "web_search")
            .expect("web search card");
        let file = transcript
            .iter()
            .filter_map(|message| message.tool.as_ref())
            .find(|tool| tool.name == "file_search")
            .expect("file search card");

        assert_eq!(web.status, "done");
        assert_eq!(web.metadata["citations"][0]["type"], "url");
        assert_eq!(file.status, "done");
        assert_eq!(file.metadata["citations"][0]["type"], "file");
        assert!(
            transcript
                .iter()
                .any(|message| message.role == "assistant" && message.text == "answer")
        );
    }
}
