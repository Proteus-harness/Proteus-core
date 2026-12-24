use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use anyhow::{Result, anyhow, bail};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};

use crate::{
    contracts::Model,
    core::{
        JournalEntry, ModelResponseOutcome,
        session_store::{open_canonical_journal, read_canonical_journal},
    },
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
    let (store, (request, exchange)) = if let Some(id) = options.exchange_id {
        let store = open_canonical_journal(storage, path.as_ref())?;
        let exchange =
            select_exchange_from_scan(Some(id), |observe| store.visit_validated_records(observe))?;
        (store, exchange)
    } else {
        let (store, records) = read_canonical_journal(storage, path.as_ref())?;
        let exchange = select_exchange(records, None)?;
        (store, exchange)
    };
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
    request: Option<CanonicalModelRequest>,
    summary_only: bool,
}

fn select_exchange(
    records: Vec<crate::core::JournalRecord>,
    requested_id: Option<ExchangeId>,
) -> Result<(CanonicalModelRequest, RecordedExchange)> {
    select_exchange_from_scan(requested_id, |observe| {
        records.into_iter().for_each(observe);
        Ok(())
    })
}

fn select_exchange_from_scan(
    requested_id: Option<ExchangeId>,
    scan: impl FnOnce(&mut dyn FnMut(crate::core::JournalRecord)) -> Result<()>,
) -> Result<(CanonicalModelRequest, RecordedExchange)> {
    let mut requests = Vec::new();
    let mut outcomes = HashMap::new();
    let mut selection_error = None;
    let retain = |id| requested_id.is_none_or(|selected| id == selected);
    scan(&mut |record| {
        if selection_error.is_some() {
            return;
        }
        let (exchange_id, request) = match record.entry {
            JournalEntry::ModelRequestRecorded(recorded) => {
                (recorded.exchange_id, Some(recorded.request))
            }
            JournalEntry::ModelRequestSummaryRecorded(recorded) => (recorded.exchange_id, None),
            JournalEntry::ModelResponseRecorded(recorded) => {
                // Keep unrelated response IDs for a missing-ID diagnostic,
                // not their potentially large response bodies.
                outcomes.insert(
                    recorded.exchange_id,
                    retain(recorded.exchange_id).then_some(recorded.outcome),
                );
                return;
            }
            _ => return,
        };
        let Some(execution_id) = record.execution_id else {
            selection_error = Some(anyhow!(
                "model exchange {exchange_id} request is missing execution_id"
            ));
            return;
        };
        requests.push(PendingExchange {
            exchange_id,
            execution_id,
            thread_id: record.thread_id,
            turn_id: record.turn_id,
            summary_only: request.is_none(),
            request: request.filter(|_| retain(exchange_id)),
        });
    })?;
    if let Some(error) = selection_error {
        return Err(error);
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
    let request = selected.request.ok_or_else(|| {
        anyhow!(
            "model exchange {} retained only a request summary and cannot be replayed. Enable PROTEUS_MODEL_REQUEST_TRACE=full before recording a new exchange",
            selected.exchange_id
        )
    })?;
    let outcome = outcomes.remove(&selected.exchange_id).flatten().ok_or_else(|| {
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
        model: request.model.clone(),
        outcome,
    };
    Ok((request, exchange))
}

fn available_exchange_ids(
    requests: &[PendingExchange],
    outcomes: &HashMap<ExchangeId, Option<ModelResponseOutcome>>,
) -> String {
    #[repr(u8)]
    enum Availability {
        Complete,
        SummaryOnly,
        Incomplete,
    }
    impl Availability {
        fn suffix(&self) -> &'static str {
            match self {
                Self::Complete => "",
                Self::SummaryOnly => " (summary only)",
                Self::Incomplete => " (incomplete)",
            }
        }
    }

    // Preserve the entire diagnostic and journal order without building
    // one allocated string for every exchange. Keep only a byte per status
    // while sizing the output, so each outcome is looked up just once.
    let mut bytes =
        requests.len() * uuid::fmt::Hyphenated::LENGTH + requests.len().saturating_sub(1) * 2;
    let states: Vec<_> = requests
        .iter()
        .map(|exchange| {
            let state = if exchange.summary_only {
                Availability::SummaryOnly
            } else if outcomes.contains_key(&exchange.exchange_id) {
                Availability::Complete
            } else {
                Availability::Incomplete
            };
            bytes += state.suffix().len();
            state
        })
        .collect();
    let mut output = String::with_capacity(bytes);
    let mut uuid_buffer = uuid::Uuid::encode_buffer();
    for (index, (exchange, state)) in requests.iter().zip(states).enumerate() {
        if index != 0 {
            output.push_str(", ");
        }
        output.push_str(
            exchange
                .exchange_id
                .hyphenated()
                .encode_lower(&mut uuid_buffer),
        );
        output.push_str(state.suffix());
    }
    output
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
    let recorded_parts = reply_parts(recorded_response);
    let replay_parts = reply_parts(replay_response);
    let text_equal = recorded_parts
        .text
        .as_ref()
        .zip(replay_parts.text.as_ref())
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
        recorded_outcome: outcome_summary(&exchange.outcome, recorded_parts.text),
        replay_outcome: outcome_summary(&replay_outcome, replay_parts.text),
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
            recorded: recorded_parts.hosted_activities,
            replay: replay_parts.hosted_activities,
        },
        citations: PromptReplayCounts {
            recorded: recorded_parts.citations,
            replay: replay_parts.citations,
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

#[derive(Default)]
struct ReplyParts {
    text: Option<String>,
    hosted_activities: usize,
    citations: usize,
}

fn reply_parts(response: Option<&CanonicalModelResponse>) -> ReplyParts {
    let mut facts = ReplyParts::default();
    if let Some(response) = response {
        // An empty response has text Some(""), unlike a failed outcome.
        let mut text = String::new();
        for part in response.messages.iter().flat_map(|message| &message.parts) {
            match &part.payload {
                ContentPart::Text { text: chunk } => text.push_str(chunk),
                ContentPart::HostedToolActivity { .. } => facts.hosted_activities += 1,
                ContentPart::Citation { .. } => facts.citations += 1,
                _ => {}
            }
        }
        facts.text = Some(text);
    }
    facts
}

fn local_tool_call_names(response: Option<&CanonicalModelResponse>) -> Vec<String> {
    response
        .into_iter()
        .flat_map(|response| response.tool_calls.iter())
        .map(|call| call.name.clone())
        .collect()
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
