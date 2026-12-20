//! Compact context statistics shared by live reads and the SQLite display index.
#[cfg(not(unix))]
use std::fmt;
use std::path::Path;

use crate::model_standard::{CanonicalMessage, ContentPart, MessageRole};
use proteus_contracts::app_protocol::AppContextHistorySummary;
use serde_json::Value;

const NULL_JSON_BYTES: usize = b"null".len();

fn json_bytes(value: &impl serde::Serialize) -> usize {
    crate::json_size::encoded_len(value, usize::MAX).unwrap_or_default()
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

pub(crate) fn summarize_context_history(messages: &[CanonicalMessage]) -> AppContextHistorySummary {
    let mut summary = AppContextHistorySummary::default();
    summary.messages = messages.len();
    let mut bytes = 0usize;
    for message in messages {
        bytes += value_bytes(&message.metadata) + 4;
        note_role(&mut summary, &message.role);
        if let Some(len) = message.parts.stored_plain_body_bytes() {
            bytes += len;
            message.parts.for_each_binding(|_, _, result| {
                if result.is_some() {
                    summary.tool_results += 1;
                    bytes += NULL_JSON_BYTES;
                }
            });
            continue;
        }
        message.parts.with_parts(|parts| {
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
                        bytes +=
                            path_display_bytes(path) + content.as_deref().unwrap_or_default().len();
                    }
                    ContentPart::ToolCall { call } => {
                        bytes += call.name.len() + value_bytes(&call.args);
                    }
                    ContentPart::ToolResult { result } => {
                        summary.tool_results += 1;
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
                    _ => {}
                }
            }
        });
    }
    summary.estimated_tokens = estimate_tokens_from_bytes(bytes);
    summary
}

/// Counts over authoritative one-text-part rows as their compact owners are built.
pub(super) struct PlainHistoryContext {
    summary: AppContextHistorySummary,
    bytes: usize,
}

impl PlainHistoryContext {
    pub(super) fn new(messages: usize) -> Self {
        Self {
            summary: AppContextHistorySummary {
                messages,
                ..Default::default()
            },
            bytes: 0,
        }
    }

    pub(super) fn observe(&mut self, role: &MessageRole, text_bytes: usize) {
        note_role(&mut self.summary, role);
        self.bytes += NULL_JSON_BYTES + 4 + text_bytes;
    }

    pub(super) fn finish(mut self) -> AppContextHistorySummary {
        self.summary.estimated_tokens = estimate_tokens_from_bytes(self.bytes);
        self.summary
    }
}

fn note_role(summary: &mut AppContextHistorySummary, role: &MessageRole) {
    match role {
        MessageRole::User => summary.user_messages += 1,
        MessageRole::Assistant => summary.assistant_messages += 1,
        MessageRole::System | MessageRole::Developer => summary.system_messages += 1,
        MessageRole::Tool => {}
        _ => {}
    }
}

fn estimate_tokens_from_bytes(bytes: usize) -> u32 {
    if bytes == 0 {
        0
    } else {
        u32::try_from((bytes / 4).max(1)).unwrap_or(u32::MAX)
    }
}
