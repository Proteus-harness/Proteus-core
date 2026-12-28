//! Derived facts for the immutable part array only. Never accept these hints
//! from the wire or key them by a message ID; the envelope can change alone.
use super::{CanonicalMessage, CanonicalPart, ContentPart};
use crate::domain::ToolContent;
use serde_json::Value;
#[cfg(not(unix))]
use std::fmt;
use std::path::Path;

impl CanonicalMessage {
    /// Only structured fields can contain keys affected by journal redaction.
    /// Always recheck the independently mutable envelope, even on a cache hit.
    pub fn can_share_for_redaction(&self) -> bool {
        !has_sensitive_key(&self.metadata)
            && match self.parts.record() {
                Some(record) => record.redaction_safe,
                None => self.parts.with_parts(redaction_safe),
            }
    }

    /// Unrounded byte contribution (excluding per-message overhead) and tool
    /// result count used by the context display. No read of paged bodies.
    pub fn history_context_size(&self) -> (usize, usize) {
        let (bytes, results) = match self.parts.record() {
            Some(record) => (
                record.context_bytes,
                record
                    .bindings()
                    .iter()
                    .filter(|b| b.result.is_some())
                    .count(),
            ),
            None => self.parts.with_parts(context_size),
        };
        (bytes + value_bytes(&self.metadata), results)
    }
}

pub(super) fn redaction_safe(parts: &[CanonicalPart]) -> bool {
    parts.iter().all(|part| shareable(&part.payload))
}

fn has_sensitive_key(value: &Value) -> bool {
    match value {
        Value::Object(map) => map
            .iter()
            .any(|(key, item)| is_sensitive_history_key(key) || has_sensitive_key(item)),
        Value::Array(items) => items.iter().any(has_sensitive_key),
        _ => false,
    }
}

fn shareable(payload: &ContentPart) -> bool {
    match payload {
        ContentPart::Text { .. }
        | ContentPart::Reasoning { .. }
        | ContentPart::ReasoningSummary { .. } => true,
        ContentPart::ToolCall { call } => {
            // Raw arguments are an opaque string on the wire. Only structured
            // arguments can contain keys visited by journal redaction.
            let crate::domain::ToolCall {
                id: _,
                name: _,
                args,
                surface: _,
                raw_arguments: _,
            } = call;
            !has_sensitive_key(args)
        }
        ContentPart::ToolResult { result } => {
            !has_sensitive_key(&result.metadata)
                && result.content.iter().all(|item| match item {
                    ToolContent::Text { .. }
                    | ToolContent::Image { .. }
                    | ToolContent::Binary { .. } => true,
                    ToolContent::Json { value } => !has_sensitive_key(value),
                    _ => false,
                })
        }
        _ => false,
    }
}

const SENSITIVE_KEYS: &[&str] = &[
    "authorization",
    "api_key",
    "access_token",
    "refresh_token",
    "session_token",
    "password",
    "secret",
    "cookie",
    "set_cookie",
];

/// Journal key matching is shared by the serializer and immutable history pages.
pub fn is_sensitive_history_key(key: &str) -> bool {
    SENSITIVE_KEYS.iter().any(|expected| {
        key.len() == expected.len()
            && key.bytes().zip(expected.bytes()).all(|(actual, expected)| {
                actual.eq_ignore_ascii_case(&expected) || (actual == b'-' && expected == b'_')
            })
    })
}

const NULL_JSON_BYTES: usize = b"null".len();

fn json_bytes(value: &impl serde::Serialize) -> usize {
    crate::json_size::encoded_len(value).unwrap_or_default()
}

const LARGE_JSON_STRING_BYTES: usize = 64 * 1024;

// A high bit marks at least one zero byte in the word. Borrowing can
// mark an additional byte next to a zero, so use only the any-byte result.
fn has_zero_byte(word: u64) -> bool {
    const BYTE_ONES: u64 = u64::from_ne_bytes([1; 8]);
    const BYTE_HIGH_BITS: u64 = u64::from_ne_bytes([0x80; 8]);
    word.wrapping_sub(BYTE_ONES) & !word & BYTE_HIGH_BITS != 0
}

