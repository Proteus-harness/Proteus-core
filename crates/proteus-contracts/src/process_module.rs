//! Rust helper API used by the bundled reference process module.
//!
//! This is not an in-process extension ABI. Implementations linked into one
//! executable use ordinary Rust trait objects; the only host boundary is the
//! versioned process protocol from [`crate::contracts`]. Out-of-tree modules
//! may implement that JSON protocol directly in any language and do not need
//! this helper module.

use std::{path::PathBuf, time::Instant};

use serde::{Deserialize, Serialize};

use crate::{
    contracts::ExecutionAttribution,
    domain::{AgentOutput, AgentTask, HistoryCompactionReport, ToolSpec},
    model_standard::CanonicalMessage,
};

#[derive(Debug, Clone, PartialEq)]
pub struct ProcessModuleError {
    pub message: String,
    pub model_failure: Option<crate::model_standard::ModelFailure>,
}

impl ProcessModuleError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            model_failure: None,
        }
    }

    pub fn from_model_failure(failure: crate::model_standard::ModelFailure) -> Self {
        Self {
            message: failure.message.clone(),
            model_failure: Some(failure),
        }
    }
}

impl std::fmt::Display for ProcessModuleError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ProcessModuleError {}

impl From<ProcessModuleError> for crate::contracts::WorkflowFailure {
    fn from(error: ProcessModuleError) -> Self {
        Self {
            message: error.message,
            model_failure: error.model_failure,
            history: None,
        }
    }
}

pub type ProcessModuleResult<T> = Result<T, ProcessModuleError>;

/// Execution control for an invocation. It carries no host callback authority.
pub trait ModuleInvocation: Send + Sync {
    fn id(&self) -> &str;
    fn deadline(&self) -> Option<Instant>;
    fn is_cancelled(&self) -> bool;
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ToolModuleInvocationContext {
    pub cwd: PathBuf,
    pub attribution: ExecutionAttribution,
    pub skills: crate::domain::SkillRuntimeSettings,
    #[serde(default)]
    pub config: serde_json::Value,
}

pub trait ToolModuleHost: Send + Sync {
    fn invocation(&self) -> Option<&dyn ModuleInvocation> {
        None
    }

    fn supports_terminal_publish(&self) -> bool {
        false
    }
    fn publish_terminal(
        &self,
        _descriptor: crate::contracts::ToolTerminalDescriptor,
    ) -> ProcessModuleResult<()> {
        Err(ProcessModuleError::new("invocation has no terminal host"))
    }

    fn complete_model_json(&self, _request_json: String) -> ProcessModuleResult<String> {
        Err(ProcessModuleError::new(
            "invocation has no bound model operations",
        ))
    }
    fn execute_tool_json(&self, _call_json: String) -> ProcessModuleResult<String> {
        Err(ProcessModuleError::new(
            "invocation has no bound tool operations",
        ))
    }
    fn is_cancelled(&self) -> ProcessModuleResult<bool>;
    /// Read only the invocation-bound conversation, never an arbitrary session.
    fn read_conversation_json(&self) -> ProcessModuleResult<String> {
        Err(ProcessModuleError::new(
            "tool invocation has no conversation reader",
        ))
    }
    fn conversation_snapshot_json(&self) -> ProcessModuleResult<String> {
        Err(ProcessModuleError::new(
            "tool invocation has no bound session conversation",
        ))
    }
}

pub type ToolModuleHostMut<'a> = dyn ToolModuleHost + 'a;

pub trait ToolModule: Send + Sync + 'static {
    fn supports_terminal_control(&self) -> bool {
        false
    }
    fn terminal_control(
        &self,
        _request: crate::contracts::ToolTerminalRequest,
        _context: ToolModuleInvocationContext,
    ) -> ProcessModuleResult<crate::contracts::ToolTerminalResponse> {
        Err(ProcessModuleError::new("terminal control unsupported"))
    }

    fn spec_json(&self) -> String;
    fn model_visible(&self) -> bool {
        true
    }
    fn user_command(&self) -> Option<crate::contracts::ToolUserCommand> {
        None
    }

    fn invoke_json(
        &self,
        call_json: String,
        context_json: String,
        host: &mut dyn ToolModuleHost,
    ) -> ProcessModuleResult<String>;
}

pub type ToolModuleObject = Box<dyn ToolModule>;

/// JSON-контекст `PolicyModule::evaluate_json` внутри worker executable.
/// Implementation config остаётся непрозрачным для worker.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PolicyModuleInvocationContext {
    pub cwd: String,
    pub tool_spec: Option<ToolSpec>,
    #[serde(default)]
    pub config: serde_json::Value,
    /// Гранты текущего хода, собранные host из одобренных tool results.
    #[serde(default)]
    pub granted_permissions: Vec<String>,
}

