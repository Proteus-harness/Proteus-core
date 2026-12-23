use std::{
    collections::BTreeSet,
    fs::File,
    io::{BufRead, BufReader},
    path::Path,
    sync::Arc,
};

use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::Value;

use crate::{
    app_server::{
        AppContextBuildSnapshot, AppContextCompactionSnapshot, AppContextToolSummary,
        AppContextUsageCategory, AppContextUsageSnapshot,
    },
    domain::{
        Event, EventEnvelope, HistoryCompactionReport, SessionId, TokenUsageSnapshot,
        TokenUsageSource, TurnId,
    },
};

mod cache;

const LARGE_LINE_CAPACITY: usize = 1024 * 1024;

/// Only log-derived state is reusable: callers supply current history and activity.
#[derive(Clone, Default, Serialize)]
pub(super) struct Telemetry {
    pub tools: AppContextToolSummary,
    pub latest_usage: Option<AppContextUsageSnapshot>,
    pub latest_context: Option<AppContextBuildSnapshot>,
    pub latest_compaction: Option<AppContextCompactionSnapshot>,
    pub diagnostics: Vec<String>,
}

/// Both the live runtime and stored sessions supply the authoritative UUID.
/// A directory is display metadata, not a fallback identity for log events.
pub(super) fn read(path: &Path, session: SessionId) -> Result<Arc<Telemetry>> {
    let before = cache::SourceStamp::read(path);
    let scope = (path, session);
    if let Some(source) = before.as_ref()
        && let Some(telemetry) = cache::get(scope, source)
    {
        return Ok(telemetry);
    }
    // Concurrent requests often race on the first display after a session
    // switch. Wait only for this log and session, then retry the cache using
    // a fresh source observation, not the stamp taken before waiting.
    let read_gate = before.as_ref().map(|_| cache::read_gate(scope));
    let mut read = read_gate
        .as_ref()
        .map(|gate| gate.lock().unwrap_or_else(|poison| poison.into_inner()));
    let before = if read.is_some() {
        cache::SourceStamp::read(path)
    } else {
        before
    };
    if let Some(source) = before.as_ref() {
        if let Some((stamp, telemetry)) = read.as_deref().and_then(Option::as_ref)
            && stamp == source
        {
            return Ok(Arc::clone(telemetry));
        }
        if let Some(telemetry) = cache::get(scope, source) {
            return Ok(telemetry);
        }
    }
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Arc::new(Telemetry {
                diagnostics: vec!["event log not found; using session history only".to_owned()],
                ..Default::default()
            }));
        }
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read {}", path.display()));
        }
    };
    let opened = file
        .metadata()
        .ok()
        .and_then(cache::SourceStamp::from_metadata);
    let telemetry = Arc::new(
        parse(BufReader::new(file), session)
            .with_context(|| format!("failed to read {}", path.display()))?,
    );
    // Never label a mixed/replaced read as belonging to a newer source version.
    if let Some(before) = before
        && opened.as_ref() == Some(&before)
        && cache::SourceStamp::read(path).as_ref() == Some(&before)
    {
        if let Some(read) = read.as_deref_mut() {
            // Oversized views can still satisfy in-flight readers, without
            // bypassing the long-lived cache's ordinary memory budget.
            *read = Some((before.clone(), Arc::clone(&telemetry)));
        }
        cache::insert(scope, before, telemetry.clone());
    }
    Ok(telemetry)
}

fn parse(mut reader: impl BufRead, session: SessionId) -> Result<Telemetry> {
    let mut telemetry = Telemetry::default();
    let mut names = BTreeSet::new();
    let mut latest_usage = None;
    let mut skipped = 0usize;
    let mut line = String::new();
    while reader.read_line(&mut line)? != 0 {
        if !line.trim().is_empty() {
            match serde_json::from_str::<EventEnvelope>(&line) {
                Ok(envelope) if envelope.session_id == session => {
                    telemetry.apply(envelope, &mut names, &mut latest_usage);
                }
                Ok(_) => {}
                Err(_) => skipped += 1,
            }
        }
        recycle_line(&mut line);
    }
    // Only the last matching usage event contributes categories to the response.
    telemetry.latest_usage = latest_usage.map(UsageSample::into_snapshot);
    telemetry.tools.names = names.into_iter().collect();
    if skipped > 0 {
        telemetry
            .diagnostics
            .push(format!("skipped {skipped} malformed event log lines"));
    }
    Ok(telemetry)
}

