use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::{
    contracts::WorkflowHistoryUpdate,
    domain::{CallId, MessageId, PartId, ToolCall, ToolResult, new_message_id, new_part_id},
    model_standard::{
        CanonicalMessage, CanonicalPart, ContentPart, MessageRole, PartProvenance, PartScope,
    },
};

pub const WORKFLOW_HOST_CHECKPOINT_HISTORY_METHOD: &str = "host.history.checkpoint";

/// A workflow explicitly opts these calls into durable conversation history.
/// The host fills the reserved identities only with an actually recorded result.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct WorkflowToolResultBinding {
    pub call_id: CallId,
    /// Exact operation selected by the workflow for this history call. Its id
    /// must equal call_id; its name/arguments may differ from the model input.
    /// This declaration grants no authority: execution still checks the target
    /// registry, policy and safety through the ordinary host tool path.
    pub execution_call: ToolCall,
    pub message_id: MessageId,
    pub part_id: PartId,
}

impl WorkflowToolResultBinding {
    pub fn new(execution_call: ToolCall) -> Self {
        Self {
            call_id: execution_call.id.clone(),
            execution_call,
            message_id: new_message_id(),
            part_id: new_part_id(),
        }
    }

    pub fn message(&self, result: ToolResult) -> CanonicalMessage {
        let mut message =
            CanonicalMessage::new(MessageRole::Tool, vec![ContentPart::ToolResult { result }])
                .with_tool_call_id(self.call_id.clone());
        message.id = self.message_id;
        message.parts[0].part_id = self.part_id;
        message
    }

    /// Checks the exact shape produced by `message` without copying the tool output.
    pub fn matches_message(&self, message: &CanonicalMessage, expected: &ToolResult) -> bool {
        self.with_message_result(message, |result| result == expected)
            .unwrap_or(false)
    }

    /// Inspect the exact result row without pinning a decoded history page.
    pub fn with_message_result<T>(
        &self,
        message: &CanonicalMessage,
        inspect: impl FnOnce(&ToolResult) -> T,
    ) -> Option<T> {
        let CanonicalMessage {
            id,
            role,
            phase,
            parts,
            name,
            tool_call_id,
            metadata,
        } = message;
        if *id != self.message_id
            || *role != MessageRole::Tool
            || phase.is_some()
            || name.is_some()
            || tool_call_id.as_ref() != Some(&self.call_id)
            || !metadata.is_null()
        {
            return None;
        }
        parts.with_parts(|parts| {
            let [
                CanonicalPart {
                    part_id,
                    provenance,
                    scope,
                    payload: ContentPart::ToolResult { result },
                },
            ] = parts
            else {
                return None;
            };
            (*part_id == self.part_id
                && *provenance == PartProvenance::Tool
                && *scope == PartScope::Conversation)
                .then(|| inspect(result))
        })
    }
}

/// Cumulative update relative to the root turn's input history, just like its
/// terminal output. Continuations retain the supplied progress seed. A checkpoint is committed before its acknowledgement.
/// During model streaming a workflow may extend the model prefix while keeping
/// identical pending result bindings. The host carries already recorded results
/// to the end of that prefix in binding order. Once drained, results appear in
/// `history` with the reserved identities and their bindings are removed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct WorkflowHistoryCheckpoint {
    pub history: WorkflowHistoryUpdate,
    pub tool_results: Vec<WorkflowToolResultBinding>,
    /// CAS guard minted by the host for accepted preparation; null for an ordinary append.
    #[serde(deserialize_with = "Option::deserialize")]
    pub preparation_target: Option<super::ContextPreparationTarget>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct WorkflowCheckpointAck {
    pub history: WorkflowHistoryUpdate,
    /// Full canonical root projection when revision is present.
    pub messages: Vec<CanonicalMessage>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub revision: Option<u64>,
}

/// Optional wire envelope on host.history.checkpoint. The proposed identity
/// covers the cumulative update, not just the suffix crossing the pipe.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowCheckpointAppend {
    pub base: Option<WorkflowCheckpointPrefix>,
    pub proposed: WorkflowCheckpointPrefix,
}

/// Reuse the acknowledged suffix at the end of one preparation or sampling
/// input. The optional opening is the private view sent to this workflow,
/// never the recorder's unfiltered opening conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowCheckpointInput {
    pub base: WorkflowCheckpointPrefix,
    pub opening: bool,
}

/// A receipt for an exact, ordered prefix of this invocation's new_messages.
/// Neither the opening conversation nor pending tool results belong to it.
/// No decoded message bodies are kept by either end of the transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowCheckpointPrefix {
    pub rows: usize,
    digest: [u8; 32],
}