/// JSON-контекст `PolicyModule::evaluate_visibility_json` внутри worker.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PolicyModuleVisibilityContext {
    pub cwd: String,
    pub tool_spec: ToolSpec,
    #[serde(default)]
    pub config: serde_json::Value,
}

pub trait PolicyModule: Send + Sync + 'static {
    fn evaluate_json(&self, call_json: String, context_json: String)
    -> ProcessModuleResult<String>;

    fn evaluate_visibility_json(&self, context_json: String) -> ProcessModuleResult<String>;

    fn evaluate_call(
        &self,
        call: &crate::domain::ToolCall,
        context: &PolicyModuleInvocationContext,
    ) -> ProcessModuleResult<crate::domain::PolicyDecision> {
        let encode = |error: serde_json::Error| ProcessModuleError::new(error.to_string());
        let output = self.evaluate_json(
            serde_json::to_string(call).map_err(encode)?,
            serde_json::to_string(context).map_err(encode)?,
        )?;
        serde_json::from_str(&output).map_err(encode)
    }

    fn evaluate_tool_visibility(
        &self,
        context: &PolicyModuleVisibilityContext,
    ) -> ProcessModuleResult<crate::domain::PolicyDecision> {
        let encode = |error: serde_json::Error| ProcessModuleError::new(error.to_string());
        let output =
            self.evaluate_visibility_json(serde_json::to_string(context).map_err(encode)?)?;
        serde_json::from_str(&output).map_err(encode)
    }
}

pub type PolicyModuleObject = Box<dyn PolicyModule>;

pub trait ContextProviderModule: Send + Sync + 'static {
    fn provide_json(&self, input_json: String) -> ProcessModuleResult<String>;

    /// Typed in-process entry point; existing providers may keep the JSON method.
    /// This does not change the process protocol or move the wire decoder.
    fn provide(
        &self,
        input: crate::contracts::ProcessContextProviderRequest,
    ) -> ProcessModuleResult<Vec<crate::domain::ContextChunk>> {
        let input = serde_json::to_string(&input)
            .map_err(|error| ProcessModuleError::new(error.to_string()))?;
        let output = self.provide_json(input)?;
        serde_json::from_str(&output).map_err(|error| ProcessModuleError::new(error.to_string()))
    }

    fn provide_for_invocation(
        &self,
        input: crate::contracts::ProcessContextProviderRequest,
        invocation: &dyn ModuleInvocation,
    ) -> ProcessModuleResult<Vec<crate::domain::ContextChunk>> {
        if invocation.is_cancelled() {
            return Err(ProcessModuleError::new("context provider canceled"));
        }
        self.provide(input)
    }

    fn skill_catalog(
        &self,
        _input: crate::contracts::ProcessSkillCatalogInput,
    ) -> ProcessModuleResult<Option<crate::domain::SkillCatalog>> {
        Ok(None)
    }
    fn skill_catalog_for_invocation(
        &self,
        input: crate::contracts::ProcessSkillCatalogInput,
        invocation: &dyn ModuleInvocation,
    ) -> ProcessModuleResult<Option<crate::domain::SkillCatalog>> {
        if invocation.is_cancelled() {
            return Err(ProcessModuleError::new("context provider canceled"));
        }
        self.skill_catalog(input)
    }
}

pub type ContextProviderModuleObject = Box<dyn ContextProviderModule>;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ContextBuilderModuleInput {
    pub task: AgentTask,
    pub attribution: ExecutionAttribution,
    #[serde(default)]
    pub config: serde_json::Value,
}

pub trait ContextBuilderModuleHost: Send + Sync {
    fn invocation(&self) -> Option<&dyn ModuleInvocation> {
        None
    }

    fn context_provider_json(
        &self,
        provider_id: String,
        input_json: String,
    ) -> ProcessModuleResult<String>;

    /// Typed context callback for implementations that don't need a JSON string.
    /// Legacy hosts keep their existing callback implementation.
    fn context_provider_chunks(
        &self,
        input: crate::contracts::ProcessContextProviderInput,
    ) -> ProcessModuleResult<Vec<crate::domain::ContextChunk>> {
        let provider_id = input.provider_id.clone();
        let input = serde_json::to_string(&input)
            .map_err(|error| ProcessModuleError::new(error.to_string()))?;
        let response = self.context_provider_json(provider_id, input)?;
        serde_json::from_str(&response).map_err(|error| ProcessModuleError::new(error.to_string()))
    }
}

