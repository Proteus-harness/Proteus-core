//! Payload-bounded transcript projection over a fixed, already validated prefix.
//!
//! Forward references (late commits, root thread attribution, final tool results)
//! require global facts. Keep only their identities between passes; each hydrated
//! journal payload is dropped before reading the next one. The returned rows are
//! unpublished until every pass succeeds.
use anyhow::Result;
use std::{collections::HashMap, num::NonZeroU64};

use super::super::rows::reserve_text_append_tail;

use crate::{
    contracts::OperationOwner,
    core::{
        CompactTextRow, DisplayRows, JournalEntry, JournalReadSnapshot, JournalRecord,
        ModelResponseOutcome, PendingRows, StagedRenderRecord, StagedTextRow, ToolCallRecordPhase,
    },
    domain::{MessageId, ModelRequestUsage, SubagentSessionBinding, TurnId},
    model_standard::{CanonicalMessage, ContentPart},
};

use super::{
    AppTranscriptMessage, HistoryMutationKind, TranscriptProjectionState, TranscriptReplay,
    TranscriptSubagentLink, TranscriptTimestamps, TranscriptVisibility, resets_transcript,
    timestamps::projected_messages,
};

/// The caller must strictly validate the entire snapshot before invoking this
/// renderer. A reset is only a render frontier, never a validation frontier.
/// Stored projections do not filter a live turn; live replay is separate.
pub(crate) fn journal_transcript_from_source(
    source: &mut JournalReadSnapshot,
    requests: &[ModelRequestUsage],
) -> Result<Vec<AppTranscriptMessage>> {
    render_source(source, None, requests, &[])?.into_full()
}

pub(crate) fn journal_transcript_for_view(
    source: &mut JournalReadSnapshot,
    requests: &[ModelRequestUsage],
    history: &[CanonicalMessage],
) -> Result<PendingRows> {
    render_source(source, None, requests, history)
}

pub(crate) fn journal_transcript_for_startup(
    source: &mut JournalReadSnapshot,
    requests: &[ModelRequestUsage],
    share: &mut dyn FnMut(usize, &mut CompactTextRow),
    history: &[CanonicalMessage],
) -> Result<PendingRows> {
    render_source(source, Some(share), requests, history)
}

fn render_source(
    source: &mut JournalReadSnapshot,
    share: Option<&mut dyn FnMut(usize, &mut CompactTextRow)>,
    requests: &[ModelRequestUsage],
    history: &[CanonicalMessage],
) -> Result<PendingRows> {
    if let Some((root_threads, single_record)) = source.take_staged_causal_roots() {
        let allow_compact = share.is_some();
        if let Some(share) = share
            && requests.is_empty()
            && let Some((count, batches)) = source.staged_text_append_counts()
            && let Some(rows) = collect_text_appends(count, batches, share, |visit| {
                source.scan_display_capturing_prefix(true, visit)
            })?
        {
            return Ok(PendingRows::Memory(DisplayRows::Text(rows)));
        }
        return render_causal(
            &mut |visit| {
                if allow_compact {
                    source.scan_display_capturing_prefix(false, visit)
                } else {
                    source.scan_display(|record| visit(StagedRenderRecord::Journal(record)))
                }
            },
            None,
            single_record,
            allow_compact,
            TranscriptVisibility {
                root_threads,
                certified_text_responses: true,
                ..Default::default()
            },
            requests,
            history,
        );
    }
    transcript_from_passes(
        |pass, visit| match pass {
            ScanPass::Discover => source.scan_display_witnessing_large_tool_results(visit),
            ScanPass::Select => source.scan_display_skipping_witnessed_tool_results(visit),
            ScanPass::Render => source.scan_display(visit),
        },
        None,
        requests,
        true, // render_source receives a validated, immutable journal prefix.
        history,
    )
}

pub(super) fn transcript_from_scan(
    mut scan: impl FnMut(&mut dyn FnMut(JournalRecord) -> Result<()>) -> Result<()>,
    live_turn_id: Option<TurnId>,
    requests: &[ModelRequestUsage],
) -> Result<Vec<AppTranscriptMessage>> {
    transcript_from_passes(|_, visit| scan(visit), live_turn_id, requests, false, &[])?.into_full()
}

enum ScanPass {
    Discover,
    Select,
    Render,
}

