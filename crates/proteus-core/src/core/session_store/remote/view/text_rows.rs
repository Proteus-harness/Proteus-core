//! Private text rows for cold-start pages and the bounded display preview.
//! Do not change AppTranscriptMessage or the persisted page wire format.
use super::super::plain_history::TextBody;
use proteus_contracts::{
    app_protocol::{
        AppTranscriptMessage, AppTranscriptSubagent, AppTranscriptTool, AppTurnMetrics,
    },
    domain::{ImageRef, MessageId},
    model_standard::{MessagePhase, MessageRole},
};
use serde::{Serialize, Serializer};

pub(crate) enum DisplayRows {
    Full(Vec<AppTranscriptMessage>),
    Text(Vec<CompactTextRow>),
}

#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum TranscriptRowRef<'a> {
    Full(&'a AppTranscriptMessage),
    Text(&'a CompactTextRow),
}

impl<'a> TranscriptRowRef<'a> {
    pub(crate) fn preview_input(self) -> (bool, &'a str) {
        match self {
            Self::Full(row) => (row.role == "user", row.text.as_str()),
            Self::Text(row) => (row.role == MessageRole::User, row.text.as_str()),
        }
    }
}

impl DisplayRows {
    pub(super) fn rows(&self) -> impl Iterator<Item = TranscriptRowRef<'_>> {
        let (full, text): (&[_], &[_]) = match self {
            Self::Full(rows) => (rows, &[]),
            Self::Text(rows) => (&[], rows),
        };
        full.iter()
            .map(TranscriptRowRef::Full)
            .chain(text.iter().map(TranscriptRowRef::Text))
    }

    pub(super) fn visit(&self, visit: impl FnMut(TranscriptRowRef<'_>)) {
        self.rows().for_each(visit);
    }

    pub(super) fn len(&self) -> usize {
        match self {
            Self::Full(rows) => rows.len(),
            Self::Text(rows) => rows.len(),
        }
    }

    pub(super) fn preview(&self) -> super::TextPreview {
        let mut preview = super::TextPreview::default();
        preview.observe_rows(self.rows().map(TranscriptRowRef::preview_input));
        preview
    }

    pub(super) fn user_rows(&self) -> Vec<usize> {
        self.rows()
            .enumerate()
            .filter_map(|(index, row)| row.preview_input().0.then_some(index))
            .collect()
    }

    pub(super) fn copy_range(&self, range: std::ops::Range<usize>) -> Vec<AppTranscriptMessage> {
        match self {
            Self::Full(rows) => rows[range].to_vec(),
            Self::Text(rows) => rows[range].iter().map(CompactTextRow::copy_full).collect(),
        }
    }

    pub(crate) fn into_full(self) -> Vec<AppTranscriptMessage> {
        match self {
            Self::Full(rows) => rows,
            Self::Text(rows) => {
                let mut full = Vec::with_capacity(rows.len());
                full.extend(rows.into_iter().map(CompactTextRow::into_full));
                full
            }
        }
    }
}

#[derive(Clone)]
pub(crate) struct CompactTextRow {
    pub(crate) message_id: MessageId,
    pub(crate) timestamp_ms: i64,
    pub(crate) phase: Option<MessagePhase>,
    pub(crate) role: MessageRole,
    pub(crate) text: TextBody,
}

impl CompactTextRow {
    pub(crate) fn into_full(self) -> AppTranscriptMessage {
        Self::full_row(
            self.message_id,
            self.timestamp_ms,
            self.phase,
            &self.role,
            self.text.into_string(),
        )
    }

    fn copy_full(&self) -> AppTranscriptMessage {
        // A pending page borrows its source. We need the output String but
        // don't need a temporary owner of a shared text allocation.
        Self::full_row(
            self.message_id,
            self.timestamp_ms,
            self.phase,
            &self.role,
            self.text.as_str().to_owned(),
        )
    }

    fn full_row(
        message_id: MessageId,
        timestamp_ms: i64,
        phase: Option<MessagePhase>,
        role: &MessageRole,
        text: String,
    ) -> AppTranscriptMessage {
        AppTranscriptMessage {
            turn_metrics: None,
            message_id: Some(message_id),
            timestamp_ms: Some(timestamp_ms),
            phase,
            role: transcript_role(role).to_owned(),
            text,
            images: Vec::new(),
            tool: None,
            subagent: None,
            streaming: false,
        }
    }
}

pub(crate) fn transcript_role(role: &MessageRole) -> &'static str {
    match role {
        MessageRole::System | MessageRole::Developer => "system",
        MessageRole::User => "user",
        MessageRole::Assistant => "assistant",
        MessageRole::Tool => "system",
        _ => "system",
    }
}

