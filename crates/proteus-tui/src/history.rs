//! Keep the native store’s directional cursor contract while reading the
//! display projection owned by Core. Rows must retain identity after a prepend.
use crate::{
    events::{error, error_from_printable, stable, tokens},
    text::printable,
    transport::Client,
};
use proteus_contracts::app_protocol::{AppTranscriptMessage, AppTranscriptTool};
use serde_json::{Value, json};
use std::{collections::VecDeque, ops::Range, path::Path};

pub(crate) const STALE_CURSOR_TAG: &str = "ProteusHistoryCursorStale";

#[derive(Debug)]
pub(crate) struct StaleCursor;

impl std::fmt::Display for StaleCursor {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("История обновилась. Нажмите End, чтобы перейти к последним сообщениям.")
    }
}

impl std::error::Error for StaleCursor {}

/// Private coordinate space for a chat, not a storage revision token.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct CursorScope {
    epoch: u128,
    named: bool,
}

impl Default for CursorScope {
    fn default() -> Self {
        Self::new(false)
    }
}

impl CursorScope {
    fn new(named: bool) -> Self {
        Self {
            epoch: uuid::Uuid::new_v4().as_u128(),
            named,
        }
    }

    pub(crate) fn update(&mut self, named: bool, same_coordinates: bool) {
        if self.named != named || !same_coordinates {
            *self = Self::new(named);
        }
    }

    pub(crate) fn require(self, current: Self) -> anyhow::Result<()> {
        if self != current {
            return Err(StaleCursor.into());
        }
        Ok(())
    }

