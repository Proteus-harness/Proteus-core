//! Historical inspection reads storage without admitting agent execution.
use std::{collections::HashMap, path::PathBuf};

use anyhow::{Result, anyhow};
use proteus_contracts::{
    app_protocol::analysis::*,
    domain::{ExecutionId, TurnId},
    model_standard::CanonicalModelRequest,
};

use super::{
    HttpAppState,
    query::{addressed_param, required_session_query},
    sessions::read_store,
};
use crate::core::{
    JournalEntry, JournalRecord, ModelResponseOutcome, SessionStore, ToolCallRecordPhase,
    TurnSettlementStatus, canonicalize_session_dir_path,
};

pub(super) async fn read(state: &HttpAppState, query: Option<&str>) -> Result<AppSessionAnalysis> {
    let (session_dir, requested) = parse(query)?;
    let (session_dir, opened) = state.resolve_session_read(session_dir).await?;
    // A successful cold Open already selected the generation for this read.
    if opened.is_none()
        && let Some(server) = state.server_for_session_dir(&session_dir).await
    {
        let store = server
            .runtime
            .session_store()
            .cloned()
            .ok_or_else(|| anyhow!("session has no storage"))?;
        // The store keeps its storage service alive during journal replay.
        drop(server);
        return project_from_store(move || Ok(store), requested).await;
    }
    let storage = state.storage_service()?;
    project_from_store(move || read_store(storage, session_dir, opened), requested).await
}

fn parse(query: Option<&str>) -> Result<(PathBuf, Option<TurnId>)> {
    let session_dir = canonicalize_session_dir_path(required_session_query(query)?)?;
    let requested = addressed_param(query, "turn_id", |value| Ok(value.parse::<TurnId>()?))?;
    Ok((session_dir, requested))
}

async fn project_from_store(
    open_store: impl FnOnce() -> Result<SessionStore> + Send + 'static,
    requested: Option<TurnId>,
) -> Result<AppSessionAnalysis> {
    tokio::task::spawn_blocking(move || {
        let store = open_store()?;
        project(store.session_id(), requested, |consume| {
            store.visit_validated_records(consume)
        })
    })
    .await?
}

#[derive(Default)]
struct SelectedRecords {
    records: Vec<Option<JournalRecord>>,
    last_tool_results: HashMap<Option<ExecutionId>, HashMap<String, usize>>,
}

impl SelectedRecords {
    fn push(&mut self, record: JournalRecord) {
        if let JournalEntry::ToolEffectRecorded(tool) | JournalEntry::ToolResultRecorded(tool) =
            &record.entry
        {
            let last = self
                .last_tool_results
                .entry(record.execution_id)
                .or_default();
            let next = self.records.len();
            // Analysis exposes only the last result for a call. Release any
            // superseded raw output before the rest of the journal is decoded.
            if let Some(previous) = last.get_mut(&tool.result.call_id) {
                self.records[*previous] = None;
                *previous = next;
            } else {
                last.insert(tool.result.call_id.clone(), next);
            }
        }
        self.records.push(Some(record));
    }

    fn into_records(self) -> impl Iterator<Item = JournalRecord> {
        self.records.into_iter().flatten()
    }
}

fn project(
    session_id: proteus_contracts::domain::SessionId,
    requested: Option<TurnId>,
    scan: impl FnOnce(&mut dyn FnMut(JournalRecord)) -> Result<()>,
) -> Result<AppSessionAnalysis> {
    let mut selected_id = requested;
    let mut revision = 0;
    let mut selected_records = SelectedRecords::default();
    let mut turns: Vec<AppAnalysisTurn> = Vec::new();
    // Journal validation guarantees one opening and at most one settlement per turn.
    // Only unsettled turns need an index; a requested turn may already have settled.
    let mut unsettled_indices = HashMap::new();
    let mut missing_requested = requested;
    // The scan validates physical EOF before any result is published.
    // Keep only detail records for the requested or latest opened turn.
    scan(&mut |mut record| {
        revision = record.session_seq;
        let Some(turn_id) = record.turn_id else {
            return;
        };
        if requested.is_none() && matches!(record.entry, JournalEntry::TurnOpened(_)) {
            selected_id = Some(turn_id);
            // A previous provisional latest turn can be arbitrarily large.
            selected_records = SelectedRecords::default();
        }
        let selected = Some(turn_id) == selected_id;
        match &mut record.entry {
            // Already validated; analysis never renders these context payloads
            // or history mutations without a visible compaction report.
            JournalEntry::ContextRequestRecorded(_) | JournalEntry::ContextResponseRecorded(_) => {
                return;
            }
            JournalEntry::HistoryMutated(history) => {
                if !selected || history.compaction.is_none() {
                    return;
                }
                // The detail step consumes only the report and revision. Release
                // the validated checkpoint's model history and bindings now.
                history.messages = Vec::new();
                history.tool_results = Vec::new();
            }
            JournalEntry::TurnOpened(opened) => {
                unsettled_indices.insert(turn_id, turns.len());
                if missing_requested == Some(turn_id) {
                    missing_requested = None;
                }
                turns.push(AppAnalysisTurn {
                    turn_id,
                    number: turns.len() + 1,
                    prompt_preview: prompt_preview(&mut opened.task.text, selected),
                    started_at_ms: record.timestamp_ms,
                    finished_at_ms: None,
                    status: AppAnalysisTurnStatus::Unsettled,
                });
            }
            JournalEntry::TurnSettled(settled) => {
                if let Some(index) = unsettled_indices.remove(&turn_id) {
                    turns[index].finished_at_ms = Some(record.timestamp_ms);
                    turns[index].status = match settled.status {
                        TurnSettlementStatus::Success => AppAnalysisTurnStatus::Success,
                        TurnSettlementStatus::Error => AppAnalysisTurnStatus::Error,
                        TurnSettlementStatus::Canceled => AppAnalysisTurnStatus::Canceled,
                        TurnSettlementStatus::Timeout => AppAnalysisTurnStatus::Timeout,
                    };
                }
            }
            _ => {}
        }
        if selected {
            selected_records.push(record);
        }
    })?;
    if missing_requested.is_some() {
        return Err(anyhow!("requested turn does not belong to this session"));
    }
    drop(unsettled_indices);
    let selected = selected_id
        .map(|id| turn_details(selected_records.into_records(), id))
        .transpose()?;
    Ok(AppSessionAnalysis {
        session_id,
        revision,
        turns,
        selected,
    })
}

