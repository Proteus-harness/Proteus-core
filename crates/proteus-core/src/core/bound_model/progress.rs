use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
};

use anyhow::{Result, bail};

use crate::{
    domain::{CallId, MessageId, PartId},
    model_standard::{
        CanonicalMessage, CanonicalModelRequest, CanonicalModelResponse, ContentPart, MessageRole,
        ModelFailure, ModelResponseValidationContext, PartScope,
    },
};

/// Completed assistant items accepted before a terminal model failure.
pub(super) struct CompletedMessageProgress {
    request_ids: Vec<u128>,
    request_part_ids: Vec<u128>,
    completed_part_ids: HashSet<PartId>,
    messages: Vec<CanonicalMessage>,
    positions: HashMap<MessageId, usize>,
    call_ids: HashSet<CallId>,
    response_validation: ModelResponseValidationContext<'static>,
}

const INLINE_ITEM_PARTS: usize = 4;

// Scratch only for uniqueness within one item. Accepted and terminal-prefix
// identities still use their original retained hash sets.
enum ItemPartIds {
    Inline {
        ids: [PartId; INLINE_ITEM_PARTS],
        used: usize,
    },
    Table(HashSet<PartId>),
}

impl ItemPartIds {
    fn new(parts: usize) -> Self {
        if parts <= INLINE_ITEM_PARTS {
            Self::Inline {
                ids: [PartId::nil(); INLINE_ITEM_PARTS],
                used: 0,
            }
        } else {
            Self::Table(HashSet::new())
        }
    }

    fn insert(&mut self, id: PartId) -> bool {
        match self {
            Self::Inline { ids, used } => {
                if ids[..*used].contains(&id) {
                    return false;
                }
                if let Some(slot) = ids.get_mut(*used) {
                    *slot = id;
                    *used += 1;
                } else {
                    // Do not rely on length metadata to admit or reject an ID.
                    let mut table = HashSet::with_capacity(INLINE_ITEM_PARTS + 1);
                    table.extend(ids.iter().copied());
                    table.insert(id);
                    *self = Self::Table(table);
                }
                true
            }
            Self::Table(ids) => ids.insert(id),
        }
    }

    fn into_set(self, target: &mut HashSet<PartId>) {
        match self {
            Self::Inline { ids, used } => target.extend(ids[..used].iter().copied()),
            Self::Table(ids) => target.extend(ids),
        }
    }
}

struct CompletedPartIds {
    parts: ItemPartIds,
    calls: HashSet<CallId>,
}

#[derive(Default)]
struct TerminalSuffix<'a> {
    messages: HashMap<MessageId, &'a CanonicalMessage>,
    parts: HashSet<PartId>,
    calls: HashSet<CallId>,
}

impl CompletedMessageProgress {
    pub(super) fn new(request: &CanonicalModelRequest) -> Self {
        // The request never changes once the adapter starts reading it. Store
        // just its packed UUIDs for collision checks, with no hash-table slack.
        // The lossless numeric keys keep UUID byte order and compare without
        // repeatedly calling a byte-slice comparator or swapping byte order.
        let mut request_ids = Vec::with_capacity(request.messages.len());
        let mut request_part_ids =
            Vec::with_capacity(request.messages.iter().map(|row| row.parts.len()).sum());
        let mut call_ids = HashSet::new();
        for message in &request.messages {
            request_ids.push(message.id.as_u128());
            // The part metadata is available even for spilled history rows.
            message.parts.for_each_binding(|part_id, call, result| {
                request_part_ids.push(part_id.as_u128());
                if let Some(id) = call.or(result)
                    && !call_ids.contains(id)
                {
                    call_ids.insert(id.to_owned());
                }
            });
        }
        request_ids.sort_unstable();
        request_part_ids.sort_unstable();
        Self {
            request_ids,
            request_part_ids,
            completed_part_ids: HashSet::new(),
            messages: Vec::new(),
            positions: HashMap::new(),
            call_ids,
            response_validation: ModelResponseValidationContext::from_request(request).into_owned(),
        }
    }

    pub(super) fn accept(&mut self, message: Cow<'_, CanonicalMessage>) -> Result<bool> {
        let Some(ids) = self.check_message(message.as_ref(), None)? else {
            return Ok(false);
        };
        let message = message.into_owned();
        ids.parts.into_set(&mut self.completed_part_ids);
        self.call_ids.extend(ids.calls);
        self.positions.insert(message.id, self.messages.len());
        self.messages.push(message);
        Ok(true)
    }

