//! Core-owned implementation of the Workflow host capability surface.
//!
//! Process Workflow delegates here, so module identity cannot change model,
//! tool, policy, cancellation, or event semantics.

mod model_stream;
mod resource_fifo;

use std::{borrow::Cow, future::Future, path::PathBuf};

use anyhow::{Result, anyhow};

use crate::{
    contracts::{
        ContextBuildInput, ContextPreparationInput, ContextPreparationResult, ExecutionAttribution,
        HookEvent, HookEventKind, HookInput, ModelCallOrigin, ToolSelectionCandidate,
        ToolSelectionInput, ToolSelectionOutput, ToolSelectionRequest, ToolSelectionSnapshot,
        WorkflowInvocationContext, WorkflowRuntimeStatus,
    },
    domain::{AgentTask, Event, HistoryCompactionReport, ToolCall, ToolResult, ToolSpec},
    model_standard::{CanonicalModelRequest, CanonicalModelResponse},
};

use super::{
    ToolOrchestrator,
    agent_control::{TASK_TOOL, calls_are_parallel_eligible, owns_tool_source},
    model_call_scope::with_model_call_origin,
};

/// Async host capability surface shared by all process Workflow exports.
pub(crate) struct WorkflowHostRuntime {
    ctx: WorkflowInvocationContext,
    cwd: PathBuf,
    tool_orchestrator: ToolOrchestrator,
    model_streams: model_stream::ModelStreams,
    operation_gate: tokio::sync::RwLock<()>,
    rejected_preparation: std::sync::atomic::AtomicBool,
}