    fn validate(self, suffix: Option<&str>) -> anyhow::Result<()> {
        let Some(suffix) = suffix else {
            // Chat positions without an epoch cannot be verified as
            // belonging to any coordinate space. Child cursors are separate.
            return Err(StaleCursor.into());
        };
        let mode = suffix.as_bytes().first().copied();
        anyhow::ensure!(
            matches!(mode, Some(b'p' | b'n')),
            "Некорректная позиция в истории"
        );
        let number = &suffix[1..];
        anyhow::ensure!(
            !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()),
            "Некорректная позиция в истории"
        );
        let epoch = number.parse::<u128>()?;
        if mode != Some(self.mode() as u8) || epoch != self.epoch {
            return Err(StaleCursor.into());
        }
        Ok(())
    }

    fn mode(self) -> char {
        if self.named { 'n' } else { 'p' }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Window {
    pub start: usize,
    pub end: usize,
    pub asc: bool,
    pub total: usize,
    scope: Option<CursorScope>,
}

impl Window {
    /// A cursor also encodes whether a page lies before or after its cut.
    /// OpenCode only sends `order` on the first request, including Home.
    pub fn new(query: &str, total: usize, limit: usize) -> anyhow::Result<Self> {
        Self::new_in(query, total, limit, None)
    }

    pub(crate) fn new_scoped(
        query: &str,
        total: usize,
        limit: usize,
        scope: CursorScope,
    ) -> anyhow::Result<Self> {
        Self::new_in(query, total, limit, Some(scope))
    }

    fn new_in(
        query: &str,
        total: usize,
        limit: usize,
        scope: Option<CursorScope>,
    ) -> anyhow::Result<Self> {
        use crate::bridge::query as get;
        let (asc, before, index) = if let Some(cursor) = get(query, "cursor") {
            let (code, n) = cursor
                .split_once('_')
                .ok_or_else(|| anyhow::anyhow!("Некорректная позиция в истории"))?;
            anyhow::ensure!(
                matches!(code, "ab" | "aa" | "db" | "da"),
                "Некорректное направление"
            );
            let index = if let Some(scope) = scope {
                let (index, suffix) = n
                    .split_once('.')
                    .map_or((n, None), |(idx, suffix)| (idx, Some(suffix)));
                let index = index.parse::<usize>()?;
                scope.validate(suffix)?;
                index
            } else {
                n.parse::<usize>()?
            };
            (code.starts_with('a'), code.ends_with('b'), index.min(total))
        } else {
            let asc = get(query, "order").as_deref() == Some("asc");
            (asc, !asc, if asc { 0 } else { total })
        };
        let (start, end) = if before {
            (index.saturating_sub(limit), index)
        } else {
            (index, index.saturating_add(limit).min(total))
        };
        Ok(Self {
            start,
            end,
            asc,
            total,
            scope,
        })
    }

    /// Intersection with the resident suffix, expressed in local row indices.
    pub fn resident(self, base: usize) -> Range<usize> {
        self.start.saturating_sub(base)..self.end.saturating_sub(base)
    }

    /// The response always owns a suffix of [start, end). Client::older
    /// validates the revision and exact boundary before we prepend a page.
    pub async fn load_older(
        self,
        api: &Client,
        dir: &Path,
        revision: &str,
        rows: Vec<AppTranscriptMessage>,
    ) -> anyhow::Result<Vec<AppTranscriptMessage>> {
        let mut rows = VecDeque::from(rows);
        while rows.len() < self.end - self.start {
            let before = self.end - rows.len();
            let missing = before - self.start;
            let page = api.older(dir, revision, before, missing).await?;
            // Keep the window exact even if an older backend over-returns.
            for row in page.messages.into_iter().rev().take(missing) {
                rows.push_front(row);
            }
        }
        Ok(rows.into())
    }

    fn cursors(self) -> Value {
        let order = if self.asc { 'a' } else { 'd' };
        let cursor = |side, index| match self.scope {
            Some(scope) => format!("{order}{side}_{index}.{}{}", scope.mode(), scope.epoch),
            None => format!("{order}{side}_{index}"),
        };
        let older = (self.start > 0 && self.start < self.end).then(|| cursor('b', self.start));
        let newer = (self.end < self.total && self.start < self.end).then(|| cursor('a', self.end));
        let (next, previous) = if self.asc {
            (newer, older)
        } else {
            (older, newer)
        };
        json!({"previous":previous, "next":next})
    }
}

pub fn page(
    sid: &str,
    rows: Vec<AppTranscriptMessage>,
    model: &Value,
    window: Window,
    idle: bool,
    links: &crate::children::Children,
) -> Value {
    let mut messages = Vec::with_capacity(rows.len());
    let mut next_is_user = false;
    for (offset, row) in rows.into_iter().enumerate().rev() {
        let i = window.start + offset;
        let child = links.project(sid, &row);
        let (streaming, measured) = (row.streaming, row.turn_metrics.is_some());
        let (is_user, is_assistant) = (row.role == "user", row.role == "assistant");
        let data = message(sid, i, row, model, child);
        // A session can span days. OpenCode measures duration from the first
        // user prompt since the last idle marker. Keep markers tied to their
        // row so a page boundary cannot duplicate or lose them.
        if !streaming
            && (measured || is_assistant && (next_is_user || i + 1 == window.total && idle))
        {
            let time = data["time"]["completed"]
                .as_u64()
                .or_else(|| data["time"]["created"].as_u64())
                .unwrap_or(0);
            messages.push(json!({"id":stable("msg",&format!("{sid}-idle-{i}")),
                "type":"idle","outcome":"succeeded","time":{"created":time}}));
        }
        messages.push(data);
        next_is_user = is_user;
    }
    if window.asc {
        messages.reverse();
    }
    let mut page = json!({"data":null,"cursor":window.cursors()});
    page["data"] = Value::Array(messages);
    page
}

pub fn tool_input(input: &Value) -> Value {
    owned_tool_input(input.clone())
}

fn owned_tool_input(input: Value) -> Value {
    if input.is_object() {
        input
    } else {
        Value::Object([("value".into(), input)].into_iter().collect())
    }
}

pub(crate) fn parent_metadata(parent: &str) -> Value {
    json!({"proteus":{"parentCallId":parent}})
}

// Move each finished subtree into its parent. Passing a Value to json!
// would serialize the entire tool input and result again at every level.
fn tool_part(id: &str, name: &str, state: Value, time: Value) -> Value {
    let mut part = json!({"type":"tool","id":id,"name":name,"state":null,"time":null});
    part["state"] = state;
    part["time"] = time;
    part
}

fn tool(row: AppTranscriptTool, at: u64) -> Value {
    let launch = crate::children::launch(&row.name);
    let name = if launch { "task" } else { &row.name };
    let source = row.effective_args.as_ref().unwrap_or(&row.args);
    let description = (launch && source["description"].is_null()).then(|| {
        crate::children::description(&row.args)
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .take(140)
            .collect::<String>()
    });
    let mut args = owned_tool_input(row.effective_args.unwrap_or(row.args));
    if let Some(description) = description {
        args["description"] = Value::String(description);
    }
    let output = || printable(row.result.as_deref().unwrap_or_default());
    let mut time = json!({"created":at,"ran":at});
    let mut state = match row.status.as_str() {
        "running" | "approved" | "waiting_approval" => {
            json!({"status":"running","input":null,"metadata":{}})
        }
        "done" | "success" | "completed" => {
            time["completed"] = json!(at);
            let mut state =
                json!({"status":"completed","input":null,"content":[{"type":"text","text":null}]});
            state["content"][0]["text"] = Value::String(output());
            state
        }
        _ => {
            time["completed"] = json!(at);
            let result = output();
            let mut state = json!({"status":"error","input":null,"error":null});
            state["error"] = if result.is_empty() {
                error(&row.status)
            } else {
                error_from_printable(result)
            };
            state
        }
    };
    state["input"] = args;
    if let Some(parent) = &row.parent_call_id {
        state["metadata"] = parent_metadata(parent);
    }
    tool_part(&row.call_id, name, state, time)
}

fn message(
    sid: &str,
    index: usize,
    row: AppTranscriptMessage,
    model: &Value,
    child: Option<String>,
) -> Value {
    let at = row.timestamp_ms.unwrap_or_default().max(0) as u64;
    let key = stable(
        "msg",
        &format!("{sid}-{index}:{}:{:?}", row.role, row.message_id),
    );
    let mut text = printable(&row.text);
    if !row.images.is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&format!("[Изображения: {}]", row.images.len()));
    }
    let with_text = |mut value: Value| {
        value["text"] = Value::String(text);
        value
    };
    if row.role == "user" {
        return with_text(
            json!({"id":key,"type":"user","time":{"created":at},"text":null,"files":[],"agents":[]}),
        );
    }
    let mut content = if let Some(call) = row.tool {
        tool(call, at)
    } else if let Some(agent) = &row.subagent {
        let mut state =
            json!({"input":{"agent":agent.role,"description":agent.description},"metadata":{}});
        match agent.status.as_str() {
            "running" | "starting" => state["status"] = json!("running"),
            "completed" | "done" | "success" => {
                state["status"] = json!("completed");
                state["content"] = json!([]);
            }
            _ => {
                state["status"] = json!("error");
                state["error"] = error(&agent.status);
            }
        }
        tool_part(
            &stable("agent", &agent.child_thread_id),
            "task",
            state,
            json!({"created":at}),
        )
    } else {
        with_text(json!({"type":if row.role=="reasoning"{"reasoning"}else{"text"},"text":null}))
    };
    if let Some(child) = child {
        content["state"]["metadata"]["sessionID"] = json!(child);
    }
    let mut info = json!({"id":key,"type":"assistant","agent":"proteus","time":{"created":at},
        "model":model,"content":null});
    info["content"] = Value::Array(vec![content]);
    if !row.streaming {
        info["finish"] = json!("stop");
        info["time"]["completed"] = json!(at);
    }
    if let Some(metrics) = &row.turn_metrics {
        if let Some(m) = metrics.models.last() {
            info["model"] = json!({"providerID":m.provider,"id":m.model});
        }
        if let Some(output) = metrics.output_tokens {
            info["tokens"] = tokens(0, output)
        }
        if let Some(duration) = metrics.elapsed_ms {
            // The response is already timestamped when recorded. Provider time
            // is summed over model calls, excluding tool execution and waits.
            // It is a rate denominator, never an offset from the final row.
            info["metadata"]["proteus"]["modelElapsedMs"] = json!(duration);
        }
    }
    info
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcript::Transcript;

    #[tokio::test]
    async fn older_reads_only_missing_rows_and_accepts_legacy_oversized_pages() {
        use tokio::{
            io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
            net::TcpListener,
            time::{Duration, timeout},
        };

        fn rows(range: Range<usize>) -> Vec<AppTranscriptMessage> {
            let mut transcript = Transcript::default();
            for row in range {
                transcript.user(row.to_string(), Vec::new());
            }
            transcript.rows
        }

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let api = Client::new(listener.local_addr().unwrap(), "fixture".into());
        let server = tokio::spawn(async move {
            // before, requested rows, actual rows, response revision.
            for (before, limit, returned, revision) in [
                (220, 20, 20, "r1"),
                (213, 13, 13, "r1"),
                (220, 100, 100, "r1"),
                (120, 100, 100, "r1"),
                (20, 20, 20, "r1"),
                (200, 20, 100, "r1"), // legacy over-return
                (200, 20, 20, "wrong"),
                (200, 20, 0, "r1"),
            ] {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(tcp);
                let mut first = String::new();
                socket.read_line(&mut first).await.unwrap();
                assert_eq!(
                    first,
                    format!(
                        "GET /history/page?session_dir=%2Ffixture%2Fchat&revision=r1&before={before}&limit={limit} HTTP/1.1\r\n"
                    )
                );
                loop {
                    let mut line = String::new();
                    if socket.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                }
                let start = before - returned;
                let body = json!({
                    "revision": revision, "start": start, "total": 220,
                    "messages": rows(start..before),
                })
                .to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                socket
                    .get_mut()
                    .write_all(response.as_bytes())
                    .await
                    .unwrap();
            }
        });

        timeout(Duration::from_secs(5), async {
            let dir = Path::new("/fixture/chat");
            for (query, limit, resident) in [
                ("", 20, 220..220),
                ("", 20, 213..220),
                ("order=asc", usize::MAX, 220..220), // Deep export.
                ("cursor=db_200", 20, 200..200),
            ] {
                let window = Window::new(query, 220, limit).unwrap();
                let found = window
                    .load_older(&api, dir, "r1", rows(resident))
                    .await
                    .unwrap();
                assert_eq!(
                    found.iter().map(|row| &row.text).collect::<Vec<_>>(),
                    rows(window.start..window.end)
                        .iter()
                        .map(|row| &row.text)
                        .collect::<Vec<_>>()
                );
            }
            let window = Window::new("cursor=db_200", 220, 20).unwrap();
            // A mismatched revision or a non-progressing empty response is still an error.
            for _ in 0..2 {
                assert!(
                    window
                        .load_older(&api, dir, "r1", Vec::new())
                        .await
                        .is_err()
                );
            }
            server.await.unwrap();
        })
        .await
        .unwrap();
    }

    fn page(sid: &str, rows: &Transcript, model: &Value, window: Window) -> Value {
        let idle = rows.activity.is_none();
        let rows = rows.rows[window.resident(0)].to_vec();
        super::page(sid, rows, model, window, idle, &Default::default())
    }
    #[test]
    fn durable_child_links_are_available_in_history_without_exposing_paths() {
        let mut rows = Transcript::default();
        rows.user("child".into(), vec![]);
        rows.rows[0].role = "system".into();
        rows.rows[0].subagent = Some(proteus_contracts::app_protocol::AppTranscriptSubagent {
            child_thread_id: "thread".into(),
            role: "explore".into(),
            description: Some("Read metadata".into()),
            session: Some(proteus_contracts::app_protocol::AppSubagentSession {
                session_id: uuid::Uuid::new_v4(),
                session_dir: "/fixture/sessions/child".into(),
            }),
            status: "completed".into(),
            iterations: None,
            tools: vec![],
        });
        let links = crate::children::Children::default();
        let result = super::page(
            "ses_parent",
            rows.rows,
            &Value::Null,
            Window::new("", 1, 100).unwrap(),
            true,
            &links,
        );
        let part = &result["data"][0]["content"][0];
        assert_eq!(part["name"], "task");
        let alias = part["state"]["metadata"]["sessionID"].as_str().unwrap();
        assert!(links.get(alias).is_some());
        assert!(!result.to_string().contains("/fixture"));
    }
    #[test]
    fn nested_tools_keep_the_parent_separate_from_their_recorded_arguments() {
        let mut row = AppTranscriptTool {
            name: "read_file".into(),
            call_id: "inner".into(),
            parent_call_id: Some("outer".into()),
            terminal: None,
            args: json!({"path":"src/main.rs"}),
            effective_args: None,
            status: String::new(),
            result: None,
            metadata: Value::Null,
        };
        for status in ["running", "done", "failed"] {
            row.status = status.into();
            let part = tool(row.clone(), 4);
            assert_eq!(
                part["state"]["metadata"]["proteus"]["parentCallId"],
                "outer"
            );
            assert_eq!(part["state"]["input"], row.args);
        }
        row.parent_call_id = None;
        assert!(tool(row, 4)["state"]["metadata"].is_null());
    }

    #[test]
    fn settled_turn_marker_stays_with_its_source_page() {
        let mut rows = Transcript::default();
        for text in ["first", "answer", "second"] {
            rows.user(text.into(), vec![]);
        }
        rows.rows[1].role = "assistant".into();
        rows.rows[1].timestamp_ms = Some(101);
        rows.rows[1].turn_metrics =
            Some(Box::new(proteus_contracts::app_protocol::AppTurnMetrics {
                input_tokens: None,
                cached_input_tokens: None,
                models: vec![],
                output_tokens: Some(10),
                elapsed_ms: Some(22),
            }));
        let top = page("a", &rows, &Value::Null, Window::new("", 3, 1).unwrap());
        let earlier = page(
            "a",
            &rows,
            &Value::Null,
            Window::new("cursor=db_2", 3, 1).unwrap(),
        );
        assert_eq!(top["data"].as_array().unwrap().len(), 1);
        assert_eq!(top["cursor"]["next"], "db_2");
        assert_eq!(earlier["data"][0]["type"], "idle");
        assert_eq!(earlier["data"][0]["time"]["created"], 101);
        assert_eq!(earlier["data"][1]["time"]["completed"], 101);
        assert_eq!(
            earlier["data"][1]["metadata"]["proteus"]["modelElapsedMs"],
            22
        );
        assert_eq!(earlier["data"][1]["tokens"]["output"], 10);
        assert_eq!(earlier["data"][1]["type"], "assistant");
        assert_eq!(earlier["cursor"]["next"], "db_1");
    }

    #[test]
    fn model_duration_neither_invents_a_date_nor_completes_a_stream() {
        let mut rows = Transcript::default();
        rows.user("partial".into(), vec![]);
        let row = &mut rows.rows[0];
        row.role = "assistant".into();
        row.timestamp_ms = None;
        row.turn_metrics = Some(Box::new(proteus_contracts::app_protocol::AppTurnMetrics {
            input_tokens: None,
            cached_input_tokens: None,
            models: vec![],
            output_tokens: Some(24),
            elapsed_ms: Some(800),
        }));
        let settled = message("a", 0, row.clone(), &Value::Null, None);
        assert_eq!(settled["time"]["completed"], 0);
        assert_eq!(settled["metadata"]["proteus"]["modelElapsedMs"], 800);
        row.streaming = true;
        let partial = message("a", 0, row.clone(), &Value::Null, None);
        assert!(partial["time"].get("completed").is_none());
        assert!(partial.get("finish").is_none());
    }

    #[test]
    fn scoped_chat_cursors_keep_direction_across_append_and_fence_rebase() {
        let mut scope = CursorScope::default();
        let first = Window::new_scoped("", 3, 1, scope).unwrap();
        let cursor = first.cursors()["next"].as_str().unwrap().to_owned();
        assert!(cursor.starts_with("db_2.p"));
        let query = format!("cursor={cursor}");
        let page = Window::new_scoped(&query, 4, 1, scope).unwrap();
        assert_eq!((page.start, page.end), (1, 2));
        assert!(
            page.cursors()["previous"]
                .as_str()
                .unwrap()
                .starts_with("da_2.p")
        );

        assert!(
            Window::new_scoped("cursor=db_2", 3, 1, scope)
                .unwrap_err()
                .is::<StaleCursor>()
        );
        let prior = scope;
        scope.update(true, true);
        for query in [query.as_str(), "cursor=db_2"] {
            assert!(
                Window::new_scoped(query, 8, 1, scope)
                    .unwrap_err()
                    .is::<StaleCursor>()
            );
        }
        assert!(prior.require(scope).unwrap_err().is::<StaleCursor>());
        let named = Window::new_scoped("", 8, 1, scope).unwrap().cursors();
        assert!(named["next"].as_str().unwrap().starts_with("db_7.n"));
        let named_query = format!("cursor={}", named["next"].as_str().unwrap());
        assert!(Window::new_scoped(&named_query, 8, 1, scope).is_ok());
        assert!(
            Window::new_scoped(&named_query, 8, 1, CursorScope::new(true))
                .unwrap_err()
                .is::<StaleCursor>()
        );
        for malformed in [
            "cursor=db_1.p",
            "cursor=db_1.q2",
            "cursor=db_1.p2.n3",
            "cursor=db_x",
        ] {
            assert!(
                !Window::new_scoped(malformed, 8, 1, scope)
                    .unwrap_err()
                    .is::<StaleCursor>()
            );
        }
        scope.update(false, true);
        assert!(
            Window::new_scoped(&named_query, 8, 1, scope)
                .unwrap_err()
                .is::<StaleCursor>()
        );
        assert!(
            Window::new_scoped("cursor=db_2", 8, 1, scope)
                .unwrap_err()
                .is::<StaleCursor>()
        );
        assert_eq!(Window::new("cursor=db_2", 8, 1).unwrap().start, 1);
    }

    #[test]
    fn page_cursor_has_no_overlap_and_preserves_unicode() {
        let mut rows = Transcript::default();
        for i in 0..101 {
            rows.user(format!("строка {i}"), vec![])
        }
        let a = page("a", &rows, &Value::Null, Window::new("", 101, 100).unwrap());
        assert_eq!(a["data"][0]["text"], "строка 100");
        assert_eq!(a["cursor"]["next"], "db_1");
        let b = page(
            "a",
            &rows,
            &Value::Null,
            Window::new("cursor=db_1", 101, 100).unwrap(),
        );
        assert_eq!(b["data"][0]["text"], "строка 0");
        assert_eq!(b["cursor"]["next"], Value::Null);
        assert_ne!(b["data"][0]["id"], a["data"][99]["id"]);
        let start = Window::new("order=asc", 101, 50).unwrap();
        let head = page("a", &rows, &Value::Null, start);
        assert_eq!(head["data"][0]["text"], "строка 0");
        assert_eq!(head["cursor"]["next"], "aa_50");
        let mid = Window::new("cursor=aa_50", 101, 50).unwrap();
        assert_eq!(mid.cursors()["previous"], "ab_50");
        assert_eq!(Window::new("cursor=ab_50", 101, 50).unwrap(), start);
        assert!(Window::new("cursor=not_a_number", 101, 100).is_err());
    }
}
