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

pub const PROCESS_HOOK_CONTRACT_VERSION: &str = "v1";
pub const HOOK_CONTEXT_PREPARATION_DIAGNOSTICS_FEATURE: &str =
    "hook.context_preparation_diagnostics.v1";
pub const HOOK_SHARED_CONTEXT_MESSAGES_FEATURE: &str = "hook_shared_context_messages_v1";
pub const HOOK_MODEL_INSTRUCTIONS_FEATURE: &str = "hook.model_instructions.v1";
pub const HOOK_REQUEST_PROJECTION_FEATURE: &str = "hook.request_projection.v1";
pub const HOOK_INDEXED_HISTORY_FEATURE: &str = "hook.indexed_history.v1";
pub const HISTORY_REF_KEY: &str = "proteus/history_ref_v1";
pub const HOOK_NO_CONVERSATION_FEATURE: &str = "hook.no_conversation.v1";
pub const PROCESS_HOOK_INVOKE_METHOD: &str = "hook.invoke";

/// A preflight is read-only. The response is scoped to this invocation;
/// ranges index the supplied canonical rows, never a presentation transcript.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistorySelectionQuery {
    pub cwd: PathBuf,
    pub attribution: ExecutionAttribution,
    pub revision: u64,
    pub rows: Vec<HistoryRowIdentity>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HistoryRowIdentity {
    pub id: crate::domain::MessageId,
    pub sha256: String,
}

impl HistoryRowIdentity {
    pub fn from_message(message: &CanonicalMessage) -> Result<Self> {
        use std::fmt::Write;
        let mut sha256 = String::with_capacity(64);
        for byte in crate::model_standard::history_message_sha256(message)? {
            write!(&mut sha256, "{byte:02x}")?;
        }
        Ok(Self {
            id: message.id,
            sha256,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HistorySelection {
    pub revision: u64,
    /// An empty selection asks for one bounded pass to rebuild a cold index.
    /// `None` declines indexing without reading any bodies.
    pub hidden: Vec<std::ops::Range<usize>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryIndexPage {
    pub cwd: PathBuf,
    pub attribution: ExecutionAttribution,
    pub revision: u64,
    pub start: usize,
    pub total: usize,
    pub messages: Vec<CanonicalMessage>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryIndexRequest {
    pub prime_history: HistoryIndexPage,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistorySelectionRequest {
    pub select_history: HistorySelectionQuery,
}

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
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum HookResponse {
    #[serde(deserialize_with = "deserialize_continue")]
    Continue,
    /// The indexed invocation cannot prove the projection (e.g. a live
    /// edit restored a block). Valid only as a side-effect-free retry signal.
    #[serde(deserialize_with = "deserialize_continue")]
    RequireHistory,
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

// A plain unit variant in an internally tagged enum would accept extra fields.
// Keep the public unit variant, but require an empty payload on the wire.
fn deserialize_continue<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<(), D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Empty {}
    Empty::deserialize(deserializer).map(|_| ())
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

/// Diagnostics cannot change messages or mappings. Validate those before
/// mutation so a failed contribution leaves the journal input intact.
pub fn apply_preparation_diagnostics(
    input: &super::ContextPreparationInput,
    output: &mut super::ContextPreparationOutput,
    diagnostics: &super::ContextPreparationDiagnostics,
) -> Result<()> {
    super::validate_context_preparation_output(input, output)?;
    let original_token_estimate = if output.changed {
        output.original_token_estimate.or(input.token_estimate)
    } else {
        diagnostics.original_token_estimate
    };
    output.set_diagnostics(diagnostics);
    output.original_token_estimate = original_token_estimate;
    Ok(())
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
            apply_preparation_diagnostics(input, output, diagnostics)?;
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
    // Cold bodies omitted from a projection are not validation inputs. Index
    // their identities, then compare only the parts that actually survived.
    let mut original_parts = HashMap::new();
    for row in original {
        let mut index = 0;
        row.parts.for_each_binding(|id, _, _| {
            original_parts.insert(id, (&row.parts, index));
            index += 1;
        });
    }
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
        message.parts.with_parts(|parts| -> Result<()> {
            for (position, part) in parts.iter().enumerate() {
                if let Some((parts, index)) = original_parts.get(&part.part_id) {
                    if parts.with_parts(|previous| &previous[*index] != part) {
                        bail!("hook model context changes immutable part {}", part.part_id);
                    }
                } else if let Some((previous, index)) =
                    new_parts.insert(part.part_id, (&message.parts, position))
                {
                    if previous.with_parts(|p| &p[index] != part) {
                        bail!(
                            "hook model context has conflicting part id {}",
                            part.part_id
                        );
                    }
                }
            }
            Ok(())
        })?;
    }
    Ok(())
}

#[async_trait]
pub trait HookHandler: Send + Sync {
    async fn prime_history(
        &self,
        _page: HistoryIndexPage,
        _cancellation: &super::CancellationToken,
    ) -> Result<bool> {
        Ok(false)
    }

    fn indexes_history(&self) -> bool {
        false
    }

    async fn select_history(
        &self,
        _query: HistorySelectionQuery,
        _cancellation: &super::CancellationToken,
    ) -> Result<Option<HistorySelection>> {
        Ok(None)
    }

    /// A preflight may reuse the same query after priming. Implementations
    /// that can serialize a borrowed query need not duplicate its rows.
    async fn select_history_borrowed(
        &self,
        query: &HistorySelectionQuery,
        cancellation: &super::CancellationToken,
    ) -> Result<Option<HistorySelection>> {
        self.select_history(query.clone(), cancellation).await
    }

    /// A successful context-only projection is recorded in the final model
    /// request. Errors, child operations and full diagnostics keep the trace.
    fn projects_model_context(&self) -> bool {
        false
    }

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
    /// Replace only archived rows in the invocation's private workflow input.
    /// The canonical recorder and every durable ACK retain the full sequence.
    async fn project_history(
        &self,
        _attribution: ExecutionAttribution,
        _cwd: &std::path::Path,
        _revision: u64,
        _rows: &mut [CanonicalMessage],
        _interruptions: &[super::WorkflowHistoryInterruption],
    ) -> Result<bool> {
        Ok(false)
    }

    fn project_history_ack(&self, _messages: &mut [CanonicalMessage]) -> Result<()> {
        Ok(())
    }

    fn restore_history(&self, _messages: &mut [CanonicalMessage]) -> Result<()> {
        Ok(())
    }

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
