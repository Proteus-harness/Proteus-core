use std::{path::Path, sync::Arc};

use anyhow::Result;
use async_trait::async_trait;
use proteus_contracts::standard_process_authority::{
    WORKFLOW_CHECKPOINT_APPEND, WORKFLOW_CHECKPOINT_TAIL,
};

mod append;
mod inputs;
use proteus_module_protocol::{
    ProcessModuleRpcError,
    v1::{AsyncHostRequestDispatcher, ComponentHostRequest, HostRequestFuture},
};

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
        WorkflowInvocationContext, WorkflowModelStreamCursor, WorkflowModelStreamItem,
        WorkflowOutput, WorkflowPrepareContextRequest, WorkflowRuntimeStatusRequest,
        WorkflowSelectToolsRequest, WorkflowVisibleToolsRequest,
    },
    core::workflow_host::WorkflowHostRuntime,
    domain::AgentTask,
    model_standard::{CanonicalMessage, CanonicalModelResponse},
};

use super::{
    ProcessExportClient, ProcessExportConfig,
    host_rpc::{decode, encode, encode_operation_with},
};

const DEFAULT_TIMEOUT_MS: u64 = 30_000;

/// One persistent external Workflow implementation selected through config.
pub struct ProcessWorkflowAdapter {
    workflow_timeout_ms: u64,
    client: ProcessExportClient,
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
            client,
        })
    }
}

