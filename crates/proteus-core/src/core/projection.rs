//! A display hint about the most recent direct sample, not a second history.
//! Match stable identities on both sides of BeforeModel. Never hydrate cold
//! message parts, send the hint to the provider, or consult it for replay.
use crate::{
    domain::MessageId,
    model_standard::{CanonicalMessage, MessageRole},
};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
};
use uuid::Uuid;

// Keep the same ceiling as indexed history. An ambiguous or excessive input
// loses the optional decoration, never eligibility for sampling.
const ROWS: usize = 32_768;
const CALL_BYTES: usize = 512 * 1024;

#[derive(Default, Clone)]
pub(crate) struct Visibility(Arc<Mutex<Arc<Excluded>>>);

#[derive(Default, serde::Serialize)]
pub(crate) struct Excluded {
    pub(crate) revision: Uuid,
    messages: Vec<MessageId>,
    tools: Vec<String>,
}

pub(super) struct Candidates {
    messages: Vec<MessageId>,
    tools: Vec<(MessageId, String)>,
}

impl Candidates {
    pub(super) fn capture(rows: &[CanonicalMessage]) -> Option<Self> {
        if rows.len() > ROWS {
            return None;
        }
        let mut budget = CALL_BYTES;
        let mut messages = Vec::new();
        let mut tools = Vec::new();
        for row in rows {
            match row.role {
                MessageRole::Assistant => messages.push(row.id),
                MessageRole::Tool => {
                    if let Some(id) = row.tool_call_id.as_ref().filter(|s| !s.is_empty()) {
                        budget = budget.checked_sub(id.len())?;
                        tools.push((row.id, id.clone()));
                    }
                }
                _ => {}
            }
        }
        Some(Self { messages, tools })
    }

    fn removed(mut self, after: &[CanonicalMessage]) -> Excluded {
        if after.len() > ROWS {
            return Excluded::default();
        }
        let retained: HashSet<_> = after.iter().map(|m| m.id).collect();
        self.messages.retain(|id| !retained.contains(id));
        // Tool rows in the transcript have a call ID, not a message ID. A
        // reused ID must never decorate an unrelated, still visible result.
        let mut once = HashSet::new();
        let mut ambiguous = HashSet::new();
        for (_, call) in &self.tools {
            if !once.insert(call) {
                ambiguous.insert(call.as_str());
            }
        }
        // A hook can substitute a new row under the old provider call ID.
        // Its result is still represented even though the row ID changed.
        for row in after.iter().filter(|row| row.role == MessageRole::Tool) {
            if let Some(id) = &row.tool_call_id {
                ambiguous.insert(id.as_str());
            }
        }
        let tools = self
            .tools
            .iter()
            .filter(|(id, call)| !retained.contains(id) && !ambiguous.contains(call.as_str()))
            .map(|(_, call)| call.clone())
            .collect();
        Excluded {
            revision: Uuid::nil(),
            messages: self.messages,
            tools,
        }
    }
}

impl Visibility {
    pub(crate) fn snapshot(&self) -> Arc<Excluded> {
        self.0.lock().unwrap().clone()
    }
    pub(super) fn publish(&self, before: Option<Candidates>, after: &[CanonicalMessage]) {
        let mut next = before.map(|c| c.removed(after)).unwrap_or_default();
        let mut last = self.0.lock().unwrap();
        if last.messages != next.messages || last.tools != next.tools {
            next.revision = Uuid::new_v4();
            *last = Arc::new(next);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn projections_follow_ids_not_text_and_never_annotate_ambiguous_calls() {
        let user = CanonicalMessage::text(MessageRole::User, "same");
        let assistant = || CanonicalMessage::text(MessageRole::Assistant, "same");
        let tool = |s: &str| {
            CanonicalMessage::text(MessageRole::Tool, "private payload").with_tool_call_id(s.into())
        };
        let rows = [
            user,
            assistant(),
            assistant(),
            tool("call"),
            tool("other"),
            tool("other"),
        ];
        let view = Visibility::default();
        let update = || {
            view.publish(
                Candidates::capture(&rows),
                &[rows[2].clone(), rows[5].clone()],
            )
        };
        update();
        let first = view.snapshot();
        assert_eq!(first.messages, vec![rows[1].id]);
        assert_eq!(first.tools, ["call"]);
        assert!(!serde_json::to_string(&*first).unwrap().contains("payload"));
        update();
        assert_eq!(first.revision, view.snapshot().revision);
        view.publish(Candidates::capture(&rows), &[tool("call")]);
        assert!(view.snapshot().tools.is_empty());
        view.publish(Candidates::capture(&rows), &rows);
        let restored = view.snapshot();
        assert_ne!(first.revision, restored.revision);
        assert!(restored.messages.is_empty() && restored.tools.is_empty());
        assert!(Candidates::capture(&[tool(&"a".repeat(CALL_BYTES + 1))]).is_none());
    }
}