fn has_json_escape_byte(word: &[u8; 8]) -> bool {
    let word = u64::from_ne_bytes(*word);
    has_zero_byte(word & u64::from_ne_bytes([0xe0; 8]))
        || has_zero_byte(word ^ u64::from_ne_bytes([b'"'; 8]))
        || has_zero_byte(word ^ u64::from_ne_bytes([b'\\'; 8]))
}

// UTF-8 is already valid in an `str`. Only ASCII escapes change the length
// of its contents in compact JSON; quotes surrounding it are not included.
fn json_string_content_bytes(text: &str) -> Option<usize> {
    text.as_bytes()
        .chunks(4_096)
        .try_fold(text.len(), |len, chunk| {
            len.checked_add(usize::from(json_escape_bytes(chunk)))
        })
}

// A chunk is at most 4096 bytes. Five extra bytes per escaped byte fit
// in u16; the short singleton case shares the same escape counting.
#[inline]
fn json_escape_bytes(chunk: &[u8]) -> u16 {
    // Media data and prose often have long unchanged spans.
    let (words, _) = chunk.as_chunks::<8>();
    let plain = words
        .iter()
        .position(has_json_escape_byte)
        .unwrap_or(words.len())
        * 8;
    scalar_json_escape_bytes(&chunk[plain..])
}

#[inline]
fn scalar_json_escape_bytes(chunk: &[u8]) -> u16 {
    chunk
        .iter()
        .map(|&byte| {
            let short_control = matches!(byte, b'\x08'..=b'\x0A' | b'\x0C'..=b'\x0D');
            let short = short_control || byte == b'"' || byte == b'\\';
            u16::from(short) + 5 * u16::from(byte < 0x20 && !short_control)
        })
        .sum()
}

fn shallow_string_content_bytes(text: &str) -> Option<usize> {
    if text.len() < LARGE_JSON_STRING_BYTES {
        return json_string_content_bytes(text);
    }
    text.as_bytes()
        .chunks(4_096)
        .try_fold(text.len(), |length, chunk| {
            let (words, tail) = chunk.as_chunks::<8>();
            let first = words
                .iter()
                .position(has_json_escape_byte)
                .unwrap_or(words.len());
            let remaining = &words[first..];
            let extras = if remaining
                .iter()
                .take(8)
                .filter(|word| has_json_escape_byte(word))
                .count()
                >= 6
            {
                // Dense escaped data favors the straight-line count.
                scalar_json_escape_bytes(&chunk[first * 8..])
            } else {
                // A line break does not make the rest of the chunk dense.
                // Re-admit clean words cheaply, including ordinary Unicode.
                remaining
                    .iter()
                    .filter(|word| has_json_escape_byte(word))
                    .map(|word| scalar_json_escape_bytes(word))
                    .sum::<u16>()
                    + scalar_json_escape_bytes(tail)
            };
            length.checked_add(usize::from(extras))
        })
}

// Common empty metadata and argument containers have fixed compact JSON sizes.
fn value_bytes(value: &Value) -> usize {
    match value {
        Value::Null => NULL_JSON_BYTES,
        Value::Object(fields) if fields.is_empty() => b"{}".len(),
        Value::Object(fields) if fields.len() == 1 => {
            // A path argument often has one short string field. Count both
            // escaped strings and fixed object punctuation directly.
            const SHORT_FIELD_BYTES: usize = 64;
            if let Some((key, Value::String(text))) = fields.iter().next()
                && key.len() <= SHORT_FIELD_BYTES
                && text.len() <= SHORT_FIELD_BYTES
            {
                key.len()
                    + text.len()
                    + b"{\"\":\"\"}".len()
                    + usize::from(json_escape_bytes(key.as_bytes()))
                    + usize::from(json_escape_bytes(text.as_bytes()))
            } else {
                wide_scalar_object_bytes(fields).unwrap_or_else(|| json_bytes(value))
            }
        }
        Value::Object(fields) if fields.len() <= 8 => {
            wide_scalar_object_bytes(fields).unwrap_or_else(|| json_bytes(value))
        }
        Value::Array(items) if items.is_empty() => b"[]".len(),
        Value::String(text) if text.len() >= LARGE_JSON_STRING_BYTES => {
            json_string_content_bytes(text)
                .and_then(|length| length.checked_add(b"\"\"".len()))
                .unwrap_or_else(|| json_bytes(value))
        }
        _ => json_bytes(value),
    }
}

