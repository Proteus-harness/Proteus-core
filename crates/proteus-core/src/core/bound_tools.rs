use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use serde_json::{Value, json};

use crate::{
    contracts::{
        ApprovalPolicy, ApprovalRequest, ApprovalTransport, ExecutionAttribution,
        ExecutionPermissionGrants, ExecutionScope, NoopToolExecutionRecorder, PolicyContext,
        RequestOrigin, ToolContext, ToolExecutionRecorder, ToolRegistry,
    },
    domain::{PolicyDecision, ToolCall, ToolCallResolution, ToolResult, ToolSpec},
};

use self::support::{metadata_with, truncate_utf8, visibility_decision_allows};

mod hooks;
mod invocation;
mod support;

const DEFAULT_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_MAX_OUTPUT_BYTES: usize = 200_000;

/// Immutable execution binding for the tool capability.
///
/// Detached execution carries only its execution identity. An upper layer may
/// add an optional presentation projection without putting it into the scope.
#[derive(Clone)]
pub struct ToolExecutionBinding {
    scope: ExecutionScope,
    attribution: ExecutionAttribution,
    origin: RequestOrigin,
    recorder: Arc<dyn ToolExecutionRecorder>,
    terminal_factory: Option<super::tool_terminal_binding::ToolTerminalFactory>,
    observer: Option<Arc<dyn ToolExecutionObserver>>,
}

impl ToolExecutionBinding {
    pub fn detached(scope: ExecutionScope) -> Self {
        let execution_id = scope.execution_id;
        Self {
            scope,
            attribution: ExecutionAttribution::detached(execution_id),
            origin: RequestOrigin::for_execution(execution_id),
            recorder: Arc::new(NoopToolExecutionRecorder),
            terminal_factory: None,
            observer: None,
        }
    }

    pub fn with_recorder(mut self, recorder: Arc<dyn ToolExecutionRecorder>) -> Self {
        self.recorder = recorder;
        self
    }

    pub(crate) fn attributed(
        scope: ExecutionScope,
        attribution: ExecutionAttribution,
        origin: RequestOrigin,
        recorder: Arc<dyn ToolExecutionRecorder>,
    ) -> Self {
        debug_assert_eq!(scope.execution_id, attribution.execution_id);
        debug_assert_eq!(scope.execution_id, origin.execution_id);
        debug_assert_eq!(
            attribution.agent.map(|agent| agent.thread_id),
            origin.thread_id
        );
        debug_assert_eq!(attribution.agent.map(|agent| agent.turn_id), origin.turn_id);
        Self {
            scope,
            attribution,
            origin,
            recorder,
            terminal_factory: None,
            observer: None,
        }
    }

    pub(crate) fn with_terminal_factory(
        mut self,
        factory: Option<super::tool_terminal_binding::ToolTerminalFactory>,
    ) -> Self {
        self.terminal_factory = factory;
        self
    }

    pub(crate) fn with_observer(
        mut self,
        observer: Option<Arc<dyn ToolExecutionObserver>>,
    ) -> Self {
        self.observer = observer;
        self
    }

    pub fn scope(&self) -> &ExecutionScope {
        &self.scope
    }

    pub(crate) fn recorder(&self) -> Arc<dyn ToolExecutionRecorder> {
        self.recorder.clone()
    }

    pub fn attribution(&self) -> ExecutionAttribution {
        self.attribution
    }
}

/// Tool registry and safety path bound immutably to one execution.
///
/// The public execution API needs only a workspace and a canonical call.
/// Agent presentation and control-plane enrichment are supplied by the thin
/// adapter in `tool_orchestrator` and are not prerequisites for this handle.
#[derive(Clone)]
pub struct BoundTools {
    registry: ToolRegistry,
    policy: Arc<dyn ApprovalPolicy>,
    approval: Arc<dyn ApprovalTransport>,
    permission_grants: Arc<ExecutionPermissionGrants>,
    binding: ToolExecutionBinding,
    default_timeout_ms: u64,
    max_output_bytes: usize,
    hooks: Arc<dyn crate::contracts::ExecutionHooks>,
    operations: Option<Arc<dyn crate::contracts::ToolHost>>,
    conversation: Option<Arc<dyn crate::contracts::ConversationReader>>,
    conversation_session_id: Option<crate::domain::SessionId>,
}