fn transcript_from_passes(
    mut scan: impl FnMut(ScanPass, &mut dyn FnMut(JournalRecord) -> Result<()>) -> Result<()>,
    live_turn_id: Option<TurnId>,
    requests: &[ModelRequestUsage],
    validated_prefix: bool,
    history: &[CanonicalMessage],
) -> Result<PendingRows> {
    let mut start = 0;
    let mut causal_history = true;
    let mut visibility = TranscriptVisibility::default();
    let mut last_response_with_parts = None;
    let mut last_response_with_calls = None;
    let mut committed_rows = 0usize;
    let mut workflow_requests = 0usize;
    let mut wanted_parts = None;
    let mut final_results = std::collections::HashSet::new();
    let mut subagent_bindings = std::collections::HashMap::new();
    scan(ScanPass::Discover, &mut |record| {
        if !(live_turn_id.is_some() && record.turn_id == live_turn_id)
            && matches!(
                &record.entry,
                JournalEntry::HistoryMutated(mutation)
                    if resets_transcript(mutation)
            )
        {
            start = record.session_seq;
            // Later responses cannot query IDs from responses discarded by the
            // frontier. History witnesses before the frontier remain relevant.
            wanted_parts = None;
        }
        visibility.observe_root(&record);
        causal_history &= matches!(
            record.entry,
            JournalEntry::HistoryMutated(_)
                | JournalEntry::TurnOpened(_)
                | JournalEntry::TurnSettled(_)
        );
        match record.entry {
            // A hosted card can take its date from a later tool call.
            JournalEntry::HistoryMutated(mutation) => {
                committed_rows = committed_rows.saturating_add(mutation.messages.len());
                if causal_history && start == 0 {
                    causal_history = !mutation
                        .messages
                        .iter()
                        .flat_map(|m| &m.parts)
                        .any(|p| matches!(p.payload, ContentPart::HostedToolActivity { .. }));
                }
            }
            JournalEntry::ModelResponseRecorded(item) => {
                if let ModelResponseOutcome::Response { response } = item.outcome {
                    if response.messages.iter().any(|m| !m.parts.is_empty()) {
                        // Only start a bounded index at the first eligible
                        // response, after a reset of an already wide history.
                        // Otherwise the ordinary index covers the whole suffix.
                        if start != 0
                            && last_response_with_parts.is_none_or(|seq| seq < start)
                            && committed_rows >= 4_096
                        {
                            wanted_parts = Some(std::collections::HashSet::new());
                        }
                        last_response_with_parts = Some(record.session_seq);
                        if wanted_parts.is_some() {
                            collect_replayed_part_ids(&mut wanted_parts, &response.messages);
                        }
                    }
                    if !response.tool_calls.is_empty() {
                        last_response_with_calls = Some(record.session_seq);
                    }
                }
            }
            JournalEntry::SubagentSessionBoundRecorded(SubagentSessionBinding {
                source_call_id,
                child_thread_id,
                session_id,
                session_dir,
            }) => {
                subagent_bindings.insert(
                    source_call_id,
                    TranscriptSubagentLink {
                        child_thread_id,
                        session_id,
                        session_dir,
                    },
                );
            }
            JournalEntry::ToolCallRecorded(tool)
                if matches!(
                    tool.phase,
                    ToolCallRecordPhase::Requested {
                        owner: OperationOwner::Workflow
                    }
                ) =>
            {
                workflow_requests = workflow_requests.saturating_add(1);
            }
            JournalEntry::ToolResultRecorded(tool) => {
                final_results.insert(tool.result.call_id);
            }
            _ => {}
        }
        Ok(())
    })?;

    // Turn opens supply root bindings (already collected); settlements use
    // their own date. Without a reset or hosted card, history dates are causal:
    // collecting them before rendering each record gives the same first journal
    // occurrence as a separate pass, even if the wall clock steps backwards.
    if causal_history && start == 0 {
        let mut replay = TranscriptReplay {
            metrics: super::metrics::TurnUsage::new(requests),
            state: TranscriptProjectionState {
                transcript: super::TranscriptRows::for_projection(history),
                ..Default::default()
            },
            visibility,
            final_results,
            subagent_bindings,
        };
        scan(ScanPass::Render, &mut |mut record| {
            replay.state.timestamps.collect_record::<false>(&record);
            replay.render_final_record(&mut record, live_turn_id);
            Ok(())
        })?;
        return replay.finish_projection();
    }

    // Workflow lifecycle calls, including those before the frontier, can make
    // a replayed model response visible. Nested calls only reveal their own
    // display rows. Timestamp keys only need replayed messages.
    // Only a replayed model response can consume the committed-part index.
    // Its evidence may precede a reset or follow the response itself.
    let need_commits = last_response_with_parts.is_some_and(|seq| seq >= start);
    let need_workflow_calls = last_response_with_calls.is_some_and(|seq| seq >= start);
    // For a thin response suffix, the exact intersection is sufficient.
    // An old witness can still establish a replayed response's visibility.
    let mut wanted_parts = wanted_parts.filter(|_| need_commits);
    let mut committed_parts = std::collections::HashSet::new();
    let mut workflow_root_calls = std::collections::HashSet::new();
    let mut timestamps = TranscriptTimestamps::default();
    // In a mostly textual history, carrying almost all of the commit table
    // into rendering costs memory for very few tool records.
    let minimum_workflow_calls = committed_rows.div_ceil(8);
    let mut inline_dates = validated_prefix
        && start == 0
        && (128..=4_096).contains(&committed_rows)
        && workflow_requests >= minimum_workflow_calls;
    let mut response_ids = std::collections::HashSet::new();
    // This pass does not inspect ToolResultRecorded or ToolEffectRecorded.
    scan(ScanPass::Select, &mut |record| {
        if let JournalEntry::ToolCallRecorded(tool) = record.entry {
            if let ToolCallRecordPhase::Requested { owner } = tool.phase
                && visibility.is_root_record(record.thread_id, record.turn_id)
            {
                if need_workflow_calls && matches!(owner, OperationOwner::Workflow) {
                    workflow_root_calls.insert(tool.call.id.clone());
                }
                visibility.record_tool_call(
                    record.turn_id.expect("root record has a turn"),
                    tool.call.id,
                );
            }
            return Ok(());
        }
        if inline_dates
            && let JournalEntry::ModelResponseRecorded(response) = &record.entry
            && (!response_ids.insert(response.exchange_id) || response_ids.len() > 2_048)
        {
            inline_dates = false;
        }
        let commits = need_commits && matches!(record.entry, JournalEntry::HistoryMutated(_));
        let suffix = record.session_seq >= start;
        if commits || suffix {
            for message in projected_messages(&record.entry) {
                if commits {
                    if let Some(wanted) = &mut wanted_parts {
                        for part in &message.parts {
                            if wanted.remove(&part.part_id) {
                                committed_parts.insert(part.part_id);
                            }
                        }
                    } else {
                        for part in &message.parts {
                            committed_parts.insert(part.part_id);
                        }
                    }
                }
                if suffix {
                    if inline_dates && requires_forward_dates(message) {
                        inline_dates = false;
                    }
                    timestamps.require_message(message);
                }
            }
        }
        Ok(())
    })?;

    drop((wanted_parts, response_ids));

    // Keeping these lookup tables during the display scan avoids one complete
    // typed read. Bound the extra live overlap; larger or unusual histories
    // keep the separate date/visibility pass and drop tables before rendering.
    inline_dates = inline_dates
        && committed_parts.capacity() <= 4_096
        && workflow_root_calls.len() >= minimum_workflow_calls
        && workflow_root_calls.capacity() <= 1_024
        && workflow_root_calls
            .iter()
            .try_fold(32 * 1_024usize, |left, call| {
                left.checked_sub(call.capacity())
            })
            .is_some();
    if !inline_dates {
        // Resolve first occurrences in journal order, including model-message
        // records and retained parts rehosted by replacement or compaction.
        scan(ScanPass::Render, &mut |record| {
            timestamps.collect_record::<true>(&record);
            if record.session_seq >= start
                && visibility.is_root_record(record.thread_id, record.turn_id)
                && let JournalEntry::ModelResponseRecorded(response) = &record.entry
            {
                visibility.observe_response(response, &committed_parts, &workflow_root_calls);
            }
            Ok(())
        })?;
    }
    let inline_visibility = inline_dates.then_some((committed_parts, workflow_root_calls));

    let mut replay = TranscriptReplay {
        metrics: super::metrics::TurnUsage::new(requests),
        state: TranscriptProjectionState {
            transcript: super::TranscriptRows::for_projection(history),
            timestamps,
            ..Default::default()
        },
        visibility,
        final_results,
        subagent_bindings,
    };
    scan(ScanPass::Render, &mut |mut record| {
        let mut observed = false;
        if let Some((committed, workflow_calls)) = &inline_visibility {
            // Every rendered date now belongs to this record or an earlier
            // occurrence. Hosted activities can refer forward and were excluded.
            replay.state.timestamps.collect_record::<true>(&record);
            if replay
                .visibility
                .is_root_record(record.thread_id, record.turn_id)
                && let JournalEntry::ModelResponseRecorded(response) = &record.entry
            {
                replay
                    .visibility
                    .observe_response(response, committed, workflow_calls);
                observed = true;
            }
        }
        if record.session_seq >= start {
            replay.render_final_record(&mut record, live_turn_id);
        }
        if observed {
            // The preceding scan established unique response IDs. This
            // eligibility bit cannot be read by a different record.
            replay.visibility.visible_model_responses.clear();
        }
        Ok(())
    })?;
    drop(inline_visibility);
    replay.finish_projection()
}