// The common large write/patch request has a few scalar fields around
// its text. Prove the whole shape before touching a large string. Nested
// values retain the authoritative serializer without a speculative body scan.
fn wide_scalar_object_bytes(fields: &serde_json::Map<String, Value>) -> Option<usize> {
    // In regular request envelopes the large content is up front,
    // usually beside a path. Don't scan the entire ordinary small map
    // looking for a later optimization opportunity.
    if !fields
        .values()
        .take(2)
        .any(|field| matches!(field, Value::String(text) if text.len() >= LARGE_JSON_STRING_BYTES))
    {
        return None;
    }
    for (key, field) in fields {
        if key.len() > 256 || matches!(field, Value::Array(_) | Value::Object(_)) {
            return None;
        }
    }

    // Match compact serde_json: braces, commas, quoted keys and colons.
    let punctuation = 2 + fields.len().saturating_sub(1) + fields.len() * 3;
    fields.iter().try_fold(punctuation, |bytes, (key, field)| {
        let key_bytes = json_string_content_bytes(key)?;
        let field_bytes = match field {
            Value::String(text) => shallow_string_content_bytes(text)?.checked_add(2)?,
            Value::Null => NULL_JSON_BYTES,
            Value::Bool(true) => b"true".len(),
            Value::Bool(false) => b"false".len(),
            Value::Number(number) => crate::json_size::encoded_len(number).ok()?,
            _ => return None,
        };
        bytes.checked_add(key_bytes)?.checked_add(field_bytes)
    })
}

fn tool_content_bytes(item: &ToolContent) -> usize {
    // ToolContent::Text always writes the tagged object and one required
    // string. Reuse the bounded escape counter for the usual short item.
    if let ToolContent::Text { text } = item
        && text.len() <= 256
    {
        return br#"{"type":"text","text":""}"#.len()
            + text.len()
            + usize::from(json_escape_bytes(text.as_bytes()));
    }
    // Count field names, tags and quotes by the real serializer with empty
    // strings. Only replace the contents of unconditional string fields;
    // arbitrary JSON and ordinary small results retain the normal path.
    let large = |text: &str| text.len() >= LARGE_JSON_STRING_BYTES;
    let (shell, text, mime) = match item {
        ToolContent::Text { text } if large(text) => (
            ToolContent::Text {
                text: String::new(),
            },
            text,
            "",
        ),
        ToolContent::Json {
            value: Value::String(text),
        } if large(text) => (
            ToolContent::Json {
                value: Value::String(String::new()),
            },
            text,
            "",
        ),
        ToolContent::Image { mime_type, data } if large(data) => (
            ToolContent::Image {
                mime_type: String::new(),
                data: String::new(),
            },
            data,
            mime_type.as_str(),
        ),
        ToolContent::Binary { mime_type, data } if large(data) => (
            ToolContent::Binary {
                mime_type: String::new(),
                data: String::new(),
            },
            data,
            mime_type.as_str(),
        ),
        _ => return json_bytes(item),
    };
    json_string_content_bytes(text)
        .and_then(|length| length.checked_add(json_string_content_bytes(mime)?))
        .and_then(|length| length.checked_add(json_bytes(&shell)))
        .unwrap_or_else(|| json_bytes(item))
}

