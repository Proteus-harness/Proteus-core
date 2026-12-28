//! Join the validated usage ledger to the display scan by exchange identity.
//! No request payloads or extra journal reads are needed for a footer.
use std::collections::HashMap;

use crate::{
    contracts::ModelCallOrigin,
    core::JournalEntry,
    domain::{ExchangeId, ModelRequestUsage, ModelUsageStatus, TurnId},
};
use proteus_contracts::app_protocol::{AppTranscriptMessage, AppTurnMetrics};

#[derive(Default)]
pub(super) struct TurnUsage<'a> {
    unread: &'a [ModelRequestUsage],
    deferred: HashMap<ExchangeId, &'a ModelRequestUsage>,
    turns: HashMap<TurnId, Turn>,
}

#[derive(Default)]
struct Turn {
    row: Option<usize>,
    metrics: Option<Box<AppTurnMetrics>>,
}

const MIN_DEFER_RESERVE: usize = 1_024;
const DEFER_BUCKET_WORDS: usize = 512;

fn defer_bucket(exchange: ExchangeId) -> usize {
    exchange.as_u128() as usize & (u64::BITS as usize * DEFER_BUCKET_WORDS - 1)
}

fn is_deferrable(request: &ModelRequestUsage) -> bool {
    request.origin == ModelCallOrigin::Direct
        && request.status == ModelUsageStatus::Completed
        && request.turn_id.is_some()
}

impl<'a> TurnUsage<'a> {
    pub(super) fn new(requests: &'a [ModelRequestUsage]) -> Self {
        Self {
            unread: requests,
            ..Self::default()
        }
    }

