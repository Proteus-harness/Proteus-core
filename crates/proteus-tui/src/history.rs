//! Keep the native store’s directional cursor contract while reading the
//! display projection owned by Core. Rows must retain identity after a prepend.
use crate::{
    events::{error, stable, tokens},
    text::printable,
    transcript::Transcript,
    transport::Client,
};
use proteus_contracts::app_protocol::{AppTranscriptMessage, AppTranscriptTool};
use serde_json::{Value, json};
use std::{collections::VecDeque, path::Path};

pub fn total(rows: &Transcript) -> usize {
    rows.cursor.as_ref().map_or(0, |c| c.before) + rows.rows.len()
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Window {
    pub start: usize,
    pub end: usize,
    pub asc: bool,
    pub total: usize,
}

impl Window {
    /// A cursor also encodes whether a page lies before or after its cut.
    /// OpenCode only sends `order` on the first request, including Home.
    pub fn new(query: &str, total: usize, limit: usize) -> anyhow::Result<Self> {
        use crate::bridge::query as get;
        let (asc, before, index) = if let Some(cursor) = get(query, "cursor") {
            let (code, n) = cursor
                .split_once('_')
                .ok_or_else(|| anyhow::anyhow!("Некорректная позиция в истории"))?;
            anyhow::ensure!(
                matches!(code, "ab" | "aa" | "db" | "da"),
                "Некорректное направление"
            );
            (
                code.starts_with('a'),
                code.ends_with('b'),
                n.parse::<usize>()?.min(total),
            )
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
        })
    }

    /// Only the response owns this cursor. Client::older checks the revision
    /// and exact page boundary before we advance it. Grow at the front without
    /// moving every newer row again for each page of a full export.
    pub async fn load_older(
        self,
        api: &Client,
        dir: &Path,
        mut rows: Transcript,
    ) -> anyhow::Result<Transcript> {
        if let Some(cursor) = &mut rows.cursor {
            cursor.before = cursor.before.min(self.end);
            let mut messages = VecDeque::from(rows.rows);
            while cursor.before > self.start {
                let page = api.older(dir, cursor).await?;
                cursor.before = page.start;
                for row in page.messages.into_iter().rev() {
                    messages.push_front(row);
                }
            }
            rows.rows = messages.into();
        }
        Ok(rows)
    }

    fn cursors(self) -> Value {
        let order = if self.asc { 'a' } else { 'd' };
        let older =
            (self.start > 0 && self.start < self.end).then(|| format!("{order}b_{}", self.start));
        let newer = (self.end < self.total && self.start < self.end)
            .then(|| format!("{order}a_{}", self.end));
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
    rows: &Transcript,
    model: &Value,
    window: Window,
    links: &crate::children::Children,
) -> Value {
    let start = rows.cursor.as_ref().map_or(0, |c| c.before);
    let end = window.end.min(total(rows));
    let first = window.start.max(start);
    let mut messages = Vec::with_capacity(end.saturating_sub(first));
    for i in (first..end).rev() {
        let row = &rows.rows[i - start];
        let data = message(sid, i, row, model, links.project(sid, row));
        // A session can span days. OpenCode measures duration from the first
        // user prompt since the last idle marker. Keep markers tied to their
        // row so a page boundary cannot duplicate or lose them.
        if !row.streaming
            && (row.turn_metrics.is_some()
                || row.role == "assistant"
                    && (rows
                        .rows
                        .get(i - start + 1)
                        .is_some_and(|next| next.role == "user")
                        || i + 1 == window.total && rows.activity.is_none()))
        {
            let time = data["time"]["completed"]
                .as_u64()
                .or_else(|| data["time"]["created"].as_u64())
                .unwrap_or(0);
            messages.push(json!({"id":stable("msg",&format!("{sid}-idle-{i}")),
                "type":"idle","outcome":"succeeded","time":{"created":time}}));
        }
        messages.push(data);
    }
    if window.asc {
        messages.reverse();
    }
    let mut page = json!({"data":null,"cursor":window.cursors()});
    page["data"] = Value::Array(messages);
    page
}

pub fn tool_input(input: &Value) -> Value {
    if input.is_object() {
        input.clone()
    } else {
        json!({"value":input})
    }
}

pub(crate) fn parent_metadata(parent: &str) -> Value {
    json!({"proteus":{"parentCallId":parent}})
}

fn tool(row: &AppTranscriptTool, at: u64) -> Value {
    let args = tool_input(row.effective_args.as_ref().unwrap_or(&row.args));
    let result = printable(row.result.as_deref().unwrap_or_default());
    let mut time = json!({"created":at,"ran":at});
    let mut state = match row.status.as_str() {
        "running" | "approved" | "waiting_approval" => {
            json!({"status":"running","input":args,"metadata":{}})
        }
        "done" | "success" | "completed" => {
            time["completed"] = json!(at);
            json!({"status":"completed","input":args,"content":[{"type":"text","text":result}]})
        }
        _ => {
            time["completed"] = json!(at);
            json!({"status":"error","input":args,"error":error(if result.is_empty(){&row.status}else{&result})})
        }
    };
    if let Some(parent) = &row.parent_call_id {
        state["metadata"] = parent_metadata(parent);
    }
    json!({"type":"tool","id":row.call_id,"name":row.name,"state":state,"time":time})
}

fn message(
    sid: &str,
    index: usize,
    row: &AppTranscriptMessage,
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
    if row.role == "user" {
        return json!({"id":key,"type":"user","time":{"created":at},"text":text,"files":[],"agents":[]});
    }
    let mut content = if let Some(call) = &row.tool {
        let mut rendered = tool(call, at);
        if crate::children::launch(&call.name) {
            rendered["name"] = json!("task");
            if rendered["state"]["input"]["description"].is_null() {
                let title = crate::children::description(&call.args);
                rendered["state"]["input"]["description"] = json!(
                    title
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .chars()
                        .take(140)
                        .collect::<String>()
                );
            }
        }
        rendered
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
        json!({"type":"tool","id":stable("agent",&agent.child_thread_id),"name":"task","state":state,"time":{"created":at}})
    } else {
        json!({"type":if row.role=="reasoning"{"reasoning"}else{"text"},"text":text})
    };
    if let Some(child) = child {
        content["state"]["metadata"]["sessionID"] = json!(child);
    }
    let mut info = json!({"id":key,"type":"assistant","agent":"proteus","time":{"created":at},
        "model":model,"content":[content]});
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
    fn page(sid: &str, rows: &Transcript, model: &Value, window: Window) -> Value {
        super::page(sid, rows, model, window, &Default::default())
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
            &rows,
            &Value::Null,
            Window::new("", 1, 100).unwrap(),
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
            let part = tool(&row, 4);
            assert_eq!(
                part["state"]["metadata"]["proteus"]["parentCallId"],
                "outer"
            );
            assert_eq!(part["state"]["input"], row.args);
        }
        row.parent_call_id = None;
        assert!(tool(&row, 4)["state"]["metadata"].is_null());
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
            models: vec![],
            output_tokens: Some(24),
            elapsed_ms: Some(800),
        }));
        let settled = message("a", 0, row, &Value::Null, None);
        assert_eq!(settled["time"]["completed"], 0);
        assert_eq!(settled["metadata"]["proteus"]["modelElapsedMs"], 800);
        row.streaming = true;
        let partial = message("a", 0, row, &Value::Null, None);
        assert!(partial["time"].get("completed").is_none());
        assert!(partial.get("finish").is_none());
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
