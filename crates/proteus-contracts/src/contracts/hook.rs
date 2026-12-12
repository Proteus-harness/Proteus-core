//! Ordered, execution-bound contributions at typed runtime boundaries.
use super::{ExecutionAttribution, ModelCallOrigin};
use crate::{
    domain::{AgentOutput, AgentTask, ToolCall, ToolResult, ToolSpec, validate_tool_call_args},
    model_standard::{
        CanonicalMessage, CanonicalModelRequest, InstructionBlock, ModelCapabilities,
    },
};
use anyhow::{Result, bail};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, sync::Arc};

pub const PROCESS_HOOK_CONTRACT_VERSION: &str = "v8";
pub const HOOK_CONTEXT_PREPARATION_DIAGNOSTICS_FEATURE: &str =
    "hook.context_preparation_diagnostics.v1";
pub const HOOK_SHARED_CONTEXT_MESSAGES_FEATURE: &str = "hook_shared_context_messages_v1";
pub const HOOK_MODEL_INSTRUCTIONS_FEATURE: &str = "hook.model_instructions.v1";
pub const HOOK_NO_CONVERSATION_FEATURE: &str = "hook.no_conversation.v1";
pub const PROCESS_HOOK_INVOKE_METHOD: &str = "hook.invoke";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HookInput {
    pub event: HookEvent,
    pub attribution: ExecutionAttribution,
    pub cwd: PathBuf,
    /// Read-only conversation facts. Never changed by a hook response.
    #[serde(deserialize_with = "Option::deserialize")]
    pub conversation: Option<super::ConversationSnapshot>,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "event", rename_all = "snake_case", deny_unknown_fields)]