#[async_trait]
impl Workflow for ProcessWorkflowAdapter {
    async fn run(
        &self,
        task: AgentTask,
        mut history: Vec<CanonicalMessage>,
        ctx: WorkflowInvocationContext,
    ) -> Result<WorkflowOutput> {
        let cwd = task.cwd.clone();
        // The workflow owns a private view. The recorder still validates all
        // progress against the complete, immutable opening history.
        if let Ok(agent) = ctx.agent()
            && agent.continuation.is_none()
            && task.text != "/compact"
            && history.len() > 1
            && self.client.supports_feature(
                proteus_contracts::standard_process_authority::WORKFLOW_HISTORY_REFS,
            )
            && let Some(reader) = &agent.conversation
        {
            let attribution = crate::contracts::ExecutionAttribution::for_turn(
                agent.execution.scope.execution_id,
                agent.session_id,
                agent.thread_id,
                agent.turn_id,
            );
            agent
                .execution
                .hooks
                .project_history(
                    attribution,
                    &cwd,
                    reader.revision().await?,
                    &mut history,
                    &agent.interrupted_turns,
                )
                .await?;
        }
        let input = ProcessWorkflowInput {
            task,
            history,
            runtime: ctx.runtime_info(self.workflow_timeout_ms)?,
        };
        let cancellation = ctx.execution().scope.cancellation.clone();
        let runtime = Arc::new(WorkflowHostRuntime::new(ctx, cwd));
        let response: Result<ProcessWorkflowResponse> = self
            .client
            .invoke_with_dispatcher_factory(
                PROCESS_WORKFLOW_METHOD,
                input,
                |input| {
                    let continuation = input.runtime.continuation.is_some();
                    let append = !continuation
                        && !input.history.is_empty()
                        && self.client.supports_feature(WORKFLOW_CHECKPOINT_APPEND);
                    Arc::new(ProcessWorkflowDispatcher {
                        runs: self.client.supports_feature(
                            proteus_contracts::standard_process_authority::HISTORY_RUNS,
                        ) && input
                            .history
                            .iter()
                            .any(|row| row.metadata.history_ref_digest().is_some()),
                        prefix: checkpoint_prefix(input.history, continuation, append, || {
                            self.client.supports_feature(WORKFLOW_CHECKPOINT_TAIL)
                        }),
                        append: append.then(Default::default),
                        runtime: runtime.clone(),
                    })
                },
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
    runs: bool,
    append: Option<Arc<append::Receipts>>,
    prefix: Option<Arc<Vec<CanonicalMessage>>>,
    runtime: Arc<WorkflowHostRuntime>,
}

// The request is already encoded. Only the negotiated ACK comparison
// needs the original history, and it never mutates the messages.
fn checkpoint_prefix(
    history: Vec<CanonicalMessage>,
    continuation: bool,
    append: bool,
    supports_tail: impl FnOnce() -> bool,
) -> Option<Arc<Vec<CanonicalMessage>>> {
    ((history.len() >= 32 || (append && !history.is_empty())) && !continuation && supports_tail())
        .then(|| Arc::new(history))
}

fn encode_model_response(
    response: CanonicalModelResponse,
    method: &str,
) -> Result<serde_json::Value, ProcessModuleRpcError> {
    encode_with_model_metadata(response, method, &["provider_metadata"], |response| {
        Some(response)
    })
}

fn encode_model_stream_item(
    item: WorkflowModelStreamItem,
    method: &str,
) -> Result<serde_json::Value, ProcessModuleRpcError> {
    encode_with_model_metadata(
        item,
        method,
        &["response", "provider_metadata"],
        |item| match item {
            WorkflowModelStreamItem::Response { response } => Some(response),
            _ => None,
        },
    )
}

fn encode_with_model_metadata<T: serde::Serialize>(
    mut value: T,
    method: &str,
    path: &[&str],
    response: impl Fn(&mut T) -> Option<&mut CanonicalModelResponse>,
) -> Result<serde_json::Value, ProcessModuleRpcError> {
    let Some(model) = response(&mut value) else {
        return encode(value, method);
    };
    if model.provider_metadata.is_null() {
        return encode(value, method);
    }
    // Encode the typed callback result normally, then move its opaque
    // provider tree into the existing field rather than copying it.
    let metadata = std::mem::take(&mut model.provider_metadata);
    let mut encoded = encode(&value, method)?;
    let slot = path
        .iter()
        .try_fold(&mut encoded, |value, key| value.get_mut(*key));
    if let Some(slot) = slot.filter(|slot| slot.is_null()) {
        *slot = metadata;
        return Ok(encoded);
    }
    response(&mut value)
        .expect("unchanged response variant")
        .provider_metadata = metadata;
    encode(value, method)
}

impl AsyncHostRequestDispatcher for ProcessWorkflowDispatcher {
    fn dispatch(&self, request: ComponentHostRequest) -> HostRequestFuture {
        if request.params.get("checkpoint_input").is_some() {
            return self.checkpoint_input(request);
        }
        if request.method == WORKFLOW_HOST_CHECKPOINT_HISTORY_METHOD
            && request.params.get("checkpoint_append").is_some()
        {
            return self.append_checkpoint(request);
        }
        let method = request.method;
        let inputs = self.inputs();
        // Decode before retaining the runtime. Keep each host call in its own future.
        macro_rules! call {
            ($request:ty, |$host:ident, $input:ident| $operation:expr) => {
                call!($request, |$host, $input| $operation, encode)
            };
            ($request:ty, |$host:ident, $input:ident| $operation:expr, $encode:ident) => {{
                let $input = match decode::<$request>(request.params, &method) {
                    Ok(input) => input,
                    Err(error) => return Box::pin(async move { Err(error) }),
                };
                let $host = Arc::clone(&self.runtime);
                Box::pin(async move {
                    encode_operation_with(
                        $operation,
                        &method,
                        "model failure serialization",
                        $encode,
                    )
                })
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
                call!(
                    WorkflowCompleteModelRequest,
                    |host, input| inputs.complete(&host, input.request).await,
                    encode_model_response
                )
            }
            WORKFLOW_HOST_START_MODEL_STREAM_METHOD => {
                call!(WorkflowCompleteModelRequest, |host, input| {
                    inputs.start(&host, input.request).await
                })
            }
            WORKFLOW_HOST_NEXT_MODEL_STREAM_METHOD => {
                call!(
                    WorkflowModelStreamCursor,
                    |host, input| host.next_model_stream(input).await,
                    encode_model_stream_item
                )
            }
            WORKFLOW_HOST_PREPARE_CONTEXT_METHOD => {
                call!(WorkflowPrepareContextRequest, |host, input| {
                    inputs.prepare(&host, input.input).await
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
                let prefix = self.prefix.clone();
                call!(WorkflowHistoryCheckpoint, |host, input| {
                    host.checkpoint_history(input).await.map(|mut ack| {
                        if let Some(prefix) = prefix {
                            compact_checkpoint(&mut ack, &prefix);
                        }
                        ack
                    })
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

// An empty message vector with a revision is only meaningful on this
// negotiated wire. Keep the full ACK for replacements and carried results.
fn compact_checkpoint(
    ack: &mut crate::contracts::WorkflowCheckpointAck,
    prefix: &[CanonicalMessage],
) {
    if !prefix.is_empty()
        && ack.revision.is_some()
        && ack.history.history_replacement.is_none()
        && ack.messages.strip_prefix(prefix) == Some(ack.history.new_messages.as_slice())
    {
        ack.messages.clear();
    }
}

#[cfg(test)]
#[test]
fn checkpoint_prefix_reuses_only_the_negotiated_initial_history() {
    use crate::model_standard::MessageRole;
    let row = CanonicalMessage::text(MessageRole::User, "request");
    let history = vec![row.clone(); 32];
    let original = history.as_ptr();
    let encoded = serde_json::to_value(&history).unwrap();
    let prefix = checkpoint_prefix(history, false, false, || true).unwrap();
    assert_eq!(prefix.as_ptr(), original);
    assert_eq!(serde_json::to_value(&*prefix).unwrap(), encoded);
    assert!(checkpoint_prefix(vec![row.clone(); 31], false, false, || unreachable!()).is_none());
    assert!(checkpoint_prefix(vec![row.clone(); 32], true, false, || unreachable!()).is_none());
    assert!(checkpoint_prefix(vec![row; 32], false, false, || false).is_none());
}

#[cfg(test)]
#[test]
fn compact_ack_requires_exact_invocation_history_and_acknowledged_tail() {
    use crate::{
        contracts::{WorkflowCheckpointAck, WorkflowHistoryUpdate},
        model_standard::MessageRole,
    };
    let user = CanonicalMessage::text(MessageRole::User, "user");
    let reply = CanonicalMessage::text(MessageRole::Assistant, "reply");
    let mut ack = WorkflowCheckpointAck {
        history: WorkflowHistoryUpdate::new(vec![reply.clone()]),
        messages: vec![user.clone(), reply.clone()],
        revision: Some(2),
    };
    let prefix = std::slice::from_ref(&user);
    compact_checkpoint(&mut ack, std::slice::from_ref(&reply));
    assert_eq!(ack.messages.len(), 2);
    ack.messages
        .push(CanonicalMessage::text(MessageRole::Tool, "carried"));
    compact_checkpoint(&mut ack, prefix);
    assert_eq!(ack.messages.len(), 3);
    ack.messages.pop();
    compact_checkpoint(&mut ack, prefix);
    assert!(ack.messages.is_empty());
}
