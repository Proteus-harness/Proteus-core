//! An invocation-local cursor for exports negotiating checkpoint_tail_v1 and
//! workflow.checkpoint_append.v1. It keeps no messages or serialized payloads.
mod input;
use super::*;
use proteus_contracts::contracts::{
    WORKFLOW_HOST_CHECKPOINT_HISTORY_METHOD, WorkflowCheckpointAppend, WorkflowCheckpointPrefix,
};
use std::sync::Mutex;

#[derive(Default)]
pub struct WorkflowCheckpointStream(Mutex<Option<WorkflowCheckpointPrefix>>);

impl WorkflowCheckpointStream {
    /// Call only from the wrapper that expands the negotiated initial prefix.
    /// A concurrent callback uses the legacy full form instead of waiting for
    /// a host RPC. Never replay a checkpoint after a lost response.
    pub fn checkpoint(
        &self,
        bridge: &WorkflowHostBridge,
        checkpoint: &WorkflowHistoryCheckpoint,
    ) -> Result<WorkflowCheckpointAck, ProcessModuleError> {
        let Ok(mut previous) = self.0.try_lock() else {
            return bridge.checkpoint_history(checkpoint);
        };
        let Some((params, proposed)) = prepare(checkpoint, previous.take())? else {
            return bridge.checkpoint_history(checkpoint);
        };
        let reply = bridge
            .0
            .call(WORKFLOW_HOST_CHECKPOINT_HISTORY_METHOD, params)
            .map_err(model_callback_error)?;
        let (ack, confirmed) = restore(reply, proposed, checkpoint)?;
        *previous = confirmed;
        Ok(ack)
    }
}

fn prepare(
    checkpoint: &WorkflowHistoryCheckpoint,
    previous: Option<WorkflowCheckpointPrefix>,
) -> Result<Option<(Value, WorkflowCheckpointPrefix)>, ProcessModuleError> {
    let history = &checkpoint.history;
    if history.history_replacement.is_some() || history.new_messages.is_empty() {
        return Ok(None);
    }
    let proposed = WorkflowCheckpointPrefix::of(&history.new_messages).map_err(callback_error)?;
    let base = previous.filter(|prefix| prefix.matches(&history.new_messages));
    let start = base.map_or(0, |p| p.rows);
    // Do not serialize the prefix and then truncate the JSON: that defeats
    // both the allocation and CPU bound for large command results.
    let mut params = Value::Object(Default::default());
    params["history"]["new_messages"] = workflow_value(&history.new_messages[start..])?;
    params["history"]["history_replacement"] = Value::Null;
    params["history"]["compactions"] = workflow_value(&history.compactions)?;
    params["tool_results"] = workflow_value(&checkpoint.tool_results)?;
    params["preparation_target"] = workflow_value(&checkpoint.preparation_target)?;
    params["checkpoint_append"] = workflow_value(&WorkflowCheckpointAppend { base, proposed })?;
    Ok(Some((params, proposed)))
}

fn restore(
    mut value: Value,
    proposed: WorkflowCheckpointPrefix,
    checkpoint: &WorkflowHistoryCheckpoint,
) -> Result<(WorkflowCheckpointAck, Option<WorkflowCheckpointPrefix>), ProcessModuleError> {
    let receipt = value
        .as_object_mut()
        .and_then(|object| object.remove("checkpoint_append"));
    let mut ack: WorkflowCheckpointAck = workflow_response(value)?;
    let Some(receipt) = receipt else {
        return Ok((ack, None));
    };
    let confirmed: WorkflowCheckpointPrefix = workflow_response(receipt)?;
    if confirmed != proposed
        || ack.revision.is_none()
        || !ack.messages.is_empty()
        || ack.history.history_replacement.is_some()
        || !ack.history.new_messages.is_empty()
    {
        return Err(ProcessModuleError::new(
            "invalid checkpoint append acknowledgement",
        ));
    }
    ack.history
        .new_messages
        .clone_from(&checkpoint.history.new_messages);
    Ok((ack, Some(confirmed)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proteus_contracts::{
        contracts::WorkflowHistoryUpdate,
        model_standard::{CanonicalMessage, MessageRole},
    };

    fn input() -> WorkflowHistoryCheckpoint {
        WorkflowHistoryCheckpoint {
            history: WorkflowHistoryUpdate::new(vec![CanonicalMessage::text(
                MessageRole::Assistant,
                "x".repeat(64 * 1024),
            )]),
            tool_results: vec![],
            preparation_target: None,
        }
    }

    #[test]
    fn checkpoint_append_serializes_only_new_rows_and_rebuilds_an_exact_receipt() {
        let mut request = input();
        let (mut full, first) = prepare(&request, None).unwrap().unwrap();
        full.as_object_mut().unwrap().remove("checkpoint_append");
        assert_eq!(full, workflow_value(&request).unwrap());
        request
            .history
            .new_messages
            .push(CanonicalMessage::text(MessageRole::Tool, "suffix"));
        let (delta, next) = prepare(&request, Some(first)).unwrap().unwrap();
        assert!(delta.to_string().len() < 1024);
        assert_eq!(
            delta["history"]["new_messages"],
            workflow_value(&request.history.new_messages[1..]).unwrap()
        );
        let mut ack = workflow_value(&WorkflowCheckpointAck {
            messages: vec![],
            revision: Some(4),
            history: WorkflowHistoryUpdate::new(vec![]),
        })
        .unwrap();
        ack["checkpoint_append"] = workflow_value(&next).unwrap();
        let (expanded, cursor) = restore(ack.clone(), next, &request).unwrap();
        assert_eq!(cursor, Some(next));
        assert_eq!(expanded.history, request.history);
        assert!(restore(ack.clone(), first, &request).is_err());
        ack["revision"] = Value::Null;
        assert!(restore(ack, next, &request).is_err());
    }

    #[test]
    fn checkpoint_append_detects_same_id_edits_and_skips_replacements() {
        let mut request = input();
        let (_, prefix) = prepare(&request, None).unwrap().unwrap();
        let mut changed = request.clone();
        changed.history.new_messages[0].metadata = json!({"updated":true}).into();
        let (mut full, _) = prepare(&changed, Some(prefix)).unwrap().unwrap();
        assert!(full["checkpoint_append"]["base"].is_null());
        full.as_object_mut().unwrap().remove("checkpoint_append");
        assert_eq!(full, workflow_value(&changed).unwrap());
        request.history.history_replacement = Some(vec![]);
        assert!(prepare(&request, Some(prefix)).unwrap().is_none());
    }
}
