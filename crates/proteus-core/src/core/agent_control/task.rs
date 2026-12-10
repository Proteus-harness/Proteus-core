//! Policy-gated facade-tool for the root-owned agent control plane.
//!
//! The tool owns only request shaping and optional worktree lifecycle. The
//! child agent lifecycle remains behind `AgentControlToolHost`, while
//! visibility, approval, timeout, events and output bounds stay in the normal
//! `ToolRegistry -> ApprovalPolicy -> ToolOrchestrator -> Tool::invoke` path.

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use serde_json::{Value, json};

use crate::{
    contracts::{
        AgentControlRequest, AgentControlResult, AgentIsolation, AgentLifecycleStatus,
        AgentProfile, Tool, ToolContext, ToolRegistry, ToolSource,
    },
    domain::{ToolCall, ToolResult, ToolSpec},
};

mod spec;
mod workspace_lifecycle;

#[cfg(test)]
mod tests;

use spec::{is_parallel_eligible, task_tool_spec};

pub const TASK_TOOL: &str = "task";

pub(super) fn register_task_tool(
    tools: &mut ToolRegistry,
    roles: Vec<AgentProfile>,
    timeout_ms: u64,
) -> Result<()> {
    if roles.is_empty() {
        return Ok(());
    }
    tools.register_with_source(
        ToolSource::builtin(super::TASK_SOURCE),
        TaskTool::new(roles, timeout_ms),
    )
}

#[derive(Clone)]
struct TaskTool {
    roles: Vec<AgentProfile>,
    timeout_ms: u64,
}

impl TaskTool {
    fn new(roles: Vec<AgentProfile>, timeout_ms: u64) -> Self {
        Self { roles, timeout_ms }
    }

    fn role(&self, call: &ToolCall) -> Option<&AgentProfile> {
        let role = call.args.get("agent_type").and_then(Value::as_str)?;
        self.roles.iter().find(|candidate| candidate.name == role)
    }
}

#[async_trait]
impl Tool for TaskTool {
    fn spec(&self) -> ToolSpec {
        task_tool_spec(&self.roles, self.timeout_ms)
    }

    async fn invoke(&self, call: &ToolCall, ctx: ToolContext) -> Result<ToolResult> {
        let parent_task = ctx
            .task
            .clone()
            .ok_or_else(|| anyhow!("task tool requires current AgentTask in ToolContext"))?;
        let agent_control = ctx
            .agent_control
            .clone()
            .ok_or_else(|| anyhow!("task tool requires AgentControlToolHost capability"))?;
        let role = self.role(call).cloned();
        let request = match parse_task_call(call, parent_task) {
            Ok(request) => request,
            Err(message) => return Ok(task_error(&call.id, message)),
        };
        let Some(role) = role else {
            return Ok(task_error(
                &call.id,
                format!("unknown agent profile '{}'", request.role),
            ));
        };

        if role.isolation == AgentIsolation::Worktree {
            return workspace_lifecycle::run_owned(
                call.id.clone(),
                request,
                role,
                agent_control,
                ctx.cancellation,
            )
            .await;
        }
        match agent_control.run_agent(request).await {
            Ok(result) => {
                let task_id = child_task_id(&result);
                Ok(result_to_tool_result(&call.id, result, task_id, None))
            }
            Err(error) => Ok(task_error(&call.id, format!("{error:#}"))),
        }
    }
}

fn parse_task_call(
    call: &ToolCall,
    parent_task: crate::domain::AgentTask,
) -> Result<AgentControlRequest, String> {
    let args = call
        .args
        .as_object()
        .ok_or_else(|| "task args must be an object".to_owned())?;
    let agent_type = args
        .get("agent_type")
        .and_then(Value::as_str)
        .ok_or_else(|| "task requires string arg 'agent_type'".to_owned())?;
    let prompt = args
        .get("prompt")
        .and_then(Value::as_str)
        .ok_or_else(|| "task requires string arg 'prompt'".to_owned())?;
    let description = optional_string(args.get("description"), "description")?;
    let task_id = optional_string(args.get("task_id"), "task_id")?;
    let model_options = super::model_options::parse(call)?;
    if task_id.is_some() && !model_options.is_empty() {
        return Err(
            "model and effort can only be chosen for a fresh task; resume keeps its selection"
                .into(),
        );
    }

    let mut request = AgentControlRequest::new(agent_type, prompt, parent_task)
        .with_metadata(json!({ "source_call_id": call.id }));
    if let Some(description) = description {
        request = request.with_description(description);
    }
    if let Some(task_id) = task_id {
        request.metadata["task_id"] = json!(task_id);
    }
    request
        .metadata
        .as_object_mut()
        .expect("request metadata object")
        .extend(model_options);
    Ok(request)
}

fn optional_string(value: Option<&Value>, name: &str) -> Result<Option<String>, String> {
    match value {
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(format!("task arg '{name}' must be a string when provided")),
        None => Ok(None),
    }
}

pub(crate) fn calls_are_parallel_eligible(calls: &[ToolCall], roles: &[AgentProfile]) -> bool {
    calls.len() >= 2
        && calls.iter().all(|call| {
            let role = call.args.get("agent_type").and_then(Value::as_str);
            role.and_then(|name| roles.iter().find(|role| role.name == name))
                .is_some_and(is_parallel_eligible)
        })
}

fn task_error(call_id: &str, message: String) -> ToolResult {
    ToolResult::error(call_id.to_owned(), message).with_metadata(json!({ "tool": TASK_TOOL }))
}

fn child_task_id(result: &AgentControlResult) -> Option<String> {
    result
        .metadata
        .get("resumable")
        .and_then(Value::as_bool)
        .filter(|resumable| *resumable)
        .and_then(|_| result.child_thread_id.map(|id| id.to_string()))
}

fn result_to_tool_result(
    call_id: &str,
    result: AgentControlResult,
    task_id: Option<String>,
    workspace_note: Option<String>,
) -> ToolResult {
    let completed = result.status == AgentLifecycleStatus::Completed;
    let status = json!(result.status);
    let mut output = if completed {
        result.summary
    } else {
        format!(
            "[task status: {status}]\nTask completion was not confirmed. The summary below may be incomplete; actions may already have taken effect.\n\n{}",
            result.summary
        )
    };
    if let Some(task_id) = task_id {
        output.push_str(&format!("\n\n[task_id: {task_id}]"));
    }
    if let Some(note) = workspace_note {
        output.push('\n');
        output.push_str(&note);
    }

    let mut metadata = match result.metadata {
        Value::Object(metadata) => metadata,
        _ => serde_json::Map::new(),
    };
    metadata.insert("tool".into(), json!(TASK_TOOL));
    metadata.insert("status".into(), status);
    metadata.insert("child_thread_id".into(), json!(result.child_thread_id));
    let result = if completed {
        ToolResult::ok(call_id.to_owned(), output)
    } else {
        // Keep the partial summary and workspace information in the same field
        // as the error: text_or_status gives error precedence over output.
        ToolResult::error(call_id.to_owned(), output)
    };
    result.with_metadata(Value::Object(metadata))
}
