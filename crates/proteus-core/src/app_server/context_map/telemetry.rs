use std::{
    collections::BTreeSet,
    fs::File,
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    ops::Range,
    path::Path,
    sync::Arc,
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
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
/// bounded tails first and leave older or missing samples to the normal
/// reader. Never install partial telemetry in the full-report cache.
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
const USAGE_TOOL_TAIL_BYTES: u64 = 256 * 1024;
const USAGE_EXTENDED_TAIL_BYTES: u64 = 512 * 1024;

#[derive(Deserialize)]
struct UsageCandidate {
    session_id: SessionId,
    #[serde(rename = "event")]
    _event: UsageCandidateEvent,
}

#[derive(Deserialize)]
enum UsageCandidateEvent {
    TokenUsageUpdated(serde::de::IgnoredAny),
}

fn tail_usage(
    file: &mut (impl Read + Seek),
    len: u64,
    session: SessionId,
) -> Result<Option<AppContextUsageSnapshot>> {
    // Keep the small hint cheap. A tool result can push the sample outside
    // it; widen only on a miss, without reexamining complete lines. Include
    // the discarded partial prefix so a record crossing the boundary counts.
    let mut end = len;
    for budget in [
        USAGE_TAIL_BYTES,
        USAGE_TOOL_TAIL_BYTES,
        USAGE_EXTENDED_TAIL_BYTES,
    ] {
        let start = len.saturating_sub(budget);
        let (usage, examined_from) =
            scan_usage_window(file, start..end, session, budget != USAGE_TAIL_BYTES)?;
        if usage.is_some() || start == 0 {
            return Ok(usage);
        }
        end = examined_from;
    }
    Ok(None)
}

const LARGE_USAGE_ROW: usize = 4 * 1024;

fn usage_hint_cannot_match(line: &[u8], session: SessionId) -> bool {
    line.trim_ascii_start().starts_with(b"{")
        && !serde_json::from_slice::<UsageCandidate>(line)
            .is_ok_and(|candidate| candidate.session_id == session)
}

#[cfg(test)]
fn skip_large_unrelated_usage_row(line: &[u8], session: SessionId) -> bool {
    line.len() >= LARGE_USAGE_ROW && usage_hint_cannot_match(line, session)
}

fn scan_usage_window(
    file: &mut (impl Read + Seek),
    range: Range<u64>,
    session: SessionId,
    skip_unrelated_payloads: bool,
) -> Result<(Option<AppContextUsageSnapshot>, u64)> {
    file.seek(SeekFrom::Start(range.start))?;
    let count = range.end - range.start;
    let mut bytes = Vec::with_capacity(count as usize);
    file.take(count).read_to_end(&mut bytes)?;
    let skip = if range.start == 0 {
        0
    } else {
        memchr::memchr(b'\n', &bytes).map_or(bytes.len(), |end| end + 1)
    };
    let examined_from = range.start + skip as u64;
    for line in newest_usage_lines(&bytes[skip..]) {
        // On the wider scan, an unrelated variant need not allocate its
        // tool result or arguments. A possible match is still validated as
        // the ordinary EventEnvelope; neither a hint nor a foreign row wins.
        // Keep the full decoder for accepted sequence-form envelopes.
        if (skip_unrelated_payloads || line.len() >= LARGE_USAGE_ROW)
            && usage_hint_cannot_match(line, session)
        {
            continue;
        }
        if let Ok(EventEnvelope {
            session_id,
            turn_id,
            timestamp_ms,
            event: Event::TokenUsageUpdated { usage },
            ..
        }) = serde_json::from_slice(line)
            && session_id == session
        {
            return Ok((
                Some(
                    UsageSample {
                        usage,
                        turn_id,
                        timestamp_ms,
                    }
                    .into_snapshot(),
                ),
                examined_from,
            ));
        }
    }
    Ok((None, examined_from))
}

// The bounded tail can include one tool record spanning most of a window.
// Search delimiters in byte groups without inspecting JSON or UTF-8 here.
fn newest_usage_lines(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut end = bytes.len();
    memchr::memrchr_iter(b'\n', bytes)
        .map(|separator| separator + 1)
        .chain(Some(0))
        .map(move |start| {
            let line = &bytes[start..end];
            end = start.saturating_sub(1);
            line
        })
}

#[cfg(test)]
#[test]
fn newest_usage_lines_match_slice_rsplit_for_every_subrange() {
    let mut bytes = Vec::new();
    for &width in &[0, 1, 2, 15, 16, 31, 32, 63, 64, 65, 129] {
        bytes.extend(std::iter::repeat_n(b'x', width));
        bytes.extend_from_slice(b"\0\xff\r\n\n");
    }
    for start in 0..=bytes.len() {
        for end in [start, (start + 32).min(bytes.len()), bytes.len()] {
            let window = &bytes[start..end];
            assert_eq!(
                newest_usage_lines(window).collect::<Vec<_>>(),
                window.rsplit(|&b| b == b'\n').collect::<Vec<_>>(),
                "range {start}..{end}"
            );
        }
    }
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
        let reader_capacity = trim_decode_scratch(&mut line);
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
        recycle_line(&mut line, reader_capacity);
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

fn trim_decode_scratch(line: &mut Vec<u8>) -> usize {
    // A line just beyond a large geometric capacity can reserve nearly
    // twice its length. Reclaim substantial slack before the typed JSON
    // decoder allocates the same record's strings. Keep ordinary reuse.
    let len = line.len();
    let capacity = line.capacity();
    if len >= LARGE_LINE_CAPACITY && capacity - len >= len / 2 {
        line.shrink_to_fit();
    }
    capacity
}

#[cfg(test)]
#[test]
fn typed_decode_trims_only_substantial_room_in_oversized_lines() {
    let mut line = Vec::with_capacity(4 * LARGE_LINE_CAPACITY);
    line.resize(2 * LARGE_LINE_CAPACITY + 131_072, b'a');
    *line.last_mut().unwrap() = b'\n';
    let expected = line.clone();
    let reader_capacity = trim_decode_scratch(&mut line);
    assert_eq!(line, expected);
    assert_eq!(line.capacity(), line.len());
    recycle_line(&mut line, reader_capacity);
    assert!(line.is_empty());
    assert_eq!(line.capacity(), reader_capacity);

    let mut ordinary = Vec::with_capacity(2 * LARGE_LINE_CAPACITY);
    ordinary.resize(1_638_400, b'b');
    let capacity = ordinary.capacity();
    trim_decode_scratch(&mut ordinary);
    assert_eq!(ordinary.capacity(), capacity);
}

fn recycle_line(line: &mut Vec<u8>, reader_capacity: usize) {
    // Reuse scratch across consecutive large tool outputs, but release an
    // outlier once smaller events resume. This never limits a record's size.
    if reader_capacity > LARGE_LINE_CAPACITY && line.len() < reader_capacity / 4 {
        *line = Vec::new();
    } else {
        line.clear();
        if reader_capacity > line.capacity() {
            // Decoding finished, so restoring the reader's reserve cannot
            // overlap decoded bodies or alter the next line's growth band.
            let _ = line.try_reserve_exact(reader_capacity);
        }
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
    recycle_line(&mut line, capacity);
    assert!(line.is_empty());
    assert_eq!(line.capacity(), capacity);

    line.extend_from_slice(b"{}\n");
    recycle_line(&mut line, capacity);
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
        bytes.extend(vec![b'x'; USAGE_EXTENDED_TAIL_BYTES as usize]);
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), bytes).unwrap();
        assert!(recent_usage(file.path(), session).unwrap().is_none());
        let older = super::super::latest_usage(file.path(), session)
            .unwrap()
            .unwrap();
        assert_eq!(older.estimated_input_tokens, 78);
    }
    #[test]
    fn extended_tail_recovers_usage_behind_a_large_tool_result() {
        let session = new_session_id();
        let thread = new_thread_id();
        let mut bytes = Vec::new();
        let usage = |id, n| {
            EventEnvelope::new(
                EventContext::new(id, thread, None),
                n as u64,
                Event::TokenUsageUpdated {
                    usage: TokenUsageSnapshot::new(ModelRef::new("fixture", "model"), n, vec![]),
                },
            )
        };
        for item in [usage(session, 50), usage(session, 78)] {
            serde_json::to_writer(&mut bytes, &item).unwrap();
            bytes.push(b'\n');
        }
        let as_object = serde_json::to_value(usage(session, 79)).unwrap();
        let sequence = [
            "schema_version",
            "event_id",
            "session_id",
            "thread_id",
            "turn_id",
            "seq",
            "timestamp_ms",
            "event",
        ]
        .map(|key| &as_object[key]);
        serde_json::to_writer(&mut bytes, &sequence).unwrap();
        bytes.push(b'\n');
        for item in [
            EventEnvelope::new(
                EventContext::new(session, thread, None),
                80,
                Event::ToolFinished {
                    result: crate::domain::ToolResult::ok("tool".into(), "x".repeat(160 * 1024)),
                },
            ),
            usage(new_session_id(), 81),
        ] {
            serde_json::to_writer(&mut bytes, &item).unwrap();
            bytes.push(b'\n');
        }
        // This has a plausible usage discriminator and UUID but is not an
        // EventEnvelope. It must not conceal the older valid sample.
        bytes.extend_from_slice(
            format!(r#"{{"session_id":"{session}","event":{{"TokenUsageUpdated":{{}}}}}}"#)
                .as_bytes(),
        );
        let mut reader = Cursor::new(bytes.as_slice());
        let current = tail_usage(&mut reader, bytes.len() as u64, session)
            .unwrap()
            .unwrap();
        assert_eq!(current.estimated_input_tokens, 79);
        let exact = parse(std::io::BufReader::new(bytes.as_slice()), session).unwrap();
        assert_eq!(
            serde_json::to_value(&current).unwrap(),
            serde_json::to_value(exact.latest_usage).unwrap(),
        );
        assert_eq!(exact.tools.finished, 1);
        assert_eq!(exact.diagnostics, ["skipped 1 malformed event log lines"]);
    }
}

#[cfg(test)]
#[test]
fn recent_usage_large_row_hint_only_filters_definite_non_matches() {
    use crate::domain::{EventContext, ModelRef, ToolResult, new_session_id, new_thread_id};
    use std::io::Cursor;

    let session = new_session_id();
    let context = EventContext::new(session, new_thread_id(), None);
    let usage = TokenUsageSnapshot::new(ModelRef::new("fixture", "model"), 194, vec![])
        .with_phase("π🦀".repeat(1024));
    let record = EventEnvelope::new(context.clone(), 2, Event::TokenUsageUpdated { usage });
    let matched = serde_json::to_vec(&record).unwrap();
    let escaped_variant = String::from_utf8(matched.clone())
        .unwrap()
        .replace("TokenUsageUpdated", "TokenUsageUpd\\u0061ted");
    let object = serde_json::to_value(&record).unwrap();
    let array = [
        "schema_version",
        "event_id",
        "session_id",
        "thread_id",
        "turn_id",
        "seq",
        "timestamp_ms",
        "event",
    ]
    .map(|key| object[key].clone());
    let array = serde_json::to_vec(&array).unwrap();
    assert!(serde_json::from_slice::<EventEnvelope>(&array).is_ok());

    let unrelated = serde_json::to_vec(&EventEnvelope::new(
        context,
        3,
        Event::ToolFinished {
            result: ToolResult::ok("fixture".into(), "TokenUsageUpdated\\nπ".repeat(2048)),
        },
    ))
    .unwrap();
    assert!(skip_large_unrelated_usage_row(&unrelated, session));
    assert!(skip_large_unrelated_usage_row(&matched, new_session_id()));
    let mut invalid_candidate = object;
    invalid_candidate["thread_id"] = serde_json::json!(4);
    let invalid_candidate = serde_json::to_vec(&invalid_candidate).unwrap();
    assert!(!skip_large_unrelated_usage_row(&invalid_candidate, session));

    for bytes in [
        matched.as_slice(),
        escaped_variant.as_bytes(),
        array.as_slice(),
    ] {
        assert!(!skip_large_unrelated_usage_row(bytes, session));
        let log = [bytes, b"\n", &unrelated, b"\n", &invalid_candidate, b"\n"].concat();
        let len = log.len() as u64;
        assert!(len < USAGE_TAIL_BYTES);
        let usage = tail_usage(&mut Cursor::new(log), len, session)
            .unwrap()
            .unwrap();
        assert_eq!(usage.estimated_input_tokens, 194);
    }
}