impl WorkflowHostRuntime {
    pub(crate) async fn checkpoint_history(
        &self,
        checkpoint: crate::contracts::WorkflowHistoryCheckpoint,
    ) -> Result<crate::contracts::WorkflowCheckpointAck> {
        self.ensure_active()?;
        let preparation = checkpoint.preparation_target.is_some();
        let result = self
            .ctx
            .agent()?
            .history_recorder
            .checkpoint(checkpoint)
            .await;
        if preparation {
            self.rejected_preparation
                .store(result.is_err(), std::sync::atomic::Ordering::SeqCst);
        }
        result
    }
    pub(crate) fn has_rejected_preparation(&self) -> bool {
        self.rejected_preparation
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(crate) fn new(ctx: WorkflowInvocationContext, cwd: PathBuf) -> Self {
        Self {
            ctx,
            cwd,
            model_streams: Default::default(),
            operation_gate: Default::default(),
            rejected_preparation: Default::default(),
            tool_orchestrator: ToolOrchestrator::default(),
        }
    }

    pub(crate) fn status(&self) -> WorkflowRuntimeStatus {
        WorkflowRuntimeStatus {
            cancelled: self.ctx.execution().is_cancelled(),
            queued_user_messages: self
                .ctx
                .agent()
                .map(|ctx| ctx.queued_user_messages())
                .unwrap_or(0)
                .min(u32::MAX as usize) as u32,
        }
    }

    pub(crate) async fn build_context(
        &self,
        task: AgentTask,
    ) -> Result<crate::domain::ContextBundle> {
        let ctx = &self.ctx;
        let execution = ctx.execution();
        let attribution = match ctx.agent() {
            Ok(agent) => ExecutionAttribution::for_turn(
                execution.scope.execution_id,
                agent.session_id,
                agent.thread_id,
                agent.turn_id,
            ),
            Err(_) => ExecutionAttribution::detached(execution.scope.execution_id),
        };
        ctx.context()
            .build(ContextBuildInput {
                task,
                scope: execution.scope.clone(),
                attribution,
            })
            .await
    }

    pub(crate) async fn start_model_stream(
        &self,
        request: CanonicalModelRequest,
    ) -> Result<crate::contracts::WorkflowModelStreamCursor> {
        anyhow::ensure!(
            !self.has_rejected_preparation(),
            "model sampling requires an accepted context preparation checkpoint"
        );
        let _guard = self.operation_gate.read().await;
        self.ensure_active()?;
        self.model_streams
            .start(self.ctx.execution(), request)
            .await
    }

    pub(crate) async fn next_model_stream(
        &self,
        cursor: crate::contracts::WorkflowModelStreamCursor,
    ) -> Result<crate::contracts::WorkflowModelStreamItem> {
        self.run_active(self.model_streams.next(cursor)).await
    }

    pub(crate) async fn close_model_stream(&self) -> bool {
        self.model_streams.close().await
    }

    pub(crate) async fn complete_model(
        &self,
        request: CanonicalModelRequest,
    ) -> Result<CanonicalModelResponse> {
        anyhow::ensure!(
            !self.has_rejected_preparation(),
            "model sampling requires an accepted context preparation checkpoint"
        );
        let _guard = self.operation_gate.read().await;
        self.run_active(async move {
            with_model_call_origin(
                ModelCallOrigin::Direct,
                self.ctx.execution().require_model()?.complete(request),
            )
            .await
        })
        .await
    }

    pub(crate) async fn prepare_context(
        &self,
        input: ContextPreparationInput,
    ) -> Result<ContextPreparationResult> {
        let _guard = self.operation_gate.try_write().map_err(|_| {
            anyhow!("context preparation requires completed model and tool operations")
        })?;
        anyhow::ensure!(
            !self.model_streams.is_active().await,
            "context preparation requires a closed model stream"
        );
        let execution = self.ctx.execution();
        let attribution = self
            .ctx
            .agent()
            .map(|ctx| {
                ExecutionAttribution::for_turn(
                    ctx.execution.scope.execution_id,
                    ctx.session_id,
                    ctx.thread_id,
                    ctx.turn_id,
                )
            })
            .unwrap_or_else(|_| ExecutionAttribution::detached(execution.scope.execution_id));
        let preparation: std::sync::Arc<dyn crate::contracts::ContextPreparation> =
            match self.ctx.agent() {
                Ok(ctx) => ctx.context_preparation.clone(),
                Err(_) => {
                    std::sync::Arc::new(super::context_preparation::RuntimeContextPreparation::new(
                        execution.clone(),
                        attribution,
                        self.cwd.clone(),
                        None,
                    ))
                }
            };
        self.run_active(async {
            let report = if let Ok(ctx) = self.ctx.agent() {
                let reason = input.reason.clone();
                let input_messages = input.messages.len();
                let token_estimate = input.token_estimate;
                ctx.emit(Event::HistoryCompactionStarted {
                    reason: reason.clone(),
                    input_messages,
                    token_estimate,
                    trigger_tokens: None,
                })
                .await?;
                Some((ctx, reason, input_messages, token_estimate))
            } else {
                None
            };
            let result = preparation.prepare(input).await;
            if let Some((ctx, reason, input_messages, token_estimate)) = report {
                let event = match &result {
                    Ok(result) => Event::HistoryCompactionCompleted {
                        report: HistoryCompactionReport::from_context_preparation_summary(
                            reason,
                            input_messages,
                            token_estimate,
                            &result.output,
                        ),
                    },
                    Err(error) => Event::HistoryCompactionFailed {
                        reason,
                        input_messages,
                        token_estimate,
                        trigger_tokens: None,
                        message: format!("{error:#}"),
                    },
                };
                ctx.emit(event).await?;
            }
            result
        })
        .await
    }

    pub(crate) async fn visible_tools(&self, cwd: PathBuf) -> Result<Vec<ToolSpec>> {
        self.ensure_active()?;
        match self.ctx.agent() {
            Ok(ctx) => self.tool_orchestrator.visible_tool_specs(ctx, &cwd).await,
            Err(_) => self.detached_tools().visible_specs(&cwd).await,
        }
    }

    pub(crate) async fn select_tools(
        &self,
        request: ToolSelectionRequest,
    ) -> Result<ToolSelectionSnapshot> {
        let candidates = self.visible_tools(request.cwd.clone()).await?;
        let input = ToolSelectionInput::new(request, candidates);
        let execution = self.ctx.execution();
        let attribution = self
            .ctx
            .agent()
            .map(|agent| {
                ExecutionAttribution::for_turn(
                    execution.scope.execution_id,
                    agent.session_id,
                    agent.thread_id,
                    agent.turn_id,
                )
            })
            .unwrap_or_else(|_| ExecutionAttribution::detached(execution.scope.execution_id));
        self.run_active(async {
            let conversation = if execution
                .hooks
                .needs_conversation(HookEventKind::BeforeToolSelection)
                && let Some(reader) = self
                    .ctx
                    .agent()
                    .ok()
                    .and_then(|agent| agent.conversation.as_ref())
            {
                Some(reader.read().await?)
            } else {
                None
            };
            let accepted = execution
                .hooks
                .apply(HookInput {
                    event: HookEvent::BeforeToolSelection {
                        input: input.clone(),
                        output: ToolSelectionOutput::new(input.candidates.clone()),
                    },
                    attribution,
                    cwd: input.request.cwd.clone(),
                    conversation,
                })
                .await?;
            let HookEvent::BeforeToolSelection {
                input: accepted_input,
                output,
            } = accepted
            else {
                anyhow::bail!("tool selection hook returned a different event");
            };
            anyhow::ensure!(
                accepted_input == input,
                "tool selection changed bound input"
            );
            // Release the hook's copy before indexing the authoritative catalog.
            drop(accepted_input);
            output.validate_against(&input.candidates)?;
            // These identities come from the same policy evaluation as the
            // hook input, never from hook metadata or a second catalog scan.
            let mut identities = Vec::with_capacity(input.candidates.len());
            for tool in input.candidates {
                identities.push(ToolSelectionCandidate::new(tool.name, tool.safety));
            }
            Ok(ToolSelectionSnapshot::new(output, identities))
        })
        .await
    }

    pub(crate) fn execute_tool(
        &self,
        task: AgentTask,
        call: ToolCall,
    ) -> impl Future<Output = Result<ToolResult>> {
        self.execute_tool_inner(Cow::Owned(task), call)
    }

    async fn execute_tool_inner(
        &self,
        task: Cow<'_, AgentTask>,
        call: ToolCall,
    ) -> Result<ToolResult> {
        let _guard = self.operation_gate.read().await;
        self.run_active(async {
            match self.ctx.agent() {
                Ok(ctx) => self.tool_orchestrator.execute(ctx, &task, call).await,
                Err(_) => {
                    let cwd = match task {
                        Cow::Owned(task) => task.cwd,
                        Cow::Borrowed(task) => task.cwd.clone(),
                    };
                    self.detached_tools().execute(cwd, call).await
                }
            }
        })
        .await
    }

    pub(crate) async fn execute_tools(
        &self,
        task: AgentTask,
        calls: Vec<ToolCall>,
    ) -> Result<Vec<ToolResult>> {
        let _guard = self.operation_gate.read().await;
        self.run_active(execute_tool_batch(self, &task, calls))
            .await
    }

    pub(crate) async fn emit_event(&self, event: Event) -> Result<()> {
        let ctx = self.ctx.agent()?;
        self.run_active(async move { ctx.emit(event).await }).await
    }

    fn detached_tools(&self) -> super::BoundTools {
        let ctx = self.ctx.execution();
        super::BoundTools::new(
            ctx.tools.clone(),
            ctx.policy.clone(),
            ctx.approval.clone(),
            ctx.permission_grants.clone(),
            super::ToolExecutionBinding::detached(ctx.scope.clone()),
        )
        .with_hooks(ctx.hooks.clone())
        .with_operations(ctx.operations.clone())
    }

    fn ensure_active(&self) -> Result<()> {
        if self.ctx.execution().is_cancelled() {
            return Err(anyhow!("turn canceled by client"));
        }
        Ok(())
    }

    async fn run_active<T>(&self, future: impl Future<Output = Result<T>>) -> Result<T> {
        let cancellation = self.ctx.execution().scope.cancellation.clone();
        if cancellation.is_cancelled() {
            return Err(anyhow!("turn canceled by client"));
        }
        tokio::select! {
            result = future => result,
            _ = cancellation.cancelled() => Err(anyhow!("turn canceled by client")),
        }
    }
}

/// Executes a batch through the same registry/policy/safety path as in-process
/// workflows. Consecutive explicitly parallel calls may overlap; other calls
/// fence the sequence. The root-owned task group has its own role eligibility.
async fn execute_tool_batch(
    host: &WorkflowHostRuntime,
    task: &AgentTask,
    calls: Vec<ToolCall>,
) -> Result<Vec<ToolResult>> {
    host.ensure_active()?;
    // A batch needs scheduling metadata only for its own names. Full discovery
    // would synchronously query policy for every enabled but uncalled tool.
    let specs = host
        .detached_tools()
        .visible_specs_for(&task.cwd, calls.iter().map(|call| call.name.as_str()))
        .await?;
    let ordinary_parallel = |call: &ToolCall| {
        // Task calls belong to the separate role-based scheduler, even
        // when a registered spec advertises ordinary parallel execution.
        call.name != TASK_TOOL
            && specs
                .iter()
                .find(|spec| spec.name == call.name)
                .is_some_and(|spec| spec.supports_parallel_tool_calls)
    };

    // The batch owns the task until all its calls complete. Only the
    // tool context needs its own snapshot, not each dispatch future.
    let execute = |call| host.execute_tool_inner(Cow::Borrowed(task), call);
    let mut results = Vec::with_capacity(calls.len());
    let mut queue = calls.into_iter().peekable();
    while let Some(call) = queue.next() {
        if call.name == TASK_TOOL {
            let mut group = vec![call];
            while queue.peek().is_some_and(|call| call.name == TASK_TOOL) {
                group.push(queue.next().expect("peeked task call"));
            }
            let mut parallel = false;
            if let Some(control) = host
                .ctx
                .agent()
                .ok()
                .and_then(|ctx| ctx.agent_control.as_ref())
                && calls_are_parallel_eligible(&group, &control.profiles())
            {
                let delegated_batch = specs.iter().any(|spec| spec.name == TASK_TOOL)
                    && host
                        .ctx
                        .execution()
                        .tools
                        .entry(TASK_TOOL)
                        .is_some_and(|entry| owns_tool_source(&entry.source));
                parallel = !delegated_batch || control.permits_task_parallelism(group.len()).await;
            }
            host.ensure_active()?;
            if parallel {
                let outputs = futures_util::future::join_all(group.into_iter().map(execute)).await;
                for output in outputs {
                    results.push(output?);
                }
            } else {
                for call in group {
                    results.push(execute(call).await?);
                }
            }
            continue;
        }
        if ordinary_parallel(&call) {
            let mut group = vec![call];
            while queue.peek().is_some_and(&ordinary_parallel) {
                group.push(queue.next().expect("peeked call"));
            }
            let outputs = futures_util::future::join_all(group.into_iter().map(execute)).await;
            for output in outputs {
                results.push(output?);
            }
        } else {
            results.push(execute(call).await?);
        }
    }
    Ok(results)
}

#[cfg(test)]
#[path = "workflow_host/selection_tests.rs"]
mod selection_tests;

#[cfg(test)]
#[path = "workflow_host/selection_benchmark.rs"]
mod selection_benchmark;

#[cfg(test)]
#[path = "workflow_host/event_tests.rs"]
mod event_tests;

#[cfg(test)]
#[path = "workflow_host/batch_tests.rs"]
mod batch_tests;
