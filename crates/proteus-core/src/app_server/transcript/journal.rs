use std::collections::{HashMap, HashSet};

#[cfg(test)]
use std::borrow::Borrow;

#[cfg(test)]
use crate::core::JournalProjection;

mod source;
pub(crate) use source::{
    journal_transcript_for_startup, journal_transcript_from_source, journal_transcript_preview,
};

mod append;
pub(crate) use append::{
    journal_transcript_append_committed, journal_transcript_append_from_source,
};

mod timestamps;
use timestamps::TranscriptTimestamps;
mod metrics;

use crate::{
    core::{
        HistoryMutated, HistoryMutationKind, JournalEntry, JournalRecord, ModelResponseOutcome,
        ToolCallRecordPhase, TurnSettled, TurnSettlementStatus,
    },
    domain::{CallId, PartId, SessionId, ThreadId, ToolCallResolution, TurnId},
    model_standard::{CanonicalMessage, CanonicalPart, ContentPart, PartProvenance, PartScope},
};

use super::{
    AppTranscriptMessage, TranscriptRows, append_delegated_tool_call,
    append_owned_transcript_tool_result, append_transcript_parts, append_transcript_tool_result,
};

/// Строит завершённый web transcript из canonical journal. Active streaming
/// turn проецируется отдельно через in-memory `turn_progress`: здесь records
/// уже являются единственным durable источником фактов.
#[cfg(test)]
pub(crate) fn journal_transcript_messages(
    records: Vec<JournalRecord>,
    live_turn_id: Option<TurnId>,
) -> Vec<AppTranscriptMessage> {
    if live_turn_id.is_none() {
        append::tests::assert_split_equivalence(&records);
    }
    let streamed = source::from_records(&records, live_turn_id).expect("streamed transcript");
    let start = replay_start(&records, live_turn_id);
    let replay = TranscriptReplay::new(&records, start);
    // Facts own their identities/dates. Drop skipped record payloads before the
    // first rendered item, then each consumed record after its rows are built.
    let rows = replay.render(records.into_iter().skip(start), live_turn_id);
    assert_eq!(
        serde_json::to_value(&streamed).unwrap(),
        serde_json::to_value(&rows).unwrap()
    );
    rows
}

fn resets_transcript(mutation: &HistoryMutated) -> bool {
    mutation.mutation == HistoryMutationKind::Replace && mutation.compaction.is_none()
}

/// A visible, non-compaction Replace resets every mutable render/dedup field.
/// Earlier rows cannot survive it, even when later facts reveal old responses.
/// This is only a render frontier: validation, visibility, final results and
/// first-occurrence dates must still cover the entire committed projection.
fn replay_start(records: &[JournalRecord], live_turn_id: Option<TurnId>) -> usize {
    records
        .iter()
        .rposition(|record| {
            !(live_turn_id.is_some() && record.turn_id == live_turn_id)
                && matches!(
                    &record.entry,
                    JournalEntry::HistoryMutated(mutation)
                        if resets_transcript(mutation)
                )
        })
        .unwrap_or(0)
}

#[cfg(test)]
fn replay_transcript(
    projection: &JournalProjection,
    live_turn_id: Option<TurnId>,
    start: usize,
) -> Vec<AppTranscriptMessage> {
    TranscriptReplay::new(&projection.records, start)
        .render(projection.records[start..].iter(), live_turn_id)
}

struct TranscriptReplay<'a> {
    metrics: metrics::TurnUsage<'a>,
    state: TranscriptProjectionState,
    visibility: TranscriptVisibility,
    final_results: HashSet<CallId>,
    subagent_bindings: HashMap<CallId, TranscriptSubagentLink>,
}

struct TranscriptSubagentLink {
    child_thread_id: ThreadId,
    session_id: SessionId,
    session_dir: std::path::PathBuf,
}

