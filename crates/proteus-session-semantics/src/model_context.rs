//! Policy-free context accounting facts retained across workflow invocations.
//!
//! The workflow interprets window observations. The host never turns an error
//! into provider usage or chooses a compaction threshold.
use std::collections::HashMap;

use crate::{
    contracts::{
        MAX_MODEL_STEPS, ModelCallOrigin, ModelContextObservation, ModelStepUsage, ModelSteps,
    },
    domain::{ExchangeId, TurnId},
    journal::{JournalEntry, JournalRecord},
    model_standard::{
        CanonicalMessage, CanonicalModelRequest, CanonicalModelResponse, MessageRole, ModelFailure,
        ModelFailureKind,
    },
};

pub mod projection;

const PENDING_REQUEST_REUSE_LIMIT: usize = 64;

// New receipts often belong to the last few tool rounds of a long prompt.
fn receipt_window_ranges(rows: &[CanonicalMessage]) -> (&[CanonicalMessage], &[CanonicalMessage]) {
    const TAIL_PAIRS: usize = 64;
    if rows.len() > 2 * TAIL_PAIRS {
        let boundary = rows.len() - TAIL_PAIRS - 1;
        // Share one boundary row; each adjacent pair is visited exactly once.
        (&rows[..=boundary], &rows[boundary..])
    } else {
        (rows, &[])
    }
}

#[inline]
fn collect_receipts<'a>(
    rows: impl Iterator<Item = &'a [CanonicalMessage]>,
    steps: &ModelSteps,
    selected: &mut ModelSteps,
) -> bool {
    let candidates = rows.filter_map(|pair| {
        let (assistant, tool) = (&pair[0], &pair[1]);
        if assistant.role != MessageRole::Assistant
            || tool.role != MessageRole::Tool
            || assistant.metadata.is_history_ref()
            || tool.metadata.is_history_ref()
        {
            return None;
        }
        Some((assistant.id, *steps.get(&assistant.id)?))
    });
    for (id, usage) in candidates {
        selected.insert(id, usage);
        // Further matches can only repeat a stored ID with the same usage.
        // Count distinct matches because a caller may repeat input rows.
        if selected.len() == steps.len() {
            return true;
        }
    }
    false
}

fn outer_receipt_pairs(rows: &[CanonicalMessage]) -> impl Iterator<Item = &[CanonicalMessage]> {
    let pairs = rows.windows(2);
    pairs.clone().take(32).chain(pairs.rev().take(32))
}

// A projection missing most receipts should not search the ordered map for
// every old tool result. The fixed scratch filter only rejects definite
// misses; present bits still go through the full pair and identity checks.
#[inline(never)]
fn collect_older_sparse_receipts(
    rows: &[CanonicalMessage],
    steps: &ModelSteps,
    selected: &mut ModelSteps,
) -> bool {
    const BUCKETS: usize = 8192;
    let bucket = |id: crate::domain::MessageId| {
        let bytes = id.as_bytes();
        u16::from_le_bytes([bytes[14], bytes[15]]) & (BUCKETS as u16 - 1)
    };

    // Avoid preparing the filter for old text-heavy histories.
    let mut sample = [0_u16; 64];
    let mut tried = 0;
    for (slot, pair) in sample.iter_mut().zip(
        outer_receipt_pairs(rows)
            .filter(|pair| pair[0].role == MessageRole::Assistant && ends_in_tool(pair)),
    ) {
        *slot = bucket(pair[0].id);
        tried += 1;
    }
    if tried < 8 {
        return false;
    }

    let mut possible = [0_u64; BUCKETS / 64];
    for &id in steps.keys() {
        let bit = usize::from(bucket(id));
        possible[bit / 64] |= 1 << (bit % 64);
    }
    let has_bucket = |key: u16| {
        let bit = usize::from(key);
        possible[bit / 64] & (1 << (bit % 64)) != 0
    };
    let misses = sample[..tried]
        .iter()
        .filter(|&&key| !has_bucket(key))
        .count();
    if misses * 2 < tried {
        return false;
    }

    let candidates = rows
        .windows(2)
        .filter(|pair| ends_in_tool(pair) && has_bucket(bucket(pair[0].id)));
    collect_receipts(candidates, steps, selected);
    true
}

