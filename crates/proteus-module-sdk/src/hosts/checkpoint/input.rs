//! Serialize only request-specific rows when the end of the input is exactly
//! the accepted checkpoint. No caller-supplied ID is enough to reuse a row.
use super::*;
use proteus_contracts::{contracts::WorkflowCheckpointInput, model_standard::CanonicalMessage};

fn split<'a>(
    base: WorkflowCheckpointPrefix,
    opening: &[CanonicalMessage],
    messages: &'a [CanonicalMessage],
) -> Option<(&'a [CanonicalMessage], WorkflowCheckpointInput)> {
    let at = messages.len().checked_sub(base.rows)?;
    if !base.matches(&messages[at..]) {
        return None;
    }
    let extra = &messages[..at];
    let before = extra.strip_suffix(opening);
    // Equality alone conflates numbers like -0.0 and 0.0 in metadata.
    let reuse = before.is_some()
        && !opening.is_empty()
        && WorkflowCheckpointPrefix::of(opening)
            .ok()?
            .matches(&extra[at - opening.len()..]);
    let keep = if reuse { before? } else { extra };
    Some((
        keep,
        WorkflowCheckpointInput {
            base,
            opening: reuse,
        },
    ))
}

impl WorkflowCheckpointStream {
    fn input(
        &self,
        bridge: &WorkflowHostBridge,
        opening: &[CanonicalMessage],
        method: &str,
        messages: &[CanonicalMessage],
        build: impl FnOnce(&[CanonicalMessage]) -> Result<Value, ProcessModuleError>,
    ) -> Option<Result<Value, ProcessModuleError>> {
        if messages.len() < 16 {
            return None;
        }
        let guard = self.0.try_lock().ok()?;
        let (extra, view) = split((*guard)?, opening, messages)?;
        Some((|| {
            let mut params = build(extra)?;
            params["checkpoint_input"] = workflow_value(&view)?;
            if method != WORKFLOW_HOST_PREPARE_CONTEXT_METHOD {
                crate::process_memory::after_history_projection(messages.len() - extra.len());
            }
            bridge.0.call(method, params).map_err(model_callback_error)
        })())
    }

    pub fn start_model_stream(
        &self,
        bridge: &WorkflowHostBridge,
        opening: &[CanonicalMessage],
        request: &CanonicalModelRequest,
    ) -> Result<WorkflowModelStreamCursor, ProcessModuleError> {
        match self.sample(
            bridge,
            opening,
            request,
            proteus_contracts::contracts::WORKFLOW_HOST_START_MODEL_STREAM_METHOD,
        ) {
            Some(value) => workflow_response(value?),
            None => bridge.start_model_stream(request),
        }
    }

    pub fn complete_model(
        &self,
        bridge: &WorkflowHostBridge,
        opening: &[CanonicalMessage],
        request: &CanonicalModelRequest,
    ) -> Result<CanonicalModelResponse, ProcessModuleError> {
        match self.sample(
            bridge,
            opening,
            request,
            WORKFLOW_HOST_COMPLETE_MODEL_METHOD,
        ) {
            Some(value) => workflow_response(value?),
            None => bridge.complete_model(request),
        }
    }

    fn sample(
        &self,
        bridge: &WorkflowHostBridge,
        opening: &[CanonicalMessage],
        request: &CanonicalModelRequest,
        method: &str,
    ) -> Option<Result<Value, ProcessModuleError>> {
        self.input(bridge, opening, method, &request.messages, |extra| {
            let request = request.with_message_slice(extra);
            Ok(single_param("request", workflow_value(&request)?))
        })
    }

    pub fn prepare_context(
        &self,
        bridge: &WorkflowHostBridge,
        opening: &[CanonicalMessage],
        input: &ContextPreparationInput,
    ) -> Result<ContextPreparationResult, ProcessModuleError> {
        let Some(value) = self.input(
            bridge,
            opening,
            WORKFLOW_HOST_PREPARE_CONTEXT_METHOD,
            &input.messages,
            |extra| {
                let mut controls =
                    ContextPreparationInput::new(extra.to_vec(), input.request.clone())
                        .with_token_estimate(input.token_estimate)
                        .with_window_tokens(input.window_tokens);
                controls.reason.clone_from(&input.reason);
                Ok(single_param("input", workflow_value(&controls)?))
            },
        ) else {
            return bridge.prepare_context(input);
        };
        restore(value?, input)
    }
}

fn restore(
    mut value: Value,
    input: &ContextPreparationInput,
) -> Result<ContextPreparationResult, ProcessModuleError> {
    let marker = value
        .as_object_mut()
        .and_then(|v| v.remove("checkpoint_input"));
    let mut result: ContextPreparationResult = workflow_response(value)?;
    if let Some(marker) = marker {
        if marker != Value::Bool(true)
            || result.output.changed
            || !result.output.messages.is_empty()
        {
            return Err(ProcessModuleError::new(
                "invalid checkpoint input acknowledgement",
            ));
        }
        result.output.messages.clone_from(&input.messages);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proteus_contracts::{contracts::ContextPreparationOutput, model_standard::MessageRole};

    #[test]
    fn checkpoint_input_skips_only_exact_suffixes_even_for_reused_message_ids() {
        let mut opening = CanonicalMessage::text(MessageRole::User, "initial");
        opening.metadata = json!({"score":-0.0}).into();
        let initial = std::slice::from_ref(&opening);
        let extra = CanonicalMessage::text(MessageRole::Developer, "context");
        let result = CanonicalMessage::text(MessageRole::Tool, "x".repeat(128 * 1024));
        let base = WorkflowCheckpointPrefix::of(std::slice::from_ref(&result)).unwrap();
        let mut rows = vec![extra.clone(), opening.clone(), result];
        let (sent, view) = split(base, initial, &rows).unwrap();
        assert_eq!(sent, &[extra]);
        assert!(view.opening);
        rows[1].metadata["score"] = json!(0.0);
        let (sent, view) = split(base, initial, &rows).unwrap();
        assert_eq!(sent, &rows[..2]);
        assert!(!view.opening);
        rows[2].name = Some("edited".into());
        assert!(split(base, initial, &rows).is_none());
        assert!(split(base, initial, &[]).is_none());
    }

    #[test]
    fn checkpoint_input_preserves_full_reply_and_rejects_mixed_acknowledgements() {
        let input = ContextPreparationInput::new(
            vec![CanonicalMessage::text(MessageRole::User, "test")],
            None,
        );
        let mut full = workflow_value(&ContextPreparationResult {
            output: ContextPreparationOutput::unchanged(input.messages.clone()),
            target: None,
        })
        .unwrap();
        assert_eq!(
            restore(full.clone(), &input).unwrap().output.messages,
            input.messages
        );
        full["checkpoint_input"] = true.into();
        assert!(restore(full.clone(), &input).is_err());
        full["output"]["messages"] = json!([]);
        assert_eq!(
            restore(full.clone(), &input).unwrap().output.messages,
            input.messages
        );
        full["output"]["changed"] = true.into();
        assert!(restore(full, &input).is_err());
    }
}