fn requires_forward_dates(message: &CanonicalMessage) -> bool {
    // A cold row cannot certify its payload shape without loading it. Tool
    // calls/results below contribute their own binding before rendering.
    message.parts.is_cold()
        || message.parts.iter().any(|part| {
            !matches!(
                part.payload,
                ContentPart::Text { .. }
                    | ContentPart::Reasoning { .. }
                    | ContentPart::ReasoningSummary { .. }
                    | ContentPart::ToolCall { .. }
                    | ContentPart::ToolResult { .. }
                    | ContentPart::Image { .. }
                    | ContentPart::Context { .. }
                    | ContentPart::FileRef { .. }
                    | ContentPart::Patch { .. }
                    | ContentPart::Opaque { .. }
                    | ContentPart::Citation { .. }
            )
        })
}

fn collect_replayed_part_ids(
    wanted: &mut Option<std::collections::HashSet<crate::domain::PartId>>,
    messages: &[CanonicalMessage],
) {
    const MAX_WANTED_PARTS: usize = 64;
    for message in messages {
        let Some(parts) = wanted.as_mut() else {
            return;
        };
        // A dense response history keeps the ordinary committed-part index.
        // This bound is conservative when a response repeats a known ID.
        if message.parts.len() > MAX_WANTED_PARTS - parts.len() {
            *wanted = None;
            return;
        }
        message.parts.for_each_binding(|id, _, _| {
            parts.insert(id);
        });
    }
}

#[cfg(test)]
#[test]
fn part_witness_probe_falls_back_before_exceeding_its_bound() {
    use crate::model_standard::MessageRole;
    let mut exact = Some(std::collections::HashSet::new());
    let messages = (0..64)
        .map(|_| CanonicalMessage::text(MessageRole::Assistant, "stored reply"))
        .collect::<Vec<_>>();
    collect_replayed_part_ids(&mut exact, &messages);
    let set = exact.as_ref().unwrap();
    assert_eq!(set.len(), 64);
    assert!(set.contains(&messages[0].parts[0].part_id));
    let extra = CanonicalMessage::text(MessageRole::Assistant, "next reply");
    collect_replayed_part_ids(&mut exact, std::slice::from_ref(&extra));
    assert!(exact.is_none());
}

