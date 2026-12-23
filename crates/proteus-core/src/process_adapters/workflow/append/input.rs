//! A model or preparation callback can borrow the same pages an exact ACK
//! just confirmed. Never use an opaque receipt to access another invocation.
use super::*;
use crate::contracts::{ContextPreparationResult, WorkflowCheckpointInput};

impl Receipts {
    fn check_input(&self, view: WorkflowCheckpointInput) -> Result<()> {
        anyhow::ensure!(
            *self.0.lock().unwrap() == Some(view.base),
            "unknown checkpoint input"
        );
        Ok(())
    }
}

fn expand(
    messages: &mut Vec<CanonicalMessage>,
    opening: &[CanonicalMessage],
    mut additions: Vec<CanonicalMessage>,
) {
    messages.reserve_exact(opening.len() + additions.len());
    messages.extend_from_slice(opening);
    messages.append(&mut additions);
}

fn compact_preparation(
    mut result: ContextPreparationResult,
    expected: WorkflowCheckpointPrefix,
    method: &str,
) -> Result<serde_json::Value, ProcessModuleRpcError> {
    let rows = &mut result.output.messages;
    if !result.output.changed && rows.len() == expected.rows && expected.matches(rows) {
        rows.clear();
        let mut value = encode(result, method)?;
        value["checkpoint_input"] = serde_json::Value::Bool(true);
        return Ok(value);
    }
    encode(result, method)
}

impl ProcessWorkflowDispatcher {
    pub(in crate::process_adapters::workflow) fn checkpoint_input(
        &self,
        request: ComponentHostRequest,
    ) -> HostRequestFuture {
        let negotiated = self.append.clone().zip(self.prefix.clone());
        let host = self.runtime.clone();
        let inputs = self.inputs();
        Box::pin(async move {
            let invalid = |msg: &str| ProcessModuleRpcError::new(-32602, msg.to_owned());
            let (receipts, initial) =
                negotiated.ok_or_else(|| invalid("checkpoint input was not negotiated"))?;
            let mut params = request.params;
            let method = request.method.as_str();
            if !matches!(
                method,
                WORKFLOW_HOST_START_MODEL_STREAM_METHOD
                    | WORKFLOW_HOST_COMPLETE_MODEL_METHOD
                    | WORKFLOW_HOST_PREPARE_CONTEXT_METHOD
            ) {
                return Err(invalid("unexpected checkpoint input"));
            }
            let marker = params
                .as_object_mut()
                .and_then(|p| p.remove("checkpoint_input"))
                .ok_or_else(|| invalid("missing checkpoint input"))?;
            let view: WorkflowCheckpointInput = decode(marker, method)?;
            receipts
                .check_input(view)
                .map_err(|e| invalid(&e.to_string()))?;
            let opening = if view.opening {
                initial.as_slice()
            } else {
                &[]
            };
            let rows = host
                .checkpoint_rows(view.base)
                .await
                .map_err(|e| invalid(&e.to_string()))?;
            let failure = "model failure serialization";
            if method == WORKFLOW_HOST_PREPARE_CONTEXT_METHOD {
                let mut input: WorkflowPrepareContextRequest = decode(params, method)?;
                // A verified opening may contain thousands of immutable
                // references. Fingerprint the compact form for this local
                // acknowledgement, not every stub twice on every step.
                let short = (view.opening && inputs.supports_runs())
                    .then(|| crate::process_adapters::history_runs::packed(opening))
                    .flatten();
                expand(
                    &mut input.input.messages,
                    short.as_deref().unwrap_or(opening),
                    rows,
                );
                let expected = WorkflowCheckpointPrefix::of(&input.input.messages)
                    .map_err(|e| invalid(&e.to_string()))?;
                return encode_operation_with(
                    inputs.prepare(&host, input.input).await,
                    method,
                    failure,
                    |result, method| compact_preparation(result, expected, method),
                );
            }
            let mut input: WorkflowCompleteModelRequest = decode(params, method)?;
            expand(&mut input.request.messages, opening, rows);
            if method == WORKFLOW_HOST_START_MODEL_STREAM_METHOD {
                encode_operation_with(
                    inputs.start(&host, input.request).await,
                    method,
                    failure,
                    encode,
                )
            } else {
                encode_operation_with(
                    inputs.complete(&host, input.request).await,
                    method,
                    failure,
                    encode_model_response,
                )
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{contracts::ContextPreparationOutput, model_standard::MessageRole};

    #[test]
    fn checkpoint_input_is_private_to_one_live_receipt_and_keeps_request_inserts() {
        let first = CanonicalMessage::text(MessageRole::User, "user");
        let extra = CanonicalMessage::text(MessageRole::Developer, "request only");
        let tail = CanonicalMessage::text(MessageRole::Assistant, "accepted");
        let view = WorkflowCheckpointInput {
            base: WorkflowCheckpointPrefix::of(std::slice::from_ref(&tail)).unwrap(),
            opening: true,
        };
        let receipts = Receipts::default();
        assert!(receipts.check_input(view).is_err());
        *receipts.0.lock().unwrap() = Some(view.base);
        receipts.check_input(view).unwrap();
        assert!(Receipts::default().check_input(view).is_err());
        let mut rows = vec![extra.clone()];
        expand(&mut rows, std::slice::from_ref(&first), vec![tail.clone()]);
        assert_eq!(rows, [extra, first, tail]);
        let other = WorkflowCheckpointInput {
            base: WorkflowCheckpointPrefix::of(&rows).unwrap(),
            ..view
        };
        assert!(receipts.check_input(other).is_err());
    }

    #[test]
    fn checkpoint_input_never_elides_a_compaction_or_an_unmatched_row() {
        let row = CanonicalMessage::text(MessageRole::Tool, "x".repeat(128 * 1024));
        let original = WorkflowCheckpointPrefix::of(std::slice::from_ref(&row)).unwrap();
        for (changed, edited) in [(false, false), (true, false), (false, true)] {
            let mut output = ContextPreparationOutput::unchanged(vec![row.clone()]);
            output.changed = changed;
            if edited {
                output.messages[0].name = Some("edited".to_owned());
            }
            let expected = ContextPreparationResult {
                output,
                target: None,
            };
            let value = compact_preparation(expected.clone(), original, "test").unwrap();
            if changed || edited {
                assert_eq!(value, serde_json::to_value(expected).unwrap());
            } else {
                assert_eq!(value["checkpoint_input"], true);
                assert!(value.to_string().len() < 512);
            }
        }
    }
}
