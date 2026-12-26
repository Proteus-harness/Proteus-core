use std::{
    collections::BTreeSet,
    fs::File,
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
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

/// The indicator only needs the most recent sample. A chat can append many
/// events per second, invalidating the full-report cache on every read. Try
/// one bounded tail first and leave older, split or missing samples to the
/// normal reader. Never install partial telemetry in the full-report cache.
pub(super) fn recent_usage(
    path: &Path,
    session: SessionId,
) -> Result<Option<AppContextUsageSnapshot>> {
    if let Some(stamp) = cache::SourceStamp::read(path)
        && let Some(report) = cache::get((path, session), &stamp)
    {
        return Ok(report.latest_usage.clone());
    }
    let Ok(mut file) = File::open(path) else {
        return Ok(None);
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Ok(None);
    }
    tail_usage(&mut file, meta.len(), session)
        .with_context(|| format!("failed to read {}", path.display()))
}

const USAGE_TAIL_BYTES: u64 = 64 * 1024;

fn tail_usage(
    file: &mut (impl Read + Seek),
    len: u64,
    session: SessionId,
) -> Result<Option<AppContextUsageSnapshot>> {
    let start = len.saturating_sub(USAGE_TAIL_BYTES);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::with_capacity((len - start) as usize);
    file.take(len - start).read_to_end(&mut bytes)?;
    let mut lines = bytes.split(|b| *b == b'\n');
    if start != 0 {
        lines.next();
    } // Never decode a suffix of a truncated record.
    for line in lines.rev() {
        if let Ok(EventEnvelope {
            session_id,
            turn_id,
            timestamp_ms,
            event: Event::TokenUsageUpdated { usage },
            ..
        }) = serde_json::from_slice(line)
            && session_id == session
        {
            return Ok(Some(
                UsageSample {
                    usage,
                    turn_id,
                    timestamp_ms,
                }
                .into_snapshot(),
            ));
        }
    }
    Ok(None)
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
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line)? != 0 {
        // Decode each record independently. A malformed byte sequence is a
        // malformed log record, not a reason to discard all current telemetry.
        match std::str::from_utf8(&line) {
            Ok(text) if text.trim().is_empty() => {}
            Ok(text) => match serde_json::from_str::<EventEnvelope>(text) {
                Ok(envelope) if envelope.session_id == session => {
                    telemetry.apply(envelope, &mut names, &mut latest_usage);
                }
                Ok(_) => {}
                Err(_) => skipped += 1,
            },
            Err(_) => skipped += 1,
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

fn recycle_line(line: &mut Vec<u8>) {
    // Reuse scratch across consecutive large tool outputs, but release an
    // outlier once smaller events resume. This never limits a record's size.
    if line.capacity() > LARGE_LINE_CAPACITY && line.len() < line.capacity() / 4 {
        *line = Vec::new();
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
    let mut line = vec![b'x'; LARGE_LINE_CAPACITY + 1];
    let capacity = line.capacity();
    recycle_line(&mut line);
    assert!(line.is_empty());
    assert_eq!(line.capacity(), capacity);

    line.extend_from_slice(b"{}\n");
    recycle_line(&mut line);
    assert!(line.is_empty());
    assert_eq!(line.capacity(), 0);
}

#[test]
fn malformed_utf8_does_not_discard_the_rest_of_a_telemetry_log() {
    use crate::domain::{EventContext, new_session_id, new_thread_id};
    use std::io::Write;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("events.jsonl");
    let session = new_session_id();
    let context = EventContext::new(session, new_thread_id(), None);
    let event = |seq, chunks| {
        EventEnvelope::new(
            context.clone(),
            seq,
            Event::ContextBuilt {
                chunks,
                token_estimate: Some(chunks as u32 * 10),
            },
        )
    };
    let mut file = File::create(&path).unwrap();
    serde_json::to_writer(&mut file, &event(1, 1)).unwrap();
    file.write_all(b"\n{\"partial\":\"\xff\"}\n").unwrap();
    file.write_all("\u{2003}\n".as_bytes()).unwrap();
    serde_json::to_writer(&mut file, &event(2, 2)).unwrap();
    drop(file);

    let telemetry = read(&path, session).unwrap();
    let last = telemetry.latest_context.as_ref().unwrap();
    assert_eq!(last.chunks, 2);
    assert_eq!(last.token_estimate, Some(20));
    assert_eq!(
        telemetry.diagnostics,
        ["skipped 1 malformed event log lines"]
    );
}

#[cfg(test)]
mod tail_tests {
    use super::*;
    use crate::domain::{EventContext, ModelRef, new_session_id, new_thread_id};
    use std::io::Cursor;

    #[test]
    fn reads_only_a_bounded_tail_and_skips_other_sessions_and_partial_records() {
        let session = new_session_id();
        let sample = |id, n| {
            serde_json::to_vec(&EventEnvelope::new(
                EventContext::new(id, new_thread_id(), None),
                1,
                Event::TokenUsageUpdated {
                    usage: TokenUsageSnapshot::new(ModelRef::new("fixture", "model"), n, vec![]),
                },
            ))
            .unwrap()
        };
        let mut bytes = vec![b'x'; 8 * 1024 * 1024];
        for line in [
            sample(session, 12),
            sample(session, 34),
            sample(new_session_id(), 56),
            b"{bad".to_vec(),
        ] {
            bytes.push(b'\n');
            bytes.extend(line);
        }
        let len = bytes.len() as u64;
        struct Observed(Cursor<Vec<u8>>, usize);
        impl Read for Observed {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = self.0.read(buf)?;
                self.1 += n;
                Ok(n)
            }
        }
        impl Seek for Observed {
            fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
                self.0.seek(pos)
            }
        }
        let mut reader = Observed(Cursor::new(bytes), 0);
        let usage = tail_usage(&mut reader, len, session).unwrap().unwrap();
        assert_eq!(usage.estimated_input_tokens, 34);
        assert_eq!(reader.1 as u64, USAGE_TAIL_BYTES);
        let mut bytes = sample(session, 78);
        bytes.extend_from_slice(b"\n");
        bytes.extend(vec![b'x'; USAGE_TAIL_BYTES as usize]);
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), bytes).unwrap();
        assert!(recent_usage(file.path(), session).unwrap().is_none());
        let older = super::super::latest_usage(file.path(), session)
            .unwrap()
            .unwrap();
        assert_eq!(older.estimated_input_tokens, 78);
    }
}
