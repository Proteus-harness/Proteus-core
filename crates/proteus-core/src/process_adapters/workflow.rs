use std::{path::Path, sync::Arc};

use anyhow::Result;
use async_trait::async_trait;
use proteus_contracts::standard_process_authority::{
    WORKFLOW_CHECKPOINT_APPEND, WORKFLOW_CHECKPOINT_TAIL,
};

mod append;
mod inputs;
mod tool_reply;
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
    domain::{AgentTask, ToolResult},
    model_standard::{CanonicalMessage, CanonicalModelResponse},
};

use super::{
    ProcessExportClient, ProcessExportConfig,
    context::encode_context_bundle,
    host_rpc::{decode, encode, encode_operation_with},
};

use tool_reply::encode_tool_reply;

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
                if [
                    proteus_contracts::standard_process_authority::WORKFLOW_REF_PAGES,
                    proteus_contracts::standard_process_authority::HISTORY_RUNS,
                    proteus_contracts::standard_process_authority::WORKFLOW_HISTORY_REFS,
                    WORKFLOW_CHECKPOINT_TAIL,
                ]
                .iter()
                .all(|feature| self.client.supports_feature(feature))
                {
                    encode_workflow_pages
                } else {
                    encode_workflow_input
                },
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

fn encode_workflow_pages(
    input: &mut ProcessWorkflowInput,
) -> serde_json::Result<serde_json::Value> {
    if input.runtime.continuation.is_some() || !super::history_runs::eligible(&input.history) {
        return encode_workflow_input(input);
    }
    // Keep the exact projected history for the local dispatcher and receipts.
    let opening = std::mem::take(&mut input.history);
    let result = encode_workflow_input(input);
    input.history = opening;
    let mut wire = result?;
    wire["history"] = super::ref_pages::encode_rows(&input.history)?;
    wire["ref_pages"] = input.history.len().into();
    Ok(wire)
}

fn encode_workflow_input(
    input: &mut ProcessWorkflowInput,
) -> serde_json::Result<serde_json::Value> {
    let text = &input.task.text;
    if text.len() < 128 * 1024 || text.len() != text.capacity() {
        return serde_json::to_value(input);
    }

    // The dispatcher retains history for negotiated checkpoints, but never
    // reads task.text. Transfer a large tight prompt into the same wire field
    // rather than duplicating it while the complete request is encoded.
    let text = std::mem::take(&mut input.task.text);
    let mut value = serde_json::to_value(input)?;
    value["task"]["text"] = serde_json::Value::String(text);
    Ok(value)
}

#[cfg(test)]
#[test]
fn workflow_input_donates_only_large_tight_task_text() {
    use crate::{
        contracts::ProcessWorkflowRuntimeInfo,
        domain::{PermissionMode, new_execution_id},
        model_standard::MessageRole,
    };

    for (text, donate) in [
        ("".into(), false),
        ("/compact".into(), false),
        ("x".repeat(128 * 1024 - 1), false),
        ("x".repeat(128 * 1024), true),
        ("é🦀\"\n".repeat(32_768), true),
        (
            {
                let mut text = String::with_capacity(512 * 1024);
                text.push_str(&"x".repeat(256 * 1024));
                text
            },
            false,
        ),
    ] {
        let mut input = ProcessWorkflowInput {
            task: AgentTask::new(text, "/fixture/workspace".into()),
            history: vec![CanonicalMessage::text(MessageRole::User, "user context")],
            runtime: ProcessWorkflowRuntimeInfo {
                execution_id: new_execution_id(),
                conversation: None,
                model_ref: None,
                model_context: vec![],
                interrupted_turns: vec![],
                instructions: vec![],
                intent: Some("test/workflow".into()),
                continuation: None,
                permission_mode: PermissionMode::Normal,
                reasoning: Default::default(),
                max_input_tokens: None,
                model_timeout_ms: 30_000,
                context_timeout_ms: 10_000,
                workflow_timeout_ms: 300_000,
            },
        };
        let original = serde_json::to_value(&input).unwrap();
        let pointer = input.task.text.as_ptr();
        let wire = encode_workflow_input(&mut input).unwrap();
        assert_eq!(
            serde_json::to_vec(&wire).unwrap(),
            serde_json::to_vec(&original).unwrap()
        );
        let text = wire["task"]["text"].as_str().unwrap();
        if !text.is_empty() {
            assert_eq!(text.as_ptr() == pointer, donate);
        }
        if donate {
            assert!(input.task.text.is_empty());
        } else {
            assert_eq!(input.task.text, original["task"]["text"].as_str().unwrap());
        }
        assert_eq!(
            serde_json::to_value(&input.history).unwrap(),
            original["history"]
        );
        assert_eq!(
            serde_json::to_value(&input.runtime).unwrap(),
            original["runtime"]
        );
        let decoded: ProcessWorkflowInput = serde_json::from_value(wire).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), original);
    }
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
    encode_owned_model_callback(response, method, &[], |response| Some(response))
}