fn ends_in_tool(pair: &[CanonicalMessage]) -> bool {
    pair[1].role == MessageRole::Tool
}

#[inline(never)]
fn collect_older_single_receipt(
    rows: &[CanonicalMessage],
    steps: &ModelSteps,
    selected: &mut ModelSteps,
) -> bool {
    // Text-only ends suggest the regular pair scan is already cheap.
    if !outer_receipt_pairs(rows).any(ends_in_tool) {
        return false;
    }
    let (&id, _) = steps.first_key_value().expect("singleton receipt");
    // Skip unrelated rows before the standard receipt check. In text-heavy
    // history the cheap role test rejects the pair without comparing identities.
    let candidates = rows
        .windows(2)
        .filter(|pair| ends_in_tool(pair) && pair[0].id == id);
    collect_receipts(candidates, steps, selected);
    true
}

#[inline(never)]
fn collect_older_few_receipts(
    rows: &[CanonicalMessage],
    steps: &ModelSteps,
    selected: &mut ModelSteps,
) -> bool {
    // Only a prefilter: a set bit still needs the full pair and map check.
    let mut possible = [0_u64; 4];
    let bucket = |id: crate::domain::MessageId| usize::from(id.as_bytes()[15]);
    for &id in steps.keys() {
        let bit = bucket(id);
        possible[bit / 64] |= 1 << (bit % 64);
    }
    let classes: u32 = possible.iter().map(|bits| bits.count_ones()).sum();
    if classes < (steps.len() as u32).div_ceil(2).max(2) {
        return false;
    }
    let has_bucket = |pair: &[CanonicalMessage]| {
        let bit = bucket(pair[0].id);
        possible[bit / 64] & (1 << (bit % 64)) != 0
    };
    let mut tried = 0;
    let mut hits = 0;
    for pair in outer_receipt_pairs(rows).filter(|pair| ends_in_tool(pair)) {
        tried += 1;
        hits += usize::from(has_bucket(pair));
    }
    if tried >= 8 && hits * 4 >= tried * 3 {
        // Dense or clustered rows go through the unchanged ordinary scan.
        return false;
    }
    let candidates = rows
        .windows(2)
        .filter(|pair| ends_in_tool(pair) && has_bucket(pair));
    collect_receipts(candidates, steps, selected);
    true
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct ModelContextState {
    observations: Vec<ModelContextObservation>,
    // Derived only from successful responses. Old disposable checkpoints
    // without steps still decode; the canonical journal needs no migration.
    #[serde(default, skip_serializing_if = "ModelSteps::is_empty")]
    steps: ModelSteps,
    #[serde(skip)]
    legacy_steps: bool,
    requests: HashMap<ExchangeId, (ModelCallOrigin, Option<u32>)>,
}

impl ModelContextState {
    pub fn from_snapshot(observations: Vec<ModelContextObservation>) -> Self {
        Self {
            observations,
            ..Self::default()
        }
    }

    /// Replace the aggregate facts at admission without losing the ordered
    /// history cut already provided under the writer lease.
    pub fn reset_observations(&mut self, observations: Vec<ModelContextObservation>) {
        self.observations = observations;
        self.discard_requests();
    }

    fn discard_requests(&mut self) {
        if self.requests.capacity() > PENDING_REQUEST_REUSE_LIMIT {
            self.requests = HashMap::new();
        } else {
            self.requests.clear();
        }
    }

    fn release_sparse_requests(&mut self) {
        let capacity = self.requests.capacity();
        let live = self.requests.len();
        if capacity > PENDING_REQUEST_REUSE_LIMIT && live <= capacity / 4 {
            // Add headroom for another wave. Steady small tables remain
            // reusable; a long-lived root need not keep its highest fanout.
            self.requests
                .shrink_to((PENDING_REQUEST_REUSE_LIMIT / 2).max(live * 2));
        }
    }

    fn take_request(&mut self, exchange: ExchangeId) -> Option<(ModelCallOrigin, Option<u32>)> {
        let request = self.requests.remove(&exchange)?;
        self.release_sparse_requests();
        Some(request)
    }

    pub fn restore_steps(&mut self, steps: Option<ModelSteps>) {
        self.legacy_steps = steps.is_none();
        self.steps = steps.unwrap_or_default();
    }

    /// A step can annotate only the end of an assistant batch followed by
    /// tool results. Never read a cold page or send usage for a reference.
    pub fn steps_for(&self, rows: &[CanonicalMessage]) -> Option<ModelSteps> {
        if self.legacy_steps {
            return None;
        }
        if self.steps.is_empty() {
            return Some(ModelSteps::new());
        }
        let (older, recent) = receipt_window_ranges(rows);
        let mut selected = ModelSteps::new();
        // Keep the fallback contiguous instead of chaining an iterator's
        // reverse/forward branches into each step of the long scan.
        if recent.is_empty()
            || !collect_receipts(recent.windows(2).rev(), &self.steps, &mut selected)
        {
            let used_filter = older.len() >= 512
                && match self.steps.len() {
                    1 => collect_older_single_receipt(older, &self.steps, &mut selected),
                    2..=64 => collect_older_few_receipts(older, &self.steps, &mut selected),
                    n @ 65..=2048 if older.len() >= 2048 && older.len() / 8 >= n => {
                        collect_older_sparse_receipts(older, &self.steps, &mut selected)
                    }
                    _ => false,
                };
            if !used_filter {
                collect_receipts(older.windows(2), &self.steps, &mut selected);
            }
        }
        Some(selected)
    }

    pub fn snapshot(&self) -> Vec<ModelContextObservation> {
        self.observations.clone()
    }

    pub fn request(
        &mut self,
        exchange: ExchangeId,
        origin: ModelCallOrigin,
        request: &CanonicalModelRequest,
    ) {
        self.request_limits(exchange, origin, request.limits.max_input_tokens);
    }

    pub(super) fn request_limits(
        &mut self,
        exchange: ExchangeId,
        origin: ModelCallOrigin,
        max_input_tokens: Option<u32>,
    ) {
        self.requests.insert(exchange, (origin, max_input_tokens));
    }

    pub fn response(&mut self, exchange: ExchangeId, response: &CanonicalModelResponse) {
        let Some((origin, _)) = self.take_request(exchange) else {
            return;
        };
        let Some(usage) = &response.usage else { return };
        let counters = ModelStepUsage {
            input: usage.input_tokens,
            cached: usage.cached_input_tokens,
        };
        if origin == ModelCallOrigin::Direct
            && !self.legacy_steps
            && !response.tool_calls.is_empty()
            && counters.valid()
            && self.steps.len() < MAX_MODEL_STEPS
            && let Some(message) = response.messages.last()
            && message.role == MessageRole::Assistant
        {
            self.steps.entry(message.id).or_insert(counters);
        }
        let tokens = u64::from(usage.input_tokens) + u64::from(usage.output_tokens);
        let last = tokens.min(u64::from(u32::MAX)) as u32;
        if let Some(ModelContextObservation::Usage {
            total_tokens,
            last_tokens,
        }) = self.observations.last_mut()
        {
            *total_tokens = total_tokens.saturating_add(tokens);
            *last_tokens = last;
        } else {
            self.observations.push(ModelContextObservation::Usage {
                total_tokens: tokens,
                last_tokens: last,
            });
        }
    }

    pub fn failure(&mut self, exchange: ExchangeId, failure: &ModelFailure) {
        let Some((ModelCallOrigin::Direct, Some(max_input_tokens))) = self.take_request(exchange)
        else {
            return;
        };
        if failure.kind == ModelFailureKind::ContextWindowExceeded {
            self.observations
                .push(ModelContextObservation::ContextWindowExceeded { max_input_tokens });
        }
    }

    pub fn compacted_to(&mut self, rows: &[CanonicalMessage]) {
        if !self.steps.is_empty() {
            self.steps = self.steps_for(rows).unwrap_or_default();
        }
        self.compacted();
    }

    pub fn compacted(&mut self) {
        if !matches!(
            self.observations.last(),
            Some(ModelContextObservation::HistoryCompacted)
        ) {
            self.observations
                .push(ModelContextObservation::HistoryCompacted);
        }
    }

    /// Build the same facts for cold resume and for the prefix preceding a
    /// replayed turn. Root TurnOpened lineage survives resume with a new thread;
    /// detached and child executions cannot affect the shared conversation.
    pub fn from_records(records: &[JournalRecord], before_turn: Option<TurnId>) -> Self {
        let mut projection = projection::ModelContextProjection::current_only();
        for record in records {
            if matches!(record.entry, JournalEntry::TurnOpened(_))
                && before_turn.is_some_and(|turn| record.turn_id == Some(turn))
            {
                break;
            }
            projection.apply(record);
        }
        let mut state = projection.context;
        // Incomplete exchanges from a dead process cannot complete in this one.
        state.requests = HashMap::new();
        state
    }
}

#[cfg(test)]
mod requests_tests {
    use super::*;
    use crate::{
        domain::new_exchange_id,
        model_standard::{FinishReason, TokenUsage},
    };

    #[test]
    fn a_live_request_burst_retires_buckets_before_the_survivors_finish() {
        let mut state = ModelContextState::default();
        let ids: Vec<_> = (0..4096).map(|_| new_exchange_id()).collect();
        for &id in &ids {
            state.request_limits(id, ModelCallOrigin::Direct, Some(1024));
        }
        let peak = state.requests.capacity();
        let empty = CanonicalModelResponse::from_messages(vec![], vec![], FinishReason::Stop);
        let error = ModelFailure::new(ModelFailureKind::ContextWindowExceeded, "full");
        let usage = empty.clone().with_usage(TokenUsage::new(10, 2));
        for (i, &id) in ids[..4094].iter().enumerate() {
            if i % 2 == 0 {
                state.response(id, &empty);
            } else {
                state.failure(id, &error);
            }
        }
        assert_eq!(state.requests.len(), 2);
        let sparse = state.requests.capacity();
        let observations = state.observations.len();
        state.response(ids[0], &usage);
        assert_eq!(state.observations.len(), observations);
        state.response(ids[4094], &usage);
        assert_eq!(
            state.observations.last(),
            Some(&ModelContextObservation::Usage {
                total_tokens: 12,
                last_tokens: 12
            })
        );
        state.failure(ids[4095], &error);
        assert_eq!(
            state.observations.last(),
            Some(&ModelContextObservation::ContextWindowExceeded {
                max_input_tokens: 1024
            })
        );
        assert!(state.requests.is_empty());
        println!("model request buckets peak={peak}, with two still active={sparse}");
        assert!(
            sparse <= 64,
            "two pending requests retained the old burst's buckets"
        );
    }

    #[test]
    fn admission_reset_discards_stale_requests_and_burst_buckets() {
        let mut state = ModelContextState::default();
        let mut old = new_exchange_id();
        for _ in 0..4096 {
            old = new_exchange_id();
            state.request_limits(old, ModelCallOrigin::Direct, Some(1024));
        }
        let peak = state.requests.capacity();
        let seed = ModelContextObservation::HistoryCompacted;
        state.reset_observations(vec![seed.clone()]);
        state.failure(
            old,
            &ModelFailure::new(ModelFailureKind::ContextWindowExceeded, "late"),
        );
        assert_eq!(state.snapshot(), [seed]);
        assert!(state.requests.is_empty());
        println!(
            "model request buckets peak={peak}, after reset={}",
            state.requests.capacity()
        );
        assert!(
            state.requests.capacity() <= 64,
            "admission retained a discarded burst's buckets"
        );
    }
}

#[cfg(test)]
mod receipt_window_tests {
    use super::*;
    use crate::contracts::HISTORY_REF_KEY;
    use crate::model_standard::HistoryPages;

    #[test]
    fn wide_sparse_receipts_keep_duplicate_and_reference_rules() {
        let tool = CanonicalMessage::text(MessageRole::Tool, "result");
        let assistant = CanonicalMessage::text(MessageRole::Assistant, "work");
        let reference = serde_json::json!({ (HISTORY_REF_KEY): "00".repeat(32) });
        let mut rows = Vec::new();
        let mut facts = ModelSteps::new();
        for i in 0..512_u128 {
            facts.insert(
                crate::domain::MessageId::from_u128(i),
                ModelStepUsage {
                    input: i as u32 + 1,
                    cached: Some(1),
                },
            );
        }
        for i in 0..4096_u128 {
            // Colliding buckets are not identities. Most other rows cannot
            // match in the first place.
            let key = if i % 67 == 0 { i % 512 } else { 512 + i % 1024 };
            let id = crate::domain::MessageId::from_u128((1 << 63) | key);
            rows.extend([assistant.clone().with_id(id), tool.clone()]);
        }
        let hit = assistant
            .clone()
            .with_id(crate::domain::MessageId::from_u128(10));
        let cold = assistant
            .clone()
            .with_id(crate::domain::MessageId::from_u128(11));
        let tail = assistant
            .clone()
            .with_id(crate::domain::MessageId::from_u128(12));
        rows[970] = hit.clone();
        rows[1000] = hit.clone();
        rows[1002] = cold.clone().with_metadata(reference.clone());
        rows[1004] = cold.clone();
        rows[1005] = tool.clone().with_metadata(reference);
        rows[1006] = cold;
        rows[1006].role = MessageRole::User;
        let end = rows.len();
        rows[end - 2] = tail.clone();
        let (older, _) = receipt_window_ranges(&rows);
        let mut older_only = ModelSteps::new();
        assert!(collect_older_sparse_receipts(
            older,
            &facts,
            &mut older_only
        ));
        assert_eq!(older_only, ModelSteps::from([(hit.id, facts[&hit.id])]));
        let expected = ModelSteps::from([(hit.id, facts[&hit.id]), (tail.id, facts[&tail.id])]);
        let mut state = ModelContextState::default();
        state.restore_steps(Some(facts));
        assert_eq!(state.steps_for(&rows), Some(expected));
        state.restore_steps(None);
        assert_eq!(state.steps_for(&rows), None);
    }

    #[test]
    fn a_single_older_receipt_keeps_role_and_reference_checks() {
        // The same assistant identity appears in a recent reference, in an
        // older assistant followed by a tool reference, and in a valid pair.
        let mut rows = (0..1_024)
            .map(|_| CanonicalMessage::text(MessageRole::User, "history"))
            .collect::<Vec<_>>();
        let mut answer = CanonicalMessage::text(MessageRole::Assistant, "x".repeat(2_200_000));
        HistoryPages::default()
            .evict(std::slice::from_mut(&mut answer))
            .unwrap();
        assert!(answer.parts.is_cold());
        let tool = CanonicalMessage::text(MessageRole::Tool, "result");
        let reference = serde_json::json!({ (HISTORY_REF_KEY): "00".repeat(32) });
        rows[16] = answer.clone();
        rows[17] = tool.clone().with_metadata(reference.clone());
        rows[100] = answer.clone();
        rows[101] = tool.clone();
        rows[1_022] = answer.clone().with_metadata(reference);
        rows[1_023] = tool;
        let mut state = ModelContextState::default();
        state.restore_steps(Some(ModelSteps::from([(
            answer.id,
            ModelStepUsage {
                input: 42,
                cached: Some(13),
            },
        )])));
        assert_eq!(state.steps_for(&rows).unwrap(), state.steps);
        assert!(rows[100].parts.is_cold());
        rows[100].role = MessageRole::User;
        assert!(state.steps_for(&rows).unwrap().is_empty());
    }

    #[test]
    fn older_receipt_buckets_never_supply_identity_or_override_exact_usage() {
        for dense in [false, true] {
            let mut state = ModelContextState::default();
            let hit = CanonicalMessage::text(MessageRole::Assistant, "work")
                .with_id(crate::domain::MessageId::from_u128(0x101));
            let tool = CanonicalMessage::text(MessageRole::Tool, "result");
            let mut rows = Vec::new();
            let mut steps = ModelSteps::new();
            for i in 1..=16_u128 {
                steps.insert(
                    crate::domain::MessageId::from_u128((i << 8) | (1 + (i - 1) % 8)),
                    ModelStepUsage {
                        input: i as u32,
                        cached: None,
                    },
                );
            }
            for i in 17..=1024 {
                let last = if dense || i % 29 == 0 { 1 } else { 128 };
                rows.push(
                    CanonicalMessage::text(MessageRole::Assistant, "other")
                        .with_id(crate::domain::MessageId::from_u128((i << 8) | last)),
                );
                rows.push(tool.clone());
            }
            rows[1_000] = hit.clone();
            state.restore_steps(Some(steps.clone()));
            assert_eq!(
                state.steps_for(&rows),
                Some(ModelSteps::from([(hit.id, steps[&hit.id])]))
            );
        }
    }

    #[test]
    fn recent_receipts_are_probed_first_without_skipping_any_pair() {
        for rows in [0, 1, 2, 64, 127, 128, 129, 130, 193, 50_002] {
            let messages: Vec<_> = (0..rows)
                .map(|_| CanonicalMessage::text(MessageRole::User, "older text"))
                .collect();
            let (older, recent) = receipt_window_ranges(&messages);
            let mut visits = recent.windows(2).rev().chain(older.windows(2));
            if rows > 128 {
                assert_eq!(visits.next().unwrap()[0].id, messages[rows - 2].id);
                assert_eq!(
                    visits.by_ref().nth(62).unwrap()[0].id,
                    messages[rows - 65].id
                );
            }
            let seen: Vec<_> = visits.map(|pair| pair[0].id).collect();
            let expected: Vec<_> = messages[..rows.saturating_sub(if rows > 128 { 65 } else { 1 })]
                .iter()
                .map(|row| row.id)
                .collect();
            assert_eq!(seen, expected);
        }
    }

    #[test]
    fn receipts_on_both_sides_of_cut_keep_exact_usage_and_do_not_thaw_history() {
        let mut rows: Vec<_> = (0..194)
            .map(|_| CanonicalMessage::text(MessageRole::User, "long preserved prefix"))
            .collect();
        let mut first = CanonicalMessage::text(MessageRole::Assistant, "x".repeat(2_200_000));
        HistoryPages::default()
            .evict(std::slice::from_mut(&mut first))
            .unwrap();
        assert!(first.parts.is_cold());
        rows[0] = first;
        let answer = CanonicalMessage::text(MessageRole::Assistant, "assistant");
        let finish = CanonicalMessage::text(MessageRole::Tool, "tool received");
        rows[1] = finish.clone();
        // Pair starts immediately before the split, so it must stay visible.
        rows[128] = answer.clone();
        rows[129] = finish.clone();
        // Same id near the end but a reference, not a model receipt.
        rows[192] = answer.clone();
        rows[193] = finish.clone();
        rows[193].metadata = serde_json::json!({ (HISTORY_REF_KEY): "ref" }).into();
        let missing = CanonicalMessage::text(MessageRole::Assistant, "not in request");
        let facts = ModelSteps::from([
            (
                rows[0].id,
                ModelStepUsage {
                    input: 30,
                    cached: None,
                },
            ),
            (
                answer.id,
                ModelStepUsage {
                    input: 250,
                    cached: Some(123),
                },
            ),
            (
                missing.id,
                ModelStepUsage {
                    input: 200,
                    cached: None,
                },
            ),
        ]);
        let mut context = ModelContextState::default();
        context.restore_steps(Some(facts.clone()));
        for end in 127..=rows.len() {
            let expected: ModelSteps = rows[..end]
                .windows(2)
                .filter(|p| {
                    p[0].role == MessageRole::Assistant
                        && p[1].role == MessageRole::Tool
                        && !p[0].metadata.is_history_ref()
                        && !p[1].metadata.is_history_ref()
                })
                .filter_map(|p| Some((p[0].id, *facts.get(&p[0].id)?)))
                .collect();
            assert_eq!(context.steps_for(&rows[..end]), Some(expected));
        }
        assert!(rows[0].parts.is_cold());
        context.restore_steps(None);
        assert_eq!(context.steps_for(&rows), None);
    }
}