fn prompt_preview(text: &mut String, selected: bool) -> String {
    const LIMIT: usize = 180;
    // Keep the scalar limit, but copy the original UTF-8 instead of encoding
    // each character into a growing string.
    let end = if text.len() <= LIMIT {
        text.len()
    } else {
        text.char_indices()
            .nth(LIMIT)
            .map_or(text.len(), |(end, _)| end)
    };
    // Other turns lose their records below. Reuse a complete preview without
    // retaining spare capacity or taking text needed by the selected detail.
    if !selected && end == text.len() && end == text.capacity() {
        std::mem::take(text)
    } else {
        text[..end].to_owned()
    }
}

fn turn_details(
    records: impl IntoIterator<Item = JournalRecord>,
    turn_id: TurnId,
) -> Result<AppTurnAnalysis> {
    let mut detail = None;
    let mut steps: Vec<AppAnalysisStep> = Vec::new();
    // Validated journals cannot continue a model exchange after its terminal response.
    let mut pending_models = HashMap::new();
    let mut tools = HashMap::new();
    for record in records {
        let new_step = |data| AppAnalysisStep {
            sequence: record.session_seq,
            execution_id: record.execution_id,
            thread_id: record.thread_id,
            started_at_ms: record.timestamp_ms,
            finished_at_ms: None,
            data,
        };
        let new_model_step = |exchange_id, origin, request| {
            new_step(AppAnalysisStepData::Model {
                exchange_id,
                origin,
                request: Box::new(request),
                response: None,
                failure: None,
                messages: Vec::new(),
            })
        };
        match record.entry {
            JournalEntry::ContextRequestRecorded(_) | JournalEntry::ContextResponseRecorded(_) => {}
            JournalEntry::TurnOpened(opened) => {
                detail = Some(AppTurnAnalysis {
                    turn_id,
                    task: opened.task,
                    module_epoch: opened.module_epoch,
                    config_snapshot: opened.config_snapshot,
                    steps: Vec::new(),
                    output: None,
                    error: None,
                });
            }
            JournalEntry::HookInvoked(mut trace) => {
                trace.input.event =
                    materialize_context_diagnostics(trace.input.event, &mut trace.steps)?;
                let mut step = new_step(AppAnalysisStepData::Hook {
                    trace: Box::new(trace),
                });
                step.finished_at_ms = Some(record.timestamp_ms);
                steps.push(step);
            }
            JournalEntry::ModelRequestRecorded(model) => {
                pending_models.insert(model.exchange_id, steps.len());
                steps.push(new_model_step(
                    model.exchange_id,
                    model.origin,
                    model.request,
                ));
            }
            JournalEntry::ModelRequestSummaryRecorded(model) => {
                // Preserve the analysis wire shape for clients that can read
                // a model step but do not know about summary journal records.
                let request = CanonicalModelRequest::new(model.model, Vec::new())
                    .with_operation(model.operation)
                    .with_limits(model.limits)
                    .with_reasoning(model.reasoning)
                    .with_metadata(serde_json::json!({
                        "proteus/model_request_summary": {
                            "message_count": model.message_count,
                            "tool_count": model.tool_count,
                            "encoded_request_bytes": model.encoded_request_bytes,
                        }
                    }));
                pending_models.insert(model.exchange_id, steps.len());
                steps.push(new_model_step(model.exchange_id, model.origin, request));
            }
            JournalEntry::ModelMessageRecorded(message) => {
                if let Some(&index) = pending_models.get(&message.exchange_id)
                    && let AppAnalysisStepData::Model { messages, .. } = &mut steps[index].data
                {
                    messages.push(message.message);
                }
            }
            JournalEntry::ModelResponseRecorded(model) => {
                if let Some(index) = pending_models.remove(&model.exchange_id) {
                    let step = &mut steps[index];
                    step.finished_at_ms = Some(record.timestamp_ms);
                    if let AppAnalysisStepData::Model {
                        response, failure, ..
                    } = &mut step.data
                    {
                        match model.outcome {
                            ModelResponseOutcome::Response { response: value } => {
                                *response = Some(Box::new(value))
                            }
                            ModelResponseOutcome::Error { failure: value } => {
                                *failure = Some(value)
                            }
                        }
                    }
                }
            }
            JournalEntry::ToolCallRecorded(mut tool) => {
                let key = (record.execution_id, std::mem::take(&mut tool.call.id));
                let index = *tools.entry(key).or_insert_with_key(|(_, call_id)| {
                    // Only the initial step needs another owner for this ID.
                    tool.call.id = call_id.clone();
                    steps.push(new_step(AppAnalysisStepData::Tool {
                        call: tool.call,
                        approval_reason: None,
                        resolution: None,
                        result: None,
                    }));
                    steps.len() - 1
                });
                if let AppAnalysisStepData::Tool {
                    approval_reason,
                    resolution,
                    ..
                } = &mut steps[index].data
                {
                    match tool.phase {
                        ToolCallRecordPhase::Requested { .. } => {}
                        ToolCallRecordPhase::ApprovalRequested { reason } => {
                            *approval_reason = Some(reason)
                        }
                        ToolCallRecordPhase::Resolved { resolution: value } => {
                            *resolution = Some(value)
                        }
                    }
                }
            }
            JournalEntry::ToolEffectRecorded(tool) | JournalEntry::ToolResultRecorded(tool) => {
                let mut recorded_result = tool.result;
                let key = (
                    record.execution_id,
                    std::mem::take(&mut recorded_result.call_id),
                );
                if let Some(&index) = tools.get(&key) {
                    steps[index].finished_at_ms = Some(record.timestamp_ms);
                    if let AppAnalysisStepData::Tool { result, .. } = &mut steps[index].data {
                        recorded_result.call_id = key.1;
                        *result = Some(recorded_result);
                    }
                }
            }
            JournalEntry::HistoryMutated(history) => {
                if let Some(report) = history.compaction {
                    let mut step = new_step(AppAnalysisStepData::Compaction {
                        report,
                        history_revision: history.new_revision,
                    });
                    step.finished_at_ms = Some(record.timestamp_ms);
                    steps.push(step);
                }
            }
            JournalEntry::TurnSettled(settled) => {
                if let Some(detail) = &mut detail {
                    detail.output = settled.output;
                    detail.error = settled.error;
                }
            }
            JournalEntry::SubagentSessionBoundRecorded(_) => {}
        }
    }
    let mut detail = detail.ok_or_else(|| anyhow!("turn has no recorded admission"))?;
    detail.steps = steps;
    Ok(detail)
}