pub(super) fn render_causal(
    scan: &mut impl FnMut(&mut dyn FnMut(StagedRenderRecord) -> Result<()>) -> Result<()>,
    live_turn_id: Option<TurnId>,
    single_record: bool,
    allow_compact: bool,
    visibility: TranscriptVisibility,
    requests: &[ModelRequestUsage],
    history: &[CanonicalMessage],
) -> Result<PendingRows> {
    let mut replay = TranscriptReplay {
        metrics: super::metrics::TurnUsage::new(requests),
        state: TranscriptProjectionState {
            transcript: super::TranscriptRows::for_projection(history),
            timestamps: TranscriptTimestamps::staged(single_record),
            ..Default::default()
        },
        visibility,
        final_results: Default::default(),
        subagent_bindings: Default::default(),
    };
    let mut compact = None;
    scan(&mut |input| {
        let mut record = match input {
            StagedRenderRecord::Journal(record) => record,
            StagedRenderRecord::Text(append) => {
                let timestamp_ms = append.timestamp_ms;
                replay
                    .state
                    .timestamps
                    .record_staged_text_append(timestamp_ms);
                let input_rows = append.into_rows();
                let ceiling = input_rows.len();
                let mut rows = Vec::new();
                for StagedTextRow {
                    id,
                    role,
                    phase,
                    part_id,
                    scope,
                    mut text,
                } in input_rows
                {
                    if let Some(text) = replay
                        .state
                        .take_staged_text_value(part_id, scope, &mut text)
                    {
                        reserve_text_append_tail(&mut rows, ceiling);
                        rows.push(CompactTextRow {
                            message_id: id,
                            timestamp_ms,
                            phase,
                            role,
                            text: text.into(),
                        });
                    }
                }
                compact = Some(DisplayRows::Text(rows));
                return Ok(());
            }
        };
        replay.state.timestamps.collect_record::<false>(&record);
        if single_record
            && let JournalEntry::HistoryMutated(mutation) = &mut record.entry
            && mutation.mutation == HistoryMutationKind::Append
        {
            if !(live_turn_id.is_some() && record.turn_id == live_turn_id) {
                if allow_compact
                    && let Some(timestamp_ms) = replay.state.timestamps.certified_text_append_date()
                    && (4_096..=65_536).contains(&mutation.messages.len())
                    && mutation
                        .messages
                        .iter()
                        .all(|message| message.parts.len() == 1)
                {
                    let ceiling = mutation.messages.len();
                    let mut rows = Vec::new();
                    for mut message in std::mem::take(&mut mutation.messages) {
                        if let Some(text) = replay.state.take_staged_text(&mut message.parts[0]) {
                            reserve_text_append_tail(&mut rows, ceiling);
                            rows.push(CompactTextRow {
                                message_id: message.id,
                                timestamp_ms,
                                phase: message.phase,
                                role: message.role,
                                text: text.into(),
                            });
                        }
                    }
                    compact = Some(DisplayRows::Text(rows));
                } else {
                    if replay
                        .state
                        .timestamps
                        .certified_text_append_date()
                        .is_some()
                    {
                        replay
                            .state
                            .transcript
                            .certify_text_append(mutation.messages.len());
                    }
                    // Only the staged record owns these decoded rows. Release each
                    // row's unused parts and metadata as its display output grows.
                    for mut message in std::mem::take(&mut mutation.messages) {
                        replay.state.append_owned_message(&mut message, false);
                    }
                }
            }
        } else {
            replay.render_final_record(&mut record, live_turn_id);
        }
        Ok(())
    })?;
    // A compact row owner is eligible only on a certified one-record scan;
    // an extra or truncated staged record failed before reaching here.
    match compact {
        Some(rows) => Ok(PendingRows::Memory(rows)),
        None => replay.finish_projection(),
    }
}

impl TranscriptReplay<'_> {
    fn finish_projection(mut self) -> Result<PendingRows> {
        let pages = self.state.transcript.take_result_pages();
        PendingRows::stage_tools(self.finish(), pages)
    }
}

fn text_append_len(record: &JournalRecord) -> Option<usize> {
    match &record.entry {
        JournalEntry::HistoryMutated(m)
            if m.mutation == HistoryMutationKind::Append
                && m.compaction.is_none()
                && m.tool_results.is_empty()
                && m.messages.iter().all(|message| {
                    if message.parts.stored_plain_body_bytes().is_some() {
                        // A stored plain body is either text or a tool result.
                        // The binding index distinguishes them without decoding.
                        let mut is_text = true;
                        message.parts.for_each_binding(|_, _, result| is_text &= result.is_none());
                        is_text
                    } else {
                        message.parts.with_parts(|parts| {
                            matches!(parts, [part] if matches!(part.payload, ContentPart::Text { .. }))
                        })
                    }
                }) =>
        {
            Some(m.messages.len())
        }
        _ => None,
    }
}

// Dense staged histories repeat the same sequence/clock pair for every row
// in the source append. Keep only its small index per message. A repeated ID
// (including a mismatched staged file) still uses the exact old ordering.
enum FirstAppendDates {
    PerMessage(HashMap<MessageId, (NonZeroU64, i64)>),
    Grouped {
        dates: HashMap<MessageId, u16>,
        stamps: Vec<(NonZeroU64, i64)>,
    },
}

#[derive(Clone, Copy)]
struct AppendDate {
    record: (NonZeroU64, i64),
    group: u16,
}

struct TextAppends {
    state: TranscriptProjectionState,
    first_dates: Option<FirstAppendDates>,
}

impl TextAppends {
    fn new(multiple: bool) -> Self {
        Self {
            state: TranscriptProjectionState::default(),
            first_dates: multiple.then(|| FirstAppendDates::PerMessage(HashMap::new())),
        }
    }

