use std::{borrow::Cow, pin::Pin};

use anyhow::Result;
use async_trait::async_trait;
use futures_util::StreamExt;

use crate::{
    domain::{ModelRef, ToolSpec},
    model_standard::{
        CanonicalModelRequest, CanonicalModelResponse, ModelCapabilities, ModelStreamEvent,
    },
};

pub type ModelEventStream =
    Pin<Box<dyn futures_core::Stream<Item = Result<ModelStreamEvent>> + Send>>;

#[async_trait]
pub trait Model: Send + Sync {
    fn id(&self) -> Cow<'static, str>;
    /// Immutable per-model metadata; a failed description must propagate.
    fn capabilities(&self, model: &ModelRef) -> Result<ModelCapabilities>;

    fn session_options(&self, _model: &ModelRef) -> Result<Vec<super::ModelSessionOption>> {
        Ok(Vec::new())
    }

    /// Live selection metadata owned by this provider. None means discovery
    /// is unsupported; an empty catalog is an authoritative empty result.
    async fn catalog(&self) -> Result<Option<super::ModelCatalog>> {
        Ok(None)
    }

    /// Read account quota for the configured provider export. None means this
    /// provider does not expose quota discovery; it never means unlimited use.
    async fn quota(&self) -> Result<Option<super::ModelQuotaSnapshot>> {
        Ok(None)
    }

    /// Optional local sizing; never runs inference or reads provider credentials.
    /// `None` means this model cannot estimate the supplied material.
    async fn estimate_input(
        &self,
        _request: super::ModelInputEstimateRequest,
    ) -> Result<Option<super::ModelInputEstimate>> {
        Ok(None)
    }

    /// Configured provider-hosted tool instances for this model. The default
    /// keeps providers without hosted execution unchanged.
    fn provider_hosted_tools(&self, _model: &ModelRef) -> anyhow::Result<Vec<ToolSpec>> {
        Ok(Vec::new())
    }

    /// Returns provider events normalized to the canonical stream contract.
    ///
    /// A successful stream must contain one terminal `Response` whose
    /// canonical message and tool calls are complete. Provider adapters must
    /// repair provider-specific partial/empty terminal payloads before they
    /// emit that response; consumers do not reconstruct it from deltas.
    async fn stream(&self, request: CanonicalModelRequest) -> Result<ModelEventStream>;

    /// Собирает terminal outcome из выбранного stream, не реконструируя deltas.
    /// Canonical Error возвращается как исходный typed ModelFailure.
    async fn complete(&self, request: CanonicalModelRequest) -> Result<CanonicalModelResponse> {
        let mut stream = self.stream(request).await?;
        while let Some(event) = stream.next().await {
            match event? {
                ModelStreamEvent::Response { response } => return Ok(response),
                ModelStreamEvent::Error { failure } => return Err(anyhow::Error::new(failure)),
                _ => {}
            }
        }
        anyhow::bail!("model stream ended without a complete response")
    }
}

#[cfg(test)]
mod tests;