// Match AppTranscriptMessage's declaration order even in preserve_order.
#[derive(Serialize)]
struct TextWire<'a, T = &'a AppTranscriptTool> {
    message_id: Option<MessageId>,
    timestamp_ms: Option<i64>,
    phase: Option<MessagePhase>,
    role: &'a str,
    text: &'a str,
    images: &'a [ImageRef],
    tool: Option<T>,
    subagent: Option<&'a AppTranscriptSubagent>,
    streaming: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    turn_metrics: Option<&'a AppTurnMetrics>,
}

impl CompactTextRow {
    fn wire(&self) -> TextWire<'_> {
        TextWire {
            message_id: Some(self.message_id),
            timestamp_ms: Some(self.timestamp_ms),
            phase: self.phase,
            role: transcript_role(&self.role),
            text: self.text.as_str(),
            images: &[],
            tool: None,
            subagent: None,
            streaming: false,
            turn_metrics: None,
        }
    }

    pub(crate) fn bytes_within(&self, budget: usize) -> Option<usize> {
        if self.text.as_str().len() < WIDE_TEXT_BYTES {
            return crate::json_size::encoded_len(self, budget);
        }
        self.wire().count_wide_text(budget)
    }
}

impl Serialize for CompactTextRow {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.wire().serialize(serializer)
    }
}

pub(crate) const WIDE_TEXT_BYTES: usize = 64 * 1024;

pub(crate) fn full_transcript_row_bytes(
    row: &AppTranscriptMessage,
    budget: usize,
) -> Option<usize> {
    if let Some(tool) = row.tool.as_ref()
        && let Some(result) = tool.result.as_deref()
        && result.len() >= WIDE_TEXT_BYTES
    {
        // Keep the non-body fields on the serializer. A large tool result
        // often has an empty row text, but the result is also a JSON string.
        return full_wire(row, Some(ToolResultShell::new(tool)))
            .count_wide_tool_result(budget, result);
    }
    if row.text.len() < WIDE_TEXT_BYTES {
        return crate::json_size::encoded_len(row, budget);
    }
    full_wire(row, row.tool.as_ref()).count_wide_text(budget)
}

fn full_wire<T>(row: &AppTranscriptMessage, tool: Option<T>) -> TextWire<'_, T> {
    // Destructure explicitly so a new wire field cannot silently go uncounted.
    let AppTranscriptMessage {
        message_id,
        timestamp_ms,
        phase,
        role,
        text,
        images,
        tool: _,
        subagent,
        streaming,
        turn_metrics,
    } = row;
    TextWire {
        message_id: *message_id,
        timestamp_ms: *timestamp_ms,
        phase: *phase,
        role,
        text,
        images,
        tool,
        subagent: subagent.as_ref(),
        streaming: *streaming,
        turn_metrics: turn_metrics.as_deref(),
    }
}

// Shape of an AppTranscriptTool with a present, empty result. The caller
// substitutes only that string's content length; every other value is borrowed.
#[derive(Serialize)]
struct ToolResultShell<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_call_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    terminal: Option<&'a crate::contracts::ToolTerminalRef>,
    call_id: &'a str,
    name: &'a str,
    args: &'a serde_json::Value,
    effective_args: Option<&'a serde_json::Value>,
    status: &'a str,
    result: &'static str,
    metadata: &'a serde_json::Value,
}

impl<'a> ToolResultShell<'a> {
    fn new(tool: &'a AppTranscriptTool) -> Self {
        let AppTranscriptTool {
            parent_call_id,
            terminal,
            call_id,
            name,
            args,
            effective_args,
            status,
            result: _,
            metadata,
        } = tool;
        Self {
            parent_call_id: parent_call_id.as_deref(),
            terminal: terminal.as_ref(),
            call_id,
            name,
            args,
            effective_args: effective_args.as_ref(),
            status,
            result: "",
            metadata,
        }
    }
}

impl<T: Serialize> TextWire<'_, T> {
    // The row format already guarantees a present string for text. Let Serde
    // size all other fields and its delimiters, then count only escape growth
    // on the valid UTF-8 body. Neither counting pass creates JSON bytes.
    #[inline(never)]
    fn count_wide_text(self, budget: usize) -> Option<usize> {
        let bytes = self.text.as_bytes();
        let room = budget.checked_sub(bytes.len())?;
        let shell = crate::json_size::encoded_len(&Self { text: "", ..self }, room)?;
        let room = spend_json_escapes(bytes, room - shell)?;
        Some(budget - room)
    }

    fn count_wide_tool_result(self, budget: usize, result: &str) -> Option<usize> {
        // The shell already supplies the result's quotes. Count the row's
        // original fields and text exactly once, then the result's escapes.
        let without_raw_result = budget.checked_sub(result.len())?;
        let shell = self.count_wide_text(without_raw_result)?;
        let room = spend_json_escapes(result.as_bytes(), without_raw_result - shell)?;
        Some(budget - room)
    }
}

