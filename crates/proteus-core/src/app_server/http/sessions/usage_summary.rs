//! Bounded projection for frequent usage reads. The caller chooses the model
//! buckets and the long-input boundary; prices and presentation stay outside Core.
use super::{HttpResponse, Result, StatusCode, json_response, query_params};
use crate::core::{SessionStore, session_read_cache::SourceFingerprint};
use proteus_contracts::contracts::{SessionLocator, UsageSummary, UsageSummaryQuery};
use serde::Serialize;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Instant,
};

#[cfg(test)]
mod tests;

// Keep only the most recent bounded projection per locator, never the ledger,
// a session owner, a writer lease or an open snapshot. Even a client that
// missed the first response can retry without supplying a conditional token.
struct Cached {
    key: String,
    source: SourceFingerprint,
    summary: Option<Summary>,
    check_started: Instant,
}

impl Cached {
    fn current(&self, previous: Option<&str>) -> bool {
        previous.is_some() && self.source.revision().as_deref() == previous
    }

    fn response(&self, previous: Option<&str>) -> Result<HttpResponse> {
        if self.current(previous) {
            return Ok(json_response(
                StatusCode::OK,
                &serde_json::json!({"unchanged":true}),
            ));
        }
        let summary = self
            .summary
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing usage summary"))?;
        Ok(json_response(StatusCode::OK, summary))
    }
}

type Slot = Arc<tokio::sync::Mutex<Option<Cached>>>;

#[derive(Default)]
pub(in super::super) struct SummaryReads(Mutex<VecDeque<(SessionLocator, Slot)>>);

impl SummaryReads {
    fn admit(&self, session: &SessionLocator) -> Option<Slot> {
        const SESSIONS: usize = 32;
        const READERS: usize = 8;
        let mut slots = self.0.lock().unwrap();
        let slot = if let Some(i) = slots.iter().position(|(id, _)| id == session) {
            // One reference belongs to this registry. Every other reference
            // is either an async waiter or the one admitted blocking worker.
            if Arc::strong_count(&slots[i].1) > READERS {
                return None;
            }
            slots.remove(i)?.1
        } else {
            if slots.len() == SESSIONS {
                let idle = slots
                    .iter()
                    .position(|(_, slot)| Arc::strong_count(slot) == 1)?;
                slots.remove(idle);
            }
            Slot::default()
        };
        slots.push_back((session.clone(), slot.clone()));
        Some(slot)
    }

    pub(super) async fn read(
        &self,
        store: SessionStore,
        options: Options,
        previous: Option<String>,
    ) -> Result<HttpResponse> {
        let arrived = Instant::now();
        let Some(slot) = self.admit(&store.descriptor.session) else {
            return Ok(super::super::responses::error_response(
                StatusCode::TOO_MANY_REQUESTS,
                "too many pending usage summaries",
            ));
        };
        // Cancellation drops a waiter before it can enqueue a blocking job.
        // Once admitted, the worker itself owns the gate and publishes even
        // after a disconnect. Followers must still verify the current source.
        let mut slot = slot.lock_owned().await;
        let matches = |entry: &Cached| {
            entry.key == options.key
                && (entry.summary.is_some() || entry.current(previous.as_deref()))
        };
        // Share a check only if it began *after* this request arrived. A
        // caller joining a slow snapshot may already have seen a newer commit.
        if let Some(entry) = slot.as_ref().filter(|entry| matches(entry))
            && entry.check_started > arrived
        {
            return entry.response(previous.as_deref());
        }
        let known = slot.take().filter(matches);
        tokio::task::spawn_blocking(move || {
            let check_started = Instant::now();
            let key = options.key.clone();
            let (source, summary) = store.project_usage_if_changed(
                previous.as_deref(),
                known.as_ref().map(|entry| &entry.source),
                &options.query,
            )?;
            let summary = summary
                .map(|totals| Summary {
                    revision: source.revision().map(|stamp| format!("{key}.{stamp}")),
                    totals,
                })
                .or_else(|| known.filter(|entry| entry.source == source)?.summary);
            slot.insert(Cached {
                key,
                source,
                summary,
                check_started,
            })
            .response(previous.as_deref())
        })
        .await?
    }
}

pub(super) struct Options {
    query: UsageSummaryQuery,
    key: String,
}

#[derive(Serialize)]
struct Summary {
    revision: Option<String>,
    #[serde(flatten)]
    totals: UsageSummary,
}

impl Options {
    pub(super) fn parse(query: Option<&str>) -> Result<(Self, Option<String>)> {
        let [window, split, names, previous] =
            query_params(query, ["window", "split", "models", "if_current"])?;
        let window = window.as_deref().unwrap_or("20").parse::<usize>()?;
        let split = split.map(|n| n.parse()).transpose()?.unwrap_or(u32::MAX);
        let models = names
            .as_deref()
            .map(|s| s.split(',').take(33).map(str::to_owned).collect())
            .unwrap_or_default();
        let query = UsageSummaryQuery {
            window,
            split,
            models,
        };
        query.validate()?;
        // Bind a conditional read to the projection as well as the session.
        let key = proteus_contracts::contracts::storage_value_etag(&serde_json::json!([
            "usage/summary-v1",
            window,
            split,
            &query.models
        ]))?;
        let previous = previous.as_deref().and_then(|token| {
            let (options, revision) = token.split_once('.')?;
            (options == key && revision.len() == 64).then(|| revision.to_owned())
        });
        Ok((Self { query, key }, previous))
    }
}
