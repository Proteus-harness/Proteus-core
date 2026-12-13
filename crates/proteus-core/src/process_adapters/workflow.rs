use std::{path::Path, sync::Arc};

use anyhow::Result;
use async_trait::async_trait;
use proteus_module_protocol::{
    ProcessModuleRpcError,
    v3::{AsyncHostRequestDispatcher, ComponentHostRequest, HostRequestFuture},
};
use serde::Serialize;
use serde_json::Value;

use crate::{
    contracts::{
        PROCESS_WORKFLOW_CONTRACT_VERSION, PROCESS_WORKFLOW_METHOD, ProcessWorkflowInput,
        ProcessWorkflowResponse, WORKFLOW_HOST_BUILD_CONTEXT_METHOD,
        WORKFLOW_HOST_CHECKPOINT_HISTORY_METHOD, WORKFLOW_HOST_COMPLETE_MODEL_METHOD,
        WORKFLOW_HOST_EMIT_EVENT_METHOD, WORKFLOW_HOST_EXECUTE_TOOL_METHOD,
        WORKFLOW_HOST_EXECUTE_TOOLS_METHOD, WORKFLOW_HOST_NEXT_MODEL_STREAM_METHOD,
        WORKFLOW_HOST_PREPARE_CONTEXT_METHOD, WORKFLOW_HOST_RUNTIME_STATUS_METHOD,
        WORKFLOW_HOST_SELECT_TOOLS_METHOD, WORKFLOW_HOST_START_MODEL_STREAM_METHOD,
        WORKFLOW_HOST_VISIBLE_TOOLS_METHOD, Workflow, WorkflowBuildContextRequest,
        WorkflowCompleteModelRequest, WorkflowEmitEventRequest, WorkflowExecuteToolRequest,
        WorkflowExecuteToolsRequest, WorkflowHistoryCheckpoint, WorkflowHostAck,
        WorkflowInvocationContext, WorkflowModelStreamCursor, WorkflowOutput,
        WorkflowPrepareContextRequest, WorkflowRuntimeStatusRequest, WorkflowSelectToolsRequest,
        WorkflowVisibleToolsRequest,
    },
    core::workflow_host::WorkflowHostRuntime,
    domain::AgentTask,
    model_standard::CanonicalMessage,
};

use super::{
    ProcessExportClient, ProcessExportConfig,
    host_rpc::{self, decode, encode},
};

const DEFAULT_TIMEOUT_MS: u64 = 30_000;

/// One persistent external Workflow implementation selected through config.
pub struct ProcessWorkflowAdapter {
    workflow_timeout_ms: u64,
    client: Arc<ProcessExportClient>,
}

impl ProcessWorkflowAdapter {
    pub fn new(
        config: ProcessExportConfig,
        workspace: &Path,
        workflow_timeout_ms: u64,
    ) -> Result<Self> {
        let protocol_timeout_ms = if workflow_timeout_ms == 0 {
            DEFAULT_TIMEOUT_MS
        } else {
            workflow_timeout_ms.saturating_add(1_000)
        };
        let client = ProcessExportClient::connect(
            "workflow",
            PROCESS_WORKFLOW_CONTRACT_VERSION,
            config,
            workspace,
            protocol_timeout_ms,
        )?;

        Ok(Self {
            workflow_timeout_ms,
            client: Arc::new(client),
        })
    }
}

#[async_trait]
impl Workflow for ProcessWorkflowAdapter {
    async fn run(
        &self,
        task: AgentTask,
        history: Vec<CanonicalMessage>,
        ctx: WorkflowInvocationContext,
    ) -> Result<WorkflowOutput> {
        let cwd = task.cwd.clone();
        let input = ProcessWorkflowInput {
            task,
            history,
            runtime: ctx.runtime_info(self.workflow_timeout_ms)?,
        };
        let cancellation = ctx.execution().scope.cancellation.clone();
        let runtime = Arc::new(WorkflowHostRuntime::new(ctx, cwd));
        let dispatcher: Arc<dyn AsyncHostRequestDispatcher> = Arc::new(ProcessWorkflowDispatcher {
            runtime: runtime.clone(),
        });

        let response: Result<ProcessWorkflowResponse> = self
            .client
            .invoke_with_dispatcher_and_cancellation(
                PROCESS_WORKFLOW_METHOD,
                input,
                dispatcher,
                &cancellation,
            )
            .await;
        let unfinished = runtime.close_model_stream().await;
        let response = response?;
        if matches!(response, ProcessWorkflowResponse::Success { .. }) && unfinished {
            anyhow::bail!("workflow returned success with an unconsumed model stream");
        }
        match response {
            ProcessWorkflowResponse::Success { result } => {
                anyhow::ensure!(
                    !runtime.has_rejected_preparation(),
                    "workflow returned success after rejecting a context preparation checkpoint"
                );
                Ok(result)
            }
            ProcessWorkflowResponse::Error { mut failure } => {
                if runtime.has_rejected_preparation() {
                    // Rejected material cannot bypass checkpoint validation through settlement.
                    failure.history = None;
                }
                Err(failure.into())
            }
        }
    }
}