fn encode_model_stream_item(
    item: WorkflowModelStreamItem,
    method: &str,
) -> Result<serde_json::Value, ProcessModuleRpcError> {
    encode_owned_model_callback(item, method, &["response"], |item| match item {
        WorkflowModelStreamItem::Response { response } => Some(response),
        _ => None,
    })
}

fn encode_owned_model_callback<T: serde::Serialize>(
    mut value: T,
    method: &str,
    path: &[&str],
    response: impl Fn(&mut T) -> Option<&mut CanonicalModelResponse>,
) -> Result<serde_json::Value, ProcessModuleRpcError> {
    let Some(model) = response(&mut value) else {
        return encode(value, method);
    };
    let release_rows = model.messages.len() >= 2;
    if model.provider_metadata.is_null() && !release_rows {
        return encode(value, method);
    }
    // Keep moving the opaque provider tree. For a multi-item response also
    // retire each owned row after encoding it instead of pinning the whole
    // canonical response until an equally large JSON array has been built.
    let metadata = std::mem::take(&mut model.provider_metadata);
    let rows = release_rows.then(|| std::mem::take(&mut model.messages));
    let mut encoded = encode(&value, method)?;
    let body = path
        .iter()
        .try_fold(&mut encoded, |value, key| value.get_mut(*key));
    if let Some(body) = body.filter(|body| {
        body.get("provider_metadata")
            .is_some_and(serde_json::Value::is_null)
            && (rows.is_none()
                || body
                    .get("messages")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(Vec::is_empty))
    }) {
        drop(value);
        body["provider_metadata"] = metadata;
        if let Some(rows) = rows {
            let mut output = Vec::with_capacity(rows.len());
            for row in rows {
                output.push(encode(row, method)?);
            }
            body["messages"] = serde_json::Value::Array(output);
        }
        return Ok(encoded);
    }
    // The typed serializer is authoritative if its field layout changes.
    let model = response(&mut value).expect("unchanged response variant");
    model.provider_metadata = metadata;
    if let Some(rows) = rows {
        model.messages = rows;
    }
    drop(encoded);
    encode(value, method)
}

#[cfg(test)]
#[test]
fn model_callback_keeps_multi_item_fields_and_cold_rows_in_exact_wire_order() {
    use crate::model_standard::{
        FinishReason, HistoryPages, MessagePhase, MessageRole, TokenUsage,
    };

    let mut commentary =
        CanonicalMessage::text(MessageRole::Assistant, "ла\n🦀".repeat(256 * 1024));
    commentary.phase = Some(MessagePhase::Commentary);
    let mut answer = CanonicalMessage::text(MessageRole::Assistant, "final answer");
    answer.phase = Some(MessagePhase::FinalAnswer);
    let response =
        CanonicalModelResponse::from_messages(vec![commentary, answer], vec![], FinishReason::Stop)
            .with_usage(TokenUsage::new(63, 17))
            .with_end_turn(true)
            .with_provider_metadata(
                serde_json::json!({"a":-0.0, "debug":{"order":[true,null,"я"]}}),
            );
    for cold in [false, true] {
        let pages = HistoryPages::default();
        let mut response = response.clone();
        if cold {
            pages.evict(&mut response.messages).unwrap();
            assert!(response.messages[0].parts.is_cold());
        }
        let method = "model callback fixture";
        let expected = encode(&response, method).unwrap();
        assert!(encode_model_response(response.clone(), method).unwrap() == expected);
        let item = WorkflowModelStreamItem::Response { response };
        let expected = serde_json::to_vec(&encode(&item, method).unwrap()).unwrap();
        let fixed = serde_json::to_vec(&encode_model_stream_item(item, method).unwrap()).unwrap();
        assert!(fixed == expected);
    }
}