pub type ContextBuilderModuleHostMut<'a> = dyn ContextBuilderModuleHost + 'a;

pub trait ContextBuilderModule: Send + Sync + 'static {
    fn build_json(
        &self,
        input_json: String,
        host: &mut dyn ContextBuilderModuleHost,
    ) -> ProcessModuleResult<String>;
}

pub type ContextBuilderModuleObject = Box<dyn ContextBuilderModule>;

pub trait HookModuleHost: Send + Sync {
    fn invocation(&self) -> Option<&dyn ModuleInvocation> {
        None
    }

    fn estimate_model_input_json(&self, _request_json: String) -> ProcessModuleResult<String> {
        Ok("null".to_owned())
    }
    fn is_cancelled(&self) -> ProcessModuleResult<bool>;
    fn complete_model_json(&self, _request_json: String) -> ProcessModuleResult<String> {
        Err(ProcessModuleError::new(
            "invocation has no bound model operations",
        ))
    }
    fn execute_tool_json(&self, _call_json: String) -> ProcessModuleResult<String> {
        Err(ProcessModuleError::new(
            "invocation has no bound tool operations",
        ))
    }
}

pub trait HookModule: Send + Sync + 'static {
    fn prime_history(
        &self,
        _page: &crate::contracts::HistoryIndexPage,
    ) -> ProcessModuleResult<bool> {
        Ok(false)
    }

    fn indexes_history(&self) -> bool {
        false
    }

    fn select_history(
        &self,
        _query: &crate::contracts::HistorySelectionQuery,
    ) -> ProcessModuleResult<Option<crate::contracts::HistorySelection>> {
        Ok(None)
    }

    /// A successful context-only projection is recorded in the final model
    /// request. Errors, child operations and full diagnostics keep the trace.
    fn projects_model_context(&self) -> bool {
        false
    }

    fn needs_conversation(&self) -> bool {
        true
    }

    fn invoke(
        &self,
        input: &crate::contracts::HookInput,
        host: &mut dyn HookModuleHost,
    ) -> ProcessModuleResult<crate::contracts::HookResponse> {
        let input = serde_json::to_string(input)
            .map_err(|error| ProcessModuleError::new(error.to_string()))?;
        let response = self.invoke_json(input, host)?;
        serde_json::from_str(&response).map_err(|error| ProcessModuleError::new(error.to_string()))
    }

    fn invoke_json(
        &self,
        input_json: String,
        host: &mut dyn HookModuleHost,
    ) -> ProcessModuleResult<String>;
}
pub type HookModuleObject = Box<dyn HookModule>;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct WorkflowModuleInput {
    pub task: AgentTask,
    #[serde(default)]
    pub history: Vec<CanonicalMessage>,
    #[serde(default)]
    pub config: serde_json::Value,
    pub runtime: crate::contracts::ProcessWorkflowRuntimeInfo,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct WorkflowModuleOutput {
    pub output: AgentOutput,
    #[serde(default)]
    pub new_messages: Vec<CanonicalMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_replacement: Option<Vec<CanonicalMessage>>,
    #[serde(default)]
    pub compactions: Vec<HistoryCompactionReport>,
}

pub trait WorkflowModuleHost: Send + Sync {
    fn invocation(&self) -> Option<&dyn ModuleInvocation> {
        None
    }

    fn checkpoint_history(
        &self,
        checkpoint: &crate::contracts::WorkflowHistoryCheckpoint,
    ) -> ProcessModuleResult<crate::contracts::WorkflowCheckpointAck>;
    fn is_cancelled(&self) -> ProcessModuleResult<bool>;
    fn queued_user_messages(&self) -> ProcessModuleResult<u32>;
    fn build_context(&self, task: &AgentTask) -> ProcessModuleResult<crate::domain::ContextBundle>;
    fn start_model_stream(
        &self,
        request: &crate::model_standard::CanonicalModelRequest,
    ) -> ProcessModuleResult<crate::contracts::WorkflowModelStreamCursor>;
    fn next_model_stream(
        &self,
        cursor: &crate::contracts::WorkflowModelStreamCursor,
    ) -> ProcessModuleResult<crate::contracts::WorkflowModelStreamItem>;

    fn complete_model(
        &self,
        request: &crate::model_standard::CanonicalModelRequest,
    ) -> ProcessModuleResult<crate::model_standard::CanonicalModelResponse>;
    fn prepare_context(
        &self,
        input: &crate::contracts::ContextPreparationInput,
    ) -> ProcessModuleResult<crate::contracts::ContextPreparationResult>;
    fn visible_tools(&self, cwd: &std::path::Path) -> ProcessModuleResult<Vec<ToolSpec>>;
    fn select_tools(
        &self,
        request: &crate::contracts::ToolSelectionRequest,
    ) -> ProcessModuleResult<crate::contracts::ToolSelectionSnapshot>;
    fn execute_tool(
        &self,
        task: &AgentTask,
        call: &crate::domain::ToolCall,
    ) -> ProcessModuleResult<crate::domain::ToolResult>;
    fn emit_event(&self, event: &crate::domain::Event) -> ProcessModuleResult<()>;
    fn execute_tools(
        &self,
        task: &AgentTask,
        calls: &[crate::domain::ToolCall],
    ) -> ProcessModuleResult<Vec<crate::domain::ToolResult>>;
}

pub type WorkflowModuleHostMut<'a> = dyn WorkflowModuleHost + 'a;

pub trait WorkflowModule: Send + Sync + 'static {
    /// The workflow can preserve opaque, host-owned rows in its opening prefix.
    fn supports_history_refs(&self) -> bool {
        false
    }

    fn run(
        &self,
        input: WorkflowModuleInput,
        host: &mut dyn WorkflowModuleHost,
    ) -> Result<WorkflowModuleOutput, crate::contracts::WorkflowFailure>;
}