#[inline(always)]
fn spend_json_escapes(bytes: &[u8], mut room: usize) -> Option<usize> {
    for chunk in bytes.chunks(4_096) {
        // A compact JSON escape adds at most five bytes per input byte.
        // Bound the sum in u16 so release builds can group byte work.
        let (words, _) = chunk.as_chunks::<8>();
        let plain = words
            .iter()
            .position(word_needs_json_escape)
            .unwrap_or(words.len())
            * 8;
        let extras = chunk[plain..]
            .iter()
            .map(|&b| {
                let short_control = matches!(b, b'\x08'..=b'\x0a' | b'\x0c'..=b'\x0d');
                let short = short_control || matches!(b, b'"' | b'\\');
                u16::from(short) + 5 * u16::from(b < b' ' && !short_control)
            })
            .sum::<u16>();
        room = room.checked_sub(usize::from(extras))?;
    }
    Some(room)
}

// Test for any matching byte; inter-lane borrow can set extra high bits,
// but cannot change whether at least one byte matched.
fn word_needs_json_escape(bytes: &[u8; 8]) -> bool {
    fn any_zero(w: u64) -> bool {
        w.wrapping_sub(u64::from_ne_bytes([1; 8])) & !w & u64::from_ne_bytes([0x80; 8]) != 0
    }
    let w = u64::from_ne_bytes(*bytes);
    any_zero(w & u64::from_ne_bytes([0xe0; 8]))
        || any_zero(w ^ u64::from_ne_bytes([b'"'; 8]))
        || any_zero(w ^ u64::from_ne_bytes([b'\\'; 8]))
}

#[cfg(test)]
#[test]
fn wide_row_budget_matches_actual_wire_with_metrics_and_escapes() {
    for background in [0, b' ', b'x', 0x80, 0xff] {
        for byte in 0..=u8::MAX {
            for lane in 0..8 {
                let mut bytes = [background; 8];
                bytes[lane] = byte;
                assert_eq!(
                    word_needs_json_escape(&bytes),
                    bytes.iter().any(|&b| b < b' ' || matches!(b, b'"' | b'\\'))
                );
            }
        }
    }
    let body = format!(
        "{}{}",
        "Unicode 🦀 é\u{2028}".repeat(4_096),
        "\0\t\\\"\n\r\u{0008}\u{000c}\u{001f}".repeat(800)
    );
    let compact = CompactTextRow {
        message_id: MessageId::from_u128(7),
        timestamp_ms: i64::MIN,
        phase: Some(MessagePhase::FinalAnswer),
        role: MessageRole::Assistant,
        text: body.into(),
    };
    let mut full = compact.clone().into_full();
    assert!(full.text.len() >= WIDE_TEXT_BYTES);
    let compact_len = serde_json::to_vec(&compact).unwrap().len();
    for budget in [0, compact_len - 1, compact_len, compact_len + 1] {
        assert_eq!(
            compact.bytes_within(budget),
            (compact_len <= budget).then_some(compact_len)
        );
    }
    full.streaming = true;
    full.role = "\0assistant 🦀".into();
    full.turn_metrics = Some(Box::new(AppTurnMetrics {
        models: Vec::new(),
        input_tokens: None,
        cached_input_tokens: Some(u64::MAX),
        output_tokens: Some(4),
        elapsed_ms: None,
    }));
    full.tool = Some(AppTranscriptTool {
        parent_call_id: Some("root".into()),
        terminal: None,
        call_id: "a".into(),
        name: "probe".into(),
        args: serde_json::json!({"requested": [10, true, "\n"]}),
        effective_args: Some(serde_json::json!({"effective":false})),
        status: "done".into(),
        result: Some("и\\n".into()),
        metadata: serde_json::Value::Null,
    });
    let len = serde_json::to_vec(&full).unwrap().len();
    for budget in [64, len - 1, len, len + 1] {
        assert_eq!(
            full_transcript_row_bytes(&full, budget),
            (len <= budget).then_some(len)
        );
    }
}

