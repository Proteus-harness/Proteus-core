//! A verified history page can supply the body of a display card. Journal
//! rendering still decides visibility, ordering, metadata and the final text.
use super::TranscriptRows;
use crate::model_standard::{CanonicalMessage, MessageParts, StoredToolOutput};
use std::collections::HashMap;

const MIN_COLD_RESULTS: usize = 8 * 1024 * 1024;
const MIN_RESULT_BYTES: usize = 1024;

#[derive(Default)]
pub(super) struct ColdResults {
    candidates: HashMap<String, MessageParts>,
    // Tool ordinals do not move when late reasoning is inserted before an
    // answer. Call IDs alone cannot identify a card in a replay with repeats.
    by_tool: HashMap<usize, (StoredToolOutput, usize)>,
}

impl ColdResults {
    pub(super) fn clear(&mut self) {
        self.by_tool.clear();
    }
}

impl TranscriptRows {
    pub(in crate::app_server::transcript) fn for_projection(history: &[CanonicalMessage]) -> Self {
        let mut rows = Self::default();
        // Only bother indexing substantial cold results. No paging for live
        // events, explicit full reads, short histories or ordinary text.
        let cold = history
            .iter()
            .filter(|m| m.parts.is_cold() && m.parts.len() == 1);
        let mut remaining = MIN_COLD_RESULTS;
        if !cold.clone().any(|m| {
            let (bytes, results) = m.history_context_size();
            if results != 0 {
                remaining = remaining.saturating_sub(bytes);
            }
            remaining == 0
        }) {
            return rows;
        }
        let mut bodies = Box::<ColdResults>::default();
        for m in cold {
            m.parts.for_each_binding(|_, _, result| {
                if let Some(id) = result {
                    bodies.candidates.insert(id.to_owned(), m.parts.clone());
                }
            });
        }
        rows.cold = Some(bodies);
        rows
    }

    pub(in crate::app_server::transcript) fn defer_matching_result(&mut self, call: &str) {
        let Some(cold) = &mut self.cold else { return };
        let Some(parts) = cold.candidates.get(call) else {
            return;
        };
        let Some(&index) = self.latest_tools.get(call) else {
            return;
        };
        let tool = self.rows[index].tool.as_mut().expect("indexed tool");
        let Some(text) = &tool.result else { return };
        if text.len() < MIN_RESULT_BYTES {
            return;
        }
        let Some(page) = parts.stored_tool_output(call, text) else {
            return;
        };
        // The serialized shell contains a null result instead of the string.
        // Charge the exact difference (including escapes) to the page budget.
        let Ok(bytes) = crate::json_size::exact_encoded_len(text) else {
            return;
        };
        let Some(extra) = bytes.checked_sub(b"null".len()) else {
            return;
        };
        let ordinal = self
            .tool_positions
            .binary_search(&index)
            .expect("indexed tool");
        cold.by_tool.insert(ordinal, (page, extra));
        tool.result = None;
    }

    pub(in crate::app_server::transcript) fn take_result_pages(
        &mut self,
    ) -> HashMap<usize, (StoredToolOutput, usize)> {
        let Some(cold) = self.cold.take() else {
            return HashMap::new();
        };
        cold.by_tool
            .into_iter()
            .filter_map(|(pos, parts)| {
                let index = self.tool_positions[pos];
                // A later resolution can have supplied its own text.
                self.rows[index]
                    .tool
                    .as_ref()
                    .expect("indexed tool card")
                    .result
                    .is_none()
                    .then_some((index, parts))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app_server::transcript::{append_transcript_tool_result, content_row, requested_tool_row},
        core::PendingRows,
        domain::{ToolCall, ToolResult},
        model_standard::{ContentPart, HistoryPages, MessageRole},
    };
    use serde_json::json;

    #[test]
    fn cold_projection_preserves_late_insertions_duplicates_replacement_and_resets() {
        // A single small cold page exercises all branches. Share the immutable
        // page across candidates so the eligibility threshold needs no large allocation.
        let body = "А\n".repeat(2048);
        let result = ToolResult::ok("id".into(), &body);
        let mut donor = [
            CanonicalMessage::new(
                MessageRole::Tool,
                vec![ContentPart::ToolResult {
                    result: result.clone(),
                }],
            ),
            CanonicalMessage::text(MessageRole::User, "x".repeat(2 * 1024 * 1024)),
        ];
        HistoryPages::default().evict(&mut donor).unwrap();
        let history = vec![donor[0].clone(); 1500];
        let mut rows = TranscriptRows::for_projection(&history);
        let call = ToolCall::new("id", "test", json!({}));
        append_transcript_tool_result(&mut rows, &result, None);
        assert!(rows.rows[0].tool.as_ref().unwrap().result.is_none());
        rows.clear();
        let reply = CanonicalMessage::text(MessageRole::Assistant, "reply");
        rows.push(content_row(&reply, "reply".into(), None));
        rows.push(requested_tool_row(&call, None, Some(12)));
        append_transcript_tool_result(&mut rows, &result, None);
        rows.append_reasoning(reply.id, "late", None);
        rows.push(requested_tool_row(&call, None, None));
        append_transcript_tool_result(&mut rows, &result, None);
        // A later resolution supersedes the deferred body of the *latest* card.
        rows.tool_mut("id").unwrap().result = Some("denied".into());
        rows.push(requested_tool_row(&call, None, None));
        let different = ToolResult::ok("id".into(), "!".repeat(body.len()));
        append_transcript_tool_result(&mut rows, &different, None);
        let pages = rows.take_result_pages();
        assert_eq!(pages.len(), 1);
        assert!(pages.contains_key(&2));
        assert!(donor[0].parts.is_cold());
        let staged = PendingRows::stage_tools(rows.rows, pages).unwrap();
        assert!(matches!(staged, PendingRows::Staged(_)));
        let actual = staged.into_full().unwrap();
        assert_eq!(actual[0].text, "late");
        assert_eq!(actual[1].text, "reply");
        let results: Vec<_> = actual[2..]
            .iter()
            .map(|row| row.tool.as_ref().unwrap().result.as_deref().unwrap())
            .collect();
        assert_eq!(results, [body.as_str(), "denied", &different.output]);
        assert!(donor[0].parts.is_cold());
    }
}