    // A root response can follow skipped child calls at either end of the
    // ledger. Probe for its unique exchange from both ends, then index only
    // the shorter skipped range. Each probe pair costs one consumed row;
    // a missing exchange drains the remainder once, as before.
    fn request(&mut self, id: ExchangeId) -> Option<&'a ModelRequestUsage> {
        // The validated ledger has unique IDs. Neither edge can also be
        // deferred, so ordered replay and a one-call suffix need no hash.
        if let Some((request, rest)) = self.unread.split_first()
            && request.exchange_id == id
        {
            self.unread = rest;
            return Some(request);
        }
        if let Some((request, rest)) = self.unread.split_last()
            && request.exchange_id == id
        {
            self.unread = rest;
            return Some(request);
        }
        if let Some(request) = self.deferred.remove(&id) {
            // A single late response must not keep the entire earlier burst
            // allocated through the remainder of transcript projection.
            // Rehash only after a fourfold drop; keep small tables reusable.
            let remaining = self.deferred.len();
            let capacity = self.deferred.capacity();
            if capacity >= 4_096 && remaining <= capacity / 4 {
                self.deferred.shrink_to(16.max(remaining * 2));
            }
            return Some(request);
        }
        let unread = std::mem::take(&mut self.unread);
        for front in 1..unread.len().div_ceil(2) {
            if unread[front].exchange_id == id {
                self.unread = &unread[front + 1..];
                self.defer(&unread[..front]);
                return Some(&unread[front]);
            }
            let back = unread.len() - 1 - front;
            if unread[back].exchange_id == id {
                self.unread = &unread[..back];
                self.defer(&unread[back + 1..]);
                return Some(&unread[back]);
            }
        }
        self.defer(unread);
        None
    }

    fn defer(&mut self, skipped: &'a [ModelRequestUsage]) {
        if skipped.len() >= MIN_DEFER_RESERVE
            && self.deferred.capacity() == 0
            && is_deferrable(&skipped[0])
            && is_deferrable(&skipped[1])
            && defer_bucket(skipped[0].exchange_id) != defer_bucket(skipped[1].exchange_id)
        {
            self.reserve_dense_deferrals(skipped);
        }
        for request in skipped {
            if is_deferrable(request) {
                self.deferred.insert(request.exchange_id, request);
            }
        }
    }

    #[cold]
    fn reserve_dense_deferrals(&mut self, skipped: &[ModelRequestUsage]) {
        let mut buckets = [0_u64; DEFER_BUCKET_WORDS];
        let mut occupied = 0usize;
        for rows in skipped.chunks(256) {
            let previous = occupied;
            let mut eligible = 0;
            for request in rows.iter().filter(|request| is_deferrable(request)) {
                eligible += 1;
                let slot = defer_bucket(request.exchange_id);
                let word = &mut buckets[slot / 64];
                let bit = 1_u64 << (slot % 64);
                occupied += usize::from(*word & bit == 0);
                *word |= bit;
            }
            if eligible < rows.len() / 2 || occupied - previous < rows.len() / 4 {
                // Sparse, repeated or colliding IDs need no second scan of
                // the remaining suffix.
                break;
            }
        }
        // Even if an external display producer repeats IDs, collisions only
        // undercount distinct requests. Reserve only before the first
        // allocation so deleted entries cannot affect this estimate.
        if occupied >= MIN_DEFER_RESERVE / 2 {
            let _ = self.deferred.try_reserve(occupied);
        }
    }

    /// Called only for the verified root thread, on the final rendering pass.
    pub(super) fn observe(
        &mut self,
        turn: TurnId,
        entry: &JournalEntry,
        before: usize,
        rows: &mut [AppTranscriptMessage],
    ) {
        // A render with no usage evidence or tracked turns has no footer
        // work. A retained turn table still needs the ordinary reset path.
        if self.unread.is_empty() && self.deferred.is_empty() && self.turns.capacity() == 0 {
            return;
        }
        match entry {
            JournalEntry::TurnOpened(_) if !self.unread.is_empty() || !self.deferred.is_empty() => {
                let active = self.turns.entry(turn).or_default();
                active.observe_rows(before, rows);
                return;
            }
            JournalEntry::HistoryMutated(mutation) if super::resets_transcript(mutation) => {
                if self.turns.capacity() >= 4_096 {
                    // A replacement invalidates all prior row positions. Do not
                    // carry a large interrupted turn table through the new scan.
                    self.turns = HashMap::new();
                } else {
                    self.turns.clear();
                }
                return;
            }
            JournalEntry::ModelResponseRecorded(response) => {
                if let Some(request) = self.request(response.exchange_id)
                    && request.turn_id == Some(turn)
                    && request.origin == ModelCallOrigin::Direct
                    && request.status == ModelUsageStatus::Completed
                {
                    let active = self.turns.entry(turn).or_default();
                    active.add(request);
                    active.observe_rows(before, rows);
                    return;
                }
            }
            JournalEntry::TurnSettled(_) => {
                if let Some(mut done) = self.turns.remove(&turn) {
                    // A failed settlement can itself add a visible row.
                    done.observe_rows(before, rows);
                    done.finish_block(rows);
                    let capacity = self.turns.capacity();
                    let remaining = self.turns.len();
                    // Reclaim a drained burst without rehashing at every settlement.
                    if capacity >= 4_096 && remaining <= capacity / 4 {
                        self.turns.shrink_to(16.max(remaining * 2));
                    }
                }
                return;
            }
            _ => {}
        }
        // Resolved tool cards, duplicate appends and stream announcements
        // normally leave the visible rows unchanged. They cannot move a footer.
        if before < rows.len()
            && let Some(active) = self.turns.get_mut(&turn)
        {
            active.observe_rows(before, rows);
        }
    }
}

impl Turn {
    fn observe_rows(&mut self, before: usize, rows: &mut [AppTranscriptMessage]) {
        // Only newly visible users close a block: a checkpoint can repeat
        // the prompt or commit steering after an already rendered response.
        for index in before..rows.len() {
            if rows[index].role == "user" {
                self.finish_block(rows);
            } else {
                self.row = Some(index);
            }
        }
    }

    fn finish_block(&mut self, rows: &mut [AppTranscriptMessage]) {
        if let Some(row) = self.row.take().and_then(|i| rows.get_mut(i)) {
            row.turn_metrics = self.metrics.take();
        }
    }