impl TranscriptReplay<'_> {
    fn new(records: &[JournalRecord], start: usize) -> Self {
        let visibility = TranscriptVisibility::from_records(records, start);
        let state = TranscriptProjectionState {
            timestamps: TranscriptTimestamps::for_records(records, start),
            ..Default::default()
        };
        let final_results = records
            .iter()
            .filter_map(|record| match &record.entry {
                JournalEntry::ToolResultRecorded(tool) => Some(tool.result.call_id.clone()),
                _ => None,
            })
            .collect::<HashSet<_>>();
        Self {
            metrics: Default::default(),
            state,
            visibility,
            final_results,
            subagent_bindings: records
                .iter()
                .filter_map(|record| match &record.entry {
                    JournalEntry::SubagentSessionBoundRecorded(binding) => Some((
                        binding.source_call_id.clone(),
                        TranscriptSubagentLink {
                            child_thread_id: binding.child_thread_id,
                            session_id: binding.session_id,
                            session_dir: binding.session_dir.clone(),
                        },
                    )),
                    _ => None,
                })
                .collect(),
        }
    }

    #[cfg(test)]
    fn render<R: Borrow<JournalRecord>>(
        self,
        records: impl IntoIterator<Item = R>,
        live_turn_id: Option<TurnId>,
    ) -> Vec<AppTranscriptMessage> {
        let mut replay = self;
        for record in records {
            replay.render_record(record.borrow(), live_turn_id);
        }
        replay.finish()
    }

    fn render_record(&mut self, record: &JournalRecord, live_turn_id: Option<TurnId>) {
        let Self {
            state,
            visibility,
            final_results,
            ..
        } = self;
        // The live turn is owned by the inline event projection until settlement.
        if live_turn_id.is_some() && record.turn_id == live_turn_id {
            return;
        }
        match &record.entry {
            JournalEntry::HistoryMutated(mutation) => {
                if resets_transcript(mutation) {
                    state.reset();
                }
                let hide_compactor_parts = mutation.mutation != HistoryMutationKind::Append
                    && mutation.compaction.is_some();
                for message in &mutation.messages {
                    state.append_message(message, hide_compactor_parts);
                }
                state.append_compaction_notice(mutation.compaction.as_ref(), record.timestamp_ms);
            }
            JournalEntry::ModelResponseRecorded(response)
                if visibility.displays_model_response(
                    record.thread_id,
                    record.turn_id,
                    live_turn_id,
                    response.exchange_id,
                ) =>
            {
                if let ModelResponseOutcome::Response { response } = &response.outcome {
                    for message in &response.messages {
                        state.append_message(message, false);
                    }
                }
            }
            JournalEntry::ToolCallRecorded(tool)
                if visibility.displays_tool_record(
                    record.thread_id,
                    record.turn_id,
                    live_turn_id,
                    &tool.call.id,
                ) =>
            {
                match &tool.phase {
                    ToolCallRecordPhase::Requested { owner } => state
                        .append_tool_call(&tool.call, owner.parent_call_id().map(String::as_str)),
                    ToolCallRecordPhase::Resolved { resolution } => {
                        state.apply_resolution(&tool.call, resolution)
                    }
                    ToolCallRecordPhase::ApprovalRequested { .. } => {}
                }
            }
            JournalEntry::ToolResultRecorded(tool) | JournalEntry::ToolEffectRecorded(tool) => {
                let call_id = &tool.result.call_id;
                let superseded = matches!(record.entry, JournalEntry::ToolEffectRecorded(_))
                    && final_results.contains(call_id);
                if !superseded
                    && visibility.displays_tool_record(
                        record.thread_id,
                        record.turn_id,
                        live_turn_id,
                        call_id,
                    )
                    && state.seen_results.insert(call_id.clone())
                {
                    state.append_tool_result(&tool.result);
                }
            }
            JournalEntry::TurnSettled(settled)
                if record.turn_id != live_turn_id
                    && visibility.is_root_record(record.thread_id, record.turn_id) =>
            {
                state.append_turn_failure(settled, record.timestamp_ms);
            }
            _ => {}
        }
    }

    fn render_final_record(&mut self, record: &mut JournalRecord, live_turn_id: Option<TurnId>) {
        let before = self.state.transcript.rows.len();
        self.render_payload(record, live_turn_id);
        if let Some(turn) = record.turn_id
            && Some(turn) != live_turn_id
            && self.visibility.is_root_record(record.thread_id, Some(turn))
        {
            self.metrics
                .observe(turn, &record.entry, before, &mut self.state.transcript.rows);
        }
    }

    fn render_payload(&mut self, record: &mut JournalRecord, live_turn_id: Option<TurnId>) {
        if let JournalEntry::ToolEffectRecorded(tool) = &mut record.entry {
            // Only the fallback effect, never one superseded by a final result.
            if !self.final_results.contains(&tool.result.call_id) {
                self.render_owned_result(
                    record.thread_id,
                    record.turn_id,
                    live_turn_id,
                    &mut tool.result,
                );
            }
            return;
        }
        if let JournalEntry::HistoryMutated(mutation) = &mut record.entry {
            if live_turn_id.is_some() && record.turn_id == live_turn_id {
                return;
            }
            if resets_transcript(mutation) {
                self.state.reset();
            }
            let hide_compactor_parts =
                mutation.mutation != HistoryMutationKind::Append && mutation.compaction.is_some();
            // These hydrated rows are consumed only by this display scan.
            // Drop the remaining payload of each row before rendering the next.
            for mut message in std::mem::take(&mut mutation.messages) {
                self.state
                    .append_owned_message(&mut message, hide_compactor_parts);
            }
            self.state
                .append_compaction_notice(mutation.compaction.as_ref(), record.timestamp_ms);
            return;
        }
        if let JournalEntry::ModelResponseRecorded(model) = &mut record.entry {
            if self.visibility.displays_model_response(
                record.thread_id,
                record.turn_id,
                live_turn_id,
                model.exchange_id,
            ) && let ModelResponseOutcome::Response { response } = &mut model.outcome
            {
                // Earlier scans already captured visibility and dates. Only
                // this final display pass owns and consumes these messages.
                for mut message in std::mem::take(&mut response.messages) {
                    self.state.append_owned_message(&mut message, false);
                }
            }
            return;
        }
        let JournalEntry::ToolResultRecorded(tool) = &mut record.entry else {
            self.render_record(record, live_turn_id);
            return;
        };
        self.render_owned_result(
            record.thread_id,
            record.turn_id,
            live_turn_id,
            &mut tool.result,
        );
    }

    fn render_owned_result(
        &mut self,
        thread_id: Option<ThreadId>,
        turn_id: Option<TurnId>,
        live_turn_id: Option<TurnId>,
        result: &mut crate::domain::ToolResult,
    ) {
        if self
            .visibility
            .displays_tool_record(thread_id, turn_id, live_turn_id, &result.call_id)
            && self.state.seen_results.insert(result.call_id.clone())
        {
            self.state.append_owned_tool_result(result);
        }
    }

    fn finish(self) -> Vec<AppTranscriptMessage> {
        let (transcript, subagent_bindings) = {
            // Drop journal visibility, timestamps and dedup state before finalizing.
            let mut replay = self;
            (
                std::mem::take(&mut replay.state.transcript),
                replay.subagent_bindings,
            )
        };
        transcript.into_finalized_rows(|tool| {
            let Some(binding) = subagent_bindings.get(&tool.call_id) else {
                return;
            };
            if !tool.metadata.is_object() {
                tool.metadata = serde_json::json!({});
            }
            tool.metadata["tool"] = serde_json::json!(tool.name);
            tool.metadata["child_thread_id"] = serde_json::json!(binding.child_thread_id);
            tool.metadata["subagent_session"] = serde_json::json!({
                "session_id": binding.session_id, "session_dir": binding.session_dir,
            });
        })
    }
}