fn encode_tool_results(
    results: Vec<ToolResult>,
    method: &str,
) -> Result<serde_json::Value, ProcessModuleRpcError> {
    // Keep retiring each batch row immediately, and transfer its large
    // buffers using the same owned encoder as a single tool reply.
    let mut encoded = Vec::with_capacity(results.len());
    for result in results {
        encoded.push(encode_tool_reply(result, method)?);
    }
    Ok(serde_json::Value::Array(encoded))
}

#[cfg(test)]
#[test]
fn tool_result_batch_relay_matches_the_canonical_array() {
    use crate::domain::ToolContent;
    use serde_json::json;

    for results in [
        vec![],
        vec![ToolResult::ok("one".into(), "short 🙂")],
        vec![
            ToolResult::ok("two".into(), "large\n🦀".repeat(16_384))
                .with_content(vec![
                    ToolContent::Text {
                        text: "text	".into(),
                    },
                    ToolContent::Image {
                        mime_type: "image/png".into(),
                        data: "YQ==".into(),
                    },
                    ToolContent::Binary {
                        mime_type: "application/octet-stream".into(),
                        data: "AA==".into(),
                    },
                    ToolContent::Json {
                        value: json!({"z": [1, "quoted \""], "a": false}),
                    },
                ])
                .with_metadata(json!({"z": {"text": "héllo"}, "a": 17})),
            ToolResult::error("one".into(), "failed\r\n"),
            ToolResult::ok("two".into(), "later"),
        ],
    ] {
        let method = WORKFLOW_HOST_EXECUTE_TOOLS_METHOD;
        let legacy = encode(&results, method).unwrap();
        let wire = serde_json::to_vec(&legacy).unwrap();
        let encoded = encode_tool_results(results.clone(), method).unwrap();
        assert_eq!(serde_json::to_vec(&encoded).unwrap(), wire);
        assert_eq!(decode::<Vec<ToolResult>>(encoded, method).unwrap(), results);
    }
}

#[cfg(test)]
#[test]
fn batch_relay_transfers_the_buffers_without_reordering_results() {
    use crate::domain::ToolContent;

    let text = "line 🦀 \t".repeat(16_384).into_boxed_str().into_string();
    let error = "error\n".repeat(16_384).into_boxed_str().into_string();
    let data = "QUJD".repeat(32_768);
    let (text_ptr, error_ptr, data_ptr) = (text.as_ptr(), error.as_ptr(), data.as_ptr());
    let results = vec![
        ToolResult::ok("first".into(), text),
        ToolResult::error("second".into(), error).with_content(vec![ToolContent::Binary {
            mime_type: "application/octet-stream".into(),
            data,
        }]),
        ToolResult::ok("first".into(), "short repeated ID"),
    ];
    let method = WORKFLOW_HOST_EXECUTE_TOOLS_METHOD;
    let expected = serde_json::to_vec(&encode(&results, method).unwrap()).unwrap();
    let encoded = encode_tool_results(results, method).unwrap();
    assert_eq!(serde_json::to_vec(&encoded).unwrap(), expected);
    assert_eq!(encoded[0]["output"].as_str().unwrap().as_ptr(), text_ptr);
    assert_eq!(encoded[1]["error"].as_str().unwrap().as_ptr(), error_ptr);
    assert_eq!(
        encoded[1]["content"][0]["data"].as_str().unwrap().as_ptr(),
        data_ptr
    );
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
                call!(
                    WorkflowBuildContextRequest,
                    |host, input| host.build_context(input.task).await,
                    encode_context_bundle
                )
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
                call!(
                    WorkflowExecuteToolRequest,
                    |host, input| host.execute_tool(input.task, input.call).await,
                    encode_tool_reply
                )
            }
            WORKFLOW_HOST_EXECUTE_TOOLS_METHOD => {
                call!(
                    WorkflowExecuteToolsRequest,
                    |host, input| host.execute_tools(input.task, input.calls).await,
                    encode_tool_results
                )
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