    fn add(&mut self, request: &ModelRequestUsage) {
        let metrics = self.metrics.get_or_insert_with(|| {
            Box::new(AppTurnMetrics {
                models: Vec::new(),
                input_tokens: Some(0),
                cached_input_tokens: Some(0),
                output_tokens: Some(0),
                elapsed_ms: Some(0),
            })
        });
        if !metrics.models.contains(&request.model) {
            metrics.models.push(request.model.clone());
        }
        let elapsed = request
            .finished_at_ms
            .and_then(|end| end.checked_sub(request.started_at_ms))
            .filter(|ms| *ms > 0);
        // A missing measurement invalidates only the affected aggregate.
        let usage = request.usage.as_ref();
        let add = |total: Option<u64>, part: Option<u32>| total?.checked_add(u64::from(part?));
        metrics.input_tokens = add(metrics.input_tokens, usage.map(|u| u.input_tokens));
        metrics.output_tokens = add(metrics.output_tokens, usage.map(|u| u.output_tokens));
        metrics.cached_input_tokens = add(
            metrics.cached_input_tokens,
            usage.and_then(|u| {
                u.cached_input_tokens
                    .filter(|&cached| cached <= u.input_tokens)
            }),
        );
        metrics.elapsed_ms = metrics
            .elapsed_ms
            .and_then(|ms| ms.checked_add(elapsed? as u64));
    }
}

// A live boundary uses the same acknowledged request facts and the same
// independent missing-data rules as journal replay.
pub(in crate::app_server) fn live_block_metrics(
    requests: &[ModelRequestUsage],
    turn: TurnId,
    counted: &mut std::collections::HashSet<ExchangeId>,
    first_unsettled: &mut usize,
) -> Option<Box<AppTurnMetrics>> {
    let mut block = Turn::default();
    // The same live ledger only appends new request rows. A response may
    // resolve any earlier unfinished row, so never skip that mutable suffix.
    let start = if *first_unsettled <= requests.len() {
        *first_unsettled
    } else {
        0
    };
    *first_unsettled = requests.len();
    for (offset, request) in requests[start..].iter().enumerate() {
        if request.turn_id != Some(turn) || request.origin != ModelCallOrigin::Direct {
            continue;
        }
        match request.status {
            ModelUsageStatus::Completed => {
                if counted.insert(request.exchange_id) {
                    block.add(request);
                }
            }
            ModelUsageStatus::Error => {}
            _ => *first_unsettled = (*first_unsettled).min(start + offset),
        }
    }
    block.metrics
}

#[test]
fn late_usage_record_does_not_pin_a_large_deferred_index() {
    use crate::domain::{ModelRef, new_exchange_id, new_turn_id};
    use proteus_contracts::{
        model_standard::{
            CanonicalMessage, CanonicalModelResponse, FinishReason, MessageRole, TokenUsage,
        },
        storage::journal::{ModelResponseOutcome, ModelResponseRecorded},
    };

    const EARLY: usize = 8_192;
    let turn = new_turn_id();
    let ledger: Vec<_> = (0..EARLY * 3)
        .map(|_| ModelRequestUsage {
            exchange_id: new_exchange_id(),
            turn_id: Some(turn),
            model: ModelRef::new("fixture", "model"),
            origin: ModelCallOrigin::Direct,
            started_at_ms: 10,
            finished_at_ms: Some(13),
            status: ModelUsageStatus::Completed,
            finish_reason: None,
            usage: Some(TokenUsage::new(20, 2)),
            message_count: 1,
            tool_count: 0,
            reasoning_effort: None,
            max_output_tokens: None,
        })
        .collect();
    let mut usage = TurnUsage::new(&ledger);
    let deliver = |usage: &mut TurnUsage<'_>, index: usize| {
        let response = JournalEntry::ModelResponseRecorded(ModelResponseRecorded {
            exchange_id: ledger[index].exchange_id,
            outcome: ModelResponseOutcome::Response {
                response: CanonicalModelResponse::new(
                    CanonicalMessage::text(MessageRole::Assistant, "response"),
                    vec![],
                    FinishReason::Stop,
                ),
            },
        });
        usage.observe(turn, &response, 0, &mut []);
    };

    // This response arrived before the earlier requests, deferring their
    // accounting records. Deliver all but one of those, with later ledger
    // records still to be replayed.
    deliver(&mut usage, EARLY);
    let burst_capacity = usage.deferred.capacity();
    assert_eq!(usage.deferred.len(), EARLY);
    for index in 1..EARLY {
        deliver(&mut usage, index);
    }
    assert_eq!(usage.deferred.len(), 1);
    assert_eq!(usage.unread.len(), EARLY * 2 - 1);
    let sparse_capacity = usage.deferred.capacity();
    eprintln!("deferred usage slots: {burst_capacity} -> {sparse_capacity}");
    assert!(sparse_capacity <= burst_capacity / 2);

    deliver(&mut usage, 0);
    deliver(&mut usage, EARLY + 1);
    let metrics = usage.turns[&turn].metrics.as_deref().unwrap();
    assert_eq!(metrics.input_tokens, Some((EARLY as u64 + 2) * 20));
    assert_eq!(metrics.output_tokens, Some((EARLY as u64 + 2) * 2));
    assert_eq!(metrics.elapsed_ms, Some((EARLY as u64 + 2) * 3));
    assert!(usage.deferred.is_empty());
}