#[cfg(test)]
#[test]
fn wide_tool_result_budget_preserves_the_serialized_row_and_option_fields() {
    for (text, terminal) in [("", false), (" \t終", true), ("long 🦀 row\n", true)] {
        for length in [
            WIDE_TEXT_BYTES - 1,
            WIDE_TEXT_BYTES,
            WIDE_TEXT_BYTES + 1,
            250_018,
        ] {
            let show = text.repeat(if length == 250_018 { 11_000 } else { 1 });
            let mut row = CompactTextRow {
                message_id: MessageId::from_u128(29),
                timestamp_ms: -22,
                phase: Some(MessagePhase::Commentary),
                role: MessageRole::Assistant,
                text: show.into(),
            }
            .into_full();
            let prefix = "\0\u{0008}\r\n\\\"\u{001f}🦀";
            row.tool = Some(AppTranscriptTool {
                parent_call_id: terminal.then(|| "parent Ω".into()),
                terminal: terminal.then(|| crate::contracts::ToolTerminalRef {
                    id: uuid::Uuid::nil(),
                    title: "term\n".into(),
                    tty: true,
                }),
                call_id: "history-call".into(),
                name: "read_file".into(),
                args: serde_json::json!({"path":"src/lib.rs","headers":["α\n",false]}),
                effective_args: terminal.then(|| serde_json::json!({"path":"src/extra.rs"})),
                status: "done".into(),
                result: Some(
                    prefix.repeat(length / prefix.len()) + &"z".repeat(length % prefix.len()),
                ),
                metadata: serde_json::json!({"duration_ms":55,"reason":"actual\nvalue"}),
            });
            let exact = serde_json::to_vec(&row).unwrap().len();
            for budget in [0, row.text.len(), exact - 1, exact, exact + 1] {
                assert_eq!(
                    full_transcript_row_bytes(&row, budget),
                    (exact <= budget).then_some(exact)
                );
            }
            let tool = row.tool.as_ref().unwrap();
            let mut empty = tool.clone();
            empty.result.as_mut().unwrap().clear();
            assert_eq!(
                serde_json::to_vec(&ToolResultShell::new(tool)).unwrap(),
                serde_json::to_vec(&empty).unwrap(),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_text_range_keeps_owned_and_shared_rows_in_wire_order() {
        let shared = std::sync::Arc::new("описание 🦀 \r\n".repeat(32));
        let first = CompactTextRow {
            message_id: MessageId::from_u128(1),
            timestamp_ms: -17,
            phase: Some(MessagePhase::Commentary),
            role: MessageRole::Assistant,
            text: TextBody::Shared(shared.clone()),
        };
        let second = CompactTextRow {
            message_id: MessageId::from_u128(2),
            timestamp_ms: 32,
            phase: None,
            role: MessageRole::User,
            text: "ask".to_owned().into(),
        };
        let expected = serde_json::to_vec(&[&first, &second]).unwrap();
        let rows = DisplayRows::Text(vec![first, second]);
        let copied = rows.copy_range(0..2);
        assert_eq!(serde_json::to_vec(&copied).unwrap(), expected);
        assert_eq!(rows.copy_range(1..1).len(), 0);
        assert_eq!(std::sync::Arc::strong_count(&shared), 2);
        assert_ne!(copied[0].text.as_ptr(), shared.as_ptr());
    }

    #[test]
    fn dense_text_keeps_role_phase_signed_date_and_fallback_wire() {
        for (role, expected_role, phase, timestamp_ms) in [
            (MessageRole::User, "user", None, i64::MIN),
            (
                MessageRole::Assistant,
                "assistant",
                Some(MessagePhase::FinalAnswer),
                i64::MAX,
            ),
            (
                MessageRole::System,
                "system",
                Some(MessagePhase::Commentary),
                -8,
            ),
            (MessageRole::Developer, "system", None, 0),
            (MessageRole::Tool, "system", None, 234),
        ] {
            let row = CompactTextRow {
                message_id: MessageId::nil(),
                timestamp_ms,
                phase,
                role,
                text: "line\\n𝄞🦀\\u{0}\\\\".repeat(97).into(),
            };
            let text_owner = row.text.as_str().as_ptr();
            let compact = serde_json::to_vec(&row).unwrap();
            let full = DisplayRows::Text(vec![row]).into_full();
            assert_eq!(full[0].text.as_ptr(), text_owner);
            assert_eq!(full[0].role, expected_role);
            assert_eq!(full[0].timestamp_ms, Some(timestamp_ms));
            assert_eq!(full[0].phase, phase);
            assert_eq!(compact, serde_json::to_vec(&full[0]).unwrap());
        }
    }
}
