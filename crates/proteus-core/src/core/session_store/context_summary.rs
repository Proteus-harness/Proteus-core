//! Compact context statistics shared by live reads and the SQLite display index.
use crate::model_standard::{CanonicalMessage, MessageRole};
use proteus_contracts::app_protocol::AppContextHistorySummary;

const NULL_JSON_BYTES: usize = b"null".len();

pub(crate) fn summarize_context_history(messages: &[CanonicalMessage]) -> AppContextHistorySummary {
    let mut summary = AppContextHistorySummary::default();
    summary.messages = messages.len();
    let mut bytes = 0usize;
    for message in messages {
        note_role(&mut summary, &message.role);
        let (size, results) = message.history_context_size();
        bytes += size + 4;
        summary.tool_results += results;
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
