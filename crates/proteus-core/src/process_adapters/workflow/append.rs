//! One confirmed identity per workflow invocation. The recorder owns the
//! canonical rows, including any tool result that raced the next checkpoint.
use super::*;
use crate::contracts::{WorkflowCheckpointAck, WorkflowCheckpointAppend, WorkflowCheckpointPrefix};
use std::sync::Mutex;

#[derive(Default)]
pub(super) struct Receipts(Mutex<Option<WorkflowCheckpointPrefix>>);

impl Receipts {
    fn admit(
        &self,
        append: WorkflowCheckpointAppend,
        checkpoint: &WorkflowHistoryCheckpoint,
    ) -> Result<()> {
        let history = &checkpoint.history;
        anyhow::ensure!(
            history.history_replacement.is_none(),
            "cannot append across a replacement"
        );
        let start = append.base.map_or(0, |base| base.rows);
        anyhow::ensure!(
            append.proposed.rows != 0
                && start.checked_add(history.new_messages.len()) == Some(append.proposed.rows),
            "invalid checkpoint row count"
        );
        let mut previous = self.0.lock().unwrap();
        anyhow::ensure!(
            append.base.is_none() || append.base == *previous,
            "unknown checkpoint prefix"
        );
        // A dropped request or lost ACK can never advance the sender's base.
        *previous = None;
        Ok(())
    }

    fn encode_ack(
        &self,
        mut ack: WorkflowCheckpointAck,
        reusable: bool,
        append: WorkflowCheckpointAppend,
        initial: &[CanonicalMessage],
    ) -> Result<serde_json::Value, ProcessModuleRpcError> {
        let method = WORKFLOW_HOST_CHECKPOINT_HISTORY_METHOD;
        compact_checkpoint(&mut ack, initial);
        // Steering can insert user rows. Parallel execution can carry results
        // that are not in the proposal. Never echo an incomplete ACK as exact.
        if reusable
            && ack.revision.is_some()
            && ack.messages.is_empty()
            && ack.history.history_replacement.is_none()
            && ack.history.new_messages.len() == append.proposed.rows
            && append.proposed.matches(&ack.history.new_messages)
        {
            ack.history.new_messages.clear();
            let mut value = encode(ack, method)?;
            value["checkpoint_append"] = encode(append.proposed, method)?;
            *self.0.lock().unwrap() = Some(append.proposed);
            return Ok(value);
        }
        encode(ack, method)
    }
}

mod input;

impl ProcessWorkflowDispatcher {
    pub(super) fn append_checkpoint(&self, request: ComponentHostRequest) -> HostRequestFuture {
        let negotiated = self.append.clone().zip(self.prefix.clone());
        let host = self.runtime.clone();
        Box::pin(async move {
            let invalid = |msg: &str| ProcessModuleRpcError::new(-32602, msg.to_owned());
            let (receipts, initial) =
                negotiated.ok_or_else(|| invalid("checkpoint append was not negotiated"))?;
            let mut params = request.params;
            let marker = params
                .as_object_mut()
                .and_then(|p| p.remove("checkpoint_append"))
                .ok_or_else(|| invalid("missing checkpoint append"))?;
            let append = decode(marker, &request.method)?;
            let input = decode(params, &request.method)?;
            receipts
                .admit(append, &input)
                .map_err(|e| invalid(&e.to_string()))?;
            encode_operation_with(
                host.record_checkpoint(input, Some(append)).await,
                &request.method,
                "model failure serialization",
                |(ack, reusable), _| receipts.encode_ack(ack, reusable, append, &initial),
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{contracts::WorkflowHistoryUpdate, model_standard::MessageRole};

    fn receipt(rows: &[CanonicalMessage]) -> WorkflowCheckpointPrefix {
        WorkflowCheckpointPrefix::of(rows).unwrap()
    }

    fn input(messages: Vec<CanonicalMessage>) -> WorkflowHistoryCheckpoint {
        WorkflowHistoryCheckpoint {
            history: WorkflowHistoryUpdate::new(messages),
            tool_results: vec![],
            preparation_target: None,
        }
    }

    #[test]
    fn checkpoint_append_confirms_only_an_exact_ack_once_in_one_invocation() {
        let user = CanonicalMessage::text(MessageRole::User, "hello");
        let initial = std::slice::from_ref(&user);
        let a = CanonicalMessage::text(MessageRole::Assistant, "x".repeat(128 * 1024));
        let b = CanonicalMessage::text(MessageRole::Tool, "next");
        let checkpoint = input(vec![a.clone()]);
        let prefix = receipt(&checkpoint.history.new_messages);
        let start = WorkflowCheckpointAppend {
            base: None,
            proposed: prefix,
        };
        let next = WorkflowCheckpointAppend {
            base: Some(prefix),
            proposed: receipt(&[a.clone(), b.clone()]),
        };
        let suffix = input(vec![b.clone()]);
        let cursor = Receipts::default();
        cursor.admit(start, &checkpoint).unwrap();
        assert!(cursor.admit(next, &suffix).is_err());
        let ack = WorkflowCheckpointAck {
            history: checkpoint.history.clone(),
            messages: vec![user.clone(), a],
            revision: Some(1),
        };
        let value = cursor.encode_ack(ack, true, start, initial).unwrap();
        assert_eq!(
            value["checkpoint_append"],
            serde_json::to_value(prefix).unwrap()
        );
        assert!(value.to_string().len() < 512);
        assert!(Receipts::default().admit(next, &suffix).is_err());
        assert!(cursor.admit(next, &input(vec![])).is_err());
        let mut replacement = suffix.clone();
        replacement.history.history_replacement = Some(vec![]);
        assert!(cursor.admit(next, &replacement).is_err());
        cursor.admit(next, &suffix).unwrap();
        assert!(cursor.admit(next, &suffix).is_err());
    }

    #[test]
    fn checkpoint_append_retains_carried_results_and_host_insertions() {
        let user = CanonicalMessage::text(MessageRole::User, "user");
        let a = CanonicalMessage::text(MessageRole::Assistant, "call");
        let prefix = receipt(std::slice::from_ref(&a));
        let start = WorkflowCheckpointAppend {
            base: None,
            proposed: prefix,
        };
        for (role, explicit) in [(MessageRole::Tool, false), (MessageRole::User, true)] {
            let extra = CanonicalMessage::text(role, "concurrent");
            let mut rows = vec![a.clone()];
            if explicit {
                rows.push(extra.clone());
            }
            let ack = WorkflowCheckpointAck {
                history: WorkflowHistoryUpdate::new(rows),
                messages: vec![user.clone(), a.clone(), extra.clone()],
                revision: Some(2),
            };
            let value = Receipts::default()
                .encode_ack(ack, true, start, std::slice::from_ref(&user))
                .unwrap();
            assert!(value.get("checkpoint_append").is_none());
            let ack: WorkflowCheckpointAck = serde_json::from_value(value).unwrap();
            if explicit {
                assert_eq!(ack.history.new_messages.last(), Some(&extra));
            } else {
                assert_eq!(ack.messages.last(), Some(&extra));
            }
        }
    }
}
