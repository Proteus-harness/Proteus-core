//! Prepares a candidate through the ordered hooks. Persistence stays with the workflow checkpoint.
use crate::contracts::{
    ContextPreparation, ContextPreparationInput, ContextPreparationOutput,
    ContextPreparationResult, ContextPreparationTarget, ConversationReader, ExecutionAttribution,
    ExecutionContext, HookEvent, HookEventKind, HookInput, validate_context_preparation_output,
};
use anyhow::{Result, ensure};
use async_trait::async_trait;
use std::{path::PathBuf, sync::Arc};

pub(crate) struct RuntimeContextPreparation {
    execution: ExecutionContext,
    attribution: ExecutionAttribution,
    cwd: PathBuf,
    conversation: Option<Arc<dyn ConversationReader>>,
}
impl RuntimeContextPreparation {
    pub(crate) fn new(
        execution: ExecutionContext,
        attribution: ExecutionAttribution,
        cwd: PathBuf,
        conversation: Option<Arc<dyn ConversationReader>>,
    ) -> Self {
        Self {
            execution,
            attribution,
            cwd,
            conversation,
        }
    }
}
#[async_trait]
impl ContextPreparation for RuntimeContextPreparation {
    async fn prepare(
        &self,
        mut input: ContextPreparationInput,
    ) -> Result<ContextPreparationResult> {
        ensure!(
            !self.execution.is_cancelled(),
            "context preparation canceled"
        );
        let model_capabilities = input
            .request
            .as_ref()
            .zip(self.execution.model.as_ref())
            .map(|(request, model)| model.capabilities(&request.model))
            .transpose()?;
        let (conversation, revision) = match &self.conversation {
            Some(reader)
                if self
                    .execution
                    .hooks
                    .needs_conversation(HookEventKind::BeforeContext) =>
            {
                let snapshot = reader.read().await?;
                let revision = snapshot.revision;
                (Some(snapshot), Some(revision))
            }
            Some(reader) => (None, Some(reader.revision().await?)),
            None => (None, None),
        };
        let target = revision.map(|revision| ContextPreparationTarget {
            execution_id: self.execution.scope.execution_id,
            revision,
        });
        let event = self
            .execution
            .hooks
            .apply(HookInput {
                event: HookEvent::BeforeContext {
                    output: ContextPreparationOutput::unchanged(input.messages.clone()),
                    input: input.clone(),
                    model_capabilities: model_capabilities.clone(),
                    target: target.clone(),
                },
                attribution: self.attribution,
                cwd: self.cwd.clone(),
                conversation,
            })
            .await?;
        let HookEvent::BeforeContext {
            input: accepted_input,
            model_capabilities: accepted_capabilities,
            output,
            target: accepted_target,
        } = event
        else {
            anyhow::bail!("context preparation hook returned a different event");
        };
        ensure!(
            accepted_input == input
                && accepted_target == target
                && accepted_capabilities == model_capabilities,
            "context preparation changed bound input or target"
        );
        // Validation indexes the original messages and the candidate. The
        // hook's equal copy of the input no longer needs to overlap those indexes.
        drop(accepted_input);
        if output.changed {
            self.execution.hooks.restore_history(&mut input.messages)?;
        }
        validate_context_preparation_output(&input, &output)?;
        Ok(ContextPreparationResult { output, target })
    }
}

#[cfg(test)]
mod tests;