#[derive(Default)]
struct TranscriptVisibility {
    root_threads: HashMap<TurnId, ThreadId>,
    display_tool_calls: HashMap<TurnId, HashSet<CallId>>,
    visible_model_responses: HashSet<crate::domain::ExchangeId>,
    certified_text_responses: bool,
}

impl TranscriptVisibility {
    fn from_records(records: &[JournalRecord], replay_start: usize) -> Self {
        let mut root_threads = HashMap::new();
        let mut committed_parts = HashSet::new();
        let mut workflow_root_calls = HashSet::new();
        let mut display_tool_calls: HashMap<TurnId, HashSet<CallId>> = HashMap::new();

        for record in records {
            if matches!(record.entry, JournalEntry::TurnOpened(_))
                && let Some(turn_id) = record.turn_id
                && let Some(thread_id) = record.thread_id
            {
                root_threads.insert(turn_id, thread_id);
            }
            if let JournalEntry::HistoryMutated(mutation) = &record.entry {
                for message in &mutation.messages {
                    committed_parts.extend(message.parts.iter().map(|part| part.part_id));
                }
            }
        }

        for record in records {
            if let JournalEntry::ToolCallRecorded(tool) = &record.entry
                && let ToolCallRecordPhase::Requested { owner } = &tool.phase
                && is_root_record(&root_threads, record.thread_id, record.turn_id)
            {
                display_tool_calls
                    .entry(record.turn_id.expect("root record has a turn"))
                    .or_default()
                    .insert(tool.call.id.clone());
                if matches!(owner, crate::contracts::OperationOwner::Workflow) {
                    workflow_root_calls.insert(tool.call.id.clone());
                }
            }
        }

        let mut visible_model_responses = HashSet::new();
        // Only replayed responses need an eligibility decision. Their part and
        // lifecycle dependencies above still include facts before the frontier.
        for record in &records[replay_start..] {
            let JournalEntry::ModelResponseRecorded(response) = &record.entry else {
                continue;
            };
            if !is_root_record(&root_threads, record.thread_id, record.turn_id) {
                continue;
            }
            let ModelResponseOutcome::Response { response: model } = &response.outcome else {
                continue;
            };
            let committed = model
                .messages
                .iter()
                .flat_map(|message| message.parts.iter())
                .any(|part| committed_parts.contains(&part.part_id));
            let executed = model
                .tool_calls
                .iter()
                .any(|call| workflow_root_calls.contains(&call.id));
            if committed || executed {
                visible_model_responses.insert(response.exchange_id);
            }
        }

        Self {
            root_threads,
            display_tool_calls,
            visible_model_responses,
            certified_text_responses: false,
        }
    }

