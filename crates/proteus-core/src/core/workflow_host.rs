//! Core-owned implementation of the Workflow host capability surface.
//!
//! Process Workflow delegates here, so module identity cannot change model,
//! tool, policy, cancellation, or event semantics.

mod model_stream;

use std::{borrow::Cow, future::Future, path::PathBuf};

use anyhow::{Result, anyhow};
use futures_util::{StreamExt, stream::FuturesUnordered};

use crate::{
    contracts::{
        ContextBuildInput, ContextPreparation, ContextPreparationInput, ContextPreparationResult,
        ExecutionAttribution, HookEvent, HookEventKind, HookInput, ModelCallOrigin,
        ToolSelectionCandidate, ToolSelectionInput, ToolSelectionOutput, ToolSelectionRequest,
        ToolSelectionSnapshot, WorkflowInvocationContext, WorkflowRuntimeStatus,
    },
    domain::{AgentTask, Event, HistoryCompactionReport, ToolCall, ToolResult, ToolSpec},
    model_standard::{CanonicalModelRequest, CanonicalModelResponse},
};

use super::{
    agent_control::{TASK_TOOL, calls_are_parallel_eligible, owns_tool_source},
    context_preparation::RuntimeContextPreparation,
    model_call_scope::with_model_call_origin,
};

/// Async host capability surface shared by all process Workflow exports.
pub(crate) struct WorkflowHostRuntime {
    ctx: WorkflowInvocationContext,
    cwd: PathBuf,
    model_streams: model_stream::ModelStreams,
    operation_gate: tokio::sync::RwLock<()>,
    rejected_preparation: std::sync::atomic::AtomicBool,
}

impl WorkflowHostRuntime {
    pub(crate) async fn checkpoint_history(
        &self,
        checkpoint: crate::contracts::WorkflowHistoryCheckpoint,
    ) -> Result<crate::contracts::WorkflowCheckpointAck> {
        self.record_checkpoint(checkpoint, None)
            .await
            .map(|(ack, _)| ack)
    }

    pub(crate) async fn checkpoint_rows(
        &self,
        prefix: crate::contracts::WorkflowCheckpointPrefix,
    ) -> Result<Vec<crate::model_standard::CanonicalMessage>> {
        self.ensure_active()?;
        self.ctx
            .agent()?
            .history_recorder
            .checkpoint_rows(prefix)
            .await
    }

