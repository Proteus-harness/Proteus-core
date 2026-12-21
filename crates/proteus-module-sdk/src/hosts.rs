mod checkpoint;
pub use checkpoint::WorkflowCheckpointStream;

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use proteus_contracts::{
    contracts::{
        CONTEXT_HOST_PROVIDER_METHOD, ContextPreparationInput, ContextPreparationResult,
        OPERATION_HOST_COMPLETE_MODEL_METHOD, OPERATION_HOST_EXECUTE_TOOL_METHOD,
        ProcessContextProviderInput, ToolSelectionRequest, ToolSelectionSnapshot,
        WORKFLOW_HOST_BUILD_CONTEXT_METHOD, WORKFLOW_HOST_COMPLETE_MODEL_METHOD,
        WORKFLOW_HOST_EMIT_EVENT_METHOD, WORKFLOW_HOST_EXECUTE_TOOL_METHOD,
        WORKFLOW_HOST_EXECUTE_TOOLS_METHOD, WORKFLOW_HOST_PREPARE_CONTEXT_METHOD,
        WORKFLOW_HOST_RUNTIME_STATUS_METHOD, WORKFLOW_HOST_SELECT_TOOLS_METHOD,
        WORKFLOW_HOST_VISIBLE_TOOLS_METHOD, WorkflowCheckpointAck, WorkflowHistoryCheckpoint,
        WorkflowModelStreamCursor, WorkflowModelStreamItem,
    },
    domain::{AgentTask, ContextBundle, ContextChunk, Event, ToolCall, ToolResult, ToolSpec},
    model_standard::{CanonicalModelRequest, CanonicalModelResponse},
    process_module::{
        ContextBuilderModuleHost, HookModuleHost, ModuleInvocation, ProcessModuleError,
        ToolModuleHost, WorkflowModuleHost,
    },
};
use serde_json::{Value, json};

use crate::transport::ModuleTransport;

#[derive(Clone)]
pub struct HostBridge {
    pub(crate) history: Option<Arc<std::sync::Mutex<proteus_module_protocol::v1::history::Base>>>,
    transport: Arc<ModuleTransport>,
    invocation_id: String,
    canceled: Arc<AtomicBool>,
    deadline: Option<Instant>,
}

impl HostBridge {
    pub(crate) fn new(
        transport: Arc<ModuleTransport>,
        invocation_id: String,
        canceled: Arc<AtomicBool>,
        deadline: Option<Instant>,
    ) -> Self {
        Self {
            history: None,
            transport,
            invocation_id,
            canceled,
            deadline,
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.canceled.load(Ordering::SeqCst)
            || self
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
    }

    fn call(&self, method: &str, params: Value) -> anyhow::Result<Value> {
        self.exchange(method, params, false).map(|(value, _)| value)
    }

    fn call_json(
        &self,
        method: &str,
        params: Value,
        map_error: fn(anyhow::Error) -> ProcessModuleError,
    ) -> Result<String, ProcessModuleError> {
        let response = self.call(method, params).map_err(map_error)?;
        json_string(response).map_err(ProcessModuleError::new)
    }

    fn call_null_ack(
        &self,
        method: &str,
        params: impl serde::Serialize,
        invalid_ack: &str,
    ) -> Result<(), ProcessModuleError> {
        let params = workflow_value(&params)?;
        let reply = self.call(method, params).map_err(callback_error)?;
        if !reply.is_null() {
            return Err(ProcessModuleError::new(invalid_ack));
        }
        Ok(())
    }

    fn exchange(
        &self,
        method: &str,
        mut params: Value,
        reuse_preparation: bool,
    ) -> anyhow::Result<(Value, bool)> {
        // Never block an independent callback on a pending RPC. Only a
        // single in-flight exchange can advance this invocation's base.
        let Some(mut base) = self.history.as_ref().and_then(|b| b.try_lock().ok()) else {
            return self
                .transport
                .call_host(&self.invocation_id, method, params)
                .map(|value| (value, false));
        };
        let sampling = matches!(
            method,
            proteus_contracts::contracts::WORKFLOW_HOST_START_MODEL_STREAM_METHOD
                | WORKFLOW_HOST_COMPLETE_MODEL_METHOD
        );
        let rows = if sampling {
            params
                .pointer("/request/messages")
                .and_then(Value::as_array)
                .map_or(0, Vec::len)
        } else {
            0
        };
        let next = base.begin(method, &mut params, true)?;
        if rows > 0
            && let Some(added) = params
                .pointer("/request/messages/added")
                .and_then(Value::as_array)
        {
            crate::process_memory::after_history_projection(rows.saturating_sub(added.len()));
        }
        let mut result = self
            .transport
            .call_host(&self.invocation_id, method, params)?;
        let mut unchanged = false;
        if let Some(next) = next {
            unchanged = reuse_preparation && next.take_unchanged_preparation(&mut result);
            if !unchanged {
                next.finish(&mut result, false)?;
            }
            *base = next;
        }
        Ok((result, unchanged))
    }
}

impl ModuleInvocation for HostBridge {
    fn id(&self) -> &str {
        &self.invocation_id
    }

    fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    fn is_cancelled(&self) -> bool {
        self.is_cancelled()
    }
}

pub struct ToolHostBridge(pub HostBridge, pub bool);

pub struct ModelHostBridge(pub HostBridge);

impl proteus_contracts::process_module::ModelModuleHost for ModelHostBridge {
    fn invocation(&self) -> Option<&dyn ModuleInvocation> {
        Some(&self.0)
    }

    fn is_cancelled(&self) -> bool {
        self.0.is_cancelled()
    }

    fn emit(
        &self,
        event: proteus_contracts::contracts::ProcessModelEvent,
    ) -> Result<(), ProcessModuleError> {
        self.0.call_null_ack(
            proteus_contracts::contracts::MODEL_HOST_EMIT_METHOD,
            event,
            "model event acknowledgement must be null",
        )
    }
}

impl ToolModuleHost for ToolHostBridge {
    fn invocation(&self) -> Option<&dyn ModuleInvocation> {
        Some(&self.0)
    }

    fn supports_terminal_publish(&self) -> bool {
        self.1
    }
    fn publish_terminal(
        &self,
        descriptor: proteus_contracts::contracts::ToolTerminalDescriptor,
    ) -> Result<(), ProcessModuleError> {
        self.0.call_null_ack(
            proteus_contracts::contracts::TOOL_HOST_PUBLISH_TERMINAL_METHOD,
            descriptor,
            "terminal acknowledgement must be null",
        )
    }

    fn execute_tool_json(&self, call_json: String) -> Result<String, ProcessModuleError> {
        model_aware_call(
            &self.0,
            OPERATION_HOST_EXECUTE_TOOL_METHOD,
            "call",
            call_json,
        )
    }

    fn complete_model_json(&self, request_json: String) -> Result<String, ProcessModuleError> {
        model_aware_call(
            &self.0,
            OPERATION_HOST_COMPLETE_MODEL_METHOD,
            "request",
            request_json,
        )
    }

    fn conversation_snapshot_json(&self) -> Result<String, ProcessModuleError> {
        self.0.call_json(
            proteus_contracts::contracts::TOOL_HOST_CONVERSATION_SNAPSHOT_METHOD,
            json!({}),
            callback_error,
        )
    }
    fn is_cancelled(&self) -> Result<bool, ProcessModuleError> {
        Ok(self.0.is_cancelled())
    }
    fn read_conversation_json(&self) -> Result<String, ProcessModuleError> {
        self.0.call_json(
            proteus_contracts::contracts::TOOL_HOST_READ_CONVERSATION_METHOD,
            json!({}),
            callback_error,
        )
    }
}

pub struct ContextHostBridge(pub HostBridge);

impl ContextBuilderModuleHost for ContextHostBridge {
    fn invocation(&self) -> Option<&dyn ModuleInvocation> {
        Some(&self.0)
    }

    fn context_provider_json(
        &self,
        provider_id: String,
        input_json: String,
    ) -> Result<String, ProcessModuleError> {
        let mut input: Value = match serde_json::from_str(input_json.as_str()) {
            Ok(input) => input,
            Err(error) => {
                return Err(ProcessModuleError::new(error.to_string()));
            }
        };
        let Some(object) = input.as_object_mut() else {
            return Err(ProcessModuleError::new(
                "context provider input must be an object",
            ));
        };
        object.insert("provider_id".to_owned(), Value::String(provider_id));
        self.context_provider_response(input)
    }

    fn context_provider_chunks(
        &self,
        input: ProcessContextProviderInput,
    ) -> Result<Vec<ContextChunk>, ProcessModuleError> {
        let input = serde_json::to_value(input)
            .map_err(|error| ProcessModuleError::new(error.to_string()))?;
        // Keep the legacy response decoder: JSON value conversion alone would
        // change number/depth handling for arbitrary provider metadata.
        let response = self.context_provider_response(input)?;
        serde_json::from_str(&response).map_err(|error| ProcessModuleError::new(error.to_string()))
    }
}

impl ContextHostBridge {
    fn context_provider_response(&self, input: Value) -> Result<String, ProcessModuleError> {
        self.0
            .call_json(CONTEXT_HOST_PROVIDER_METHOD, input, callback_error)
    }
}

pub struct HookHostBridge(pub HostBridge);

impl HookModuleHost for HookHostBridge {
    fn invocation(&self) -> Option<&dyn ModuleInvocation> {
        Some(&self.0)
    }

