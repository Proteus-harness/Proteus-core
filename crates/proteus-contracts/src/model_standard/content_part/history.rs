//! Derived facts for the immutable part array only. Never accept these hints
//! from the wire or key them by a message ID; the envelope can change alone.
use super::{CanonicalMessage, CanonicalPart, ContentPart};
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
    use crate::domain::ToolContent;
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

// Common empty metadata and argument containers have fixed compact JSON sizes.
fn value_bytes(value: &Value) -> usize {
    match value {
        Value::Null => NULL_JSON_BYTES,
        Value::Object(fields) if fields.is_empty() => b"{}".len(),
        Value::Array(items) if items.is_empty() => b"[]".len(),
        _ => json_bytes(value),
    }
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
                    + result.content.iter().map(json_bytes).sum::<usize>();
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