    // Only for simple appends checked by text_append_len. Remember the first
    // message date even for hidden or evicted rows. take_staged_text marks
    // every part before filtering, so a visible part first occurs here.
    fn append(&mut self, record: JournalRecord, mut push: impl FnMut(CompactTextRow)) {
        let seq = std::num::NonZeroU64::new(record.session_seq)
            .expect("validated journal sequences start at one");
        let JournalEntry::HistoryMutated(mutation) = record.entry else {
            unreachable!()
        };
        let date = self.start_date(seq, record.timestamp_ms, mutation.messages.len());
        for mut message in mutation.messages {
            let date = self.first_date(message.id, date);
            if let Some(text) = self.state.take_staged_text(&mut message.parts[0]) {
                push(CompactTextRow {
                    message_id: message.id,
                    timestamp_ms: date,
                    phase: message.phase,
                    role: message.role,
                    text: text.into(),
                });
            }
        }
    }

    fn admit_append(
        &mut self,
        remaining: &mut Option<usize>,
        count: usize,
        rows: impl FnOnce() -> Option<usize>,
    ) -> bool {
        let Some(before) = *remaining else {
            return false;
        };
        let after = rows().and_then(|rows| before.checked_sub(rows));
        if before == count && after == Some(0) {
            // This one append owns the entire row budget. All its rows
            // share a timestamp, including duplicate or hidden IDs.
            // A later nonempty append still fails the checked row count.
            self.first_dates = None;
        }
        *remaining = after;
        after.is_some()
    }

    fn start_date(&mut self, seq: NonZeroU64, time: i64, rows: usize) -> AppendDate {
        let record = (seq, time);
        let group = if rows != 0
            && let Some(FirstAppendDates::Grouped { stamps, .. }) = &mut self.first_dates
        {
            // The remaining row budget is checked before starting a nonempty
            // append: even a different staged record consumes at least one.
            let index = u16::try_from(stamps.len()).expect("bounded staged text rows");
            stamps.push(record);
            index
        } else {
            0
        };
        AppendDate { record, group }
    }

    fn first_date(&mut self, id: MessageId, date: AppendDate) -> i64 {
        let first = match &mut self.first_dates {
            None => date.record,
            Some(FirstAppendDates::PerMessage(dates)) => *dates.entry(id).or_insert(date.record),
            Some(FirstAppendDates::Grouped { dates, stamps }) => {
                use std::collections::hash_map::Entry;
                match dates.entry(id) {
                    Entry::Vacant(slot) => {
                        slot.insert(date.group);
                        date.record
                    }
                    Entry::Occupied(slot) => stamps[usize::from(*slot.get())],
                }
            }
        };
        if first.0 <= date.record.0 {
            first.1
        } else {
            date.record.1
        }
    }
}

// The writer's row count is only a hint. Validate the actual records through
// physical EOF and retry normal causal replay if the shape changed.
fn collect_text_appends(
    count: usize,
    batches: usize,
    share: &mut dyn FnMut(usize, &mut CompactTextRow),
    scan: impl FnOnce(&mut dyn FnMut(StagedRenderRecord) -> Result<()>) -> Result<()>,
) -> Result<Option<Vec<CompactTextRow>>> {
    let mut remaining = Some(count);
    let mut appends = TextAppends::new(true);
    if (4_096..=usize::from(u16::MAX) + 1).contains(&count) && batches <= 64 {
        appends.first_dates = Some(FirstAppendDates::Grouped {
            dates: HashMap::new(),
            stamps: Vec::with_capacity(batches),
        });
    }
    let mut rows = Vec::new();
    scan(&mut |input| {
        let mut push = |mut row| {
            share(rows.len(), &mut row);
            reserve_text_append_tail(&mut rows, count);
            rows.push(row);
        };
        match input {
            StagedRenderRecord::Journal(record) => {
                if appends.admit_append(&mut remaining, count, || text_append_len(&record)) {
                    appends.append(record, push);
                }
            }
            StagedRenderRecord::Text(append) => {
                let seq = append.session_seq;
                let timestamp_ms = append.timestamp_ms;
                let input = append.into_rows();
                if appends.admit_append(&mut remaining, count, || Some(input.len())) {
                    let date = appends.start_date(seq, timestamp_ms, input.len());
                    for StagedTextRow {
                        id,
                        role,
                        phase,
                        part_id,
                        scope,
                        mut text,
                    } in input
                    {
                        let date = appends.first_date(id, date);
                        if let Some(text) = appends
                            .state
                            .take_staged_text_value(part_id, scope, &mut text)
                        {
                            push(CompactTextRow {
                                message_id: id,
                                timestamp_ms: date,
                                phase,
                                role,
                                text: text.into(),
                            });
                        }
                    }
                }
            }
        }
        Ok(())
    })?;
    Ok((remaining == Some(0)).then_some(rows))
}