pub type WorkflowModuleObject = Box<dyn WorkflowModule>;

pub trait ModelModuleHost: Send + Sync {
    fn invocation(&self) -> Option<&dyn ModuleInvocation> {
        None
    }

    fn is_cancelled(&self) -> bool;
    fn emit(&self, event: crate::contracts::ProcessModelEvent) -> ProcessModuleResult<()>;
}

pub trait ModelModule: Send + Sync + 'static {
    fn supports_input_estimate(&self) -> bool {
        false
    }
    fn estimate_input_json(&self, _request_json: String) -> ProcessModuleResult<String> {
        Ok("null".to_owned())
    }
    /// Typed in-process path; the default retains existing JSON implementations.
    fn estimate_input(
        &self,
        request: crate::contracts::ModelInputEstimateRequest,
    ) -> ProcessModuleResult<Option<crate::contracts::ModelInputEstimate>> {
        let json = serde_json::to_string(&request)
            .map_err(|error| ProcessModuleError::new(error.to_string()))?;
        drop(request);
        let response = self.estimate_input_json(json)?;
        serde_json::from_str(&response).map_err(|error| ProcessModuleError::new(error.to_string()))
    }
    fn describe(
        &self,
        model: crate::domain::ModelRef,
    ) -> ProcessModuleResult<crate::contracts::ProcessModelDescriptor>;
    fn catalog(
        &self,
        host: &dyn ModelModuleHost,
    ) -> ProcessModuleResult<Option<crate::contracts::ModelCatalog>>;
    fn quota(
        &self,
        host: &dyn ModelModuleHost,
    ) -> ProcessModuleResult<Option<crate::contracts::ModelQuotaSnapshot>>;
    fn stream(
        &self,
        input: crate::contracts::ProcessModelInput,
        host: &dyn ModelModuleHost,
    ) -> ProcessModuleResult<crate::contracts::ProcessModelOutput>;
}

pub type ModelModuleObject = Box<dyn ModelModule>;

/// Link-time registry used only to assemble one process worker executable.
/// It does not cross the host boundary and grants no runtime capabilities.
pub trait ModuleRegistry {
    /// Opaque config received in the process initialize handshake.
    fn module_config(&self) -> &serde_json::Value;

    fn register_model(
        &mut self,
        module_id: String,
        model: ModelModuleObject,
    ) -> ProcessModuleResult<()>;

    fn register_tool(&mut self, tool: ToolModuleObject) -> ProcessModuleResult<()>;
    fn register_policy(
        &mut self,
        module_id: String,
        policy: PolicyModuleObject,
    ) -> ProcessModuleResult<()>;
    fn register_context_provider(
        &mut self,
        provider_id: String,
        provider: ContextProviderModuleObject,
    ) -> ProcessModuleResult<()>;
    fn register_context(
        &mut self,
        module_id: String,
        builder: ContextBuilderModuleObject,
    ) -> ProcessModuleResult<()>;
    fn register_hook(
        &mut self,
        module_id: String,
        hook: HookModuleObject,
    ) -> ProcessModuleResult<()>;

    fn register_workflow(
        &mut self,
        module_id: String,
        workflow: WorkflowModuleObject,
    ) -> ProcessModuleResult<()>;
}
