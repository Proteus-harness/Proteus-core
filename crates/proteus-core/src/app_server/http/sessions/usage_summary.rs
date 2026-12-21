//! Bounded projection for frequent usage reads. The caller chooses the model
//! buckets and the long-input boundary; prices and presentation stay outside Core.
use super::{ModelRequestUsage, Result, query_params};
use anyhow::ensure;
use serde::Serialize;

pub(super) struct Options {
    window: usize,
    split: u32,
    models: Vec<String>,
    key: String,
}

#[derive(Default, Serialize)]
pub(super) struct Summary {
    revision: Option<String>,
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

#[derive(Default, Serialize)]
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

#[derive(Default, Serialize)]
struct Group {
    model: String,
    long: bool,
    requests: usize,
    fresh: u64,
    cached: u64,
    written: u64,
    output: u64,
}

impl Options {
    pub(super) fn parse(query: Option<&str>) -> Result<(Self, Option<String>)> {
        let [window, split, names, previous] =
            query_params(query, ["window", "split", "models", "if_current"])?;
        let window = window.as_deref().unwrap_or("20").parse::<usize>()?;
        ensure!((1..=1000).contains(&window), "invalid usage window");
        let split = split.map(|n| n.parse()).transpose()?.unwrap_or(u32::MAX);
        let mut models = Vec::new();
        if let Some(names) = names {
            for name in names.split(',') {
                ensure!(
                    models.len() < 32
                        && (1..=128).contains(&name.len())
                        && !models.iter().any(|m| m == name),
                    "invalid usage model list"
                );
                models.push(name.to_owned());
            }
        }
        // Bind a conditional read to the projection as well as the session.
        let key = proteus_contracts::contracts::storage_value_etag(&serde_json::json!([
            "usage/summary-v1",
            window,
            split,
            &models
        ]))?;
        let previous = previous.as_deref().and_then(|token| {
            let (options, revision) = token.split_once('.')?;
            (options == key && revision.len() == 64).then(|| revision.to_owned())
        });
        Ok((
            Self {
                window,
                split,
                models,
                key,
            },
            previous,
        ))
    }

    pub(super) fn summarize(self, rows: &[ModelRequestUsage], source: Option<String>) -> Summary {
        let mut result = Summary {
            revision: source.map(|source| format!("{}.{source}", self.key)),
            requests: rows.len(),
            ..Default::default()
        };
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
            if !self.models.contains(model) {
                continue;
            }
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
            let index = groups
                .iter()
                .position(|g| g.model == *model && g.long == long)
                .unwrap_or_else(|| {
                    groups.push(Group {
                        model: model.clone(),
                        long,
                        ..Default::default()
                    });
                    groups.len() - 1
                });
            let group = &mut groups[index];
            group.requests += 1;
            group.fresh += u64::from(fresh);
            group.cached += u64::from(cached);
            group.written += u64::from(written);
            group.output += output;
        }
        result
    }
}