    pub(crate) async fn record_checkpoint(
        &self,
        checkpoint: crate::contracts::WorkflowHistoryCheckpoint,
        append: Option<crate::contracts::WorkflowCheckpointAppend>,
    ) -> Result<(crate::contracts::WorkflowCheckpointAck, bool)> {
        self.ensure_active()?;
        let preparation = checkpoint.preparation_target.is_some();
        let recorder = &self.ctx.agent()?.history_recorder;
        let result = match append {
            Some(append) => recorder.checkpoint_append(append.base, checkpoint).await,
            None => recorder
                .checkpoint(checkpoint)
                .await
                .map(|ack| (ack, false)),
        };
        if preparation {
            self.rejected_preparation
                .store(result.is_err(), std::sync::atomic::Ordering::SeqCst);
        }
        let (mut ack, reusable) = result?;
        if ack.history.history_replacement.is_none() && self.ctx.agent()?.continuation.is_none() {
            self.ctx
                .execution()
                .hooks
                .project_history_ack(&mut ack.messages)?;
        }
        Ok((ack, reusable))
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

    fn attribution(&self) -> ExecutionAttribution {
        match &self.ctx {
            WorkflowInvocationContext::Agent(ctx) => ExecutionAttribution::for_turn(
                ctx.execution.scope.execution_id,
                ctx.session_id,
                ctx.thread_id,
                ctx.turn_id,
            ),
            WorkflowInvocationContext::Execution(ctx) => {
                ExecutionAttribution::detached(ctx.execution.scope.execution_id)
            }
        }
    }

    pub(crate) async fn build_context(
        &self,
        task: AgentTask,
    ) -> Result<crate::domain::ContextBundle> {
        self.ctx
            .context()
            .build(ContextBuildInput {
                task,
                scope: self.ctx.execution().scope.clone(),
                attribution: self.attribution(),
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
        self.run_active(async {
            let report = if let WorkflowInvocationContext::Agent(ctx) = &self.ctx {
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
            let result = match &self.ctx {
                WorkflowInvocationContext::Agent(ctx) => {
                    ctx.context_preparation.prepare(input).await
                }
                WorkflowInvocationContext::Execution(ctx) => {
                    RuntimeContextPreparation::new(
                        ctx.execution.clone(),
                        self.attribution(),
                        self.cwd.clone(),
                        None,
                    )
                    .prepare(input)
                    .await
                }
            };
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
        // Discovery uses the execution snapshot, not the turn's event or terminal bindings.
        self.detached_tools().visible_specs(&cwd).await
    }

    pub(crate) async fn select_tools(
        &self,
        request: ToolSelectionRequest,
    ) -> Result<ToolSelectionSnapshot> {
        let candidates = self.visible_tools(request.cwd.clone()).await?;
        let input = ToolSelectionInput::new(request, candidates);
        let execution = self.ctx.execution();
        let attribution = self.attribution();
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
                Ok(ctx) => super::execute_agent_tool(ctx, &task, call).await,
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
        super::BoundTools::from_execution(
            ctx,
            super::ToolExecutionBinding::detached(ctx.scope.clone()),
        )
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
    // visible_specs_for sorts distinct names before filtering. Visibility
    // can remove entries but cannot reorder the remaining snapshot.
    let spec_for = |name: &str| {
        specs
            .binary_search_by(|spec| spec.name.as_str().cmp(name))
            .ok()
            .map(|index| &specs[index])
    };
    let ordinary_parallel = |call: &ToolCall| {
        // Task calls belong to the separate role-based scheduler, even
        // when a registered spec advertises ordinary parallel execution.
        call.name != TASK_TOOL
            && spec_for(&call.name).is_some_and(|spec| spec.supports_parallel_tool_calls)
    };

    // The batch owns the task until all its calls complete. Only the
    // tool context needs its own snapshot, not each dispatch future.
    let execute = |call| host.execute_tool_inner(Cow::Borrowed(task), call);
    let mut results = Vec::with_capacity(calls.len());
    let mut queue = calls.into_iter();
    while let Some(call) = queue.as_slice().first() {
        let task_group = call.name == TASK_TOOL;
        if !task_group && !ordinary_parallel(call) {
            results.push(execute(queue.next().expect("pending call")).await?);
            continue;
        }
        // These calls already occupy a contiguous range in the batch.
        // Borrow it for eligibility, then consume only this group in order.
        let group_len = 1 + queue.as_slice()[1..]
            .iter()
            .take_while(|next| {
                (task_group && next.name == TASK_TOOL) || (!task_group && ordinary_parallel(next))
            })
            .count();
        let mut parallel = !task_group;
        if task_group {
            if let Some(control) = host
                .ctx
                .agent()
                .ok()
                .and_then(|ctx| ctx.agent_control.as_ref())
                && calls_are_parallel_eligible(&queue.as_slice()[..group_len], &control.profiles())
            {
                let delegated_batch = spec_for(TASK_TOOL).is_some()
                    && host
                        .ctx
                        .execution()
                        .tools
                        .entry(TASK_TOOL)
                        .is_some_and(|entry| owns_tool_source(&entry.source));
                parallel = !delegated_batch || control.permits_task_parallelism(group_len).await;
            }
            host.ensure_active()?;
        }
        let group = queue.by_ref().take(group_len);
        if parallel {
            collect_parallel_group(group.map(execute), &mut results).await?;
        } else {
            for call in group {
                results.push(execute(call).await?);
            }
        }
    }
    Ok(results)
}

// The batch has already reserved its final result vector. Append completed
// values there; only a completion out of order needs a compact permutation.
struct ParallelResultTail<'a, T> {
    values: &'a mut Vec<T>,
    start: usize,
    order: Option<Vec<usize>>,
}

impl<'a, T> ParallelResultTail<'a, T> {
    fn new(values: &'a mut Vec<T>) -> Self {
        Self {
            start: values.len(),
            values,
            order: None,
        }
    }

    fn push(&mut self, index: usize, count: usize, value: T) {
        let slot = self.values.len() - self.start;
        if slot != index && self.order.is_none() {
            let mut order = Vec::with_capacity(count);
            order.extend(0..slot);
            self.order = Some(order);
        }
        if let Some(order) = &mut self.order {
            order.push(index);
        }
        self.values.push(value);
    }

    fn discard_all(&mut self) {
        self.order = None;
        *self.values = Vec::new();
        self.start = 0;
    }

    fn finish(mut self, count: usize) {
        assert_eq!(self.values.len() - self.start, count, "completed calls");
        if let Some(order) = &mut self.order {
            for slot in 0..order.len() {
                while order[slot] != slot {
                    let target = order[slot];
                    self.values.swap(self.start + slot, self.start + target);
                    order.swap(slot, target);
                }
            }
        }
        self.start = self.values.len();
    }
}

impl<T> Drop for ParallelResultTail<'_, T> {
    fn drop(&mut self) {
        // Cancellation cannot expose the incomplete tail or change older results.
        self.values.truncate(self.start);
    }
}

/// Parallel calls must all settle, including after one returns an error.
/// Keep request order and first-in-request error precedence without retaining
/// unreturnable outputs behind an unrelated slow sibling.
async fn collect_parallel_group<T>(
    mut calls: impl ExactSizeIterator<Item = impl Future<Output = Result<T>>>,
    results: &mut Vec<T>,
) -> Result<()> {
    let count = calls.len();
    if count == 1 {
        results.push(calls.next().expect("single parallel call").await?);
        return Ok(());
    }
    let mut pending: FuturesUnordered<_> = calls
        .enumerate()
        .map(|(index, call)| async move { (index, call.await) })
        .collect();
    let mut tail = ParallelResultTail::new(results);
    let mut first_error: Option<(usize, anyhow::Error)> = None;
    while let Some((index, outcome)) = pending.next().await {
        match outcome {
            Ok(value) if first_error.is_none() => tail.push(index, count, value),
            Ok(_) => {}
            Err(error) => {
                if first_error.is_none() {
                    tail.discard_all();
                }
                if first_error
                    .as_ref()
                    .is_none_or(|(first_index, _)| index < *first_index)
                {
                    first_error = Some((index, error));
                }
            }
        }
    }
    if let Some((_, error)) = first_error {
        return Err(error);
    }
    tail.finish(count);
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn parallel_group_releases_failed_outputs_without_cancelling_siblings() {
    use std::sync::Arc;

    let output = Arc::new(());
    let weak = Arc::downgrade(&output);
    let (finish, pending) = tokio::sync::oneshot::channel();
    let calls = [
        Box::pin(async move { Ok(output) }) as std::pin::Pin<Box<dyn Future<Output = _> + Send>>,
        Box::pin(async move {
            pending.await?;
            Err(anyhow!("earlier error"))
        }),
        Box::pin(async { Err(anyhow!("later error")) }),
    ];
    let mut results = Vec::new();
    let collection = collect_parallel_group(calls.into_iter(), &mut results);
    tokio::pin!(collection);
    assert!(futures_util::poll!(&mut collection).is_pending());
    assert!(weak.upgrade().is_none());
    finish.send(()).unwrap();
    assert_eq!(collection.await.unwrap_err().to_string(), "earlier error");
}

#[cfg(test)]
#[tokio::test]
async fn canceling_a_pending_parallel_group_discards_only_its_appended_tail() {
    let previous = std::sync::Arc::new(0);
    let completed = std::sync::Arc::new(1);
    let weak = std::sync::Arc::downgrade(&completed);
    let mut results = Vec::with_capacity(3);
    results.push(previous.clone());
    let (sender, receiver) = tokio::sync::oneshot::channel::<()>();
    let calls = [
        Box::pin(async move {
            receiver.await?;
            Ok(std::sync::Arc::new(2))
        }) as std::pin::Pin<Box<dyn Future<Output = _> + Send>>,
        Box::pin(async move { Ok(completed) }),
    ];
    let mut group = Box::pin(collect_parallel_group(calls.into_iter(), &mut results));
    assert!(futures_util::poll!(&mut group).is_pending());
    assert!(weak.upgrade().is_some());
    drop(group);
    assert!(sender.is_closed());
    assert!(weak.upgrade().is_none());
    assert_eq!(results.as_slice(), [previous]);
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