    /// Validate against streamed progress and, for a terminal-only message,
    /// the earlier terminal-only prefix. Neither is modified on error.
    fn check_message(
        &self,
        message: &CanonicalMessage,
        suffix: Option<&TerminalSuffix<'_>>,
    ) -> Result<Option<CompletedPartIds>> {
        if message.role != MessageRole::Assistant {
            bail!("completed model message must have the assistant role");
        }
        if self
            .request_ids
            .binary_search(&message.id.as_u128())
            .is_ok()
        {
            bail!(
                "completed model message id {} conflicts with the request history",
                message.id
            );
        }
        if message
            .parts
            .iter()
            .any(|part| matches!(part.payload, ContentPart::ToolResult { .. }))
        {
            bail!(
                "completed model message {} cannot contain a tool result",
                message.id
            );
        }
        let known = self
            .positions
            .get(&message.id)
            .map(|&index| &self.messages[index])
            .or_else(|| suffix?.messages.get(&message.id).copied());
        if let Some(known) = known {
            if !same_message_ignoring_part_ids(known, message) {
                bail!("completed model message id {} was reused", message.id);
            }
            return Ok(None);
        }
        // A completed item must be safe to retain as conversation history.
        // Check before accepting it so malformed progress cannot invalidate a
        // later workflow checkpoint containing previously accepted messages.
        let mut ids = CompletedPartIds {
            parts: ItemPartIds::new(message.parts.len()),
            calls: HashSet::new(),
        };
        for part in &message.parts {
            if part.scope != PartScope::Conversation {
                bail!(
                    "completed model message {} contains non-conversation part {}",
                    message.id,
                    part.part_id
                );
            }
            if self
                .request_part_ids
                .binary_search(&part.part_id.as_u128())
                .is_ok()
                || self.completed_part_ids.contains(&part.part_id)
                || suffix.is_some_and(|suffix| suffix.parts.contains(&part.part_id))
                || !ids.parts.insert(part.part_id)
            {
                bail!(
                    "completed model message {} contains reused part id {}",
                    message.id,
                    part.part_id
                );
            }
            if let ContentPart::ToolCall { call } = &part.payload {
                self.response_validation
                    .validate_tool_call(call)
                    .map_err(anyhow::Error::msg)?;
                if self.call_ids.contains(&call.id)
                    || suffix.is_some_and(|suffix| suffix.calls.contains(&call.id))
                    || !ids.calls.insert(call.id.clone())
                {
                    bail!(
                        "completed model message {} reused tool call id '{}'",
                        message.id,
                        call.id
                    );
                }
            }
        }
        Ok(Some(ids))
    }

    /// Accepted completed items are authoritative. Terminal output must retain
    /// their order/content; reuse their canonical part identities after parsing.
    pub(super) fn reconcile_response(
        &mut self,
        response: &mut CanonicalModelResponse,
    ) -> Result<()> {
        if response.messages.len() < self.messages.len() {
            bail!("terminal response omitted completed model messages");
        }
        for (accepted, terminal) in self.messages.iter().zip(&response.messages) {
            if accepted.id != terminal.id || !same_message_ignoring_part_ids(accepted, terminal) {
                bail!(
                    "terminal response changed completed model message {}",
                    accepted.id
                );
            }
        }
        // A provider may omit MessageCompleted entirely, or add a suffix only
        // at terminal time. Apply identical history-safe invariants without
        // publishing synthetic/duplicate completion events.
        let mut suffix = TerminalSuffix::default();
        for message in &response.messages[self.messages.len()..] {
            let Some(ids) = self.check_message(message, Some(&suffix))? else {
                bail!(
                    "terminal response reused completed model message {}",
                    message.id
                );
            };
            suffix.messages.insert(message.id, message);
            ids.parts.into_set(&mut suffix.parts);
            suffix.calls.extend(ids.calls);
        }
        drop(suffix);
        // Validate the exact accepted messages (not merely equal JSON or paths).
        // Restore them on rejection so only streamed progress enters the failure.
        let count = self.messages.len();
        self.messages
            .swap_with_slice(&mut response.messages[..count]);
        if let Err(error) = self.response_validation.validate_response(response) {
            self.messages
                .swap_with_slice(&mut response.messages[..count]);
            return Err(anyhow::Error::msg(error));
        }
        self.messages.clear();
        Ok(())
    }

    pub(super) fn attach_to_failure(mut self, mut failure: ModelFailure) -> ModelFailure {
        let accepted = self.messages.len();
        let accepted_capacity = self.messages.capacity();
        for message in std::mem::take(&mut failure.completed_messages) {
            if let Err(error) = self.accept(Cow::Owned(message)) {
                // Only the previously streamed prefix survives an invalid terminal suffix.
                self.messages.truncate(accepted);
                self.messages.shrink_to(accepted_capacity);
                return ModelFailure::other(format!("model protocol error: {error}"))
                    .with_completed_messages(self.messages);
            }
        }
        failure.completed_messages = self.messages;
        failure
    }
}