impl WorkflowCheckpointPrefix {
    pub fn of(rows: &[CanonicalMessage]) -> Result<Self> {
        let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
        for row in rows {
            digest.update(&crate::model_standard::history_message_sha256(row)?);
        }
        Ok(Self {
            rows: rows.len(),
            digest: digest.finish().as_ref().try_into().expect("SHA256 length"),
        })
    }

    pub fn matches(&self, rows: &[CanonicalMessage]) -> bool {
        self.rows != 0
            && rows
                .get(..self.rows)
                .is_some_and(|prefix| Self::of(prefix).is_ok_and(|actual| actual == *self))
    }
}

#[async_trait]
pub trait WorkflowHistoryRecorder: Send + Sync {
    async fn checkpoint(
        &self,
        checkpoint: WorkflowHistoryCheckpoint,
    ) -> Result<WorkflowCheckpointAck>;

    /// Read only this turn's previously acknowledged additions. Callers must
    /// first check the invocation-scoped receipt; no range is chosen by ID.
    async fn checkpoint_rows(
        &self,
        _prefix: WorkflowCheckpointPrefix,
    ) -> Result<Vec<CanonicalMessage>> {
        anyhow::bail!("checkpoint prefix is unsupported")
    }

    /// Optional optimization for an already acknowledged cumulative update.
    /// A recorder must explicitly opt in before a caller can omit rows.
    async fn checkpoint_append(
        &self,
        prefix: Option<WorkflowCheckpointPrefix>,
        checkpoint: WorkflowHistoryCheckpoint,
    ) -> Result<(WorkflowCheckpointAck, bool)> {
        anyhow::ensure!(prefix.is_none(), "checkpoint prefix is unsupported");
        Ok((self.checkpoint(checkpoint).await?, false))
    }
}

/// For callers which do not provide conversation persistence (e.g. a replay
/// harness). Runtime turns install the same recorder for every workflow export.
#[derive(Default)]
pub struct NoopWorkflowHistoryRecorder;

#[async_trait]
impl WorkflowHistoryRecorder for NoopWorkflowHistoryRecorder {
    async fn checkpoint(
        &self,
        checkpoint: WorkflowHistoryCheckpoint,
    ) -> Result<WorkflowCheckpointAck> {
        let mut messages = checkpoint
            .history
            .history_replacement
            .clone()
            .unwrap_or_default();
        messages.extend(checkpoint.history.new_messages.clone());
        Ok(WorkflowCheckpointAck {
            history: checkpoint.history,
            messages,
            revision: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn borrowed_match_agrees_with_full_canonical_equality() {
        use crate::model_standard::MessagePhase;

        let binding = WorkflowToolResultBinding::new(ToolCall::new("call", "probe", json!({})));
        let result =
            ToolResult::ok("call".into(), "sample output").with_metadata(json!({"duration_ms": 3}));
        let canonical = binding.message(result.clone());
        assert!(binding.matches_message(&canonical, &result));

        let mut variants = Vec::new();
        let mut edit = |change: fn(&mut CanonicalMessage)| {
            let mut candidate = canonical.clone();
            change(&mut candidate);
            variants.push(candidate);
        };
        edit(|m| m.id = new_message_id());
        edit(|m| m.role = MessageRole::Assistant);
        edit(|m| m.phase = Some(MessagePhase::FinalAnswer));
        edit(|m| m.name = Some("probe".into()));
        edit(|m| m.tool_call_id = None);
        edit(|m| m.metadata = json!({}).into());
        edit(|m| m.parts.clear());
        edit(|m| {
            let extra = m.parts[0].clone();
            m.parts.push(extra);
        });
        edit(|m| m.parts[0].part_id = new_part_id());
        edit(|m| m.parts[0].provenance = PartProvenance::Runtime);
        edit(|m| m.parts[0].scope = PartScope::Trace);
        edit(|m| {
            let ContentPart::ToolResult { result } = &mut m.parts[0].payload else {
                panic!("expected tool result");
            };
            result.metadata = json!({"duration_ms": 4});
        });
        for candidate in variants {
            assert_ne!(candidate, canonical);
            assert!(!binding.matches_message(&candidate, &result));
        }
    }

    #[test]
    fn checkpoint_binding_requires_an_explicit_execution_call() {
        let binding = WorkflowToolResultBinding::new(ToolCall::new("call", "probe", json!({})));
        let mut value = serde_json::to_value(&binding).unwrap();
        assert_eq!(
            serde_json::from_value::<WorkflowToolResultBinding>(value.clone()).unwrap(),
            binding
        );
        value.as_object_mut().unwrap().remove("execution_call");
        assert!(
            serde_json::from_value::<WorkflowToolResultBinding>(value)
                .unwrap_err()
                .to_string()
                .contains("execution_call")
        );
    }
}