struct ProcessWorkflowDispatcher {
    runtime: Arc<WorkflowHostRuntime>,
}

impl AsyncHostRequestDispatcher for ProcessWorkflowDispatcher {
    fn dispatch(&self, request: ComponentHostRequest) -> HostRequestFuture {
        let method = request.method;
        // Decode before retaining the runtime. Keep each host call in its own future.
        macro_rules! call {
            ($request:ty, |$host:ident, $input:ident| $operation:expr) => {{
                let $input = match decode::<$request>(request.params, &method) {
                    Ok(input) => input,
                    Err(error) => return Box::pin(async move { Err(error) }),
                };
                let $host = Arc::clone(&self.runtime);
                Box::pin(async move { host_result($operation, &method) })
            }};
        }
        match method.as_str() {
            WORKFLOW_HOST_RUNTIME_STATUS_METHOD => {
                let result = decode::<WorkflowRuntimeStatusRequest>(request.params, &method)
                    .and_then(|_| encode(self.runtime.status(), &method));
                Box::pin(async move { result })
            }
            WORKFLOW_HOST_BUILD_CONTEXT_METHOD => {
                call!(WorkflowBuildContextRequest, |host, input| {
                    host.build_context(input.task).await
                })
            }
            WORKFLOW_HOST_COMPLETE_MODEL_METHOD => {
                call!(WorkflowCompleteModelRequest, |host, input| {
                    host.complete_model(input.request).await
                })
            }
            WORKFLOW_HOST_START_MODEL_STREAM_METHOD => {
                call!(WorkflowCompleteModelRequest, |host, input| {
                    host.start_model_stream(input.request).await
                })
            }
            WORKFLOW_HOST_NEXT_MODEL_STREAM_METHOD => {
                call!(WorkflowModelStreamCursor, |host, input| {
                    host.next_model_stream(input).await
                })
            }
            WORKFLOW_HOST_PREPARE_CONTEXT_METHOD => {
                call!(WorkflowPrepareContextRequest, |host, input| {
                    host.prepare_context(input.input).await
                })
            }
            WORKFLOW_HOST_VISIBLE_TOOLS_METHOD => {
                call!(WorkflowVisibleToolsRequest, |host, input| {
                    host.visible_tools(input.cwd).await
                })
            }
            WORKFLOW_HOST_SELECT_TOOLS_METHOD => {
                call!(WorkflowSelectToolsRequest, |host, input| {
                    host.select_tools(input.request).await
                })
            }
            WORKFLOW_HOST_EXECUTE_TOOL_METHOD => {
                call!(WorkflowExecuteToolRequest, |host, input| {
                    host.execute_tool(input.task, input.call).await
                })
            }
            WORKFLOW_HOST_EXECUTE_TOOLS_METHOD => {
                call!(WorkflowExecuteToolsRequest, |host, input| {
                    host.execute_tools(input.task, input.calls).await
                })
            }
            WORKFLOW_HOST_EMIT_EVENT_METHOD => call!(WorkflowEmitEventRequest, |host, input| {
                host.emit_event(input.event)
                    .await
                    .map(|()| WorkflowHostAck::default())
            }),
            WORKFLOW_HOST_CHECKPOINT_HISTORY_METHOD => {
                call!(WorkflowHistoryCheckpoint, |host, input| {
                    host.checkpoint_history(input).await
                })
            }
            _ => Box::pin(async move {
                Err(ProcessModuleRpcError::new(
                    -32601,
                    format!("workflow host method is not implemented: {method}"),
                ))
            }),
        }
    }
}

fn host_result<T: Serialize>(
    result: Result<T>,
    method: &str,
) -> Result<Value, ProcessModuleRpcError> {
    encode(
        result.map_err(|error| callback_error(method, error))?,
        method,
    )
}

fn callback_error(method: &str, error: anyhow::Error) -> ProcessModuleRpcError {
    let rpc = host_rpc::callback_error(method, &error);
    match error.downcast_ref::<crate::model_standard::ModelFailure>() {
        Some(failure) => {
            rpc.with_data(serde_json::to_value(failure).expect("model failure serialization"))
        }
        None => rpc,
    }
}
