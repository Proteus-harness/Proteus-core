//! Bound agent conversations are documents. Reading one must not resume a
//! worker, create a new run or change which project the parent has open.
use crate::{
    events::{stable, tokens},
    history,
    transcript::Transcript,
    transport::Client,
};
use anyhow::{Result, ensure};
use proteus_contracts::app_protocol::{
    AppContextMapSnapshot, AppSubagentSession, AppTranscriptCursor, AppTranscriptMessage,
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

#[derive(Clone, Default)]
pub(crate) struct Children(Arc<Mutex<HashMap<String, Child>>>);

#[derive(Clone)]
pub(crate) struct Child {
    parent: String,
    bound: AppSubagentSession,
    title: String,
}

pub(crate) fn launch(name: &str) -> bool {
    matches!(name, "task" | "spawn_agent" | "followup_task")
}

pub(crate) fn binding(metadata: &Value) -> Option<AppSubagentSession> {
    if !launch(metadata.get("tool")?.as_str()?)
        || metadata.get("child_thread_id")?.as_str()?.trim().is_empty()
    {
        return None;
    }
    serde_json::from_value(metadata.get("subagent_session")?.clone()).ok()
}

pub(crate) fn description(input: &Value) -> &str {
    [
        "description",
        "title",
        "role",
        "subagent_type",
        "agent",
        "message",
        "prompt",
    ]
    .iter()
    .find_map(|key| {
        input[*key]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    })
    .unwrap_or("Субагент")
}

impl Children {
    // Only Core's bound session objects enter this table. The terminal never
    // sees a directory in the tool metadata and cannot provide a path here.
    pub fn remember(&self, parent: &str, bound: AppSubagentSession, title: &str) -> Option<String> {
        if !bound.session_dir.is_absolute() || bound.session_id.is_nil() {
            return None;
        }
        let id = stable("ses_agent", &format!("{parent}/{}", bound.session_id));
        let title = crate::text::printable(title.lines().next().unwrap_or_default())
            .chars()
            .take(92)
            .collect();
        let entry = Child {
            parent: parent.to_owned(),
            bound,
            title,
        };
        let mut children = self.0.lock().ok()?;
        if children
            .get(&id)
            .is_some_and(|known| known.bound != entry.bound)
        {
            return None;
        }
        if !children.contains_key(&id) || entry.title != "Субагент" {
            children.insert(id.clone(), entry);
        }
        Some(id)
    }

    pub fn get(&self, id: &str) -> Option<Child> {
        self.0.lock().ok()?.get(id).cloned()
    }

    pub fn project(&self, parent: &str, row: &AppTranscriptMessage) -> Option<String> {
        if let Some(agent) = &row.subagent {
            return self.remember(
                parent,
                agent.session.clone()?,
                agent.description.as_deref().unwrap_or(&agent.role),
            );
        }
        let tool = row.tool.as_ref()?;
        if !launch(&tool.name) {
            return None;
        }
        self.remember(parent, binding(&tool.metadata)?, description(&tool.args))
    }
}

impl Child {
    async fn verify(&self, api: &Client) -> Result<AppContextMapSnapshot> {
        let dir = &self.bound.session_dir;
        let scope: AppContextMapSnapshot = api.scoped(dir, "/context").await?;
        ensure!(
            scope.session_id == Some(self.bound.session_id)
                && scope.session_dir.as_ref() == Some(dir),
            "Изменилась привязка чата субагента"
        );
        Ok(scope)
    }

    pub async fn read(
        &self,
        api: &Client,
        links: &Children,
        id: &str,
        tail: &[&str],
        qs: &str,
        model: Value,
    ) -> Result<Option<Value>> {
        if matches!(tail, ["permission"] | ["inbox"]) {
            return Ok(Some(json!({"data":[]})));
        }
        if !matches!(tail, [] | ["message"]) {
            return Ok(None);
        }
        let scope = self.verify(api).await?;
        if tail.is_empty() {
            let dir = scope
                .workspace_path
                .ok_or_else(|| anyhow::anyhow!("Неизвестная папка субагента"))?;
            return Ok(Some(json!({"data":{
                "id":id,"projectID":stable("project",&dir.to_string_lossy()),"location":{"directory":dir},
                "metadata":{"proteus":{"readOnly":true,"parentSessionID":self.parent}},
                "title":self.title,"agent":"proteus","model":model,"time":{"created":0,"updated":0},
                "tokens":tokens(0,0),"cost":0
            }})));
        }
        let limit = crate::bridge::query(qs, "limit")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(100)
            .clamp(1, 200);
        let dir = &self.bound.session_dir;
        let page = api.latest(dir, limit).await?;
        let window = history::Window::new(qs, page.total, limit)?;
        let mut rows = Transcript::default();
        rows.cursor = Some(AppTranscriptCursor {
            revision: page.revision,
            before: page.start,
            base: page.base,
        });
        rows.rows = page.messages;
        rows.rows.truncate(window.end.saturating_sub(page.start));
        let rows = window.load_older(api, dir, rows).await?;
        Ok(Some(history::page(id, &rows, &model, window, links)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn reading_a_bound_child_only_uses_context_and_history_and_checks_identity() {
        use tokio::{
            io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
            net::TcpListener,
        };
        let uuid = uuid::Uuid::new_v4();
        let links = Children::default();
        let alias = links
            .remember(
                "ses_home",
                AppSubagentSession {
                    session_id: uuid,
                    session_dir: "/view/child".into(),
                },
                "Review",
            )
            .unwrap();
        let view = links.get(&alias).unwrap();
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let api = Client::new(listener.local_addr().unwrap(), "test".into());
        let mut transcript = Transcript::default();
        transcript.user("Agent work".into(), vec![]);
        transcript.user("Earlier".into(), vec![]);
        let server = tokio::spawn(async move {
            let context = json!({
                "session_id":uuid,"session_dir":"/view/child","workspace_path":"/project",
                "history":{"messages":2,"user_messages":2,"assistant_messages":0,
                    "system_messages":0,"tool_results":0,"estimated_tokens":1},
                "tools":{"requested":0,"finished":0,"failed":0,"names":[]},"diagnostics":[]
            });
            let mut foreign = context.clone();
            foreign["session_id"] = json!(uuid::Uuid::new_v4());
            let latest =
                json!({"revision":"r1","start":1,"total":2,"messages":[transcript.rows[0]]});
            let earlier =
                json!({"revision":"r1","start":0,"total":2,"messages":[transcript.rows[1]]});
            let mut stale = earlier.clone();
            stale["revision"] = json!("r2");
            let mut overlap = earlier.clone();
            overlap["start"] = json!(1);
            let older = "/history/page?session_dir=%2Fview%2Fchild&revision=r1&before=1&limit=100";
            let mut replies = vec![("/context?", &context)];
            for page in [&earlier, &stale, &overlap] {
                replies.extend([
                    ("/context?", &context),
                    ("/history/page?", &latest),
                    (older, page),
                ]);
            }
            replies.push(("/context?", &foreign));
            for (path, reply) in replies {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut socket = BufReader::new(tcp);
                let mut first = String::new();
                socket.read_line(&mut first).await.unwrap();
                assert!(first.starts_with(&format!("GET {path}")), "{first}");
                while {
                    let mut line = String::new();
                    socket.read_line(&mut line).await.unwrap() != 0 && line != "\r\n"
                } {}
                let reply = reply.to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{reply}",
                    reply.len()
                );
                socket
                    .get_mut()
                    .write_all(response.as_bytes())
                    .await
                    .unwrap();
            }
        });
        let info = view
            .read(&api, &links, &alias, &[], "", Value::Null)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(info["data"]["metadata"]["proteus"]["readOnly"], true);
        assert_eq!(
            info["data"]["metadata"]["proteus"]["parentSessionID"],
            "ses_home"
        );
        let page = view
            .read(&api, &links, &alias, &["message"], "", Value::Null)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(page["data"][0]["text"], "Agent work");
        assert_eq!(page["data"][1]["text"], "Earlier");
        for _ in 0..3 {
            assert!(
                view.read(&api, &links, &alias, &["message"], "", Value::Null)
                    .await
                    .is_err()
            );
        }
        server.await.unwrap();
    }

    #[test]
    fn links_are_opaque_stable_and_require_a_bound_child() {
        let links = Children::default();
        let bound = AppSubagentSession {
            session_id: uuid::Uuid::new_v4(),
            session_dir: "/fixture/opaque".into(),
        };
        let mut meta = json!({"tool":"task","child_thread_id":"child","subagent_session":bound});
        let first = links
            .remember("ses_main", binding(&meta).unwrap(), "Check")
            .unwrap();
        assert!(crate::bridge::session_id(&first));
        assert_eq!(
            links.remember("ses_main", bound.clone(), "Check"),
            Some(first.clone())
        );
        assert_eq!(links.get(&first).unwrap().bound, bound);
        assert!(links.get("child").is_none());
        meta["tool"] = json!("read_file");
        assert!(binding(&meta).is_none());
        meta["tool"] = json!("spawn_agent");
        meta["child_thread_id"] = json!("");
        assert!(binding(&meta).is_none());
        meta["child_thread_id"] = json!("x");
        meta["subagent_session"]["session_dir"] = json!("relative");
        assert!(
            links
                .remember("ses_main", binding(&meta).unwrap(), "Test")
                .is_none()
        );
        meta["subagent_session"]["extra"] = json!("unknown");
        assert!(binding(&meta).is_none());
    }
}