// Unix displays path bytes as lossy UTF-8, without normalizing separators.
// Count the same valid chunks and per-chunk replacement directly.
#[cfg(unix)]
fn path_display_bytes(path: &Path) -> usize {
    use std::os::unix::ffi::OsStrExt;
    let bytes = path.as_os_str().as_bytes();
    if bytes.is_ascii() {
        return bytes.len();
    }
    bytes
        .utf8_chunks()
        .map(|chunk| {
            chunk.valid().len() + usize::from(!chunk.invalid().is_empty()) * '�'.len_utf8()
        })
        .sum()
}

#[cfg(not(unix))]
fn path_display_bytes(path: &Path) -> usize {
    struct ByteCount(usize);

    impl fmt::Write for ByteCount {
        fn write_str(&mut self, text: &str) -> fmt::Result {
            self.0 += text.len();
            Ok(())
        }
    }

    let mut count = ByteCount(0);
    fmt::write(&mut count, format_args!("{}", path.display()))
        .expect("counting path display bytes cannot fail");
    count.0
}

pub(super) fn context_size(parts: &[CanonicalPart]) -> (usize, usize) {
    let mut bytes = 0;
    let mut results = 0;
    for part in parts {
        match &part.payload {
            ContentPart::Text { text }
            | ContentPart::ReasoningSummary { text }
            | ContentPart::Reasoning { text, .. } => {
                bytes += text.len();
            }
            ContentPart::Context { chunk } => {
                bytes += chunk.source.len()
                    + chunk
                        .path
                        .as_ref()
                        .map(|path| path_display_bytes(path))
                        .unwrap_or_default()
                    + chunk.content.len()
                    + value_bytes(&chunk.metadata);
            }
            ContentPart::FileRef { path, content } => {
                bytes += path_display_bytes(path) + content.as_deref().unwrap_or_default().len();
            }
            ContentPart::ToolCall { call } => {
                bytes += call.name.len() + value_bytes(&call.args);
            }
            ContentPart::ToolResult { result } => {
                results += 1;
                bytes += result.output.len()
                    + result.error.as_deref().unwrap_or_default().len()
                    + value_bytes(&result.metadata)
                    + result.content.iter().map(tool_content_bytes).sum::<usize>();
            }
            ContentPart::Patch { patch } => {
                bytes += patch.content.len();
            }
            ContentPart::HostedToolActivity { activity } => {
                bytes += json_bytes(activity);
            }
            ContentPart::Citation { citation } => {
                bytes += json_bytes(citation);
            }
            ContentPart::Image { .. } | ContentPart::Opaque { .. } => {}
        }
    }
    (bytes, results)
}