    fn estimate_model_input_json(
        &self,
        request_json: String,
    ) -> Result<String, ProcessModuleError> {
        let request = parse_value(request_json).map_err(ProcessModuleError::new)?;
        self.0.call_json(
            proteus_contracts::contracts::HOOK_HOST_ESTIMATE_MODEL_INPUT_METHOD,
            request,
            model_callback_error,
        )
    }

    fn execute_tool_json(&self, call_json: String) -> Result<String, ProcessModuleError> {
        model_aware_call(
            &self.0,
            OPERATION_HOST_EXECUTE_TOOL_METHOD,
            "call",
            call_json,
        )
    }

    fn is_cancelled(&self) -> Result<bool, ProcessModuleError> {
        Ok(self.0.is_cancelled())
    }

    fn complete_model_json(&self, request_json: String) -> Result<String, ProcessModuleError> {
        model_aware_call(
            &self.0,
            OPERATION_HOST_COMPLETE_MODEL_METHOD,
            "request",
            request_json,
        )
    }
}

fn callback_error(error: anyhow::Error) -> ProcessModuleError {
    ProcessModuleError::new(format!("{error:#}"))
}

fn model_callback_error(mut error: anyhow::Error) -> ProcessModuleError {
    if let Some(rpc) = error.downcast_mut::<proteus_module_protocol::ProcessModuleRpcError>()
        && let Some(data) = rpc.data.take()
    {
        return match serde_json::from_value::<proteus_contracts::model_standard::ModelFailure>(data)
        {
            Ok(failure) => ProcessModuleError::from_model_failure(failure),
            Err(error) => {
                ProcessModuleError::new(format!("invalid model callback failure: {error}"))
            }
        };
    }
    callback_error(error)
}

pub struct WorkflowHostBridge(pub HostBridge);

impl WorkflowModuleHost for WorkflowHostBridge {
    fn invocation(&self) -> Option<&dyn ModuleInvocation> {
        Some(&self.0)
    }

    fn checkpoint_history(
        &self,
        checkpoint: &WorkflowHistoryCheckpoint,
    ) -> Result<WorkflowCheckpointAck, ProcessModuleError> {
        self.call(
            proteus_contracts::contracts::WORKFLOW_HOST_CHECKPOINT_HISTORY_METHOD,
            workflow_value(checkpoint)?,
        )
    }
    fn is_cancelled(&self) -> Result<bool, ProcessModuleError> {
        Ok(self.0.is_cancelled())
    }

    fn queued_user_messages(&self) -> Result<u32, ProcessModuleError> {
        match self.0.call(WORKFLOW_HOST_RUNTIME_STATUS_METHOD, json!({})) {
            Ok(value) => value
                .get("queued_user_messages")
                .and_then(Value::as_u64)
                .and_then(|value| u32::try_from(value).ok())
                .map_or_else(
                    || {
                        Err(ProcessModuleError::new(
                            "runtime status omitted queued_user_messages",
                        ))
                    },
                    Ok,
                ),
            Err(error) => workflow_error(error),
        }
    }

    fn build_context(&self, task: &AgentTask) -> Result<ContextBundle, ProcessModuleError> {
        self.call(
            WORKFLOW_HOST_BUILD_CONTEXT_METHOD,
            single_param("task", workflow_value(task)?),
        )
    }

    fn start_model_stream(
        &self,
        request: &CanonicalModelRequest,
    ) -> Result<WorkflowModelStreamCursor, ProcessModuleError> {
        self.call(
            proteus_contracts::contracts::WORKFLOW_HOST_START_MODEL_STREAM_METHOD,
            single_param("request", workflow_value(request)?),
        )
    }

    fn next_model_stream(
        &self,
        cursor: &WorkflowModelStreamCursor,
    ) -> Result<WorkflowModelStreamItem, ProcessModuleError> {
        let value = self
            .0
            .call(
                proteus_contracts::contracts::WORKFLOW_HOST_NEXT_MODEL_STREAM_METHOD,
                workflow_value(cursor)?,
            )
            .map_err(model_callback_error)?;
        workflow_response(value).map_err(|error| {
            ProcessModuleError::new(format!("invalid model stream payload: {}", error.message))
        })
    }

    fn complete_model(
        &self,
        request: &CanonicalModelRequest,
    ) -> Result<CanonicalModelResponse, ProcessModuleError> {
        self.call(
            WORKFLOW_HOST_COMPLETE_MODEL_METHOD,
            single_param("request", workflow_value(request)?),
        )
    }

