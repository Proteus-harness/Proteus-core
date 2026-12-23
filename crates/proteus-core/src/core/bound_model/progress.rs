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
    request_ids: HashSet<MessageId>,
    part_ids: HashSet<PartId>,
    messages: Vec<CanonicalMessage>,
    positions: HashMap<MessageId, usize>,
    call_ids: HashSet<CallId>,
    response_validation: ModelResponseValidationContext<'static>,
}

#[derive(Default)]
struct CompletedPartIds {
    parts: HashSet<PartId>,
    calls: HashSet<CallId>,
}

#[derive(Default)]
struct TerminalSuffix<'a> {
    messages: HashMap<MessageId, &'a CanonicalMessage>,
    ids: CompletedPartIds,
}

impl CompletedMessageProgress {
    pub(super) fn new(request: &CanonicalModelRequest) -> Self {
        let mut progress = Self {
            request_ids: HashSet::with_capacity(request.messages.len()),
            part_ids: HashSet::new(),
            messages: Vec::new(),
            positions: HashMap::new(),
            call_ids: HashSet::new(),
            response_validation: ModelResponseValidationContext::from_request(request).into_owned(),
        };
        // Index all immutable request identities together before reading the stream.
        for message in &request.messages {
            progress.request_ids.insert(message.id);
            // The part metadata is available even for spilled history rows.
            message.parts.for_each_binding(|part_id, call, result| {
                progress.part_ids.insert(part_id);
                if let Some(id) = call.or(result) {
                    progress.call_ids.insert(id.to_owned());
                }
            });
        }
        progress
    }

    pub(super) fn accept(&mut self, message: Cow<'_, CanonicalMessage>) -> Result<bool> {
        let Some(ids) = self.check_message(message.as_ref(), None)? else {
            return Ok(false);
        };
        let message = message.into_owned();
        self.part_ids.extend(ids.parts);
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
        if self.request_ids.contains(&message.id) {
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
        let mut ids = CompletedPartIds::default();
        for part in &message.parts {
            if part.scope != PartScope::Conversation {
                bail!(
                    "completed model message {} contains non-conversation part {}",
                    message.id,
                    part.part_id
                );
            }
            if self.part_ids.contains(&part.part_id)
                || suffix.is_some_and(|suffix| suffix.ids.parts.contains(&part.part_id))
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
                    || suffix.is_some_and(|suffix| suffix.ids.calls.contains(&call.id))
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
            suffix.ids.parts.extend(ids.parts);
            suffix.ids.calls.extend(ids.calls);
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
        domain::{ModelRef, ToolCall, ToolResult},
        model_standard::HistoryPages,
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
        assert_eq!(progress.part_ids, expected_ids.into_iter().collect());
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
}