#[cfg(test)]
mod exact_size_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn escape_probe_agrees_with_scalar_byte_classification_in_every_lane() {
        let escapes = |byte: u8| byte < 0x20 || byte == b'"' || byte == b'\\';
        for pad in [b'a', b'!', 0x80, 0xFF] {
            for index in 0..8 {
                for byte in 0..=u8::MAX {
                    let mut word = [pad; 8];
                    word[index] = byte;
                    assert_eq!(has_json_escape_byte(&word), word.into_iter().any(escapes));
                }
            }
        }
    }

    #[test]
    fn string_content_count_matches_compact_json_for_all_ascii_and_utf8() {
        let ascii: String = (0..=127).map(char::from).collect();
        let unit = format!("{ascii}🌍éЖ\u{2028}\u{2029}\u{0080}");
        let late_single_escape = format!("{}\0{}", "a".repeat(4_095), "z".repeat(4_099));
        let late_quote_per_chunk = format!("{}\\", "q".repeat(4_095)).repeat(24);
        for input in [
            String::new(),
            ascii,
            unit.clone(),
            unit.repeat(1_000),
            late_single_escape,
            late_quote_per_chunk,
        ] {
            let ordinary = serde_json::to_vec(&input).unwrap();
            assert_eq!(json_string_content_bytes(&input), Some(ordinary.len() - 2));
            assert_eq!(value_bytes(&Value::String(input)), ordinary.len());
        }
    }

    #[test]
    fn short_singleton_object_counts_exact_json_including_escapes() {
        for key in ["", "path", "\0\"\\ é文", "😀"] {
            for len in [0, 1, 7, 8, 9, 63, 64, 65, 128] {
                for suffix in ["", "é🦀", "\t\r\\\"\0"] {
                    let mut text = "x".repeat(len);
                    text.push_str(suffix);
                    let value = json!({ (key): text });
                    assert_eq!(
                        value_bytes(&value),
                        serde_json::to_vec(&value).unwrap().len()
                    );
                }
            }
        }
    }

    #[test]
    fn wide_scalar_object_count_preserves_all_compact_json_bytes() {
        let values = [
            "",
            "Réponse\u{2028} 电脑🦀",
            "line\n\t\r\0\u{0007}\u{0008}\u{000B}\u{000C}\"\\é🦀",
            "ASCII unchanged words;",
        ];
        for escaped in values {
            for len in [
                0,
                63,
                64,
                65,
                LARGE_JSON_STRING_BYTES - 1,
                LARGE_JSON_STRING_BYTES,
                LARGE_JSON_STRING_BYTES + 1,
            ] {
                let mut text = escaped.repeat(len / escaped.len().max(1));
                text.extend(std::iter::repeat_n('a', len - text.len()));
                for value in [
                    json!({"body":text}),
                    json!({"\t\"\0clé":text, "t":true, "f":false, "n":null, "num":-0.0, "u":u64::MAX, "i":i64::MIN, "short":"🦀\n"}),
                    json!({"body":text,"nested":[]}),
                    json!({"body":text,"nested":{"z":0.125}}),
                ] {
                    let want = serde_json::to_vec(&value).unwrap().len();
                    assert_eq!(value_bytes(&value), want);
                    let fields = value.as_object().unwrap();
                    assert_eq!(
                        wide_scalar_object_bytes(fields),
                        (len >= LARGE_JSON_STRING_BYTES && !fields.contains_key("nested"))
                            .then_some(want)
                    );
                }
            }
        }
    }

    #[test]
    fn short_structured_tool_text_keeps_its_exact_tagged_json_size() {
        assert_eq!(
            serde_json::to_vec(&ToolContent::Text {
                text: String::new()
            })
            .unwrap(),
            br#"{"type":"text","text":""}"#
        );
        let ascii: String = (0..=127).map(char::from).collect();
        for atom in ["plain", "多字节🦀\u{2028}", &ascii] {
            for len in [0, 1, 7, 8, 9, 63, 64, 65, 255, 256, 257, 1_024] {
                let mut text = atom.repeat(len / atom.len());
                text.extend(std::iter::repeat_n('a', len - text.len()));
                let item = ToolContent::Text { text };
                assert_eq!(
                    tool_content_bytes(&item),
                    serde_json::to_vec(&item).unwrap().len()
                );
            }
        }
    }

    #[test]
    fn summarized_tool_content_preserves_serde_size_at_and_above_large_gate() {
        let atom = "\0\x07\x08\t\n\x0B\x0C\r\"\\é🦀/";
        for len in [
            0,
            LARGE_JSON_STRING_BYTES - 1,
            LARGE_JSON_STRING_BYTES,
            LARGE_JSON_STRING_BYTES + 1,
            2 * LARGE_JSON_STRING_BYTES + 13,
        ] {
            let mut payload = atom.repeat(len / atom.len());
            payload.extend(std::iter::repeat_n('x', len - payload.len()));
            for item in [
                ToolContent::Text {
                    text: payload.clone(),
                },
                ToolContent::Json {
                    value: Value::String(payload.clone()),
                },
                ToolContent::Json {
                    value: json!({"nested":payload}),
                },
                ToolContent::Image {
                    mime_type: "image/\"pngé".into(),
                    data: payload.clone(),
                },
                ToolContent::Binary {
                    mime_type: String::new(),
                    data: payload,
                },
            ] {
                assert_eq!(
                    tool_content_bytes(&item),
                    serde_json::to_vec(&item).unwrap().len()
                );
            }
        }
    }
}