fn recycle_line(line: &mut String) {
    // Reuse scratch across consecutive large tool outputs, but release an
    // outlier once smaller events resume. This never limits a record's size.
    if line.capacity() > LARGE_LINE_CAPACITY && line.len() < line.capacity() / 4 {
        *line = String::new();
    } else {
        line.clear();
    }
}

impl Telemetry {
    fn apply(
        &mut self,
        envelope: EventEnvelope,
        names: &mut BTreeSet<String>,
        latest_usage: &mut Option<UsageSample>,
    ) {
        let mut note_compaction = |status: &str, report: Option<HistoryCompactionReport>| {
            let mut snapshot = AppContextCompactionSnapshot::new(status);
            snapshot.turn_id = envelope.turn_id;
            snapshot.timestamp_ms = Some(envelope.timestamp_ms);
            if let Some(mut report) = report {
                snapshot.summary_present = report.summary.take().is_some();
                report.metadata = Value::Null;
                snapshot.report = Some(report);
            }
            self.latest_compaction = Some(snapshot);
        };
        match envelope.event {
            Event::ToolCallRequested { call, .. } => {
                self.tools.requested += 1;
                names.insert(call.name);
            }
            Event::ToolFinished { result } => {
                self.tools.finished += 1;
                if !result.ok {
                    self.tools.failed += 1;
                }
            }
            Event::ContextBuilt {
                chunks,
                token_estimate,
            } => {
                let mut context = AppContextBuildSnapshot::new(chunks);
                context.token_estimate = token_estimate;
                context.turn_id = envelope.turn_id;
                context.timestamp_ms = Some(envelope.timestamp_ms);
                self.latest_context = Some(context);
            }
            Event::TokenUsageUpdated { usage } => {
                *latest_usage = Some(UsageSample {
                    usage,
                    turn_id: envelope.turn_id,
                    timestamp_ms: envelope.timestamp_ms,
                });
            }
            Event::HistoryCompactionStarted { .. } => note_compaction("started", None),
            Event::HistoryCompactionCompleted { report } => {
                note_compaction("completed", Some(report))
            }
            Event::HistoryCompactionFailed { .. } => note_compaction("failed", None),
            _ => {}
        }
    }
}

struct UsageSample {
    usage: TokenUsageSnapshot,
    turn_id: Option<TurnId>,
    timestamp_ms: i64,
}

impl UsageSample {
    fn into_snapshot(self) -> AppContextUsageSnapshot {
        let Self {
            usage,
            turn_id,
            timestamp_ms,
        } = self;
        let mut snapshot = AppContextUsageSnapshot::new(
            usage.model.provider,
            usage.model.model,
            usage.estimated_input_tokens,
            source_label(usage.source),
        );
        snapshot.phase = usage.phase;
        snapshot.max_input_tokens = usage.max_input_tokens;
        snapshot.compaction_trigger_tokens = usage.compaction_trigger_tokens;
        snapshot.categories = usage
            .categories
            .into_iter()
            .map(|category| {
                AppContextUsageCategory::new(category.name, category.tokens)
                    .with_source(source_label(category.source))
            })
            .collect();
        snapshot.actual = usage.actual;
        snapshot.turn_id = turn_id;
        snapshot.timestamp_ms = Some(timestamp_ms);
        snapshot
    }
}

fn source_label(source: TokenUsageSource) -> &'static str {
    match source {
        TokenUsageSource::Estimated => "estimated",
        TokenUsageSource::Provider => "provider",
        TokenUsageSource::Mixed => "mixed",
        _ => "unknown",
    }
}

#[test]
fn telemetry_releases_large_scratch_when_short_records_resume() {
    let mut line = "x".repeat(LARGE_LINE_CAPACITY + 1);
    let capacity = line.capacity();
    recycle_line(&mut line);
    assert!(line.is_empty());
    assert_eq!(line.capacity(), capacity);

    line.push_str("{}\n");
    recycle_line(&mut line);
    assert!(line.is_empty());
    assert_eq!(line.capacity(), 0);
}
