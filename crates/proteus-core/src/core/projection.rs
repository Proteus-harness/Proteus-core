//! A display hint about the most recent direct sample, not a second history.
//! Match stable identities on both sides of BeforeModel. Never hydrate cold
//! message parts, send the hint to the provider, or consult it for replay.
use crate::{
    domain::MessageId,
    model_standard::{CanonicalMessage, MessageRole},
};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
};
use uuid::Uuid;

// Keep the same ceiling as indexed history. An ambiguous or excessive input
// loses the optional decoration, never eligibility for sampling.
const ROWS: usize = 32_768;
const CALL_BYTES: usize = 512 * 1024;
const MAX_SPARSE_TOOL_OMISSIONS: usize = 64;

#[derive(Default, Clone)]
pub(crate) struct Visibility(Arc<Mutex<Arc<Excluded>>>);

#[derive(Default, serde::Serialize)]
pub(crate) struct Excluded {
    pub(crate) revision: Uuid,
    messages: Vec<MessageId>,
    tools: Vec<String>,
}

pub(super) struct Candidates {
    input_rows: usize,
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
        Some(Self {
            input_rows: rows.len(),
            messages,
            tools,
        })
    }

    // Hooks that only add instructions or change text usually preserve the
    // selected row identities and their order. Prove that before allocating
    // any membership tables; a mismatch always uses the general projection.
    fn ordered_ids_survive(&self, after: &[CanonicalMessage]) -> bool {
        let mut messages = self.messages.as_slice();
        let mut tools = self.tools.as_slice();
        if messages.is_empty() && tools.is_empty() {
            return true;
        }
        // Keep the short path and typical truncation on the existing code.
        if self.input_rows < 128 || after.len() < self.input_rows {
            return false;
        }
        // Reject a changed tail before walking a long prefix. The probe is
        // bounded since an edited request can end in unrelated rows.
        let last = after.iter().rev().take(32).find(|row| {
            row.role == MessageRole::Assistant
                || (row.role == MessageRole::Tool
                    && row.tool_call_id.as_ref().is_some_and(|id| !id.is_empty()))
        });
        let tail_matches = last.is_some_and(|row| {
            let expected = if row.role == MessageRole::Assistant {
                messages.last()
            } else {
                tools.last().map(|(id, _)| id)
            };
            expected == Some(&row.id)
        });
        if !tail_matches {
            return false;
        }
        for row in after {
            match row.role {
                MessageRole::Assistant if let Some((id, rest)) = messages.split_first() => {
                    if *id != row.id {
                        return false;
                    }
                    messages = rest;
                }
                MessageRole::Tool
                    if row.tool_call_id.as_ref().is_some_and(|id| !id.is_empty())
                        && let Some(((id, _), rest)) = tools.split_first() =>
                {
                    if *id != row.id {
                        return false;
                    }
                    tools = rest;
                }
                _ => {}
            }
            if messages.is_empty() && tools.is_empty() {
                return true;
            }
        }
        false
    }

    fn removed(mut self, after: &[CanonicalMessage]) -> Excluded {
        if after.len() > ROWS || self.ordered_ids_survive(after) {
            return Excluded::default();
        }
        let retained: HashSet<_> = after.iter().map(|m| m.id).collect();
        self.messages.retain(|id| !retained.contains(id));
        let tools = self
            .removed_sparse_tools(after, &retained)
            .unwrap_or_else(|| self.removed_tools(after, &retained));
        Excluded {
            revision: Uuid::nil(),
            messages: self.messages,
            tools,
        }
    }

    // A hook often replaces one answer but leaves the tool history intact.
    // Index only potentially missing calls when the change is sparse. Keep
    // the general path for short histories and larger truncations.
    fn removed_sparse_tools(
        &self,
        after: &[CanonicalMessage],
        retained: &HashSet<MessageId>,
    ) -> Option<Vec<String>> {
        if self.tools.len() < 128 || after.len().saturating_add(32) < self.input_rows {
            return None;
        }
        // Probe across the history, not just its ends: a hook can
        // rehost a wide middle block without changing the total length.
        // This is only an admission hint; verify every ID if it passes.
        let stride = self.tools.len().div_ceil(64);
        let mut probe_misses = 0;
        for (id, _) in self.tools.iter().step_by(stride) {
            if !retained.contains(id) {
                probe_misses += 1;
                if probe_misses >= 3 {
                    return None;
                }
            }
        }
        let mut candidates = HashMap::new();
        let mut missing = 0;
        for (id, call) in &self.tools {
            if !retained.contains(id) {
                missing += 1;
                if missing > MAX_SPARSE_TOOL_OMISSIONS {
                    return None;
                }
                candidates.insert(call.as_str(), 0u8);
            }
        }
        if candidates.is_empty() {
            return Some(Vec::new());
        }
        // A call repeated in the old input or present on a replacement tool
        // row is still ambiguous, even when its message ID was removed.
        for (_, call) in &self.tools {
            if let Some(count) = candidates.get_mut(call.as_str()) {
                *count = (*count + 1).min(2);
            }
        }
        for row in after.iter().filter(|row| row.role == MessageRole::Tool) {
            if let Some(call) = &row.tool_call_id {
                candidates.remove(call.as_str());
            }
        }
        if candidates.is_empty() {
            return Some(Vec::new());
        }
        Some(
            self.tools
                .iter()
                .filter(|(_, call)| candidates.get(call.as_str()) == Some(&1))
                .map(|(_, call)| call.clone())
                .collect(),
        )
    }

    fn removed_tools(
        &self,
        after: &[CanonicalMessage],
        retained: &HashSet<MessageId>,
    ) -> Vec<String> {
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
        self.tools
            .iter()
            .filter(|(id, call)| !retained.contains(id) && !ambiguous.contains(call.as_str()))
            .map(|(_, call)| call.clone())
            .collect()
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
    fn ordered_proof_allows_body_edits_but_does_not_guess_missing_ids() {
        let rows = (0..256)
            .map(|i| match i % 3 {
                0 => CanonicalMessage::text(MessageRole::User, "input"),
                1 => CanonicalMessage::text(MessageRole::Assistant, "answer"),
                _ => CanonicalMessage::text(MessageRole::Tool, "result")
                    .with_tool_call_id(format!("call-{i}")),
            })
            .collect::<Vec<_>>();
        let mut response = rows.clone();
        response.insert(
            0,
            CanonicalMessage::text(MessageRole::System, "instructions"),
        );
        response[3].tool_call_id = Some("renamed call".into());
        let before = || Candidates::capture(&rows).unwrap();
        assert!(before().ordered_ids_survive(&response));
        let unchanged = before().removed(&response);
        assert!(unchanged.messages.is_empty() && unchanged.tools.is_empty());

        let absent = response.remove(2).id;
        response.push(CanonicalMessage::text(MessageRole::User, "another prompt"));
        assert!(!before().ordered_ids_survive(&response));
        assert_eq!(before().removed(&response).messages, [absent]);
        response.push(
            CanonicalMessage::text(MessageRole::User, "retained by identity").with_id(absent),
        );
        assert!(before().removed(&response).messages.is_empty());

        let call = rows[2].tool_call_id.as_ref().unwrap().clone();
        response.retain(|row| row.id != rows[2].id);
        response.push(
            CanonicalMessage::text(MessageRole::Tool, "rehosted result").with_tool_call_id(call),
        );
        assert!(before().removed(&response).tools.is_empty());
    }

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
    #[test]
    fn sparse_omission_keeps_call_order_and_rejects_dupes_and_rehosts() {
        let tool = |call| CanonicalMessage::text(MessageRole::Tool, "read").with_tool_call_id(call);
        let mut rows = (0..160)
            .map(|i| tool(format!("call-{i}")))
            .collect::<Vec<_>>();
        rows[80].tool_call_id = rows[6].tool_call_id.clone();
        let old_answer = CanonicalMessage::text(MessageRole::Assistant, "draft");
        rows.push(old_answer);
        let mut after = rows.clone();
        for i in [100, 93, 8, 7, 6] {
            after.remove(i);
        }
        // Rehost one result with a fresh message ID. The surviving duplicate
        // has a different row ID, and absent calls keep the original order.
        after.push(tool("call-8".into()));
        let before = Candidates::capture(&rows).unwrap();
        let retained = after.iter().map(|row| row.id).collect();
        let expected = before.removed_tools(&after, &retained);
        assert_eq!(expected, ["call-7", "call-93", "call-100"]);
        assert_eq!(
            before.removed_sparse_tools(&after, &retained),
            Some(expected.clone())
        );
        assert_eq!(before.removed(&after).tools, expected);

        let mut after = rows.clone();
        after.drain(48..114);
        let before = Candidates::capture(&rows).unwrap();
        let retained = after.iter().map(|row| row.id).collect();
        assert!(before.removed_sparse_tools(&after, &retained).is_none());
        let expected = before.removed_tools(&after, &retained);
        assert_eq!(before.removed(&after).tools, expected);
    }
}