    fn is_root_record(&self, thread_id: Option<ThreadId>, turn_id: Option<TurnId>) -> bool {
        is_root_record(&self.root_threads, thread_id, turn_id)
    }

    fn displays_tool_record(
        &self,
        thread_id: Option<ThreadId>,
        turn_id: Option<TurnId>,
        live_turn_id: Option<TurnId>,
        call_id: &str,
    ) -> bool {
        turn_id != live_turn_id
            && self.is_root_record(thread_id, turn_id)
            && self.displays_tool(turn_id, call_id)
    }

    fn displays_model_response(
        &self,
        thread_id: Option<ThreadId>,
        turn_id: Option<TurnId>,
        live_turn_id: Option<TurnId>,
        exchange_id: crate::domain::ExchangeId,
    ) -> bool {
        turn_id != live_turn_id
            && self.is_root_record(thread_id, turn_id)
            && (self.certified_text_responses
                || self.visible_model_responses.contains(&exchange_id))
    }

    fn displays_tool(&self, turn_id: Option<TurnId>, call_id: &str) -> bool {
        turn_id
            .and_then(|turn| self.display_tool_calls.get(&turn))
            .is_some_and(|calls| calls.contains(call_id))
    }
}

fn is_root_record(
    root_threads: &HashMap<TurnId, ThreadId>,
    thread_id: Option<ThreadId>,
    turn_id: Option<TurnId>,
) -> bool {
    turn_id
        .and_then(|turn_id| root_threads.get(&turn_id))
        .zip(thread_id)
        .is_some_and(|(root_thread_id, thread_id)| *root_thread_id == thread_id)
}

#[derive(Default)]
struct TranscriptProjectionState {
    timestamps: TranscriptTimestamps,
    transcript: TranscriptRows,
    seen_parts: HashSet<PartId>,
    seen_calls: HashSet<CallId>,
    seen_results: HashSet<CallId>,
}

impl TranscriptProjectionState {
    fn reset(&mut self) {
        self.transcript.clear();
        self.seen_parts.clear();
        self.seen_calls.clear();
        self.seen_results.clear();
    }

    // Owned display payloads are separate from canonical state.
    fn append_owned_message(&mut self, message: &mut CanonicalMessage, hide_compactor_parts: bool) {
        if let [part] = message.parts.as_mut_slice()
            && let ContentPart::ToolResult { result } = &mut part.payload
            // Without a call date, keep the borrowed path's message-date fallback.
            && let Some(date) = self.timestamps.call(&result.call_id)
        {
            // Match append_message: a hidden part consumes its identity, not the call ID.
            if self.seen_parts.insert(part.part_id)
                && part.scope == PartScope::Conversation
                && !(hide_compactor_parts && part.provenance == PartProvenance::Compactor)
                && self.seen_results.insert(result.call_id.clone())
            {
                append_owned_transcript_tool_result(&mut self.transcript, result, Some(date));
            }
            return;
        }
        if let [part] = message.parts.as_mut_slice()
            && matches!(part.payload, ContentPart::Text { .. })
            && !(hide_compactor_parts && part.provenance == PartProvenance::Compactor)
        {
            if let Some(text) = self.take_staged_text(part) {
                let timestamp_ms = self.timestamps.message(message);
                self.transcript
                    .push(super::content_row(message, text, timestamp_ms));
            }
        } else {
            self.append_message(message, hide_compactor_parts);
        }
    }

    fn take_staged_text(&mut self, part: &mut CanonicalPart) -> Option<String> {
        let ContentPart::Text { text } = &mut part.payload else {
            return None;
        };
        self.take_staged_text_value(part.part_id, part.scope, text)
    }