pub enum HookEvent {
    TurnStarted {
        task: AgentTask,
        history: Vec<CanonicalMessage>,
    },
    BeforeToolSelection {
        input: super::ToolSelectionInput,
        output: super::ToolSelectionOutput,
    },
    BeforeContext {
        input: super::ContextPreparationInput,
        /// Host-owned description of the selected request model; absent for model-free work.
        #[serde(default)]
        model_capabilities: Option<ModelCapabilities>,
        output: super::ContextPreparationOutput,
        #[serde(deserialize_with = "Option::deserialize")]
        target: Option<super::ContextPreparationTarget>,
    },
    BeforeModel {
        origin: ModelCallOrigin,
        request: CanonicalModelRequest,
    },
    BeforeTool {
        call: ToolCall,
        spec: Option<ToolSpec>,
        blocked: Option<String>,
    },
    AfterTool {
        call: ToolCall,
        result: ToolResult,
    },
    BeforeStop {
        task: AgentTask,
        history: Vec<CanonicalMessage>,
        output: AgentOutput,
        attempt: u32,
        continuation: Option<String>,
    },
    TurnSettled {
        status: HookTurnStatus,
        output: Option<AgentOutput>,
        error: Option<String>,
    },
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HookEventKind {
    TurnStarted,
    BeforeToolSelection,
    BeforeContext,
    BeforeModel,
    BeforeTool,
    AfterTool,
    BeforeStop,
    TurnSettled,
}

impl HookEventKind {
    /// An observer failure is recorded but does not stop the remaining notifications.
    pub fn is_notification(self) -> bool {
        match self {
            Self::TurnStarted | Self::TurnSettled => true,
            Self::BeforeToolSelection
            | Self::BeforeContext
            | Self::BeforeModel
            | Self::BeforeTool
            | Self::AfterTool
            | Self::BeforeStop => false,
        }
    }
}

impl HookEvent {
    pub fn kind(&self) -> HookEventKind {
        match self {
            Self::TurnStarted { .. } => HookEventKind::TurnStarted,
            Self::BeforeToolSelection { .. } => HookEventKind::BeforeToolSelection,
            Self::BeforeContext { .. } => HookEventKind::BeforeContext,
            Self::BeforeModel { .. } => HookEventKind::BeforeModel,
            Self::BeforeTool { .. } => HookEventKind::BeforeTool,
            Self::AfterTool { .. } => HookEventKind::AfterTool,
            Self::BeforeStop { .. } => HookEventKind::BeforeStop,
            Self::TurnSettled { .. } => HookEventKind::TurnSettled,
        }
    }
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HookTurnStatus {
    Success,
    Error,
    Canceled,
    Timeout,
}
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum HookResponse {
    Continue,
    ToolSelection {
        output: super::ToolSelectionOutput,
    },
    ContextPreparation {
        output: super::ContextPreparationOutput,
    },
    ContextPreparationDiagnostics {
        diagnostics: super::ContextPreparationDiagnostics,
    },
    ModelInstructions {
        instructions: Vec<InstructionBlock>,
    },
    ModelContext {
        messages: Vec<CanonicalMessage>,
        instructions: Vec<InstructionBlock>,
    },
    ToolArguments {
        args: serde_json::Value,
    },
    ContinueTurn {
        reason: String,
    },
    BlockTool {
        reason: String,
    },
    ToolOutput {
        output: String,
    },
}
impl<'de> Deserialize<'de> for HookResponse {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
        enum Wire {
            Continue {},
            ToolSelection {
                output: super::ToolSelectionOutput,
            },
            ContextPreparation {
                output: super::ContextPreparationOutput,
            },
            ContextPreparationDiagnostics {
                diagnostics: super::ContextPreparationDiagnostics,
            },
            ModelInstructions {
                instructions: Vec<InstructionBlock>,
            },
            ModelContext {
                messages: Vec<CanonicalMessage>,
                instructions: Vec<InstructionBlock>,
            },
            ToolArguments {
                args: serde_json::Value,
            },
            ContinueTurn {
                reason: String,
            },
            BlockTool {
                reason: String,
            },
            ToolOutput {
                output: String,
            },
        }
        Ok(match Wire::deserialize(deserializer)? {
            Wire::Continue {} => Self::Continue,
            Wire::ToolSelection { output } => Self::ToolSelection { output },
            Wire::ContextPreparation { output } => Self::ContextPreparation { output },
            Wire::ContextPreparationDiagnostics { diagnostics } => {
                Self::ContextPreparationDiagnostics { diagnostics }
            }
            Wire::ModelInstructions { instructions } => Self::ModelInstructions { instructions },
            Wire::ModelContext {
                messages,
                instructions,
            } => Self::ModelContext {
                messages,
                instructions,
            },
            Wire::ToolArguments { args } => Self::ToolArguments { args },
            Wire::ContinueTurn { reason } => Self::ContinueTurn { reason },
            Wire::BlockTool { reason } => Self::BlockTool { reason },
            Wire::ToolOutput { output } => Self::ToolOutput { output },
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProcessHookResponse {
    pub result: HookResponse,
}

pub fn apply_hook_response(event: &HookEvent, response: &HookResponse) -> Result<HookEvent> {
    // The previous selection is only a validation boundary. Do not copy its
    // schemas into a scratch event just to replace them with the response.
    if let (
        HookEvent::BeforeToolSelection { input, output },
        HookResponse::ToolSelection { output: candidate },
    ) = (event, response)
    {
        validate_tool_selection(input, output, candidate)?;
        return Ok(HookEvent::BeforeToolSelection {
            input: input.clone(),
            output: candidate.clone(),
        });
    }
    if let (
        HookEvent::BeforeModel { origin, request },
        HookResponse::ModelContext {
            messages,
            instructions,
        },
    ) = (event, response)
    {
        validate_model_context(&request.messages, messages)?;
        // The caller still owns the original event. Copy only the parts of
        // the request that survive this context replacement.
        return Ok(HookEvent::BeforeModel {
            origin: *origin,
            request: CanonicalModelRequest {
                operation: request.operation,
                model: request.model.clone(),
                instructions: instructions.clone(),
                messages: messages.clone(),
                tools: request.tools.clone(),
                tool_choice: request.tool_choice.clone(),
                response_format: request.response_format.clone(),
                sampling: request.sampling.clone(),
                reasoning: request.reasoning.clone(),
                limits: request.limits.clone(),
                cache: request.cache.clone(),
                client_metadata: request.client_metadata.clone(),
                metadata: request.metadata.clone(),
            },
        });
    }
    apply_hook_response_owned(event.clone(), response)
}

fn validate_tool_selection(
    input: &super::ToolSelectionInput,
    current: &super::ToolSelectionOutput,
    candidate: &super::ToolSelectionOutput,
) -> Result<()> {
    candidate.validate_against(&input.candidates)?;
    candidate.validate_against(&current.tools)
}

/// Check a borrowed event without constructing a replacement for the two
/// responses that must also respect the original hook-chain input.
pub fn validate_hook_response(event: &HookEvent, response: &HookResponse) -> Result<()> {
    match (event, response) {
        (
            HookEvent::BeforeToolSelection { input, output },
            HookResponse::ToolSelection { output: candidate },
        ) => validate_tool_selection(input, output, candidate),
        (HookEvent::BeforeModel { request, .. }, HookResponse::ModelContext { messages, .. }) => {
            validate_model_context(&request.messages, messages)
        }
        _ => validate_hook_response_owned(event.clone(), response),
    }
}

/// Apply and validate a response when the input event is already owned.
/// A rejected response consumes the scratch event, never a caller's live state.
pub fn apply_hook_response_owned(event: HookEvent, response: &HookResponse) -> Result<HookEvent> {
    apply_or_validate_hook_response(event, response, true)
}

/// Check a response against a disposable event without returning the composed event.
/// Enforces the same rules as `apply_hook_response_owned`.
pub fn validate_hook_response_owned(event: HookEvent, response: &HookResponse) -> Result<()> {
    apply_or_validate_hook_response(event, response, false).map(drop)
}

fn apply_or_validate_hook_response(
    mut event: HookEvent,
    response: &HookResponse,
    retain_output: bool,
) -> Result<HookEvent> {
    // In validation mode, only copy replacements that are
    // needed for further checks (context composition and tool arguments).
    match (&mut event, response) {
        (_, HookResponse::Continue) => {}
        (
            HookEvent::BeforeToolSelection { input, output },
            HookResponse::ToolSelection { output: candidate },
        ) => {
            validate_tool_selection(input, output, candidate)?;
            if retain_output {
                *output = candidate.clone();
            }
        }
        (
            HookEvent::BeforeContext { input, output, .. },
            HookResponse::ContextPreparation { output: candidate },
        ) => {
            super::context_preparation::compose_outputs_in_place(input, output, candidate)?;
        }
        (
            HookEvent::BeforeContext { input, output, .. },
            HookResponse::ContextPreparationDiagnostics { diagnostics },
        ) => {
            let original_token_estimate = if output.changed {
                output.original_token_estimate.or(input.token_estimate)
            } else {
                diagnostics.original_token_estimate
            };
            output.set_diagnostics(diagnostics);
            output.original_token_estimate = original_token_estimate;
            super::validate_context_preparation_output(input, output)?;
        }
        (
            HookEvent::BeforeModel { request, .. },
            HookResponse::ModelInstructions { instructions },
        ) => {
            if retain_output {
                request.instructions = instructions.clone();
            }
        }
        (
            HookEvent::BeforeModel { request, .. },
            HookResponse::ModelContext {
                messages,
                instructions,
            },
        ) => {
            validate_model_context(&request.messages, messages)?;
            if retain_output {
                request.messages = messages.clone();
                request.instructions = instructions.clone();
            }
        }
        (HookEvent::BeforeTool { call, spec, .. }, HookResponse::ToolArguments { args }) => {
            call.args = args.clone();
            call.raw_arguments = None;
            if let Some(spec) = spec
                && let Some(error) = validate_tool_call_args(call, spec)
            {
                bail!("invalid hook tool arguments: {error}");
            }
        }
        (HookEvent::BeforeStop { continuation, .. }, HookResponse::ContinueTurn { reason })
            if !reason.trim().is_empty() =>
        {
            if retain_output {
                *continuation = Some(reason.clone());
            }
        }
        (HookEvent::BeforeTool { blocked, .. }, HookResponse::BlockTool { reason })
            if !reason.trim().is_empty() =>
        {
            if retain_output {
                *blocked = Some(reason.clone());
            }
        }
        (HookEvent::AfterTool { result, .. }, HookResponse::ToolOutput { output }) => {
            if retain_output {
                result.output = output.clone();
            }
        }
        _ => bail!("hook response is not allowed for this event, or block reason is blank"),
    }
    Ok(event)
}
/// Expand an optional diagnostic update for consumers using the base hook wire shape.
pub fn expand_context_preparation_response(
    event: &HookEvent,
    response: &HookResponse,
) -> Result<HookResponse> {
    if !matches!(response, HookResponse::ContextPreparationDiagnostics { .. }) {
        return Ok(response.clone());
    }
    let HookEvent::BeforeContext { output, .. } = apply_hook_response(event, response)? else {
        unreachable!("validated diagnostic response belongs to context preparation")
    };
    Ok(HookResponse::ContextPreparation { output })
}

fn validate_model_context(
    original: &[CanonicalMessage],
    messages: &[CanonicalMessage],
) -> Result<()> {
    use std::collections::{HashMap, HashSet};
    if messages.is_empty() {
        return Ok(());
    }
    let original_parts = original
        .iter()
        .flat_map(|m| &m.parts)
        .map(|p| (p.part_id, p))
        .collect::<HashMap<_, _>>();
    let mut original_messages = original
        .iter()
        .map(|m| (m.id, Some(m)))
        .collect::<HashMap<_, _>>();
    // Existing message slots double as seen flags. Index only identities
    // introduced by this response separately from the original context.
    let mut new_message_ids = HashSet::new();
    let mut new_parts = HashMap::new();
    for message in messages {
        let previous = match original_messages.get_mut(&message.id).map(Option::take) {
            Some(Some(previous)) => Some(previous),
            None if new_message_ids.insert(message.id) => None,
            _ => bail!("hook model context has duplicate message id {}", message.id),
        };
        if let Some(previous) = previous {
            if message.role != previous.role
                || message.phase != previous.phase
                || message.name != previous.name
                || message.tool_call_id != previous.tool_call_id
                || message.metadata != previous.metadata
            {
                bail!(
                    "hook model context changes existing message identity {}",
                    message.id
                );
            }
        }
        for part in &message.parts {
            if let Some(previous) = original_parts.get(&part.part_id) {
                if *previous != part {
                    bail!("hook model context changes immutable part {}", part.part_id);
                }
            } else if let Some(previous) = new_parts.insert(part.part_id, part) {
                if previous != part {
                    bail!(
                        "hook model context has conflicting part id {}",
                        part.part_id
                    );
                }
            }
        }
    }
    Ok(())
}

#[async_trait]
pub trait HookHandler: Send + Sync {
    fn needs_conversation(&self) -> bool {
        true
    }

    async fn invoke(
        &self,
        input: HookInput,
        host: Arc<dyn super::HookHost>,
    ) -> Result<HookResponse>;
}
#[async_trait]
pub trait ExecutionHooks: Send + Sync {
    fn is_active(&self) -> bool {
        true
    }
    fn is_active_for(&self, _event: HookEventKind) -> bool {
        self.is_active()
    }
    fn needs_conversation(&self, event: HookEventKind) -> bool {
        self.is_active_for(event)
    }
    async fn apply(&self, input: HookInput) -> Result<HookEvent>;
}
#[derive(Debug, Default)]
pub struct NoExecutionHooks;
#[async_trait]
impl ExecutionHooks for NoExecutionHooks {
    fn is_active(&self) -> bool {
        false
    }
    async fn apply(&self, input: HookInput) -> Result<HookEvent> {
        Ok(input.event)
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HookTrace {
    pub owner: super::OperationOwner,
    pub input: HookInput,
    pub steps: Vec<HookStep>,
    pub output: Option<HookEvent>,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct HookStep {
    pub invocation_id: uuid::Uuid,
    pub module_id: String,
    pub outcome: HookStepOutcome,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum HookStepOutcome {
    Accepted {
        response: HookResponse,
    },
    Failed {
        message: String,
        #[serde(deserialize_with = "Option::deserialize")]
        model_failure: Option<crate::model_standard::ModelFailure>,
    },
}

#[cfg(test)]
mod tests;