    fn prepare_context(
        &self,
        input: &ContextPreparationInput,
    ) -> Result<ContextPreparationResult, ProcessModuleError> {
        let (value, unchanged) = self
            .0
            .exchange(
                WORKFLOW_HOST_PREPARE_CONTEXT_METHOD,
                single_param("input", workflow_value(input)?),
                true,
            )
            .map_err(model_callback_error)?;
        // Keep the strict decoder for the entire envelope, including diagnostics.
        // An exact delta refers to this call's typed input, even on a rolling base.
        let mut result: ContextPreparationResult = workflow_response(value)?;
        if unchanged {
            result.output.messages.clone_from(&input.messages);
        }
        Ok(result)
    }

    fn visible_tools(&self, cwd: &std::path::Path) -> Result<Vec<ToolSpec>, ProcessModuleError> {
        self.call(
            WORKFLOW_HOST_VISIBLE_TOOLS_METHOD,
            single_param("cwd", Value::String(cwd.display().to_string())),
        )
    }

    fn select_tools(
        &self,
        request: &ToolSelectionRequest,
    ) -> Result<ToolSelectionSnapshot, ProcessModuleError> {
        self.call(
            WORKFLOW_HOST_SELECT_TOOLS_METHOD,
            single_param("request", workflow_value(request)?),
        )
    }

    fn execute_tool(
        &self,
        task: &AgentTask,
        call: &ToolCall,
    ) -> Result<ToolResult, ProcessModuleError> {
        self.call(
            WORKFLOW_HOST_EXECUTE_TOOL_METHOD,
            two_params(
                ("task", workflow_value(task)?),
                ("call", workflow_value(call)?),
            ),
        )
    }

    fn emit_event(&self, event: &Event) -> Result<(), ProcessModuleError> {
        self.0
            .call(
                WORKFLOW_HOST_EMIT_EVENT_METHOD,
                single_param("event", workflow_value(event)?),
            )
            .map(|_| ())
            .map_err(model_callback_error)
    }

    fn execute_tools(
        &self,
        task: &AgentTask,
        calls: &[ToolCall],
    ) -> Result<Vec<ToolResult>, ProcessModuleError> {
        self.call(
            WORKFLOW_HOST_EXECUTE_TOOLS_METHOD,
            two_params(
                ("task", workflow_value(task)?),
                ("calls", workflow_value(calls)?),
            ),
        )
    }
}

impl WorkflowHostBridge {
    fn call<T: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
    ) -> Result<T, ProcessModuleError> {
        let value = self.0.call(method, params).map_err(model_callback_error)?;
        workflow_response(value)
    }
}

fn workflow_value(value: &(impl serde::Serialize + ?Sized)) -> Result<Value, ProcessModuleError> {
    serde_json::to_value(value).map_err(|error| ProcessModuleError::new(error.to_string()))
}

fn workflow_response<T: serde::de::DeserializeOwned>(
    value: Value,
) -> Result<T, ProcessModuleError> {
    // Responses carry arbitrary metadata. Keep the existing JSON decoder's
    // number normalization, recursion limit and line/column error messages.
    let json = json_string(value).map_err(ProcessModuleError::new)?;
    serde_json::from_str(&json).map_err(|error| ProcessModuleError::new(error.to_string()))
}

/// JSON host callbacks with typed model failures shared by workflow, hook and tool slots.
fn model_aware_call(
    bridge: &HostBridge,
    method: &str,
    field: &str,
    payload: String,
) -> Result<String, ProcessModuleError> {
    let value = parse_value(payload).map_err(ProcessModuleError::new)?;
    bridge.call_json(method, single_param(field, value), model_callback_error)
}

fn single_param(field: &str, value: Value) -> Value {
    let mut params = serde_json::Map::new();
    params.insert(field.to_owned(), value);
    Value::Object(params)
}

fn two_params(left: (&str, Value), right: (&str, Value)) -> Value {
    let mut params = serde_json::Map::new();
    params.insert(left.0.to_owned(), left.1);
    params.insert(right.0.to_owned(), right.1);
    Value::Object(params)
}

fn parse_value(value: String) -> Result<Value, String> {
    serde_json::from_str(value.as_str()).map_err(|error| error.to_string())
}

fn json_string(value: Value) -> Result<String, String> {
    serde_json::to_string(&value)
        .map(String::from)
        .map_err(|error| error.to_string())
}

fn workflow_error<T>(error: anyhow::Error) -> Result<T, ProcessModuleError> {
    Err(model_callback_error(error))
}

#[cfg(test)]
mod workflow_tests;
