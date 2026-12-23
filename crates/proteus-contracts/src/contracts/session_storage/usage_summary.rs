//! Bounded, read-only projection of a single pinned usage ledger. Both the
//! storage worker and legacy host fallback use the same arithmetic and order.
use super::StorageSnapshot;
use crate::domain::ModelRequestUsage;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

const MAX_MODELS: usize = 32;
const _: () = assert!(MAX_MODELS * 2 < u8::MAX as usize);

pub const SESSION_STORAGE_USAGE_SUMMARY_FEATURE: &str = "session_storage.usage_summary.v1";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageSummaryQuery {
    pub window: usize,
    pub split: u32,
    pub models: Vec<String>,
}

/// A negotiated extension of `read_usage`, not another journal operation.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageSummaryReply {
    pub snapshot: StorageSnapshot,
    pub query: UsageSummaryQuery,
    pub totals: UsageSummary,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageSummary {
    requests: usize,
    input: Option<u64>,
    output: Option<u64>,
    cache_input: u64,
    cache_hits: u64,
    cache_unmeasured: usize,
    mean: Average,
    recent: Average,
    last: Option<f64>,
    groups: Vec<Group>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Average {
    sum: f64,
    n: usize,
}

impl Average {
    fn add(&mut self, ratio: f64) {
        self.sum += ratio;
        self.n += 1;
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Group {
    model: String,
    long: bool,
    requests: usize,
    fresh: u64,
    cached: u64,
    written: u64,
    output: u64,
}

impl UsageSummaryQuery {
    pub fn validate(&self) -> Result<()> {
        ensure!((1..=1000).contains(&self.window), "invalid usage window");
        ensure!(
            self.models.len() <= MAX_MODELS
                && self
                    .models
                    .iter()
                    .enumerate()
                    .all(|(i, name)| (1..=128).contains(&name.len())
                        && !name.contains(',')
                        && !self.models[..i].contains(name)),
            "invalid usage model list"
        );
        Ok(())
    }

    pub fn summarize(&self, rows: &[ModelRequestUsage]) -> UsageSummary {
        let mut result = UsageSummary {
            requests: rows.len(),
            ..Default::default()
        };
        // Index the requested names only for a large model list and ledger.
        // Short summaries keep the inexpensive linear lookup, and neither
        // path copies row keys or changes the first-seen order of groups.
        let model_indexes = (self.models.len() > 8 && rows.len() >= 512).then(|| {
            self.models
                .iter()
                .map(String::as_str)
                .enumerate()
                .map(|(i, name)| (name, i))
                .collect::<HashMap<_, _>>()
        });
        let mut group_indexes = [[u8::MAX; 2]; MAX_MODELS];
        for (i, row) in rows.iter().enumerate() {
            let Some(usage) = &row.usage else {
                result.cache_unmeasured += 1;
                continue;
            };
            let input = usage.input_tokens;
            let output = u64::from(usage.output_tokens);
            *result.input.get_or_insert(0) += u64::from(input);
            *result.output.get_or_insert(0) += output;
            // Absent cache telemetry is not a measured zero. A known zero
            // input cannot affect the weighted hit rate or its coverage.
            if input > 0 {
                if let Some(cached) = usage.cached_input_tokens.filter(|&c| c <= input) {
                    result.cache_input += u64::from(input);
                    result.cache_hits += u64::from(cached);
                    let ratio = f64::from(cached) / f64::from(input);
                    result.mean.add(ratio);
                    if rows.len() - i <= self.window {
                        result.recent.add(ratio);
                    }
                    if i + 1 == rows.len() {
                        result.last = Some(ratio);
                    }
                } else {
                    result.cache_unmeasured += 1;
                }
            }
            let model = &row.model.model;
            let position = match &model_indexes {
                Some(index) => index.get(model.as_str()).copied(),
                None if self.models.len() == 1 => (self.models[0] == *model).then_some(0),
                None => self.models.iter().position(|name| name == model),
            };
            let Some(slots) = position.and_then(|pos| group_indexes.get_mut(pos)) else {
                continue;
            };
            let cached = usage.cached_input_tokens.unwrap_or(0);
            let written = usage.cache_creation_input_tokens.unwrap_or(0);
            let Some(fresh) = input
                .checked_sub(cached)
                .and_then(|n| n.checked_sub(written))
            else {
                continue;
            };
            let long = input > self.split;
            let groups = &mut result.groups;
            let index = &mut slots[usize::from(long)];
            if *index == u8::MAX {
                // At most two buckets per accepted model, so all positions fit.
                *index = groups.len() as u8;
                groups.push(Group {
                    model: model.clone(),
                    long,
                    ..Default::default()
                });
            }
            let group = &mut groups[usize::from(*index)];
            group.requests += 1;
            group.fresh += u64::from(fresh);
            group.cached += u64::from(cached);
            group.written += u64::from(written);
            group.output += output;
        }
        result
    }
}

impl UsageSummaryReply {
    pub fn checked(
        self,
        snapshot: &StorageSnapshot,
        query: &UsageSummaryQuery,
    ) -> Result<UsageSummary> {
        ensure!(
            &self.snapshot == snapshot && &self.query == query,
            "usage summary belongs to another snapshot or query"
        );
        let s = &self.totals;
        let valid = |avg: &Average| (0.0..=avg.n as f64).contains(&avg.sum);
        ensure!(
            s.requests as u64 <= snapshot.revision.session_seq
                && s.input.is_some() == s.output.is_some()
                && s.cache_hits <= s.cache_input
                && s.cache_input <= s.input.unwrap_or(0)
                && s.mean.n <= s.requests
                && s.cache_unmeasured <= s.requests - s.mean.n
                && s.recent.n <= s.mean.n.min(query.window)
                && valid(&s.mean)
                && valid(&s.recent)
                && s.last
                    .is_none_or(|r| s.recent.n > 0 && (0.0..=1.0).contains(&r))
                && (s.input.is_some() || s.cache_unmeasured == s.requests)
                && s.groups.len() <= 2 * query.models.len(),
            "invalid usage summary"
        );
        let mut requests = s.requests;
        let mut input = s.input.unwrap_or_default();
        let mut output = s.output.unwrap_or_default();
        for (i, g) in s.groups.iter().enumerate() {
            ensure!(
                query.models.contains(&g.model)
                    && g.requests > 0
                    && g.requests <= requests
                    && !s.groups[..i]
                        .iter()
                        .any(|p| p.model == g.model && p.long == g.long)
                    && g.output <= output,
                "invalid usage group"
            );
            requests -= g.requests;
            output -= g.output;
            input = input
                .checked_sub(g.fresh)
                .and_then(|v| v.checked_sub(g.cached))
                .and_then(|v| v.checked_sub(g.written))
                .ok_or_else(|| anyhow::anyhow!("usage group exceeds total input"))?;
        }
        Ok(self.totals)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        contracts::ModelCallOrigin,
        domain::{ModelRef, ModelUsageStatus, new_exchange_id},
        model_standard::TokenUsage,
    };

    #[test]
    fn indexed_summary_preserves_first_seen_buckets_and_optional_usage() {
        let requests: Vec<_> = (0..640)
            .map(|i| {
                let (model, input) = match i % 5 {
                    0 => ("b", 40),
                    1 => ("a", 20),
                    2 => ("b", 20),
                    3 => ("a", 40),
                    _ => ("unlisted", 10),
                };
                ModelRequestUsage {
                    exchange_id: new_exchange_id(),
                    turn_id: None,
                    model: ModelRef::new("fixture", model),
                    origin: ModelCallOrigin::Direct,
                    started_at_ms: i,
                    finished_at_ms: Some(i + 1),
                    status: ModelUsageStatus::Completed,
                    finish_reason: None,
                    usage: (i % 13 != 12).then(|| {
                        TokenUsage::new(input, 3)
                            .with_cached_input_tokens((i % 11 != 10).then_some(4))
                            .with_cache_creation_input_tokens(Some(3))
                    }),
                    message_count: 1,
                    tool_count: 0,
                    reasoning_effort: None,
                    max_output_tokens: None,
                }
            })
            .collect();
        let summary = |models: &str| {
            let query = UsageSummaryQuery {
                window: 20,
                split: 30,
                models: models.split(',').map(str::to_owned).collect(),
            };
            query.validate().unwrap();
            query.summarize(&requests)
        };
        let linear = summary("a,b");
        let indexed = summary("a,b,c,d,e,f,g,h,i");
        assert_eq!(indexed, linear);
        let buckets: Vec<_> = indexed
            .groups
            .iter()
            .map(|g| (g.model.as_str(), g.long))
            .collect();
        assert_eq!(
            buckets,
            [("b", true), ("a", false), ("b", false), ("a", true)]
        );
    }
}