/// Display only. The bounded storage tail does not establish a history cursor.
pub(crate) fn journal_transcript_preview(records: Vec<JournalRecord>) -> Vec<AppTranscriptMessage> {
    use crate::core::session_read_cache::TranscriptWindow;
    use proteus_contracts::app_protocol::{HISTORY_PAGE_ROWS, MAX_HISTORY_PAGE_ROWS};

    // Reuse an extra page already returned by ReadDisplayTail. No new read,
    // and no guessed cursor: verification still replaces this entire window.
    let bounded = |rows: Vec<AppTranscriptMessage>| {
        let window = TranscriptWindow::startup(MAX_HISTORY_PAGE_ROWS);
        let mut range = window.range(rows.len()).expect("suffix is always in range");
        window.bound_live_tail(&rows, &mut range);
        if range.start == 0 && rows.capacity() <= MAX_HISTORY_PAGE_ROWS {
            return rows;
        }
        let mut tail = Vec::with_capacity(range.len());
        tail.extend(rows.into_iter().skip(range.start));
        tail
    };
    // A pure text append can only add rows. No later tool, reasoning,
    // citation or reset can change an earlier row. Check the whole shape
    // before consuming anything: mixed tails still need the full replay.
    // For small batches the extra queue can cost more than the rows it saves.
    // Count across physical records: ordinary saves can divide a large
    // display tail into many small appends. Only certify parts once the
    // cheap record lengths show that bounded rendering can save rows.
    let mut candidates = 0usize;
    let long_text_appends = records.iter().any(|record| {
        if let JournalEntry::HistoryMutated(mutation) = &record.entry {
            candidates = candidates.saturating_add(mutation.messages.len());
        }
        candidates >= 2 * HISTORY_PAGE_ROWS
    }) && records
        .iter()
        .all(|record| text_append_len(record).is_some());
    if long_text_appends {
        let mut appends = TextAppends::new(records.len() > 1);
        let mut tail = std::collections::VecDeque::new();
        for record in records {
            appends.append(record, |row| {
                if tail.len() == MAX_HISTORY_PAGE_ROWS {
                    tail.pop_front();
                }
                tail.push_back(row);
            });
        }
        return bounded(tail.into_iter().map(CompactTextRow::into_full).collect());
    }
    // ReadDisplayTail already checked record kinds and sequence. Unlike a
    // streamed journal, this bounded tail is resident: borrow it for dates
    // and visibility, then consume the payloads once on the final pass.
    let start = super::replay_start(&records, None);
    let mut replay = TranscriptReplay::new(&records, start);
    let mut checkpoint_prompts = 0;
    for (index, mut record) in records.into_iter().enumerate().skip(start) {
        replay.render_final_record(&mut record, None);
        // A bounded read stops at a full checkpoint. It contains model
        // memory, not a transcript: previous replies can be absent, and the
        // checkpoint clock says nothing about the age of retained prompts.
        if index == 0
            && let JournalEntry::HistoryMutated(change) = &record.entry
            && change.previous_revision != 0
            && change.mutation.is_full_history()
            && !resets_transcript(change)
        {
            let rows = &mut replay.state.transcript.rows;
            let notice = change
                .compaction
                .as_ref()
                .is_some_and(|report| report.changed);
            for row in rows.iter_mut().rev().skip(usize::from(notice)) {
                row.timestamp_ms = None;
                checkpoint_prompts += usize::from(row.role == "user");
            }
        }
    }
    // Keep deduplication and call bindings intact until replay ends. Late
    // reasoning may move the last prompt, so locate it in the final rows.
    let mut rows = replay.finish();
    if checkpoint_prompts > 0
        && let Some((first, _)) = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.role == "user")
            .nth(checkpoint_prompts - 1)
    {
        rows.drain(..first);
    }
    bounded(rows)
}