#[test]
fn retiring_open_turns_reclaims_their_metrics_slots_without_losing_new_footers() {
    use crate::domain::{AgentTask, ModelRef, new_exchange_id, new_turn_id};
    use proteus_contracts::{
        model_standard::{
            CanonicalMessage, CanonicalModelResponse, FinishReason, MessageRole, TokenUsage,
        },
        storage::journal::{
            HistoryMutated, HistoryMutationKind, ModelResponseOutcome, ModelResponseRecorded,
            TurnOpened, TurnSettled, TurnSettlementStatus,
        },
    };

    let fresh = new_turn_id();
    let ledger = [ModelRequestUsage {
        exchange_id: new_exchange_id(),
        turn_id: Some(fresh),
        model: ModelRef::new("fixture", "new"),
        origin: ModelCallOrigin::Direct,
        started_at_ms: 10,
        finished_at_ms: Some(13),
        status: ModelUsageStatus::Completed,
        finish_reason: None,
        usage: Some(TokenUsage::new(20, 2)),
        message_count: 1,
        tool_count: 0,
        reasoning_effort: None,
        max_output_tokens: None,
    }];
    let opened = JournalEntry::TurnOpened(TurnOpened {
        task: AgentTask::new("prompt", ".".into()),
        intent: None,
        base_history_revision: 0,
        module_epoch: 0,
        config_snapshot: serde_json::Value::Null,
    });
    let settled = JournalEntry::TurnSettled(TurnSettled {
        status: TurnSettlementStatus::Canceled,
        output: None,
        error: None,
    });
    let replacement = JournalEntry::HistoryMutated(HistoryMutated {
        previous_revision: 0,
        new_revision: 1,
        mutation: HistoryMutationKind::Replace,
        messages: Vec::new(),
        compaction: None,
        tool_results: Vec::new(),
    });
    let response = JournalEntry::ModelResponseRecorded(ModelResponseRecorded {
        exchange_id: ledger[0].exchange_id,
        outcome: ModelResponseOutcome::Response {
            response: CanonicalModelResponse::new(
                CanonicalMessage::text(MessageRole::Assistant, "answer"),
                vec![],
                FinishReason::Stop,
            ),
        },
    });
    let old: Vec<_> = (0..8_192).map(|_| new_turn_id()).collect();
    for reset in [true, false] {
        let mut usage = TurnUsage::new(&ledger);
        for turn in &old {
            usage.observe(*turn, &opened, 0, &mut []);
        }
        let peak = usage.turns.capacity();
        if reset {
            usage.observe(fresh, &replacement, 0, &mut []);
        } else {
            for turn in &old {
                usage.observe(*turn, &settled, 0, &mut []);
            }
        }
        assert!(usage.turns.is_empty());
        let retained = usage.turns.capacity();
        let mut rows = [AppTranscriptMessage {
            message_id: None,
            timestamp_ms: None,
            phase: None,
            role: "assistant".into(),
            text: "answer".into(),
            images: vec![],
            tool: None,
            subagent: None,
            streaming: false,
            turn_metrics: None,
        }];
        usage.observe(fresh, &opened, 0, &mut []);
        usage.observe(fresh, &response, 0, &mut rows);
        usage.observe(fresh, &settled, 1, &mut rows);
        let footer = rows[0].turn_metrics.as_deref().unwrap();
        assert_eq!(footer.models, [ledger[0].model.clone()]);
        assert_eq!(footer.input_tokens, Some(20));
        assert_eq!(footer.output_tokens, Some(2));
        assert_eq!(footer.elapsed_ms, Some(3));
        eprintln!("turn slots after reset={reset}: {peak} -> {retained}");
        assert!(retained <= peak / 2);
    }
}