impl BoundTools {
    pub fn new(
        registry: ToolRegistry,
        policy: Arc<dyn ApprovalPolicy>,
        approval: Arc<dyn ApprovalTransport>,
        permission_grants: Arc<ExecutionPermissionGrants>,
        binding: ToolExecutionBinding,
    ) -> Self {
        Self {
            registry,
            policy,
            approval,
            permission_grants,
            binding,
            default_timeout_ms: DEFAULT_TIMEOUT_MS,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            hooks: Arc::new(crate::contracts::NoExecutionHooks),
            operations: None,
            conversation: None,
            conversation_session_id: None,
        }
    }

    pub(crate) fn with_limits(mut self, default_timeout_ms: u64, max_output_bytes: usize) -> Self {
        self.default_timeout_ms = default_timeout_ms;
        self.max_output_bytes = max_output_bytes;
        self
    }

    pub fn binding(&self) -> &ToolExecutionBinding {
        &self.binding
    }

    pub(crate) fn supports_parallel_tool_calls(&self, name: &str) -> bool {
        self.registry
            .get(name)
            .is_some_and(|tool| tool.spec().supports_parallel_tool_calls)
    }

    pub fn with_hooks(mut self, hooks: Arc<dyn crate::contracts::ExecutionHooks>) -> Self {
        self.hooks = hooks;
        self
    }

    pub fn with_operations(
        mut self,
        operations: Option<Arc<dyn crate::contracts::ToolHost>>,
    ) -> Self {
        self.operations = operations;
        self
    }

    pub fn with_conversation(
        mut self,
        conversation: Option<Arc<dyn crate::contracts::ConversationReader>>,
        session_id: Option<crate::domain::SessionId>,
    ) -> Self {
        self.conversation = conversation;
        self.conversation_session_id = session_id;
        self
    }

    pub async fn visible_specs(&self, cwd: &Path) -> Result<Vec<ToolSpec>> {
        self.filter_visible_specs(cwd, self.registry.specs()).await
    }

