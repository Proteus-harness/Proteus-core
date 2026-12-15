//! Invocation-bound extension callbacks. The facade retains no strong hook cycle.
use super::{
    BoundTools,
    model_call_scope::{OperationFrame, with_model_call_origin},
};
use crate::{
    contracts::{ExecutionHooks, HookEvent, HookHost, HookInput, Model, ModelCallOrigin, ToolHost},
    domain::{ToolCall, ToolResult},
    model_standard::{CanonicalModelRequest, CanonicalModelResponse},
};
use anyhow::{Result, anyhow, ensure};
use async_trait::async_trait;
use std::{
    path::PathBuf,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

#[derive(Clone)]
pub(crate) struct ExtensionOperations {
    pub model: Option<Arc<dyn Model>>,
    pub tools: BoundTools,
}

pub(super) struct InvocationOperations {
    pub operations: Option<ExtensionOperations>,
    pub frame: OperationFrame,
    pub cwd: PathBuf,
    pub model_allowed: bool,
    pub tools_allowed: bool,
    pub started_child: AtomicBool,
}
#[async_trait]
impl HookHost for InvocationOperations {
    async fn complete_model(
        &self,
        request: CanonicalModelRequest,
    ) -> Result<CanonicalModelResponse> {
        ensure!(
            self.model_allowed,
            "model callback is unavailable in lifecycle notifications"
        );
        let model = self
            .operations
            .as_ref()
            .and_then(|ops| ops.model.as_ref())
            .ok_or_else(|| anyhow!("no model is configured for this execution"))?;
        self.started_child.store(true, Ordering::Relaxed);
        // Captured scope is restored here because broker callbacks run in spawned tasks.
        self.frame
            .clone()
            .scope(with_model_call_origin(
                ModelCallOrigin::Auxiliary,
                model.complete(request),
            ))
            .await
    }
    async fn execute_tool(&self, call: ToolCall) -> Result<ToolResult> {
        ensure!(
            self.tools_allowed,
            "nested tool callback is unavailable in this hook phase"
        );
        let operations = self
            .operations
            .as_ref()
            .ok_or_else(|| anyhow!("tool callbacks are not bound"))?;
        self.started_child.store(true, Ordering::Relaxed);
        self.frame
            .clone()
            .scope(operations.tools.execute(self.cwd.clone(), call))
            .await
    }
    async fn estimate_model_input(
        &self,
        request: crate::contracts::ModelInputEstimateRequest,
    ) -> Result<Option<crate::contracts::ModelInputEstimate>> {
        ensure!(
            self.model_allowed,
            "model callback is unavailable in lifecycle notifications"
        );
        request.validate().map_err(anyhow::Error::msg)?;
        let model = self
            .operations
            .as_ref()
            .and_then(|ops| ops.model.as_ref())
            .ok_or_else(|| anyhow!("no model is configured for this execution"))?;
        self.frame
            .clone()
            .scope(model.estimate_input(request))
            .await
    }

    fn is_cancelled(&self) -> bool {
        self.frame.cancellation.is_cancelled()
    }
}
#[async_trait]
impl ToolHost for InvocationOperations {
    async fn complete_model(
        &self,
        request: CanonicalModelRequest,
    ) -> Result<CanonicalModelResponse> {
        let model = self
            .operations
            .as_ref()
            .and_then(|ops| ops.model.as_ref())
            .ok_or_else(|| anyhow!("no model is configured"))?;
        with_model_call_origin(ModelCallOrigin::Auxiliary, model.complete(request)).await
    }
    async fn execute_tool(&self, call: ToolCall) -> Result<ToolResult> {
        self.operations
            .as_ref()
            .ok_or_else(|| anyhow!("tool callbacks are not bound"))?
            .tools
            .execute(self.cwd.clone(), call)
            .await
    }
    fn is_cancelled(&self) -> bool {
        self.frame.cancellation.is_cancelled()
    }
}

pub(crate) struct WeakExecutionHooks(pub Weak<dyn ExecutionHooks>);
#[async_trait]
impl ExecutionHooks for WeakExecutionHooks {
    fn is_active(&self) -> bool {
        self.0.upgrade().is_some_and(|hooks| hooks.is_active())
    }
    fn is_active_for(&self, event: crate::contracts::HookEventKind) -> bool {
        self.0
            .upgrade()
            .is_some_and(|hooks| hooks.is_active_for(event))
    }
    fn needs_conversation(&self, event: crate::contracts::HookEventKind) -> bool {
        self.0
            .upgrade()
            .is_some_and(|hooks| hooks.needs_conversation(event))
    }
    async fn apply(&self, input: HookInput) -> Result<HookEvent> {
        let hooks = self
            .0
            .upgrade()
            .ok_or_else(|| anyhow!("execution hook binding has expired"))?;
        hooks.apply(input).await
    }
}

pub(super) struct WeakToolHost(pub Weak<InvocationOperations>);
#[async_trait]
impl ToolHost for WeakToolHost {
    async fn complete_model(
        &self,
        request: CanonicalModelRequest,
    ) -> Result<CanonicalModelResponse> {
        let host = self
            .0
            .upgrade()
            .ok_or_else(|| anyhow!("execution operation binding has expired"))?;
        ToolHost::complete_model(host.as_ref(), request).await
    }
    async fn execute_tool(&self, call: ToolCall) -> Result<ToolResult> {
        let host = self
            .0
            .upgrade()
            .ok_or_else(|| anyhow!("execution operation binding has expired"))?;
        ToolHost::execute_tool(host.as_ref(), call).await
    }
}

#[cfg(test)]
#[path = "extension_operations_tests.rs"]
mod tests;
