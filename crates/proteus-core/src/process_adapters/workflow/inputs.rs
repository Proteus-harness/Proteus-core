//! Expand wire runs before *any* operation observes the request. The opening
//! belongs to this dispatch only. Suffix receipts are resolved independently.
use super::{
    CanonicalMessage, CanonicalModelResponse, ProcessWorkflowDispatcher, WorkflowHostRuntime,
};
use crate::{
    contracts::{ContextPreparationInput, ContextPreparationResult, WorkflowModelStreamCursor},
    model_standard::CanonicalModelRequest,
    process_adapters::history_runs,
};
use anyhow::{Result, anyhow};
use std::sync::Arc;

pub(super) struct Inputs(Option<Arc<Vec<CanonicalMessage>>>);

impl ProcessWorkflowDispatcher {
    pub(super) fn inputs(&self) -> Inputs {
        Inputs(if self.runs { self.prefix.clone() } else { None })
    }
}

impl Inputs {
    pub(super) fn supports_runs(&self) -> bool {
        self.0.is_some()
    }

    fn expand(&self, rows: &mut Vec<CanonicalMessage>) -> Result<Option<Vec<CanonicalMessage>>> {
        if !history_runs::has_runs(rows) {
            return Ok(None);
        }
        let prefix = self
            .0
            .as_ref()
            .ok_or_else(|| anyhow!("history runs were not negotiated"))?;
        let expanded = history_runs::expanded(rows, prefix)?;
        Ok(Some(std::mem::replace(rows, expanded)))
    }

    pub(super) async fn prepare(
        &self,
        host: &WorkflowHostRuntime,
        mut input: ContextPreparationInput,
    ) -> Result<ContextPreparationResult> {
        let wire = self.expand(&mut input.messages)?;
        let mut result = host.prepare_context(input).await?;
        // The host already checked exact equality. Preserve the *wire* form
        // for the checkpoint digest; never abbreviate a real compaction.
        if !result.output.changed
            && let Some(rows) = wire
        {
            result.output.messages = rows;
        }
        Ok(result)
    }

    pub(super) async fn start(
        &self,
        host: &WorkflowHostRuntime,
        mut request: CanonicalModelRequest,
    ) -> Result<WorkflowModelStreamCursor> {
        self.expand(&mut request.messages)?;
        host.start_model_stream(request).await
    }

    pub(super) async fn complete(
        &self,
        host: &WorkflowHostRuntime,
        mut request: CanonicalModelRequest,
    ) -> Result<CanonicalModelResponse> {
        self.expand(&mut request.messages)?;
        host.complete_model(request).await
    }
}