    fn take_staged_text_value(
        &mut self,
        part_id: PartId,
        scope: PartScope,
        text: &mut String,
    ) -> Option<String> {
        if !self.seen_parts.insert(part_id)
            || scope != PartScope::Conversation
            || text.trim().is_empty()
        {
            return None;
        }
        // A row can outlive the scan. Do not retain donor spare capacity.
        Some(if text.len() == text.capacity() {
            std::mem::take(text)
        } else {
            text.as_str().to_owned()
        })
    }

    fn append_message(&mut self, message: &CanonicalMessage, hide_compactor_parts: bool) {
        // Keep canonical payloads borrowed: duplicate checkpoints and hidden
        // parts must not be copied merely to discard them before rendering.
        let mut parts = message
            .parts
            .iter()
            .filter(|part| {
                if !self.seen_parts.insert(part.part_id)
                    || part.scope != PartScope::Conversation
                    || (hide_compactor_parts && part.provenance == PartProvenance::Compactor)
                {
                    return false;
                }
                match &part.payload {
                    ContentPart::ToolCall { call } => self.seen_calls.insert(call.id.clone()),
                    ContentPart::ToolResult { result } => {
                        self.seen_results.insert(result.call_id.clone())
                    }
                    _ => true,
                }
            })
            .peekable();
        if parts.peek().is_some() {
            // Hidden and already displayed parts need no date projection.
            let timestamp_ms = self.timestamps.message(message);
            // Late reasoning can insert before existing rows. Assign dates
            // when rows are created, never by index after the insertion.
            append_transcript_parts(&mut self.transcript, message, parts, timestamp_ms, |id| {
                self.timestamps.call(id)
            });
        }
    }

    fn append_tool_call(&mut self, call: &crate::domain::ToolCall, parent_call_id: Option<&str>) {
        if self.seen_calls.insert(call.id.clone()) {
            append_delegated_tool_call(
                &mut self.transcript,
                call,
                self.timestamps.call(&call.id),
                parent_call_id,
            );
        }
    }

    fn append_tool_result(&mut self, result: &crate::domain::ToolResult) {
        append_transcript_tool_result(
            &mut self.transcript,
            result,
            self.timestamps.call(&result.call_id),
        );
    }

    fn append_owned_tool_result(&mut self, result: &mut crate::domain::ToolResult) {
        append_owned_transcript_tool_result(
            &mut self.transcript,
            result,
            self.timestamps.call(&result.call_id),
        );
    }

    fn apply_resolution(
        &mut self,
        call: &crate::domain::ToolCall,
        resolution: &ToolCallResolution,
    ) {
        let Some(tool) = self.transcript.tool_mut(&call.id) else {
            return;
        };
        if resolution.permits_side_effect() {
            tool.effective_args = Some(call.args.clone());
            return;
        }
        let reason = match resolution {
            ToolCallResolution::ApprovalDenied { reason }
            | ToolCallResolution::PolicyDenied { reason }
            | ToolCallResolution::ValidationFailed { reason }
            | ToolCallResolution::Unsupported { reason } => reason.clone(),
            _ => "tool call was not permitted".to_owned(),
        };
        tool.status = "failed".to_owned();
        tool.result = Some(reason);
    }

    fn append_compaction_notice(
        &mut self,
        report: Option<&crate::domain::HistoryCompactionReport>,
        timestamp_ms: i64,
    ) {
        if let Some(row) = report
            .and_then(|report| AppTranscriptMessage::compaction_notice(report, Some(timestamp_ms)))
        {
            self.transcript.push(row);
        }
    }

    fn append_turn_failure(&mut self, settled: &TurnSettled, timestamp_ms: i64) {
        if settled.status == TurnSettlementStatus::Success {
            return;
        }
        // The status word lets clients tell a stop by the user from a failure.
        let (status, fallback) = match settled.status {
            TurnSettlementStatus::Success => return,
            TurnSettlementStatus::Error => ("error", "turn failed"),
            TurnSettlementStatus::Canceled => ("canceled", "turn canceled by client"),
            TurnSettlementStatus::Timeout => ("timeout", "turn timed out"),
        };
        let error = settled
            .error
            .as_deref()
            .map(str::trim)
            .filter(|error| !error.is_empty())
            .unwrap_or(fallback);
        self.transcript.push(AppTranscriptMessage {
            turn_metrics: None,
            timestamp_ms: Some(timestamp_ms),
            images: Vec::new(),
            message_id: None,
            phase: None,
            role: "system".to_owned(),
            text: format!("AppServer {status}: {error}"),
            tool: None,
            subagent: None,
            streaming: false,
        });
    }
}

#[cfg(test)]
mod tests;
