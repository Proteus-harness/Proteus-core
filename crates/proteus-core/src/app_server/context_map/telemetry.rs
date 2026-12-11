use std::{
    borrow::Cow,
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
        AppContextUsageCategory, AppContextUsageSnapshot, paths_equal,
    },
    domain::{Event, EventEnvelope, SessionId, TokenUsageSnapshot, TokenUsageSource, TurnId},
};

mod cache;

/// Only log-derived state is reusable: callers supply current history and activity.
#[derive(Clone, Default, Serialize)]
pub(super) struct Telemetry {
    pub tools: AppContextToolSummary,
    pub latest_usage: Option<AppContextUsageSnapshot>,
    pub latest_context: Option<AppContextBuildSnapshot>,
    pub latest_compaction: Option<AppContextCompactionSnapshot>,
    pub diagnostics: Vec<String>,
}

pub(super) fn read(
    path: &Path,
    session_id: Option<SessionId>,
    session_dir: Option<&Path>,
) -> Result<Arc<Telemetry>> {
    let before = cache::SourceStamp::read(path);
    let session = match (session_id, session_dir) {
        (Some(id), _) => SessionFilter::Id(id),
        (None, Some(path)) => SessionFilter::Directory(Cow::Borrowed(path)),
        (None, None) => SessionFilter::Unspecified,
    };
    let scope = (path, &session);
    if let Some(source) = before.as_ref()
        && let Some(telemetry) = cache::get(scope, source)
    {
        return Ok(telemetry);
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
        parse(BufReader::new(file), &session)
            .with_context(|| format!("failed to read {}", path.display()))?,
    );
    // Never label a mixed/replaced read as belonging to a newer source version.
    if let Some(before) = before
        && opened.as_ref() == Some(&before)
        && cache::SourceStamp::read(path).as_ref() == Some(&before)
    {
        cache::insert(scope, before, telemetry.clone());
    }
    Ok(telemetry)
}

fn parse(mut reader: impl BufRead, session: &SessionFilter<'_>) -> Result<Telemetry> {
    let mut telemetry = Telemetry::default();
    let mut names = BTreeSet::new();
    let mut latest_usage = None;
    let mut skipped = 0usize;
    let mut line = String::new();
    while reader.read_line(&mut line)? != 0 {
        if !line.trim().is_empty() {
            match serde_json::from_str::<EventEnvelope>(&line) {
                Ok(envelope) if session.matches(&envelope) => {
                    telemetry.apply(envelope, &mut names, &mut latest_usage);
                }
                Ok(_) => {}
                Err(_) => skipped += 1,
            }
        }
        line.clear();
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

/// Parsing and cache lookup use the same selection. A directory hint is only
/// meaningful without a UUID, and then matches SessionStarted itself.
#[derive(PartialEq, Eq)]
enum SessionFilter<'a> {
    Id(SessionId),
    Directory(Cow<'a, Path>),
    Unspecified,
}

impl SessionFilter<'_> {
    fn matches(&self, envelope: &EventEnvelope) -> bool {
        match self {
            Self::Id(id) => envelope.session_id == *id,
            Self::Directory(dir) => matches!(
                &envelope.event,
                Event::SessionStarted { session_dir: Some(started), .. } if paths_equal(started, dir)
            ),
            Self::Unspecified => false,
        }
    }

    fn owned(&self) -> SessionFilter<'static> {
        match self {
            Self::Id(id) => SessionFilter::Id(*id),
            Self::Directory(dir) => SessionFilter::Directory(Cow::Owned(dir.to_path_buf())),
            Self::Unspecified => SessionFilter::Unspecified,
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
            Event::HistoryCompactionStarted { .. } => {
                self.latest_compaction = Some(Self::compaction_snapshot(
                    "started",
                    envelope.turn_id,
                    envelope.timestamp_ms,
                ));
            }
            Event::HistoryCompactionCompleted { mut report } => {
                let mut snapshot =
                    Self::compaction_snapshot("completed", envelope.turn_id, envelope.timestamp_ms);
                snapshot.summary_present = report.summary.take().is_some();
                report.metadata = Value::Null;
                snapshot.report = Some(report);
                self.latest_compaction = Some(snapshot);
            }
            Event::HistoryCompactionFailed { .. } => {
                self.latest_compaction = Some(Self::compaction_snapshot(
                    "failed",
                    envelope.turn_id,
                    envelope.timestamp_ms,
                ));
            }
            _ => {}
        }
    }

    fn compaction_snapshot(
        status: &str,
        turn_id: Option<TurnId>,
        timestamp: i64,
    ) -> AppContextCompactionSnapshot {
        let mut snapshot = AppContextCompactionSnapshot::new(status);
        snapshot.turn_id = turn_id;
        snapshot.timestamp_ms = Some(timestamp);
        snapshot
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
