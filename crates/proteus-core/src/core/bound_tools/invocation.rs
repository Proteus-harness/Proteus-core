//! Invocation timing, cancellation settlement, and bound extension callbacks.
use super::*;
use crate::{
    contracts::{OperationOwner, ToolHost},
    core::{cancellation::cancel_and_settle, model_call_scope::OperationFrame},
    model_standard::{CanonicalModelRequest, CanonicalModelResponse},
    process_adapters::{ProcessInvocationError, ProcessInvocationFailure},
};
use async_trait::async_trait;
use futures_util::future::Either;
use std::{
    future,
    time::{Duration, Instant},
};
use tokio::time::sleep;
impl BoundTools {
    pub(super) async fn invoke_allowed<F>(
        &self,
        call: &ToolCall,
        timeout_ms: u64,
        cwd: PathBuf,
        enrich: F,
    ) -> Result<ToolResult>
    where
        F: FnOnce(&mut ToolContext),
    {
        if let Some(turn) = &self.binding.presentation {
            turn.tool_call_resolved(call).await?;
        }
        let tool = self
            .registry
            .get(&call.name)
            .ok_or_else(|| anyhow!("unknown tool: {}", call.name))?;
        let started = Instant::now();
        let parent_cancellation =
            crate::core::model_call_scope::operation_cancellation(&self.binding.scope.cancellation);
        let tool_cancellation = parent_cancellation.child_token();
        let mut tool_ctx = ToolContext {
            cwd: cwd.clone(),
            attribution: self.binding.attribution,
            cancellation: tool_cancellation.clone(),
            user_input: None,
            task: None,
            agent_control: None,
            conversation: self.conversation.clone(),
            conversation_session_id: self.conversation_session_id,
            host: None,
            terminal_host: None,
        };
        enrich(&mut tool_ctx);
        // Binding-owned fields remain authoritative after optional enrichment.
        tool_ctx.attribution = self.binding.attribution;
        tool_ctx.cancellation = tool_cancellation.clone();
        tool_ctx.terminal_host = self
            .binding
            .presentation
            .as_ref()
            .and_then(|turn| turn.terminal_host(&call.id));
        tool_ctx.host = Some(Arc::new(DelegatingToolHost {
            tools: self.clone().with_conversation(
                tool_ctx.conversation.clone(),
                tool_ctx.conversation_session_id,
            ),
            cwd: cwd.clone(),
            frame: OperationFrame::new(
                OperationOwner::Tool {
                    call_id: call.id.clone(),
                },
                crate::core::model_call_scope::current_tool_lineage(),
                tool_cancellation.clone(),
            ),
            child_gate: Default::default(),
        }));
        let timeout_future = async move {
            if timeout_ms == 0 {
                future::pending::<()>().await;
            } else {
                sleep(Duration::from_millis(timeout_ms)).await;
            }
        };
        tokio::pin!(timeout_future);
        let mut invocation = tool.invoke(call, tool_ctx);
        enum InvocationOutcome<T> {
            Completed(T),
            TimedOut,
            Canceled,
        }
        let outcome = tokio::select! {
            result = &mut invocation => InvocationOutcome::Completed(result),
            _ = &mut timeout_future => InvocationOutcome::TimedOut,
            _ = parent_cancellation.cancelled() => InvocationOutcome::Canceled,
        };
        let result = match outcome {
            InvocationOutcome::Completed(result) => match result {
                Ok(result) => result,
                Err(error) => failed_tool_result(call, error),
            },
            InvocationOutcome::TimedOut => {
                cancel_and_settle(&tool_cancellation, &mut invocation).await;
                ToolResult::error(
                    call.id.clone(),
                    format!("tool timed out after {timeout_ms}ms"),
                )
                .with_metadata(json!({
                    "tool": call.name,
                    "timed_out": true,
                    "timeout_ms": timeout_ms,
                }))
            }
            InvocationOutcome::Canceled => {
                cancel_and_settle(&tool_cancellation, &mut invocation).await;
                ToolResult::error(call.id.clone(), "tool call canceled").with_metadata(json!({
                    "tool": call.name,
                    "canceled": true,
                }))
            }
        };

        // A tool that did not settle inside the cancellation grace still
        // owns its invocation state. Release it before recording or hooks.
        drop(invocation);
        let mut result = Self::truncate_result(result);
        result.metadata = metadata_with(
            result.metadata,
            "duration_ms",
            json!(started.elapsed().as_millis() as u64),
        );
        self.finish(&cwd, call, result).await
    }
}

fn failed_tool_result(call: &ToolCall, error: anyhow::Error) -> ToolResult {
    let mut metadata = json!({ "tool": call.name });
    if let Some(error) = error.downcast_ref::<ProcessInvocationError>() {
        use ProcessInvocationFailure as Failure;
        // This field is diagnostic only. Keep the legacy text and never
        // copy arbitrary module error.data into model, journal or UI results.
        metadata["process_failure"] = match error.failure() {
            Failure::Module(rpc) => json!({ "kind": "module_error", "rpc_code": rpc.code }),
            Failure::Canceled => json!({ "kind": "canceled" }),
            Failure::TimedOut => json!({ "kind": "timed_out" }),
            Failure::FrameTooLarge {
                bytes,
                max_frame_bytes,
            } => json!({
                "kind": "frame_too_large",
                "bytes": bytes,
                "max_frame_bytes": max_frame_bytes,
            }),
            Failure::ComponentLost(_) => json!({ "kind": "component_lost" }),
        };
    }
    ToolResult::error(call.id.clone(), error.to_string()).with_metadata(metadata)
}

/// The active tool supplies lineage and cancellation rather than trusting a module.
struct DelegatingToolHost {
    tools: BoundTools,
    cwd: PathBuf,
    frame: OperationFrame,
    // Sibling callbacks share a gate; descendants receive their own facade so
    // a serial parent can still await a child without acquiring its own lock.
    child_gate: tokio::sync::RwLock<()>,
}
#[async_trait]
impl ToolHost for DelegatingToolHost {
    async fn complete_model(
        &self,
        request: CanonicalModelRequest,
    ) -> Result<CanonicalModelResponse> {
        let host = self
            .tools
            .operations
            .as_ref()
            .ok_or_else(|| anyhow!("model callbacks are not bound"))?;
        self.frame.clone().scope(host.complete_model(request)).await
    }
    async fn execute_tool(&self, call: ToolCall) -> Result<ToolResult> {
        let acquire = async {
            if self
                .tools
                .registry
                .get(&call.name)
                .is_some_and(|tool| tool.spec().supports_parallel_tool_calls)
            {
                Either::Left(self.child_gate.read().await)
            } else {
                Either::Right(self.child_gate.write().await)
            }
        };
        let _permit = tokio::select! {
            biased;
            _ = self.frame.cancellation.cancelled() => {
                return Err(anyhow!("nested tool call canceled before scheduling"));
            }
            permit = acquire => permit,
        };
        self.frame
            .clone()
            .scope(self.tools.execute(self.cwd.clone(), call))
            .await
    }
    fn is_cancelled(&self) -> bool {
        self.frame.cancellation.is_cancelled()
    }
}