#[cfg(test)]
pub(super) fn from_records(
    records: &[JournalRecord],
    live_turn_id: Option<TurnId>,
) -> Result<Vec<AppTranscriptMessage>> {
    transcript_from_scan(
        |visit| {
            for record in records {
                if crate::core::is_display_kind(record.entry.kind()) {
                    visit(record.clone())?;
                }
            }
            Ok(())
        },
        live_turn_id,
        &[],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        core::{HistoryMutated, JOURNAL_SCHEMA_VERSION},
        domain::{new_record_id, new_session_id},
        model_standard::{CanonicalMessage, MessageRole},
    };

    mod staged_text;

    fn history(kind: HistoryMutationKind, messages: Vec<CanonicalMessage>) -> JournalRecord {
        JournalRecord {
            schema_version: JOURNAL_SCHEMA_VERSION,
            record_id: new_record_id(),
            session_seq: 1,
            timestamp_ms: 42,
            session_id: new_session_id(),
            execution_id: None,
            thread_id: None,
            turn_id: None,
            entry: JournalEntry::HistoryMutated(HistoryMutated {
                previous_revision: 0,
                new_revision: 1,
                mutation: kind,
                messages,
                compaction: None,
                tool_results: vec![],
            }),
        }
    }

    #[test]
    fn hosted_activity_keeps_the_date_of_a_later_call() {
        use crate::{
            core::{ToolCallRecorded, TurnOpened},
            domain::{
                AgentTask, HostedToolActivity, HostedToolStatus, ToolCall, WebSearchAction,
                new_thread_id, new_turn_id,
            },
        };

        let mut messages = (0..128)
            .map(|_| CanonicalMessage::text(MessageRole::User, "previous row"))
            .collect::<Vec<_>>();
        messages.push(CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::HostedToolActivity {
                activity: HostedToolActivity::WebSearch {
                    id: "later-search".into(),
                    status: HostedToolStatus::Completed,
                    action: WebSearchAction::Search {
                        queries: vec!["notes".into()],
                        sources: vec![],
                    },
                },
            }],
        ));
        let mut first = history(HistoryMutationKind::Append, messages);
        first.session_seq = 2;
        first.thread_id = Some(new_thread_id());
        first.turn_id = Some(new_turn_id());
        let opened = JournalRecord {
            record_id: new_record_id(),
            session_seq: 1,
            entry: JournalEntry::TurnOpened(TurnOpened {
                task: AgentTask::new("notes", ".".into()),
                intent: None,
                base_history_revision: 0,
                module_epoch: 1,
                config_snapshot: serde_json::Value::Null,
            }),
            ..first.clone()
        };
        let call = |seq, id: String| JournalRecord {
            record_id: new_record_id(),
            session_seq: seq,
            timestamp_ms: 81,
            entry: JournalEntry::ToolCallRecorded(ToolCallRecorded {
                call: ToolCall::new(id, "search", serde_json::json!({})),
                phase: ToolCallRecordPhase::Requested {
                    owner: OperationOwner::Workflow,
                },
            }),
            ..first.clone()
        };
        let mut records = vec![opened, first.clone(), call(3, "later-search".into())];
        records.extend((4..21).map(|seq| call(seq, format!("ordinary-{seq}"))));
        let mut passes = 0;
        let rows = transcript_from_passes(
            |_, visit| {
                passes += 1;
                for record in &records {
                    visit(record.clone())?;
                }
                Ok(())
            },
            None,
            &[],
            true,
            &[],
        )
        .unwrap()
        .into_full()
        .unwrap();
        assert_eq!(passes, 4, "forward dates require the separate pass");
        let hosted = rows
            .iter()
            .find(|row| {
                row.tool
                    .as_ref()
                    .is_some_and(|tool| tool.call_id == "later-search")
            })
            .unwrap();
        assert_eq!(hosted.timestamp_ms, Some(81));
    }

    #[test]
    fn preview_moves_owned_text_but_retains_only_a_bounded_window() {
        let mut messages: Vec<_> = (0..100)
            .map(|n| CanonicalMessage::text(MessageRole::User, n.to_string()))
            .collect();
        let payload = "x".repeat(4_096);
        let original = payload.as_ptr();
        messages.push(CanonicalMessage::text(MessageRole::Assistant, payload));
        let rows = journal_transcript_preview(vec![history(HistoryMutationKind::Append, messages)]);
        assert_eq!(rows.len(), 100);
        assert_eq!(rows[0].text, "1");
        assert_eq!(rows[99].text.as_ptr(), original);
    }

    #[test]
    fn preview_caps_bytes_including_escaped_text_and_never_skips_a_row() {
        let messages = [
            "old".to_owned(),
            "\\".repeat(2 * 1024 * 1024),
            "latest".to_owned(),
        ]
        .into_iter()
        .map(|text| CanonicalMessage::text(MessageRole::User, text))
        .collect();
        let rows = journal_transcript_preview(vec![history(HistoryMutationKind::Append, messages)]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].text, "latest");
    }

    #[test]
    fn text_preview_keeps_first_dates_and_hidden_part_ids_across_eviction() {
        let mut hidden = CanonicalMessage::text(MessageRole::User, "hidden");
        hidden.parts[0].scope = crate::model_standard::PartScope::Trace;
        let mut duplicate = hidden.clone();
        duplicate.parts[0].scope = crate::model_standard::PartScope::Conversation;
        let mut latest = CanonicalMessage::text(MessageRole::Assistant, "last");
        latest.id = hidden.id;
        let messages = std::iter::once(hidden)
            .chain((0..110).map(|n| CanonicalMessage::text(MessageRole::User, n.to_string())))
            .collect();
        let first = history(HistoryMutationKind::Append, messages);
        let mut second = history(HistoryMutationKind::Append, vec![duplicate, latest]);
        second.session_id = first.session_id;
        second.session_seq = 2;
        second.timestamp_ms = 1;
        let rows = journal_transcript_preview(vec![first, second]);
        assert_eq!(rows.len(), 100);
        assert_eq!(rows[0].text, "11");
        assert_eq!(rows[98].text, "109");
        assert_eq!(rows[99].text, "last");
        assert_eq!(rows[99].timestamp_ms, Some(42));
    }

    #[test]
    fn resume_preview_does_not_replay_compacted_prompts_as_new_messages() {
        // The tail reader stops at the last complete model checkpoint. After
        // compaction it can hold old prompts but none of their replies.
        let mut messages: Vec<_> = (0..270)
            .map(|n| CanonicalMessage::text(MessageRole::User, n.to_string()))
            .collect();
        messages.push(CanonicalMessage::text(MessageRole::Assistant, "answer"));
        let mut base = history(HistoryMutationKind::Checkpoint, messages);
        base.session_seq = 500;
        let JournalEntry::HistoryMutated(change) = &mut base.entry else {
            unreachable!()
        };
        change.previous_revision = 400;
        change.new_revision = 401;
        let mut later = history(
            HistoryMutationKind::Append,
            vec![CanonicalMessage::text(MessageRole::User, "next")],
        );
        later.session_id = base.session_id;
        later.session_seq = 501;
        later.timestamp_ms = 99;
        let rows = journal_transcript_preview(vec![base, later]);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].text, "269");
        assert_eq!(rows[1].text, "answer");
        assert_eq!(rows[2].text, "next");
        assert_eq!(rows[0].timestamp_ms, None);
        assert_eq!(rows[1].timestamp_ms, None);
        assert_eq!(rows[2].timestamp_ms, Some(99));
    }

    #[test]
    fn resume_preview_dates_the_compaction_notice_but_not_the_rehosted_prompt() {
        let messages = ["old", "latest"].map(|m| CanonicalMessage::text(MessageRole::User, m));
        let mut base = history(HistoryMutationKind::Replace, messages.into());
        let JournalEntry::HistoryMutated(change) = &mut base.entry else {
            unreachable!()
        };
        change.previous_revision = 1;
        change.new_revision = 2;
        let mut report = crate::domain::HistoryCompactionReport::unchanged(2, None);
        report.changed = true;
        change.compaction = Some(report);
        let rows = journal_transcript_preview(vec![base]);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].text, "latest");
        assert_eq!(rows[0].timestamp_ms, None);
        assert_eq!(rows[1].role, "system");
        assert_eq!(rows[1].timestamp_ms, Some(42));
    }

    #[test]
    fn preview_of_many_small_appends_matches_full_display() {
        let session = new_session_id();
        let mut records: Vec<_> = (0..32)
            .map(|batch| {
                let messages = (0..8)
                    .map(|row| {
                        CanonicalMessage::text(
                            if row % 2 == 0 {
                                MessageRole::User
                            } else {
                                MessageRole::Assistant
                            },
                            format!("{batch}:{row}"),
                        )
                    })
                    .collect();
                let mut record = history(HistoryMutationKind::Append, messages);
                record.session_id = session;
                record.session_seq = batch + 1;
                record.timestamp_ms = 1000 - batch as i64;
                let JournalEntry::HistoryMutated(mutation) = &mut record.entry else {
                    unreachable!()
                };
                mutation.previous_revision = batch;
                mutation.new_revision = batch + 1;
                record
            })
            .collect();
        // Preserve causal timestamps when a later append rehosts a row.
        let JournalEntry::HistoryMutated(first) = &records[0].entry else {
            unreachable!()
        };
        let mut last = CanonicalMessage::text(MessageRole::Assistant, "rehosted");
        last.id = first.messages[0].id;
        let JournalEntry::HistoryMutated(mutation) = &mut records[31].entry else {
            unreachable!()
        };
        mutation.messages.push(last);
        let full = TranscriptReplay::new(&records, 0).render(records.iter(), None);
        let preview = journal_transcript_preview(records);
        let limit = proteus_contracts::app_protocol::MAX_HISTORY_PAGE_ROWS;
        assert_eq!(
            serde_json::to_value(&preview).unwrap(),
            serde_json::to_value(&full[full.len() - limit..]).unwrap()
        );
        assert_eq!(preview[limit - 1].timestamp_ms, Some(1000));
    }

    #[test]
    fn failures_in_every_scan_discard_even_rendered_rows() {
        for (kind, expected_passes) in [
            (HistoryMutationKind::Append, 2),
            (HistoryMutationKind::Replace, 4),
        ] {
            let record = history(
                kind,
                vec![CanonicalMessage::text(MessageRole::User, "visible")],
            );
            for failing_pass in 1..=expected_passes {
                let mut passes = 0;
                let error = transcript_from_scan(
                    |visit| {
                        passes += 1;
                        visit(record.clone())?;
                        anyhow::ensure!(passes != failing_pass, "injected scan failure");
                        Ok(())
                    },
                    None,
                    &[],
                )
                .unwrap_err();
                assert_eq!(passes, failing_pass);
                assert_eq!(error.to_string(), "injected scan failure");
            }
        }
    }

    fn counted_replay(records: &[JournalRecord]) -> (Vec<AppTranscriptMessage>, usize) {
        let mut passes = 0;
        let rows = transcript_from_scan(
            |visit| {
                passes += 1;
                for record in records {
                    visit(record.clone())?;
                }
                Ok(())
            },
            None,
            &[],
        )
        .unwrap();
        let reference =
            super::super::TranscriptReplay::new(records, 0).render(records.iter(), None);
        assert_eq!(
            serde_json::to_value(&rows).unwrap(),
            serde_json::to_value(reference).unwrap()
        );
        (rows, passes)
    }

    #[test]
    fn causal_history_dates_survive_rehosting_and_a_clock_step() {
        let original = CanonicalMessage::text(MessageRole::Assistant, "part one");
        let mut latest = CanonicalMessage::text(MessageRole::Assistant, "part two");
        latest.parts.push(original.parts[0].clone());
        let first = history(HistoryMutationKind::Append, vec![original]);
        let mut second = history(HistoryMutationKind::Replace, vec![latest]);
        let JournalEntry::HistoryMutated(mutation) = &mut second.entry else {
            unreachable!()
        };
        let mut report = crate::domain::HistoryCompactionReport::unchanged(0, None);
        report.changed = true;
        mutation.compaction = Some(report);
        mutation.previous_revision = 1;
        mutation.new_revision = 2;
        second.session_id = first.session_id;
        second.session_seq = 2;
        second.timestamp_ms = 15;
        let projection =
            crate::core::JournalProjection::build(first.session_id, vec![first, second]).unwrap();
        let (rows, passes) = counted_replay(&projection.records);
        assert_eq!(passes, 2);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].text, "part two");
        assert_eq!(rows[1].timestamp_ms, Some(42));
        assert_eq!(rows[2].role, "system");
        assert_eq!(rows[2].text, "Контекст автоматически сжат");
        assert_eq!(rows[2].timestamp_ms, Some(15));
    }

    #[test]
    fn a_hosted_card_can_take_its_date_from_a_future_call() {
        use crate::domain::{HostedToolActivity, HostedToolStatus, ToolCall, WebSearchAction};
        let hosted = CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::HostedToolActivity {
                activity: HostedToolActivity::WebSearch {
                    id: "shared".into(),
                    status: HostedToolStatus::Completed,
                    action: WebSearchAction::Search {
                        queries: vec![],
                        sources: vec![],
                    },
                },
            }],
        );
        let call = CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::ToolCall {
                call: ToolCall::new("shared", "tool", serde_json::json!({})),
            }],
        );
        let first = history(HistoryMutationKind::Append, vec![hosted]);
        let mut second = history(HistoryMutationKind::Append, vec![call]);
        let JournalEntry::HistoryMutated(mutation) = &mut second.entry else {
            unreachable!()
        };
        mutation.previous_revision = 1;
        mutation.new_revision = 2;
        second.session_id = first.session_id;
        second.session_seq = 2;
        second.timestamp_ms = 15;
        let projection =
            crate::core::JournalProjection::build(first.session_id, vec![first, second]).unwrap();
        let (rows, passes) = counted_replay(&projection.records);
        assert_eq!(passes, 4);
        assert_eq!(rows[0].timestamp_ms, Some(15));
    }
}