fn same_message_ignoring_part_ids(left: &CanonicalMessage, right: &CanonicalMessage) -> bool {
    left.role == right.role
        && left.phase == right.phase
        && left.name == right.name
        && left.tool_call_id == right.tool_call_id
        && left.metadata == right.metadata
        && left.parts.len() == right.parts.len()
        && left.parts.iter().zip(&right.parts).all(|(left, right)| {
            left.provenance == right.provenance
                && left.scope == right.scope
                && left.payload == right.payload
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        domain::{ModelRef, ToolCall, ToolResult, new_part_id},
        model_standard::{FinishReason, HistoryPages},
    };

    #[test]
    fn progress_indexes_a_cold_tool_result_without_pinning_its_body() {
        let call = CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::ToolCall {
                call: ToolCall::new("requested", "read_file", serde_json::json!({})),
            }],
        );
        let result = CanonicalMessage::new(
            MessageRole::Tool,
            vec![ContentPart::ToolResult {
                result: ToolResult::ok("finished".into(), "x".repeat(3 * 1024 * 1024)),
            }],
        );
        let expected_ids = [call.parts[0].part_id, result.parts[0].part_id];
        let mut messages = vec![call, result];
        HistoryPages::default().evict(&mut messages).unwrap();
        assert!(messages[1].parts.is_cold());
        let request = CanonicalModelRequest::new(ModelRef::new("fixture", "model"), messages);
        let progress = CompletedMessageProgress::new(&request);
        assert_eq!(progress.request_ids.len(), 2);
        assert!(expected_ids.iter().all(|id| {
            progress
                .request_part_ids
                .binary_search(&id.as_u128())
                .is_ok()
        }));
        assert!(progress.completed_part_ids.is_empty());
        assert_eq!(
            progress.call_ids,
            ["requested".to_owned(), "finished".to_owned()]
                .into_iter()
                .collect()
        );
        assert!(
            request.messages[1].parts.is_cold(),
            "ID indexing pinned the decoded tool result"
        );
    }
    #[test]
    fn sorted_request_ids_keep_uuid_order_and_binary_search() {
        // Exercise both halves, high bits, and a carry between the halves,
        // without depending on the UUID version generated by the runtime.
        let ids = [
            u128::MAX,
            0,
            1 << 64,
            u64::MAX.into(),
            1 << 127,
            1 << 63,
            1,
            1 << 8,
            (1 << 64) + 1,
            1,
        ];
        let messages = ids
            .iter()
            .enumerate()
            .map(|(index, &id)| {
                let mut row = CanonicalMessage::text(MessageRole::User, "request");
                row.id = MessageId::from_u128(id);
                row.parts[0].part_id = PartId::from_u128(ids[ids.len() - 1 - index] ^ (1 << 126));
                row
            })
            .collect::<Vec<_>>();
        let mut expected_ids = messages.iter().map(|row| row.id).collect::<Vec<_>>();
        let mut expected_part_ids = messages
            .iter()
            .map(|row| row.parts[0].part_id)
            .collect::<Vec<_>>();
        expected_ids.sort_unstable();
        expected_part_ids.sort_unstable();
        let request = CanonicalModelRequest::new(ModelRef::new("fixture", "model"), messages);
        let progress = CompletedMessageProgress::new(&request);

        assert!(
            progress
                .request_ids
                .iter()
                .copied()
                .eq(expected_ids.iter().map(MessageId::as_u128))
        );
        assert!(
            progress
                .request_part_ids
                .iter()
                .copied()
                .eq(expected_part_ids.iter().map(PartId::as_u128))
        );
        for row in &request.messages {
            assert!(
                progress
                    .request_ids
                    .binary_search(&row.id.as_u128())
                    .is_ok()
            );
            assert!(
                progress
                    .request_part_ids
                    .binary_search(&row.parts[0].part_id.as_u128())
                    .is_ok()
            );
        }
        assert!(progress.request_ids.binary_search(&2).is_err());
        assert!(progress.request_part_ids.binary_search(&2).is_err());
    }

    #[test]
    fn request_and_streamed_part_collisions_preserve_the_accepted_prefix() {
        let request_row = CanonicalMessage::text(MessageRole::User, "request");
        let request = CanonicalModelRequest::new(
            ModelRef::new("fixture", "model"),
            vec![request_row.clone()],
        );
        let mut progress = CompletedMessageProgress::new(&request);
        // The request's message and part ID namespaces are independent.
        let mut accepted = CanonicalMessage::text(MessageRole::Assistant, "accepted")
            .with_id(request_row.parts[0].part_id);
        accepted.parts[0].part_id = request_row.id;
        assert!(progress.accept(Cow::Borrowed(&accepted)).unwrap());

        let mut replay = accepted.clone();
        replay.parts[0].part_id = new_part_id();
        assert!(!progress.accept(Cow::Borrowed(&replay)).unwrap());

        let mut from_request = CanonicalMessage::text(MessageRole::Assistant, "late");
        from_request.parts[0].part_id = request_row.parts[0].part_id;
        for reused in [request_row.parts[0].part_id, accepted.parts[0].part_id] {
            let mut response = CanonicalModelResponse::from_messages(
                vec![replay.clone(), from_request.clone()],
                vec![],
                FinishReason::Stop,
            );
            response.messages[1].parts[0].part_id = reused;
            assert!(
                progress
                    .reconcile_response(&mut response)
                    .unwrap_err()
                    .to_string()
                    .contains("contains reused part id")
            );
        }

        let invalid_failure = ModelFailure::other("provider error").with_completed_messages(vec![
            CanonicalMessage::text(MessageRole::Assistant, "provisional suffix"),
            from_request,
        ]);
        let failure = progress.attach_to_failure(invalid_failure);
        assert!(failure.message.contains("contains reused part id"));
        assert_eq!(failure.completed_messages, vec![accepted]);
    }

    #[test]
    fn item_scratch_preserves_duplicates_before_and_after_the_inline_cut() {
        let request = CanonicalModelRequest::new(ModelRef::new("fixture", "model"), vec![]);
        let prefix = CanonicalMessage::text(MessageRole::Assistant, "accepted");
        for len in [2, INLINE_ITEM_PARTS, INLINE_ITEM_PARTS + 1, 12] {
            let mut progress = CompletedMessageProgress::new(&request);
            assert!(progress.accept(Cow::Borrowed(&prefix)).unwrap());
            let parts = (0..len)
                .map(|i| ContentPart::Text {
                    text: format!("item {i}"),
                })
                .collect();
            let mut row = CanonicalMessage::new(MessageRole::Assistant, parts);
            let original = row.parts[len - 1].part_id;
            row.parts[len - 1].part_id = row.parts[0].part_id;
            assert!(
                progress
                    .accept(Cow::Borrowed(&row))
                    .unwrap_err()
                    .to_string()
                    .contains("contains reused part id")
            );
            let mut terminal = CanonicalModelResponse::from_messages(
                vec![prefix.clone(), row.clone()],
                vec![],
                FinishReason::Stop,
            );
            assert!(
                progress
                    .reconcile_response(&mut terminal)
                    .unwrap_err()
                    .to_string()
                    .contains("contains reused part id")
            );
            assert_eq!(progress.messages, [prefix.clone()]);
            assert_eq!(progress.completed_part_ids.len(), 1);
            row.parts[len - 1].part_id = original;
            assert!(progress.accept(Cow::Borrowed(&row)).unwrap());
            assert_eq!(progress.completed_part_ids.len(), len + 1);
        }
    }

    #[test]
    fn inline_growth_retains_every_id_even_without_an_advance_size_hint() {
        let mut scratch = ItemPartIds::new(0);
        for i in 0..=INLINE_ITEM_PARTS {
            let id = PartId::from_u128(i as u128);
            assert!(scratch.insert(id));
            assert!(!scratch.insert(id));
        }
        let mut accepted = HashSet::new();
        scratch.into_set(&mut accepted);
        assert_eq!(accepted.len(), INLINE_ITEM_PARTS + 1);
        for i in 0..=INLINE_ITEM_PARTS {
            assert!(accepted.contains(&PartId::from_u128(i as u128)));
        }
    }

    #[test]
    fn provider_cannot_reuse_a_call_id_present_only_in_a_request_result() {
        let id = "prior-result".to_owned();
        let result = CanonicalMessage::new(
            MessageRole::Tool,
            vec![ContentPart::ToolResult {
                result: ToolResult::ok(id.clone(), "done"),
            }],
        );
        let request = CanonicalModelRequest::new(
            ModelRef::new("fixture", "model"),
            vec![result.clone(), result],
        );
        let call = ToolCall::new(id, "read_file", serde_json::json!({"path":"notes.txt"}));
        let mut progress = CompletedMessageProgress::new(&request);
        assert_eq!(progress.call_ids.len(), 1);

        let message =
            CanonicalMessage::new(MessageRole::Assistant, vec![ContentPart::ToolCall { call }]);
        assert!(
            progress
                .accept(Cow::Borrowed(&message))
                .unwrap_err()
                .to_string()
                .contains("reused tool call id 'prior-result'")
        );
        assert!(
            progress
                .attach_to_failure(ModelFailure::other("EOF"))
                .completed_messages
                .is_empty()
        );
    }
}
