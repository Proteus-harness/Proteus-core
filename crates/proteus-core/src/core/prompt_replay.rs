use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use anyhow::{Context, Result, anyhow, bail};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};

use crate::{
    contracts::Model,
    core::{JournalEntry, ModelResponseOutcome, SessionStore},
    domain::{ExchangeId, ExecutionId, ModelRef, SessionId, ThreadId, ToolSurface, TurnId},
    model_standard::{
        CanonicalModelRequest, CanonicalModelResponse, ContentPart, ModelResponseValidationContext,
        ModelStreamEvent, TokenUsage,
    },
};

pub const PROMPT_REPLAY_REPORT_SCHEMA_VERSION: u32 = 2;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PromptReplayOptions {
    pub exchange_id: Option<ExchangeId>,
    pub allow_hosted_tools: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PromptReplayReport {
    pub schema_version: u32,
    pub source: PromptReplaySource,
    pub recorded_model: ModelRef,
    pub replay_model: ModelRef,
    pub replay_adapter: String,
    pub recorded_outcome: PromptReplayOutcomeSummary,
    pub replay_outcome: PromptReplayOutcomeSummary,
    pub usage: PromptReplayUsage,
    pub text_equal: Option<bool>,
    pub local_tool_calls: PromptReplayCounts,
    pub local_tool_call_names: PromptReplayNames,
    pub hosted_activities: PromptReplayCounts,
    pub citations: PromptReplayCounts,
    pub request_hosted_tools: Vec<String>,
    pub hosted_tools_allowed: bool,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PromptReplaySource {
    pub journal_path: PathBuf,
    pub session_id: SessionId,
    pub execution_id: ExecutionId,
    pub thread_id: Option<ThreadId>,
    pub turn_id: Option<TurnId>,
    pub exchange_id: ExchangeId,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PromptReplayOutcomeSummary {
    pub status: PromptReplayOutcomeStatus,
    pub finish_reason: Option<String>,
    pub error: Option<String>,
    pub text: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PromptReplayOutcomeStatus {
    Response,
    Error,
}

impl PromptReplayOutcomeStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Response => "response",
            Self::Error => "error",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PromptReplayUsage {
    pub recorded: Option<TokenUsage>,
    pub replay: Option<TokenUsage>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PromptReplayCounts {
    pub recorded: usize,
    pub replay: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PromptReplayNames {
    pub recorded: Vec<String>,
    pub replay: Vec<String>,
}

/// Replays one recorded post-shaping request through a raw model adapter.
///
/// The caller must pass the adapter itself rather than `ModelService`: this
/// boundary deliberately skips request shaping, journal recording and runtime
/// delta emission. The returned response is reported only; local tool calls
/// are never executed here.
pub async fn replay_prompt(
    storage: crate::core::StorageService,
    path: impl AsRef<Path>,
    model: Arc<dyn Model>,
    options: PromptReplayOptions,
) -> Result<PromptReplayReport> {
    let session_dir = path.as_ref().to_path_buf();
    let store = SessionStore::open(storage, session_dir.clone()).with_context(|| {
        format!(
            "failed to open canonical session journal at {}",
            session_dir.display()
        )
    })?;
    // Consume the validated projection before waiting on the adapter. Only the
    // selected request goes to the model; the report needs its identity and outcome.
    let (request, exchange) =
        select_exchange(store.load_projection()?.records, options.exchange_id)?;
    let request_hosted_tools = hosted_tool_names(&request);
    if !request_hosted_tools.is_empty() && !options.allow_hosted_tools {
        bail!(
            "model exchange {} includes provider-hosted tools [{}]; prompt replay is disabled by default because the provider may perform external side effects; rerun with --allow-hosted-tools to send the saved canonical request unchanged",
            exchange.exchange_id,
            request_hosted_tools.join(", ")
        );
    }

    let replay_adapter = model.id().into_owned();
    let started = Instant::now();
    let replay_outcome = match invoke_model(model, request).await {
        Ok(response) => ModelResponseOutcome::Response { response },
        Err(error) => ModelResponseOutcome::Error {
            failure: crate::model_standard::ModelFailure::from_error(&error),
        },
    };
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    Ok(build_report(
        store.journal_path(),
        store.session_id(),
        exchange,
        replay_adapter,
        replay_outcome,
        request_hosted_tools,
        options.allow_hosted_tools,
        duration_ms,
    ))
}

struct RecordedExchange {
    exchange_id: ExchangeId,
    execution_id: ExecutionId,
    thread_id: Option<ThreadId>,
    turn_id: Option<TurnId>,
    model: ModelRef,
    outcome: ModelResponseOutcome,
}

struct PendingExchange {
    exchange_id: ExchangeId,
    execution_id: ExecutionId,
    thread_id: Option<ThreadId>,
    turn_id: Option<TurnId>,
    request: CanonicalModelRequest,
}

fn select_exchange(
    records: Vec<crate::core::JournalRecord>,
    requested_id: Option<ExchangeId>,
) -> Result<(CanonicalModelRequest, RecordedExchange)> {
    let mut requests = Vec::new();
    let mut outcomes = HashMap::new();
    for record in records {
        match record.entry {
            JournalEntry::ModelRequestRecorded(recorded) => {
                let execution_id = record.execution_id.ok_or_else(|| {
                    anyhow!(
                        "model exchange {} request is missing execution_id",
                        recorded.exchange_id
                    )
                })?;
                requests.push(PendingExchange {
                    exchange_id: recorded.exchange_id,
                    execution_id,
                    thread_id: record.thread_id,
                    turn_id: record.turn_id,
                    request: recorded.request,
                });
            }
            JournalEntry::ModelResponseRecorded(recorded) => {
                outcomes.insert(recorded.exchange_id, recorded.outcome);
            }
            _ => {}
        }
    }

    if requests.is_empty() {
        bail!("canonical session journal contains no model exchanges");
    }
    let available = || available_exchange_ids(&requests, &outcomes);
    let index = match requested_id {
        Some(exchange_id) => requests
            .iter()
            .position(|exchange| exchange.exchange_id == exchange_id)
            .ok_or_else(|| {
                anyhow!(
                    "model exchange {exchange_id} was not found; available exchange IDs: {}",
                    available()
                )
            })?,
        None if requests.len() == 1 => 0,
        None => bail!(
            "canonical session journal contains multiple model exchanges; pass --exchange-id <id>; available exchange IDs: {}",
            available()
        ),
    };
    let selected = requests.swap_remove(index);
    let outcome = outcomes.remove(&selected.exchange_id).ok_or_else(|| {
        anyhow!(
            "model exchange {} is incomplete: model_request_recorded has no model_response_recorded",
            selected.exchange_id
        )
    })?;

    let exchange = RecordedExchange {
        exchange_id: selected.exchange_id,
        execution_id: selected.execution_id,
        thread_id: selected.thread_id,
        turn_id: selected.turn_id,
        model: selected.request.model.clone(),
        outcome,
    };
    Ok((selected.request, exchange))
}

fn available_exchange_ids(
    requests: &[PendingExchange],
    outcomes: &HashMap<ExchangeId, ModelResponseOutcome>,
) -> String {
    requests
        .iter()
        .map(|exchange| {
            if outcomes.contains_key(&exchange.exchange_id) {
                exchange.exchange_id.to_string()
            } else {
                format!("{} (incomplete)", exchange.exchange_id)
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

async fn invoke_model(
    model: Arc<dyn Model>,
    request: CanonicalModelRequest,
) -> Result<CanonicalModelResponse> {
    let validation = ModelResponseValidationContext::from_request(&request).into_owned();
    let mut stream = model.stream(request).await?;
    while let Some(event) = stream.next().await {
        match event? {
            ModelStreamEvent::Response { response } => {
                validation
                    .validate_response(&response)
                    .map_err(|error| anyhow!("invalid replay model response: {error}"))?;
                return Ok(response);
            }
            ModelStreamEvent::Error { failure } => {
                return Err(anyhow::Error::new(failure));
            }
            _ => {}
        }
    }
    bail!("model stream ended without a complete response")
}

#[allow(clippy::too_many_arguments)]
fn build_report(
    journal_path: PathBuf,
    session_id: SessionId,
    exchange: RecordedExchange,
    replay_adapter: String,
    replay_outcome: ModelResponseOutcome,
    request_hosted_tools: Vec<String>,
    hosted_tools_allowed: bool,
    duration_ms: u64,
) -> PromptReplayReport {
    let recorded_response = response_from_outcome(&exchange.outcome);
    let replay_response = response_from_outcome(&replay_outcome);
    let recorded_text = text_from_outcome(&exchange.outcome);
    let replay_text = text_from_outcome(&replay_outcome);
    let text_equal = recorded_text
        .as_ref()
        .zip(replay_text.as_ref())
        .map(|(recorded, replay)| recorded == replay);
    let local_tool_call_names = PromptReplayNames {
        recorded: local_tool_call_names(recorded_response),
        replay: local_tool_call_names(replay_response),
    };

    PromptReplayReport {
        schema_version: PROMPT_REPLAY_REPORT_SCHEMA_VERSION,
        source: PromptReplaySource {
            journal_path,
            session_id,
            execution_id: exchange.execution_id,
            thread_id: exchange.thread_id,
            turn_id: exchange.turn_id,
            exchange_id: exchange.exchange_id,
        },
        recorded_model: exchange.model.clone(),
        replay_model: exchange.model,
        replay_adapter,
        recorded_outcome: outcome_summary(&exchange.outcome, recorded_text),
        replay_outcome: outcome_summary(&replay_outcome, replay_text),
        usage: PromptReplayUsage {
            recorded: recorded_response.and_then(|response| response.usage.clone()),
            replay: replay_response.and_then(|response| response.usage.clone()),
        },
        text_equal,
        local_tool_calls: PromptReplayCounts {
            recorded: local_tool_call_names.recorded.len(),
            replay: local_tool_call_names.replay.len(),
        },
        local_tool_call_names,
        hosted_activities: PromptReplayCounts {
            recorded: count_parts(recorded_response, is_hosted_activity),
            replay: count_parts(replay_response, is_hosted_activity),
        },
        citations: PromptReplayCounts {
            recorded: count_parts(recorded_response, is_citation),
            replay: count_parts(replay_response, is_citation),
        },
        request_hosted_tools,
        hosted_tools_allowed,
        duration_ms,
    }
}

fn response_from_outcome(outcome: &ModelResponseOutcome) -> Option<&CanonicalModelResponse> {
    match outcome {
        ModelResponseOutcome::Response { response } => Some(response),
        ModelResponseOutcome::Error { .. } => None,
    }
}

fn outcome_summary(
    outcome: &ModelResponseOutcome,
    text: Option<String>,
) -> PromptReplayOutcomeSummary {
    match outcome {
        ModelResponseOutcome::Response { response } => PromptReplayOutcomeSummary {
            status: PromptReplayOutcomeStatus::Response,
            finish_reason: Some(finish_reason_name(&response.finish_reason).to_owned()),
            error: None,
            text,
        },
        ModelResponseOutcome::Error { failure } => PromptReplayOutcomeSummary {
            status: PromptReplayOutcomeStatus::Error,
            finish_reason: None,
            error: Some(failure.message.clone()),
            text: None,
        },
    }
}

fn finish_reason_name(reason: &crate::model_standard::FinishReason) -> &'static str {
    use crate::model_standard::FinishReason;

    match reason {
        FinishReason::Stop => "stop",
        FinishReason::ToolCalls => "tool_calls",
        FinishReason::Length => "length",
        FinishReason::ContentFilter => "content_filter",
        FinishReason::Error => "error",
        FinishReason::Unknown => "unknown",
        _ => "unknown",
    }
}

fn text_from_outcome(outcome: &ModelResponseOutcome) -> Option<String> {
    response_from_outcome(outcome).map(|response| {
        response
            .messages
            .iter()
            .flat_map(|message| message.parts.iter())
            .filter_map(|part| match &part.payload {
                ContentPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>()
    })
}

fn local_tool_call_names(response: Option<&CanonicalModelResponse>) -> Vec<String> {
    response
        .into_iter()
        .flat_map(|response| response.tool_calls.iter())
        .map(|call| call.name.clone())
        .collect()
}

fn count_parts(
    response: Option<&CanonicalModelResponse>,
    predicate: fn(&ContentPart) -> bool,
) -> usize {
    response.map_or(0, |response| {
        response
            .messages
            .iter()
            .flat_map(|message| message.parts.iter())
            .filter(|part| predicate(&part.payload))
            .count()
    })
}

fn is_hosted_activity(part: &ContentPart) -> bool {
    matches!(part, ContentPart::HostedToolActivity { .. })
}

fn is_citation(part: &ContentPart) -> bool {
    matches!(part, ContentPart::Citation { .. })
}

fn hosted_tool_names(request: &CanonicalModelRequest) -> Vec<String> {
    request
        .tools
        .iter()
        .filter(|tool| matches!(tool.surface, ToolSurface::ProviderHosted { .. }))
        .map(|tool| tool.name.clone())
        .collect()
}

#[cfg(test)]
mod tests;