#[test]
fn hidden_response_and_settlement_row_keep_usage_on_the_right_block() {
    use crate::domain::{ModelRef, new_exchange_id, new_turn_id};
    use proteus_contracts::{
        model_standard::{
            CanonicalMessage, CanonicalModelResponse, FinishReason, MessageRole, TokenUsage,
        },
        storage::journal::{
            ModelResponseOutcome, ModelResponseRecorded, TurnSettled, TurnSettlementStatus,
        },
    };

    let turn = new_turn_id();
    let ledger = [10, 20].map(|input| ModelRequestUsage {
        exchange_id: new_exchange_id(),
        turn_id: Some(turn),
        model: ModelRef::new("fixture", "model"),
        origin: ModelCallOrigin::Direct,
        started_at_ms: 10,
        finished_at_ms: Some(14),
        status: ModelUsageStatus::Completed,
        finish_reason: None,
        usage: Some(TokenUsage::new(input, 2)),
        message_count: 1,
        tool_count: 0,
        reasoning_effort: None,
        max_output_tokens: None,
    });
    let response = |index: usize| {
        JournalEntry::ModelResponseRecorded(ModelResponseRecorded {
            exchange_id: ledger[index].exchange_id,
            outcome: ModelResponseOutcome::Response {
                response: CanonicalModelResponse::new(
                    CanonicalMessage::text(MessageRole::Assistant, "answer"),
                    vec![],
                    FinishReason::Stop,
                ),
            },
        })
    };
    let row = |role: &str| AppTranscriptMessage {
        message_id: None,
        timestamp_ms: None,
        phase: None,
        role: role.into(),
        text: String::new(),
        images: vec![],
        tool: None,
        subagent: None,
        streaming: false,
        turn_metrics: None,
    };
    let mut usage = TurnUsage::new(&ledger);
    let mut rows = vec![row("assistant")];
    usage.observe(turn, &response(0), 0, &mut rows);
    // The second response doesn't render another row. It still contributes
    // to the active block, which a newly visible steering prompt closes.
    usage.observe(turn, &response(1), 1, &mut rows);
    rows.push(row("user"));
    let no_body =
        JournalEntry::HistoryMutated(proteus_contracts::storage::journal::HistoryMutated {
            previous_revision: 1,
            new_revision: 2,
            mutation: proteus_contracts::storage::journal::HistoryMutationKind::Append,
            messages: vec![],
            compaction: None,
            tool_results: vec![],
        });
    usage.observe(turn, &no_body, 1, &mut rows);
    assert_eq!(
        rows[0].turn_metrics.as_ref().unwrap().input_tokens,
        Some(30)
    );
    assert!(rows[1].turn_metrics.is_none());

    // A failed settlement can append a new footer host rather than moving a
    // previously attached block's counters to the failure message.
    rows.push(row("system"));
    let failed = JournalEntry::TurnSettled(TurnSettled {
        status: TurnSettlementStatus::Error,
        output: None,
        error: Some("fixture".into()),
    });
    usage.observe(turn, &failed, 2, &mut rows);
    assert_eq!(
        rows[0].turn_metrics.as_ref().unwrap().input_tokens,
        Some(30)
    );
    assert!(rows[2].turn_metrics.is_none());

    let mut pending = TurnUsage::new(&ledger);
    let mut rows = vec![row("assistant"), row("system")];
    pending.observe(turn, &response(0), 0, &mut rows[..1]);
    pending.observe(turn, &response(1), 1, &mut rows[..1]);
    pending.observe(turn, &failed, 1, &mut rows);
    assert!(rows[0].turn_metrics.is_none());
    assert_eq!(
        rows[1].turn_metrics.as_ref().unwrap().input_tokens,
        Some(30)
    );
}
