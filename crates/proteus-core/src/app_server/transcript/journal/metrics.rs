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
        for request in skipped {
            if request.origin == ModelCallOrigin::Direct
                && request.status == ModelUsageStatus::Completed
                && request.turn_id.is_some()
            {
                self.deferred.insert(request.exchange_id, request);
            }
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
        if matches!(entry, JournalEntry::TurnOpened(_))
            && (!self.unread.is_empty() || !self.deferred.is_empty())
        {
            self.turns.entry(turn).or_default();
        }
        if let JournalEntry::HistoryMutated(mutation) = entry
            && super::resets_transcript(mutation)
        {
            self.turns.clear();
        }
        if let JournalEntry::ModelResponseRecorded(response) = entry
            && let Some(request) = self.request(response.exchange_id)
            && request.turn_id == Some(turn)
            && request.origin == ModelCallOrigin::Direct
            && request.status == ModelUsageStatus::Completed
        {
            self.turns.entry(turn).or_default().add(request);
        }
        // Steering can commit its user row *after* the already-rendered
        // model answer. Deduplication emits no second copy of the answer.
        if let Some(active) = self.turns.get_mut(&turn)
            && let Some(added) = rows.get(before..)
            && let Some(index) = added.iter().rposition(|row| row.role != "user")
        {
            active.row = Some(before + index);
        }
        if matches!(entry, JournalEntry::TurnSettled(_))
            && let Some(done) = self.turns.remove(&turn)
            && let Some(row) = done.row.and_then(|i| rows.get_mut(i))
        {
            row.turn_metrics = done.metrics;
        }
    }
}

impl Turn {
    fn add(&mut self, request: &ModelRequestUsage) {
        let metrics = self.metrics.get_or_insert_with(|| {
            Box::new(AppTurnMetrics {
                models: Vec::new(),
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
        // Partial usage would overstate or understate the rate. Keep the
        // actual model names even when the totals cannot be established.
        let totals = metrics
            .output_tokens
            .zip(metrics.elapsed_ms)
            .zip(request.usage.as_ref())
            .zip(elapsed)
            .and_then(|(((tokens, ms), usage), duration)| {
                Some((
                    tokens.checked_add(u64::from(usage.output_tokens))?,
                    ms.checked_add(duration as u64)?,
                ))
            });
        (metrics.output_tokens, metrics.elapsed_ms) = totals.unzip();
    }
}
