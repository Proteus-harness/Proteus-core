use std::sync::Arc;

use anyhow::Result;
use proteus_kernel::{AdmittedExecution, CancellationToken, ExecutionScope};

use crate::{
    contracts::{
        ApprovalTransport, ExecutionRecorder, NoopExecutionRecorder, NoopToolExecutionRecorder,
        ToolExecutionRecorder,
    },
    core::{
        BoundTools, ModelExecutionBinding, SessionConfigSnapshot, SessionExecutionRecorder,
        SessionToolExecutionRecorder, ToolExecutionBinding,
    },
    domain::{ModelRef, PermissionMode, ReasoningConfig, ToolCall, ToolResult, TurnId},
};

use super::{AgentRuntime, RuntimeSnapshot, SessionState};

/// Coherent effective runtime state captured once for one admitted execution.
///
/// This stays private to `AgentRuntime`: callers receive only typed operation
/// inputs/results, never the registry or a broad ambient service context.
#[derive(Clone)]
pub(super) struct ExecutionAdmissionSnapshot {
    pub(super) runtime: Arc<RuntimeSnapshot>,
    pub(super) permission_mode: PermissionMode,
    pub(super) model_ref: Option<ModelRef>,
    pub(super) reasoning: ReasoningConfig,
    pub(super) config_snapshot: Option<Arc<SessionConfigSnapshot>>,
}

impl ExecutionAdmissionSnapshot {
    /// Capture journal metadata from the settings already admitted for a root turn.
    pub(super) fn with_config_snapshot(mut self, approval: &dyn ApprovalTransport) -> Self {
        if let Some(config) = &self.runtime.config_snapshot {
            // The effective fields are refreshed for this admission. Cloning
            // the old tool schemas first would immediately discard that copy.
            self.config_snapshot = Some(Arc::new(SessionConfigSnapshot {
                schema_version: config.schema_version,
                ts: config.ts,
                profile_name: config.profile_name.clone(),
                active_provider: config.active_provider.clone(),
                model: self.model_ref.clone(),
                reasoning: self.reasoning.clone(),
                modules: config.modules.clone(),
                agent_control_surface: config.agent_control_surface.clone(),
                tools: crate::core::SessionConfigTool::capture(&self.runtime.registry.tools),
                permission_mode_default: self.permission_mode,
                approval_available: approval.can_request_approval(),
            }));
        }
        self
    }
}

/// One top-level admission: exactly one immutable snapshot and one scope.
pub(super) type ExecutionAdmission = AdmittedExecution<ExecutionAdmissionSnapshot>;

impl AgentRuntime {
    pub(crate) fn live_turn_usage(
        &self,
    ) -> Option<Arc<std::sync::Mutex<proteus_session_semantics::UsageProjection>>> {
        self.session
            .live_usage
            .lock()
            .expect("live usage owner")
            .upgrade()
    }

    /// Runs one configured tool as a top-level logical execution without
    /// creating chat/session lifecycle state.
    ///
    /// Registry selection, policy mode, approval, grants, cancellation and
    /// recording are bound before the canonical call reaches the tool. The
    /// caller never receives the underlying registry or service context.
    pub async fn execute_tool(
        &self,
        call: ToolCall,
        cancellation: CancellationToken,
    ) -> Result<ToolResult> {
        let admission = self.admit_execution(cancellation).await;
        let tools = self.bind_detached_tools(&admission)?;
        tools.execute(self.services.cwd.clone(), call).await
    }

    pub(super) async fn admit_execution(
        &self,
        cancellation: CancellationToken,
    ) -> ExecutionAdmission {
        ExecutionAdmission::new(
            ExecutionScope::fresh(cancellation),
            self.capture_execution_snapshot(None).await,
        )
    }

    pub(super) async fn capture_execution_snapshot(
        &self,
        permission_mode: Option<PermissionMode>,
    ) -> ExecutionAdmissionSnapshot {
        let state = self.services.execution_state.read().await;
        ExecutionAdmissionSnapshot {
            runtime: state.runtime.clone(),
            permission_mode: permission_mode.unwrap_or(state.permission_mode),
            model_ref: state.model_ref.clone(),
            reasoning: state.reasoning.clone(),
            config_snapshot: None,
        }
    }

    pub(super) fn bind_detached_tools(&self, admission: &ExecutionAdmission) -> Result<BoundTools> {
        let scope = admission.scope();
        let recorder = self.session.tool_recorder();
        let binding = ToolExecutionBinding::attributed(scope.clone(), None, None, recorder.clone());
        let snapshot = admission.binding();
        let registry = &snapshot.runtime.registry;
        let hook_recorder = self.session.execution_recorder(scope, None);
        let execution = registry.execution_context_for_model(
            ModelExecutionBinding::with_recorder(scope.clone(), hook_recorder)
                .with_tool_recorder(recorder),
            self.services.approval.clone(),
            snapshot.permission_mode,
            snapshot.model_ref.as_ref(),
        )?;
        Ok(BoundTools::from_execution(&execution, binding))
    }
}

impl SessionState {
    pub(super) fn execution_recorder(
        &self,
        scope: &ExecutionScope,
        turn_id: Option<TurnId>,
    ) -> Arc<dyn ExecutionRecorder> {
        let Some(store) = self.session_store.clone() else {
            return Arc::new(NoopExecutionRecorder);
        };
        let id = scope.execution_id;
        Arc::new(match turn_id {
            Some(turn_id) => {
                let mut recorder =
                    SessionExecutionRecorder::for_turn(store, id, self.thread_id, turn_id);
                let usage = Arc::default();
                *self.live_usage.lock().expect("live usage owner") = Arc::downgrade(&usage);
                recorder.live_usage = Some(usage);
                recorder
            }
            None => SessionExecutionRecorder::detached(store, id),
        })
    }

    pub(super) fn tool_recorder(&self) -> Arc<dyn ToolExecutionRecorder> {
        match &self.session_store {
            Some(store) => Arc::new(SessionToolExecutionRecorder::new(store.clone())),
            None => Arc::new(NoopToolExecutionRecorder),
        }
    }
}

impl std::fmt::Debug for ExecutionAdmissionSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecutionAdmissionSnapshot")
            .field("epoch", &self.runtime.epoch.as_u64())
            .field("permission_mode", &self.permission_mode)
            .field("model_ref", &self.model_ref)
            .finish_non_exhaustive()
    }
}