    /// Capture only the distinct names needed by a batch's scheduling decision.
    /// This is the same model-visibility gate as the full discovery catalog;
    /// execution still performs fresh argument and policy checks per call.
    pub(crate) async fn visible_specs_for<'a>(
        &self,
        cwd: &Path,
        names: impl IntoIterator<Item = &'a str>,
    ) -> Result<Vec<ToolSpec>> {
        let mut names = names.into_iter().collect::<Vec<_>>();
        names.sort_unstable();
        names.dedup();
        let specs = names
            .into_iter()
            .filter_map(|name| {
                let spec = self.registry.spec(name).ok()?;
                // A changed identity cannot grant parallel scheduling to the
                // registry entry captured under the original name.
                (spec.name == name).then_some(spec)
            })
            .collect::<Vec<_>>();
        self.filter_visible_specs(cwd, specs).await
    }

    async fn filter_visible_specs(
        &self,
        cwd: &Path,
        mut specs: Vec<ToolSpec>,
    ) -> Result<Vec<ToolSpec>> {
        specs.retain(|spec| {
            self.registry
                .get(&spec.name)
                .is_some_and(|tool| tool.model_visible())
        });
        let decisions = self.visibility_decisions(cwd, &specs).await?;
        let visible: Vec<_> = specs
            .into_iter()
            .zip(decisions)
            .filter_map(|(spec, decision)| {
                visibility_decision_allows(&spec, decision, self.approval.can_request_approval())
                    .then_some(spec)
            })
            .collect();
        // In-place collection can retain the whole catalog for zero visible tools.
        Ok(if visible.is_empty() {
            Vec::new()
        } else {
            visible
        })
    }

    async fn visibility_decisions(
        &self,
        cwd: &Path,
        specs: &[ToolSpec],
    ) -> Result<Vec<PolicyDecision>> {
        if specs.is_empty() {
            return Ok(Vec::new());
        }
        let cancellation =
            super::model_call_scope::operation_cancellation(&self.binding.scope.cancellation);
        let decisions = tokio::select! {
            biased;
            _ = cancellation.cancelled() => anyhow::bail!("policy visibility canceled"),
            result = self.policy.evaluate_visible_tools(cwd, specs) => {
                result.map_err(|error| anyhow!("policy component failed while checking tool visibility: {error:#}"))?
            }
        };
        anyhow::ensure!(
            decisions.len() == specs.len(),
            "invalid policy visibility result length"
        );
        Ok(decisions)
    }

    pub(crate) async fn validate_model_tools(&self, tools: &[ToolSpec], cwd: &Path) -> Result<()> {
        self.validate_model_tool_specs(tools)?;
        for (tool, decision) in tools
            .iter()
            .zip(self.visibility_decisions(cwd, tools).await?)
        {
            anyhow::ensure!(
                visibility_decision_allows(tool, decision, self.approval.can_request_approval(),),
                "model request contains policy-hidden tool '{}'",
                tool.name
            );
        }
        Ok(())
    }

    fn validate_model_tool_specs(&self, tools: &[ToolSpec]) -> Result<()> {
        let mut names = std::collections::HashSet::new();
        for tool in tools {
            anyhow::ensure!(
                names.insert(&tool.name),
                "duplicate model tool: {}",
                tool.name
            );
            if matches!(
                tool.surface,
                crate::domain::ToolSurface::WorkflowFunction { .. }
            ) {
                anyhow::ensure!(
                    self.registry.get(&tool.name).is_none(),
                    "workflow tool '{}' shadows a registered host tool",
                    tool.name
                );
                crate::domain::tool_validation::validate_tool_input_schema(tool)
                    .map_err(anyhow::Error::msg)?;
            } else {
                let registered = self.registry.spec(&tool.name)?;
                anyhow::ensure!(
                    self.registry
                        .get(&tool.name)
                        .is_some_and(|tool| tool.model_visible()),
                    "model request contains user-only tool '{}'",
                    tool.name
                );
                anyhow::ensure!(
                    registered == *tool,
                    "model request changed registered tool '{}'",
                    tool.name
                );
            }
        }
        Ok(())
    }

    pub async fn execute(&self, cwd: PathBuf, call: ToolCall) -> Result<ToolResult> {
        self.execute_enriched(cwd, call, self.observer(), |_| {})
            .await
    }

    pub(crate) fn observer(&self) -> &dyn ToolExecutionObserver {
        self.binding
            .observer
            .as_deref()
            .unwrap_or(&NoopToolExecutionObserver)
    }

    pub(crate) async fn execute_enriched<F>(
        &self,
        cwd: PathBuf,
        mut call: ToolCall,
        observer: &dyn ToolExecutionObserver,
        enrich: F,
    ) -> Result<ToolResult>
    where
        F: FnOnce(&mut ToolContext),
    {
        use super::model_call_scope::*;
        let cancellation = operation_cancellation(&self.binding.scope.cancellation);
        anyhow::ensure!(!cancellation.is_cancelled(), "tool execution canceled");
        let mut lineage = current_tool_lineage();
        if let Some(tool) = self.registry.get(&call.name) {
            let identity = Arc::as_ptr(&tool) as *const () as usize;
            anyhow::ensure!(
                !lineage.contains(&identity),
                "nested tool cycle for registry tool '{}'",
                call.name
            );
            lineage.push(identity);
        }
        if let Some(raw_arguments) = call.raw_arguments.as_deref()
            && let Ok(parsed_arguments) = serde_json::from_str(raw_arguments)
        {
            call.args = parsed_arguments;
        }
        let owner = current_operation_owner();
        let parent_call_id = owner.parent_call_id().cloned();
        self.binding
            .recorder
            .tool_call_requested(self.binding.attribution, owner, &call)
            .await?;
        with_operation_scope(
            crate::contracts::OperationOwner::Tool {
                call_id: call.id.clone(),
            },
            lineage,
            cancellation,
            self.execute_requested(cwd, call, parent_call_id, observer, enrich),
        )
        .await
    }

    async fn execute_requested<F>(
        &self,
        cwd: PathBuf,
        mut call: ToolCall,
        parent_call_id: Option<crate::domain::CallId>,
        observer: &dyn ToolExecutionObserver,
        enrich: F,
    ) -> Result<ToolResult>
    where
        F: FnOnce(&mut ToolContext),
    {
        if super::model_call_scope::operation_cancellation(&self.binding.scope.cancellation)
            .is_cancelled()
        {
            anyhow::bail!("tool execution canceled");
        }

        observer.tool_call_requested(&call, parent_call_id).await?;

        let tool_spec = self.registry.spec(&call.name).ok();
        if let Some(spec) = tool_spec.as_ref()
            && let Some(error) = self.registry.validate_call_args(&call, spec)
        {
            self.record_resolution(
                &call,
                &ToolCallResolution::ValidationFailed {
                    reason: error.clone(),
                },
            )
            .await?;
            let result = ToolResult::error(call.id.clone(), error).with_metadata(json!({
                "tool": call.name,
                "validation_error": true,
            }));
            return self.finish(observer, &cwd, &call, result).await;
        }

        if let Some(result) = self
            .enforce_before_tool(observer, &cwd, &mut call, tool_spec.clone())
            .await?
        {
            return Ok(result);
        }

        if super::model_call_scope::operation_cancellation(&self.binding.scope.cancellation)
            .is_cancelled()
        {
            anyhow::bail!("tool execution canceled");
        }
        let (decision, tool_spec) = self.evaluate_access(&cwd, &call, tool_spec).await?;
        let timeout_ms = tool_spec
            .as_ref()
            .and_then(|spec| spec.timeout_ms)
            .unwrap_or(self.default_timeout_ms);
        match decision {
            PolicyDecision::Allow => {
                drop(tool_spec);
                self.record_resolution(&call, &ToolCallResolution::Allowed)
                    .await?;
                self.invoke_allowed(observer, &call, timeout_ms, cwd, enrich)
                    .await
            }
            PolicyDecision::Ask { reason } => {
                self.binding
                    .recorder
                    .tool_approval_requested(self.binding.attribution, &call, &reason)
                    .await?;
                observer.approval_requested(&call, &reason).await?;
                let approval_request = self.approval.request_approval(
                    ApprovalRequest::new(call.clone(), cwd.clone(), reason.clone(), tool_spec)
                        .with_origin(self.binding.origin.clone()),
                );
                let parent_cancellation = super::model_call_scope::operation_cancellation(
                    &self.binding.scope.cancellation,
                );
                let approval = tokio::select! {
                    result = approval_request => result?,
                    _ = parent_cancellation.cancelled() => {
                        return Err(anyhow!("tool execution canceled"));
                    }
                };
                observer.approval_resolved(&call, approval.approved).await?;
                if approval.approved {
                    self.record_resolution(&call, &ToolCallResolution::Approved)
                        .await?;
                    let result = self
                        .invoke_allowed(observer, &call, timeout_ms, cwd, enrich)
                        .await?;
                    self.merge_granted_permissions(&result);
                    return Ok(result);
                }

                let result = ToolResult::error(
                    call.id.clone(),
                    approval
                        .note
                        .unwrap_or_else(|| format!("tool call was not approved: {reason}")),
                );
                self.record_resolution(
                    &call,
                    &ToolCallResolution::ApprovalDenied {
                        reason: result.text_or_status(),
                    },
                )
                .await?;
                self.finish(observer, &cwd, &call, result).await
            }
            PolicyDecision::Deny { reason } => {
                drop(tool_spec);
                self.record_resolution(
                    &call,
                    &ToolCallResolution::PolicyDenied {
                        reason: reason.clone(),
                    },
                )
                .await?;
                self.finish(
                    observer,
                    &cwd,
                    &call,
                    ToolResult::error(call.id.clone(), reason),
                )
                .await
            }
            other => {
                drop(tool_spec);
                let reason = format!("unsupported policy decision: {other:?}");
                self.record_resolution(
                    &call,
                    &ToolCallResolution::Unsupported {
                        reason: reason.clone(),
                    },
                )
                .await?;
                self.finish(
                    observer,
                    &cwd,
                    &call,
                    ToolResult::error(call.id.clone(), reason),
                )
                .await
            }
        }
    }

    async fn evaluate_access(
        &self,
        cwd: &Path,
        call: &ToolCall,
        tool_spec: Option<ToolSpec>,
    ) -> Result<(PolicyDecision, Option<ToolSpec>)> {
        let Some(spec) = tool_spec else {
            return Ok((
                PolicyDecision::Deny {
                    reason: format!("unknown tool: {}", call.name),
                },
                None,
            ));
        };
        let ctx = PolicyContext::new(cwd.to_path_buf(), Some(spec))
            .with_granted_permissions(self.permission_grants.snapshot());
        let cancellation =
            super::model_call_scope::operation_cancellation(&self.binding.scope.cancellation);
        let decision = tokio::select! {
            biased;
            _ = cancellation.cancelled() => anyhow::bail!("policy evaluation canceled"),
            result = self.policy.evaluate_call(call, &ctx) => {
                result.map_err(|error| anyhow!("policy component failed while checking tool call: {error:#}"))
            }
        }?;
        // Keep the exact snapshot checked by policy for a possible approval.
        Ok((decision, ctx.tool_spec))
    }

    async fn record_resolution(
        &self,
        call: &ToolCall,
        resolution: &ToolCallResolution,
    ) -> Result<()> {
        self.binding
            .recorder
            .tool_call_resolved(self.binding.attribution, call, resolution)
            .await
    }

    async fn record_result(
        &self,
        observer: &dyn ToolExecutionObserver,
        result: ToolResult,
    ) -> Result<ToolResult> {
        self.binding
            .recorder
            .tool_result_recorded(self.binding.attribution, &result)
            .await?;
        observer.tool_finished(&result).await?;
        Ok(result)
    }

    fn truncate_result(&self, mut result: ToolResult) -> ToolResult {
        let (output, output_truncated, output_original_bytes) =
            truncate_utf8(result.output, self.max_output_bytes, "output");
        result.output = output;

        let (error, error_truncated, error_original_bytes) = result
            .error
            .map(|error| truncate_utf8(error, self.max_output_bytes, "error"))
            .map(|(error, truncated, original_bytes)| (Some(error), truncated, original_bytes))
            .unwrap_or((None, false, 0));
        result.error = error;

        if output_truncated || error_truncated {
            let mut metadata = result.metadata;
            if output_truncated {
                metadata = metadata_with(metadata, "output_truncated", json!(true));
                metadata = metadata_with(
                    metadata,
                    "output_original_bytes",
                    json!(output_original_bytes),
                );
            }
            if error_truncated {
                metadata = metadata_with(metadata, "error_truncated", json!(true));
                metadata = metadata_with(
                    metadata,
                    "error_original_bytes",
                    json!(error_original_bytes),
                );
            }
            metadata = metadata_with(metadata, "max_output_bytes", json!(self.max_output_bytes));
            result.metadata = metadata;
        }

        result
    }

    fn merge_granted_permissions(&self, result: &ToolResult) {
        if !result.ok {
            return;
        }
        let Some(permissions) = result.metadata.get("granted_permissions") else {
            return;
        };
        let Some(permissions) = permissions.as_array() else {
            return;
        };
        self.permission_grants.grant(
            permissions
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned),
        );
    }
}

#[async_trait]
pub(crate) trait ToolExecutionObserver: Send + Sync {
    async fn tool_call_requested(
        &self,
        _call: &ToolCall,
        _parent_call_id: Option<crate::domain::CallId>,
    ) -> Result<()> {
        Ok(())
    }
    async fn tool_call_resolved(&self, _call: &ToolCall) -> Result<()> {
        Ok(())
    }
    async fn approval_requested(&self, call: &ToolCall, reason: &str) -> Result<()>;
    async fn approval_resolved(&self, call: &ToolCall, approved: bool) -> Result<()>;
    async fn tool_finished(&self, result: &ToolResult) -> Result<()>;
}

pub(crate) struct NoopToolExecutionObserver;

#[async_trait]
impl ToolExecutionObserver for NoopToolExecutionObserver {
    async fn approval_requested(&self, _call: &ToolCall, _reason: &str) -> Result<()> {
        Ok(())
    }

    async fn approval_resolved(&self, _call: &ToolCall, _approved: bool) -> Result<()> {
        Ok(())
    }

    async fn tool_finished(&self, _result: &ToolResult) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
#[path = "bound_tools_tests.rs"]
mod tests;