fn materialize_context_diagnostics(
    mut event: crate::contracts::HookEvent,
    steps: &mut [crate::contracts::HookStep],
) -> Result<crate::contracts::HookEvent> {
    use crate::contracts::{HookEvent, HookResponse, HookStepOutcome, apply_hook_response_owned};

    let HookEvent::BeforeContext { output, .. } = &event else {
        return Ok(event);
    };
    if !steps.iter().any(|step| {
        matches!(
            step.outcome,
            HookStepOutcome::Accepted {
                response: HookResponse::ContextPreparationDiagnostics { .. }
            }
        )
    }) {
        return Ok(event);
    }

    // Accepted BeforeContext responses compose only the output. Keep its
    // original value, not a second copy of all input messages and controls.
    let original = output.clone();
    let mut accepted = steps.iter_mut().filter_map(|step| match &mut step.outcome {
        HookStepOutcome::Accepted { response } => Some(response),
        _ => None,
    });
    let last = accepted
        .next_back()
        .expect("an accepted context diagnostic was found");
    for response in accepted {
        event = apply_hook_response_owned(event, response)?;
        if matches!(response, HookResponse::ContextPreparationDiagnostics { .. }) {
            let HookEvent::BeforeContext { output, .. } = &event else {
                unreachable!("validated diagnostics belong to context preparation");
            };
            *response = HookResponse::ContextPreparation {
                output: output.clone(),
            };
        }
    }
    event = apply_hook_response_owned(event, last)?;
    let HookEvent::BeforeContext { output, .. } = &mut event else {
        unreachable!("validated diagnostics belong to context preparation");
    };
    let composed = std::mem::replace(output, original);
    if matches!(last, HookResponse::ContextPreparationDiagnostics { .. }) {
        *last = HookResponse::ContextPreparation { output: composed };
    }
    Ok(event)
}

#[cfg(test)]
mod tests;
