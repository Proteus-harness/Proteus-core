use std::collections::{HashMap, HashSet};

#[cfg(test)]
use std::borrow::Borrow;

#[cfg(test)]
use crate::core::JournalProjection;

mod source;
pub(crate) use source::{
    journal_transcript_for_startup, journal_transcript_for_view, journal_transcript_from_source,
    journal_transcript_preview,
};

mod append;
pub(crate) use append::{
    journal_transcript_append_committed, journal_transcript_append_from_source,
};

mod timestamps;
use timestamps::TranscriptTimestamps;
mod metrics;
pub(in crate::app_server) use metrics::live_block_metrics;

use crate::{
    core::{
        HistoryMutated, HistoryMutationKind, JournalEntry, JournalRecord, ModelResponseOutcome,
        ToolCallRecordPhase, TurnSettled, TurnSettlementStatus,
    },
    domain::{CallId, PartId, SessionId, ThreadId, ToolCall, ToolCallResolution, TurnId},
    model_standard::{
        CanonicalMessage, CanonicalPart, ContentPart, MessageRole, PartProvenance, PartScope,
    },
};

use super::{
    AppTranscriptMessage, TranscriptRows, append_owned_transcript_tool_result,
    append_transcript_parts,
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

    // Independent borrowed reference for replay tests. Production consumes
    // each hydrated payload once in render_payload.
    #[cfg(test)]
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
                        state
                            .apply_resolution(&tool.call.id, resolution, || tool.call.args.clone());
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
        let (thread, turn) = (record.thread_id, record.turn_id);
        let state = &mut self.state;
        let visibility = &self.visibility;
        match &mut record.entry {
            JournalEntry::HistoryMutated(mutation) => {
                if live_turn_id.is_some() && turn == live_turn_id {
                    return;
                }
                if resets_transcript(mutation) {
                    state.reset();
                }
                let hide_compactor_parts = mutation.mutation != HistoryMutationKind::Append
                    && mutation.compaction.is_some();
                // Drop each hydrated message before rendering the next.
                for mut message in std::mem::take(&mut mutation.messages) {
                    state.append_owned_message(&mut message, hide_compactor_parts);
                }
                state.append_compaction_notice(mutation.compaction.as_ref(), record.timestamp_ms);
            }
            JournalEntry::ModelResponseRecorded(model) => {
                if visibility.displays_model_response(thread, turn, live_turn_id, model.exchange_id)
                    && let ModelResponseOutcome::Response { response } = &mut model.outcome
                {
                    for mut message in std::mem::take(&mut response.messages) {
                        state.append_owned_message(&mut message, false);
                    }
                }
            }
            JournalEntry::ToolCallRecorded(tool)
                if visibility.displays_tool_record(thread, turn, live_turn_id, &tool.call.id) =>
            {
                match &tool.phase {
                    ToolCallRecordPhase::Requested { owner } => state.append_owned_tool_call(
                        &mut tool.call,
                        owner.parent_call_id().map(String::as_str),
                    ),
                    ToolCallRecordPhase::Resolved { resolution } => {
                        state.apply_resolution(&tool.call.id, resolution, || {
                            // This is an owned display record, separate from canonical state.
                            let mut args = std::mem::take(&mut tool.call.args);
                            super::compact_transcript_value(&mut args);
                            args
                        });
                    }
                    ToolCallRecordPhase::ApprovalRequested { .. } => {}
                }
            }
            // A final result always supersedes the fallback effect.
            JournalEntry::ToolEffectRecorded(tool)
                if self.final_results.contains(&tool.result.call_id) => {}
            JournalEntry::ToolEffectRecorded(tool) | JournalEntry::ToolResultRecorded(tool) => {
                let call_id = &tool.result.call_id;
                if visibility.displays_tool_record(thread, turn, live_turn_id, call_id)
                    && state.seen_results.insert(call_id.clone())
                {
                    state.append_owned_tool_result(&mut tool.result);
                }
            }
            JournalEntry::TurnSettled(settled)
                if turn != live_turn_id && visibility.is_root_record(thread, turn) =>
            {
                state.append_turn_failure(settled, record.timestamp_ms);
            }
            _ => {}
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

// Keep a single tool ID inline in the
// outer turn index, and allocate an inner set only after a distinct second ID.
enum TurnToolCalls {
    One(CallId),
    Many(HashSet<CallId>),
}

impl TurnToolCalls {
    fn insert(&mut self, id: CallId) {
        match self {
            Self::One(first) if *first == id => {}
            Self::One(first) => {
                let calls = HashSet::from([std::mem::take(first), id]);
                *self = Self::Many(calls);
            }
            Self::Many(calls) => {
                calls.insert(id);
            }
        }
    }

    fn contains(&self, id: &str) -> bool {
        match self {
            Self::One(first) => first == id,
            Self::Many(calls) => calls.contains(id),
        }
    }
}

#[derive(Default)]
struct TranscriptVisibility {
    root_threads: HashMap<TurnId, ThreadId>,
    display_tool_calls: HashMap<TurnId, TurnToolCalls>,
    visible_model_responses: HashSet<crate::domain::ExchangeId>,
    certified_text_responses: bool,
}

impl TranscriptVisibility {
    fn from_records(records: &[JournalRecord], replay_start: usize) -> Self {
        let mut visibility = Self::default();
        let mut committed_parts = HashSet::new();
        let mut workflow_root_calls = HashSet::new();

        for record in records {
            visibility.observe_root(record);
            if let JournalEntry::HistoryMutated(mutation) = &record.entry {
                for message in &mutation.messages {
                    message.parts.for_each_binding(|id, _, _| {
                        committed_parts.insert(id);
                    });
                }
            }
        }

        for record in records {
            if let JournalEntry::ToolCallRecorded(tool) = &record.entry
                && let ToolCallRecordPhase::Requested { owner } = &tool.phase
                && visibility.is_root_record(record.thread_id, record.turn_id)
            {
                visibility.record_tool_call(
                    record.turn_id.expect("root record has a turn"),
                    tool.call.id.clone(),
                );
                if matches!(owner, crate::contracts::OperationOwner::Workflow) {
                    workflow_root_calls.insert(tool.call.id.clone());
                }
            }
        }

        // Only replayed responses need an eligibility decision. Their part and
        // lifecycle dependencies above still include facts before the frontier.
        for record in &records[replay_start..] {
            if let JournalEntry::ModelResponseRecorded(response) = &record.entry
                && visibility.is_root_record(record.thread_id, record.turn_id)
            {
                visibility.observe_response(response, &committed_parts, &workflow_root_calls);
            }
        }
        visibility
    }

    fn record_tool_call(&mut self, turn: TurnId, id: CallId) {
        use std::collections::hash_map::Entry;
        match self.display_tool_calls.entry(turn) {
            Entry::Vacant(slot) => {
                slot.insert(TurnToolCalls::One(id));
            }
            Entry::Occupied(mut slot) => slot.get_mut().insert(id),
        }
    }

    fn observe_root(&mut self, record: &JournalRecord) {
        if matches!(record.entry, JournalEntry::TurnOpened(_))
            && let Some(turn_id) = record.turn_id
            && let Some(thread_id) = record.thread_id
        {
            self.root_threads.insert(turn_id, thread_id);
        }
    }

    fn is_root_record(&self, thread_id: Option<ThreadId>, turn_id: Option<TurnId>) -> bool {
        turn_id
            .and_then(|turn| self.root_threads.get(&turn))
            .zip(thread_id)
            .is_some_and(|(root, thread)| *root == thread)
    }

    fn observe_response(
        &mut self,
        response: &crate::core::ModelResponseRecorded,
        committed_parts: &HashSet<PartId>,
        workflow_root_calls: &HashSet<CallId>,
    ) {
        let ModelResponseOutcome::Response { response: model } = &response.outcome else {
            return;
        };
        // Visibility needs only a committed part ID, not a decoded payload.
        let committed = model.messages.iter().any(|message| {
            let mut found = false;
            message.parts.for_each_binding(|id, _, _| {
                found = found || committed_parts.contains(&id);
            });
            found
        });
        let executed = model
            .tool_calls
            .iter()
            .any(|call| workflow_root_calls.contains(&call.id));
        if committed || executed {
            self.visible_model_responses.insert(response.exchange_id);
        }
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

#[cfg(test)]
#[test]
fn tool_visibility_promotes_only_distinct_calls_in_the_same_turn() {
    let mut visibility = TranscriptVisibility::default();
    let turn = TurnId::from_u128(1);
    let other = TurnId::from_u128(2);
    let root = ThreadId::from_u128(10);
    let child = ThreadId::from_u128(11);
    visibility.root_threads.insert(turn, root);
    visibility.root_threads.insert(other, root);

    for _ in 0..3 {
        visibility.record_tool_call(turn, "same".into());
    }
    visibility.record_tool_call(other, "other".into());
    assert!(matches!(
        visibility.display_tool_calls[&turn],
        TurnToolCalls::One(_)
    ));
    assert!(visibility.displays_tool_record(Some(root), Some(turn), None, "same"));
    assert!(!visibility.displays_tool_record(Some(root), Some(turn), Some(turn), "same"));
    assert!(!visibility.displays_tool_record(Some(child), Some(turn), None, "same"));
    assert!(!visibility.displays_tool_record(Some(root), Some(other), None, "same"));

    visibility.record_tool_call(turn, "another".into());
    visibility.record_tool_call(turn, "same".into());
    assert!(matches!(
        visibility.display_tool_calls[&turn],
        TurnToolCalls::Many(_)
    ));
    assert!(matches!(
        visibility.display_tool_calls[&other],
        TurnToolCalls::One(_)
    ));
    assert!(visibility.displays_tool_record(Some(root), Some(turn), None, "same"));
    assert!(visibility.displays_tool_record(Some(root), Some(turn), None, "another"));
    assert!(!visibility.displays_tool_record(Some(root), Some(turn), None, "other"));
}

#[cfg(test)]
mod cold_visibility_tests {
    use super::*;
    use crate::{
        core::TurnOpened,
        domain::{
            AgentTask, new_exchange_id, new_record_id, new_session_id, new_thread_id, new_turn_id,
        },
        model_standard::{CanonicalModelResponse, FinishReason, HistoryPages, MessageRole},
    };

    #[test]
    fn visibility_keeps_cold_commit_witnesses_and_responses_unloaded() {
        let mut witness = [CanonicalMessage::text(
            MessageRole::Assistant,
            "x".repeat(3 * 1024 * 1024),
        )];
        let mut reply = witness.clone();
        HistoryPages::default().evict(&mut witness).unwrap();
        HistoryPages::default().evict(&mut reply).unwrap();
        let [message] = witness;
        let [reply] = reply;
        let (witness_parts, reply_parts) = (message.parts.clone(), reply.parts.clone());
        assert!(witness_parts.is_cold() && reply_parts.is_cold());

        let (session, thread, turn, exchange) = (
            new_session_id(),
            new_thread_id(),
            new_turn_id(),
            new_exchange_id(),
        );
        let record = |session_seq, entry| JournalRecord {
            schema_version: 21,
            record_id: new_record_id(),
            session_seq,
            timestamp_ms: 0,
            session_id: session,
            execution_id: None,
            thread_id: Some(thread),
            turn_id: Some(turn),
            entry,
        };
        let records = [
            record(
                1,
                JournalEntry::TurnOpened(TurnOpened {
                    intent: None,
                    task: AgentTask::new("fixture", "/tmp".into()),
                    base_history_revision: 0,
                    module_epoch: 0,
                    config_snapshot: serde_json::json!({}),
                }),
            ),
            record(
                2,
                JournalEntry::ModelResponseRecorded(crate::core::ModelResponseRecorded {
                    exchange_id: exchange,
                    outcome: ModelResponseOutcome::Response {
                        response: CanonicalModelResponse::new(reply, vec![], FinishReason::Stop),
                    },
                }),
            ),
            record(
                3,
                JournalEntry::HistoryMutated(HistoryMutated {
                    previous_revision: 0,
                    new_revision: 1,
                    mutation: HistoryMutationKind::Append,
                    messages: vec![message],
                    compaction: None,
                    tool_results: vec![],
                }),
            ),
        ];
        assert!(
            TranscriptVisibility::from_records(&records, 1).displays_model_response(
                Some(thread),
                Some(turn),
                None,
                exchange
            )
        );
        assert!(
            !TranscriptVisibility::from_records(&records[..2], 1).displays_model_response(
                Some(thread),
                Some(turn),
                None,
                exchange
            )
        );
        assert!(
            witness_parts.is_cold(),
            "committed IDs must not load the body"
        );
        assert!(
            reply_parts.is_cold(),
            "visibility must not render the model response"
        );
    }
}

fn take_requested_tool(
    call: &mut ToolCall,
    parent_call_id: Option<&str>,
) -> super::AppTranscriptTool {
    // The final scan owns this display copy. Visibility and deduplication
    // have already selected it, and the metrics pass does not read its args.
    let mut args = std::mem::take(&mut call.args);
    super::compact_transcript_value(&mut args);
    super::requested_tool(call, parent_call_id, args)
}

fn can_donate_part(part: &CanonicalPart, hide_compactor_parts: bool) -> bool {
    part.scope == PartScope::Conversation
        && !(hide_compactor_parts && part.provenance == PartProvenance::Compactor)
}

fn can_donate_large_text(text: &String) -> bool {
    text.len() >= 16 * 1024 && text.len() == text.capacity() && !text.trim_start().is_empty()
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
        if message.parts.len() > 1 {
            // The final display scan owns both bodies. A reasoning row is
            // projected separately from the answer and needs no second copy.
            let assistant = message.role == MessageRole::Assistant;
            let mut donated = [None, None];
            for (position, part) in message.parts.as_mut_slice().iter_mut().enumerate() {
                if !can_donate_part(part, hide_compactor_parts) {
                    continue;
                }
                let (donor, text) = match &mut part.payload {
                    ContentPart::Text { text } => (&mut donated[0], text),
                    ContentPart::Reasoning { text, .. }
                    | ContentPart::ReasoningSummary { text }
                        if assistant =>
                    {
                        (&mut donated[1], text)
                    }
                    _ => continue,
                };
                if donor.is_none() && can_donate_large_text(text) {
                    *donor = Some((position, std::mem::take(text)));
                    if donated[0].is_some() && donated[1].is_some() {
                        break;
                    }
                }
            }
            self.append_message_donating(message, hide_compactor_parts, donated);
            return;
        }
        if let [part] = message.parts.as_mut_slice()
            && let ContentPart::ToolCall { call } = &mut part.payload
        {
            // Filtering consumes the part identity, not the call identity.
            if self.seen_parts.insert(part.part_id)
                && part.scope == PartScope::Conversation
                && !(hide_compactor_parts && part.provenance == PartProvenance::Compactor)
                && self.seen_calls.insert(call.id.clone())
            {
                let date = self.timestamps.call(&call.id);
                let tool = take_requested_tool(call, None);
                let date = date.or_else(|| self.timestamps.message(message));
                self.transcript.push(super::tool_row(tool, date));
            }
            return;
        }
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
        if message.role == MessageRole::Assistant
            && let [part] = message.parts.as_mut_slice()
            && can_donate_part(part, hide_compactor_parts)
            && let ContentPart::Reasoning { text, .. } | ContentPart::ReasoningSummary { text } =
                &mut part.payload
            && can_donate_large_text(text)
        {
            let thought = std::mem::take(text);
            self.append_message_donating(message, hide_compactor_parts, [None, Some((0, thought))]);
            return;
        }
        if let [part] = message.parts.as_mut_slice()
            && let ContentPart::Text { text } = &mut part.payload
            && !(hide_compactor_parts && part.provenance == PartProvenance::Compactor)
        {
            if let Some(text) = self.take_staged_text_value(part.part_id, part.scope, text) {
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
        if self.seen_parts.insert(part_id) && scope == PartScope::Conversation {
            super::take_visible_text(text)
        } else {
            None
        }
    }

    fn append_message(&mut self, message: &CanonicalMessage, hide_compactor_parts: bool) {
        self.append_message_donating(message, hide_compactor_parts, [None, None]);
    }

    fn append_message_donating(
        &mut self,
        message: &CanonicalMessage,
        hide_compactor_parts: bool,
        mut donated: [Option<(usize, String)>; 2],
    ) {
        // Keep canonical payloads borrowed: duplicate checkpoints and hidden
        // parts must not be copied merely to discard them before rendering.
        let mut parts = message
            .parts
            .iter()
            .enumerate()
            .filter_map(|(position, part)| {
                if !self.seen_parts.insert(part.part_id)
                    || part.scope != PartScope::Conversation
                    || (hide_compactor_parts && part.provenance == PartProvenance::Compactor)
                {
                    return None;
                }
                let visible = match &part.payload {
                    ContentPart::ToolCall { call } => self.seen_calls.insert(call.id.clone()),
                    ContentPart::ToolResult { result } => {
                        self.seen_results.insert(result.call_id.clone())
                    }
                    _ => true,
                };
                visible.then(|| {
                    let owned = donated
                        .iter_mut()
                        .find(|entry| entry.as_ref().is_some_and(|(index, _)| *index == position))
                        .and_then(Option::take)
                        .map(|(_, text)| text);
                    (part, owned)
                })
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

    fn append_owned_tool_call(&mut self, call: &mut ToolCall, parent_call_id: Option<&str>) {
        if self.seen_calls.insert(call.id.clone()) {
            let date = self.timestamps.call(&call.id);
            self.transcript.push(super::tool_row(
                take_requested_tool(call, parent_call_id),
                date,
            ));
        }
    }

    #[cfg(test)]
    fn append_tool_call(&mut self, call: &ToolCall, parent_call_id: Option<&str>) {
        if self.seen_calls.insert(call.id.clone()) {
            self.transcript.push(super::requested_tool_row(
                call,
                parent_call_id,
                self.timestamps.call(&call.id),
            ));
        }
    }

    #[cfg(test)]
    fn append_tool_result(&mut self, result: &crate::domain::ToolResult) {
        super::append_transcript_tool_result(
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
        call_id: &str,
        resolution: &ToolCallResolution,
        effective_args: impl FnOnce() -> serde_json::Value,
    ) {
        let Some(tool) = self.transcript.tool_mut(call_id) else {
            return;
        };
        if resolution.permits_side_effect() {
            tool.effective_args = Some(effective_args());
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
        if let Some(row) = report.and_then(|report| super::compaction_row(report, timestamp_ms)) {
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
        self.transcript.push(super::message_row(
            "system",
            format!("AppServer {status}: {error}"),
            Some(timestamp_ms),
        ));
    }
}

#[cfg(test)]
mod tests;
