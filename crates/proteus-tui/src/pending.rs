//! The Core snapshot owns the lifetime of prompts. A submitted reply only
//! reserves its current wire ID until Core publishes a removal or rejects it.
use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result, bail, ensure};
use proteus_contracts::{
    app_protocol::{AppApprovalRequest, AppPendingRequests, StdioRequest},
    contracts::{
        ApprovalCacheScope, UserInputAnswer, UserInputQuestion, UserInputRequest, UserInputResponse,
    },
    domain::SessionId,
};
use serde_json::{Value, json};

use crate::{
    events::{Output, id, stable},
    text::printable,
};

#[derive(Default)]
pub(crate) struct Pending {
    stream: Option<(SessionId, String)>,
    retired: HashSet<(SessionId, String)>,
    seq: u64,
    requests: Vec<Ask>,
}

struct Ask {
    wire: String,
    core: String,
    stamp: String,
    info: Value,
    prompt: Prompt,
    sent: Option<Sent>,
}

enum Prompt {
    Permission { private: bool },
    Form(Vec<UserInputQuestion>),
    DeclineOnly,
}

// The store uses settlement events for removal. Don't retain or rebroadcast
// the user's free text, rejection notes or any other answers.
#[derive(Clone, Copy)]
enum Sent {
    Once,
    Reject,
    Answer,
    Cancel,
}

impl Ask {
    fn kind(&self) -> &'static str {
        match self.prompt {
            Prompt::Permission { .. } => "permission",
            _ => "form",
        }
    }

    fn opened(&self, out: &Output) {
        match self.prompt {
            Prompt::Permission { .. } => out.emit("permission.asked", self.info.clone()),
            _ => out.emit("form.created", json!({"form": self.info})),
        }
    }

    fn closed(&self, out: &Output) {
        match self.prompt {
            Prompt::Permission { .. } => {
                let reply = if matches!(self.sent, Some(Sent::Once)) {
                    "once"
                } else {
                    "reject"
                };
                out.emit(
                    "permission.replied",
                    json!({"requestID": self.wire, "reply": reply}),
                );
            }
            _ if matches!(self.sent, Some(Sent::Answer)) => {
                out.emit("form.replied", json!({"id": self.wire, "answer": {}}));
            }
            _ => out.emit("form.cancelled", json!({"id": self.wire})),
        }
    }

    fn submit(&mut self, method: &str, body: &Value) -> Result<StdioRequest> {
        ensure!(self.sent.is_none(), "Ответ уже отправлен");
        let body = body.as_object().context("Нужен объект ответа")?;
        let (sent, command) = match &self.prompt {
            Prompt::Permission { private } => {
                ensure!(
                    body.keys()
                        .all(|key| matches!(key.as_str(), "decision" | "message")),
                    "Недопустимое поле разрешения"
                );
                let (sent, approved) = match body.get("decision").and_then(Value::as_str) {
                    Some("once") if !private => (Sent::Once, true),
                    Some("reject") => (Sent::Reject, false),
                    _ => bail!("Нужен явный разовый ответ или отказ"),
                };
                let note = body
                    .get("message")
                    .map(|value| value.as_str().context("Некорректное пояснение"))
                    .transpose()?
                    .map(str::to_owned);
                (
                    sent,
                    StdioRequest::Approval {
                        id: None,
                        approval_id: self.core.clone(),
                        approved,
                        note,
                        cache: ApprovalCacheScope::None,
                    },
                )
            }
            prompt => {
                let (sent, response) = if method == "DELETE" {
                    ensure!(body.is_empty(), "При отмене ответы не принимаются");
                    (Sent::Cancel, UserInputResponse::empty())
                } else {
                    ensure!(body.len() == 1, "Нужен один набор ответов");
                    let answer = body.get("answer").context("Нет ответов формы")?;
                    if let Prompt::Form(questions) = prompt {
                        (Sent::Answer, answers(questions, answer)?)
                    } else {
                        ensure!(
                            answer == &json!({"decline": "decline"}),
                            "Допустим только отказ"
                        );
                        (Sent::Cancel, UserInputResponse::empty())
                    }
                };
                (
                    sent,
                    StdioRequest::UserInput {
                        id: None,
                        request_id: self.core.clone(),
                        response,
                    },
                )
            }
        };
        self.sent = Some(sent);
        Ok(command)
    }
}

type Route = (Option<StdioRequest>, Value);

impl Pending {
    pub fn update(&mut self, out: &Output, snapshot: &AppPendingRequests) -> bool {
        let stream = (snapshot.session_id, snapshot.stream_id.clone());
        if self.stream.as_ref() == Some(&stream) {
            if snapshot.seq <= self.seq {
                return false;
            }
        } else {
            if self.retired.contains(&stream) {
                return false;
            }
            if let Some(previous) = self.stream.replace(stream) {
                self.retired.insert(previous);
            }
            for old in self.requests.drain(..) {
                old.closed(out);
            }
        }
        self.seq = snapshot.seq;

        // Retain a wire ID only for the same uninterrupted Core request. In
        // particular, a changed tool call cannot reuse a previously shown ID.
        let mut previous: HashMap<_, _> = self
            .requests
            .drain(..)
            .map(|ask| ((ask.kind(), ask.core.clone()), ask))
            .collect();
        let mut fresh = Vec::new();
        let mut append = |kind: &'static str,
                          core: &str,
                          stamp: String,
                          make: &dyn Fn(&str) -> (Value, Prompt)| {
            let key = (kind, core.to_owned());
            if let Some(old) = previous.remove(&key) {
                if old.stamp == stamp {
                    self.requests.push(old);
                    return;
                }
                old.closed(out);
            }
            let wire = id(if kind == "form" { "frm" } else { "per" });
            let (mut info, prompt) = make(&wire);
            info["sessionID"] = json!(out.id);
            fresh.push(self.requests.len());
            self.requests.push(Ask {
                wire,
                core: core.to_owned(),
                stamp,
                info,
                prompt,
                sent: None,
            });
        };
        for request in unique(&snapshot.approvals, |r| &r.approval_id) {
            if let Ok(raw) = serde_json::to_string(request) {
                append(
                    "permission",
                    &request.approval_id,
                    stable("ask", &raw),
                    &|wire| permission(wire, request),
                );
            }
        }
        for request in unique(&snapshot.user_inputs, |r| &r.request_id) {
            if let Ok(raw) = serde_json::to_string(request) {
                append("form", &request.request_id, stable("ask", &raw), &|wire| {
                    form(wire, request)
                });
            }
        }
        for old in previous.into_values() {
            old.closed(out);
        }
        for index in fresh {
            self.requests[index].opened(out);
        }
        true
    }

    pub fn list(&self, kind: &str) -> Vec<Value> {
        self.requests
            .iter()
            .filter(|ask| ask.kind() == kind)
            .map(|ask| ask.info.clone())
            .collect()
    }

    fn find(&mut self, kind: &str, wire: &str) -> Result<&mut Ask> {
        self.requests
            .iter_mut()
            .find(|ask| ask.kind() == kind && ask.wire == wire)
            .context("Запрос уже закрыт или устарел")
    }

    pub fn route(&mut self, method: &str, path: &[&str], body: &Value) -> Result<Option<Route>> {
        let result = match (method, path) {
            ("GET", [kind @ ("form" | "permission")]) => (None, json!({"data": self.list(kind)})),
            ("GET", [kind @ ("form" | "permission"), wire]) => {
                let mut info = self.find(kind, wire)?.info.clone();
                if *kind == "form" {
                    info["state"] = json!({"status":"pending"});
                }
                (None, json!({"data": info}))
            }
            ("POST", [kind @ ("form" | "permission"), wire, "reply"])
            | ("DELETE", [kind @ "form", wire]) => {
                let command = self.find(kind, wire)?.submit(method, body)?;
                (Some(command), Value::Null)
            }
            _ => return Ok(None),
        };
        Ok(Some(result))
    }

    pub fn failed(&mut self, path: &[&str]) {
        if let [kind @ ("form" | "permission"), wire, "reply"] | [kind @ "form", wire] = path
            && let Ok(ask) = self.find(kind, wire)
        {
            ask.sent = None;
        }
    }
}

// Duplicate Core IDs are ambiguous. Never dispatch a response to either copy.
fn unique<T>(items: &[T], key: fn(&T) -> &str) -> impl Iterator<Item = &T> {
    let mut seen = HashSet::new();
    let mut duplicates = HashSet::new();
    for item in items {
        if !seen.insert(key(item)) {
            duplicates.insert(key(item));
        }
    }
    items
        .iter()
        .filter(move |item| !key(item).trim().is_empty() && !duplicates.contains(key(item)))
}

fn permission(wire: &str, request: &AppApprovalRequest) -> (Value, Prompt) {
    // OpenCode's autoaccept mode skips only prompts with metadata.required.
    // A nonempty save array would additionally offer a persistent rule.
    let secret = |v: &Value| {
        ["secret", "is_secret"].iter().any(|key| {
            v.get(*key)
                .is_some_and(|flag| flag.as_bool() != Some(false))
        })
    };
    let args = &request.call.args;
    let private = secret(args)
        || args["questions"]
            .as_array()
            .is_some_and(|qs| qs.iter().any(secret));
    let (action, resources, message) = if private {
        let text = "Защищённый запрос. Подтвердите его в Desktop или откажитесь.";
        (text.to_owned(), vec![], text.to_owned())
    } else {
        let name = printable(&request.call.name);
        let mut details = vec![
            printable(&request.reason),
            printable(&request.cwd.to_string_lossy()),
        ];
        if let Some(label) = request
            .origin
            .as_ref()
            .and_then(|origin| origin.label.as_deref())
        {
            details.push(printable(label));
        }
        if let Some(preview) = &request.preview {
            details.push(printable(&preview.title));
            details.push(printable(&preview.summary));
            details.extend(preview.affected_files.iter().map(|file| printable(file)));
            if let Some(body) = &preview.body {
                details.push(printable(body));
            }
        }
        details.retain(|line| !line.trim().is_empty());
        let message = details.join("\n");
        // Session TUI shows resources for shell but only the action for a
        // generic tool. Keep the Core preview visible in both presentations.
        let action = if name == "shell" {
            name
        } else {
            format!("Proteus · {name}\n{message}")
        };
        (action, details, message)
    };
    (
        json!({"id":wire, "action":action, "resources":resources, "message":message,
        "save":[], "metadata":{"required":true}}),
        Prompt::Permission { private },
    )
}

fn form(wire: &str, request: &UserInputRequest) -> (Value, Prompt) {
    let mut ids = HashSet::new();
    let blocked = request.questions.is_empty()
        || request.questions.iter().any(|q| {
            let mut labels = HashSet::new();
            q.is_secret
                || q.id.trim().is_empty()
                || printable(&q.id) != q.id
                || !ids.insert(&q.id)
                || q.options.iter().any(|o| {
                    o.label.trim().is_empty()
                        || printable(&o.label) != o.label
                        || !labels.insert(&o.label)
                })
        });
    // In 2.5.1 a session's form editor does not mask a hidden string. A
    // protected or ambiguous form must never offer a text field or its hints.
    if blocked {
        return (
            json!({"id":wire, "title":"Запрос ввода",
            "metadata":{"message":"Ответьте в Desktop или отмените запрос."},
            "fields":[{"type":"string","key":"decline","title":"Отменить запрос",
                "required":true,"custom":false,"options":[{"label":"Отказаться","value":"decline"}]}]}),
            Prompt::DeclineOnly,
        );
    }
    let fields: Vec<_> = request
        .questions
        .iter()
        .map(|q| {
            let mut field = json!({"key":q.id, "title":printable(&q.header),
            "description":printable(&q.question), "required":true, "type":"string"});
            // An absent options property, unlike an empty array, opens the text editor.
            if q.multi_select || !q.options.is_empty() {
                let choices:Vec<_> = q.options.iter().map(|choice| {
                let description = std::iter::once(choice.description.as_str())
                    .chain(choice.preview.as_deref()).filter(|s| !s.is_empty())
                    .map(printable).collect::<Vec<_>>().join("\n");
                json!({"value":choice.label, "label":choice.label, "description":description})
            }).collect();
                field["options"] = Value::Array(choices);
                field["custom"] = json!(q.is_other || q.options.is_empty());
            }
            if q.multi_select {
                field["type"] = json!("multiselect");
                field["minItems"] = json!(1);
            }
            field
        })
        .collect();
    let title = printable(request.title.as_deref().unwrap_or("Вопрос"));
    let mut info = json!({"id":wire, "title":title, "fields":fields});
    if let Some(label) = request.origin.as_ref().and_then(|o| o.label.as_deref()) {
        info["metadata"] = json!({"message":printable(label)});
    }
    (info, Prompt::Form(request.questions.clone()))
}

fn answers(questions: &[UserInputQuestion], value: &Value) -> Result<UserInputResponse> {
    let answer = value.as_object().context("Нужны ответы формы")?;
    ensure!(answer.len() == questions.len(), "Проверьте список вопросов");
    let mut result = HashMap::new();
    for q in questions {
        let value = answer.get(&q.id).context("Нет ответа на вопрос")?;
        let items = if q.multi_select {
            let selected = value.as_array().context("Нужен список выбранных ответов")?;
            ensure!(!selected.is_empty(), "Выберите хотя бы один ответ");
            selected.as_slice()
        } else {
            std::slice::from_ref(value)
        };
        let mut seen = HashSet::new();
        let mut custom = false;
        let mut values = Vec::new();
        for item in items {
            let text = item.as_str().context("Ответ должен быть строкой")?;
            ensure!(
                !text.trim().is_empty() && seen.insert(text),
                "Пустой или повторный ответ"
            );
            if !q.options.is_empty() && !q.options.iter().any(|o| o.label == text) {
                ensure!(q.is_other && !custom, "Такого варианта ответа нет");
                custom = true;
            }
            values.push(text.to_owned());
        }
        result.insert(q.id.clone(), UserInputAnswer::new(values));
    }
    Ok(UserInputResponse::new(result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proteus_contracts::{
        app_protocol::AppApprovalPreview,
        contracts::UserInputQuestionOption,
        domain::{ToolCall, new_call_id, new_session_id},
    };
    use tokio::sync::broadcast;

    fn fixture() -> (
        Output,
        broadcast::Receiver<bytes::Bytes>,
        AppPendingRequests,
    ) {
        let (tx, rx) = broadcast::channel(32);
        let out = Output {
            children: Default::default(),
            sequence: Default::default(),
            id: "ses_test".into(),
            location: json!({"directory":"/sandbox"}),
            tx,
        };
        let mut snapshot = AppPendingRequests::new(new_session_id(), "first".into());
        snapshot.approvals.push(
            AppApprovalRequest::new(
                "core/permission".into(),
                ToolCall::new(new_call_id(), "shell", json!({})),
                "/sandbox".into(),
                "Requires review".into(),
                None,
            )
            .with_preview(Some(
                AppApprovalPreview::new("shell", "Check", "Preview").with_body("echo hello", "sh"),
            )),
        );
        let options = || {
            vec![
                UserInputQuestionOption::new("Alpha", "First").with_preview("Sample"),
                UserInputQuestionOption::new("Beta", "Second"),
            ]
        };
        snapshot.user_inputs.push(
            UserInputRequest::new(
                "core/form",
                "/sandbox".into(),
                vec![
                    UserInputQuestion::new("one", "Single", "Pick one", options())
                        .with_other(false),
                    UserInputQuestion::new("many", "Multiple", "Pick several", options())
                        .with_multi_select(true),
                    UserInputQuestion::new("text", "Comment", "Explain", vec![]).with_other(false),
                ],
            )
            .with_title("Choice"),
        );
        (out, rx, snapshot)
    }

    fn event(rx: &mut broadcast::Receiver<bytes::Bytes>) -> Value {
        let frame = rx.try_recv().unwrap();
        serde_json::from_slice(frame.strip_prefix(b"data: ").unwrap()).unwrap()
    }

    fn wire(state: &Pending, kind: &str) -> String {
        state.list(kind)[0]["id"].as_str().unwrap().to_owned()
    }

    #[test]
    fn session_views_match_asked_events_and_only_explicit_once_can_grant() {
        let (out, mut rx, mut snapshot) = fixture();
        let mut state = Pending::default();
        state.update(&out, &snapshot);
        let permission = event(&mut rx);
        assert_eq!(permission["type"], "permission.asked");
        assert_eq!(permission["data"], state.list("permission")[0]);
        assert_eq!(permission["data"]["metadata"]["required"], true);
        assert_eq!(permission["data"]["save"], json!([]));
        assert!(
            permission["data"]["message"]
                .as_str()
                .unwrap()
                .contains("echo hello")
        );
        let form = event(&mut rx);
        assert_eq!(form["type"], "form.created");
        assert_eq!(form["data"]["form"], state.list("form")[0]);
        assert_eq!(form["data"]["form"]["sessionID"], out.id);
        let id = wire(&state, "permission");
        let path = ["permission", &id, "reply"];
        for body in [
            json!({}),
            json!({"decision":"always"}),
            json!({"decision":true}),
            json!({"decision":"once","cache":"exact_call"}),
            json!({"decision":"once","message":false}),
        ] {
            assert!(state.route("POST", &path, &body).is_err());
        }
        let once = json!({"decision":"once"});
        let (command, response) = state.route("POST", &path, &once).unwrap().unwrap();
        assert!(response.is_null());
        assert!(matches!(command, Some(StdioRequest::Approval {
            approved: true, cache: ApprovalCacheScope::None, approval_id, ..
        }) if approval_id == "core/permission"));
        assert!(state.route("POST", &path, &once).is_err());
        snapshot.seq += 1;
        state.update(&out, &snapshot);
        assert!(rx.try_recv().is_err());
        assert!(state.route("POST", &path, &once).is_err());
        state.failed(&path);
        let body = json!({"decision":"reject","message":"reason"});
        let (command, _) = state.route("POST", &path, &body).unwrap().unwrap();
        assert!(matches!(command, Some(StdioRequest::Approval {
            approved: false, cache: ApprovalCacheScope::None, note: Some(note), ..
        }) if note == "reason"));
        snapshot.approvals.clear();
        snapshot.seq += 1;
        state.update(&out, &snapshot);
        let closed = event(&mut rx);
        assert_eq!(closed["type"], "permission.replied");
        assert_eq!(
            closed["data"],
            json!({"sessionID":out.id,"requestID":id,"reply":"reject"})
        );
        assert!(state.route("POST", &path, &once).is_err());
    }

    #[test]
    fn form_distinguishes_typed_text_single_and_multiple_and_never_echoes_answers() {
        let (out, mut rx, mut snapshot) = fixture();
        snapshot.approvals.clear();
        let mut state = Pending::default();
        state.update(&out, &snapshot);
        let fields = &event(&mut rx)["data"]["form"]["fields"];
        assert_eq!(fields[0]["type"], "string");
        assert_eq!(fields[0]["custom"], false);
        assert_eq!(fields[0]["options"][0]["description"], "First\nSample");
        assert_eq!(fields[1]["type"], "multiselect");
        assert_eq!(fields[1]["custom"], true);
        assert!(fields[2].get("options").is_none());
        let id = wire(&state, "form");
        let path = ["form", &id, "reply"];
        let (_, list) = state.route("GET", &["form"], &json!({})).unwrap().unwrap();
        assert_eq!(list["data"], json!(state.list("form")));
        let (_, detail) = state.route("GET", &path[..2], &json!({})).unwrap().unwrap();
        assert_eq!(detail["data"]["state"]["status"], "pending");
        assert!(
            state
                .route("POST", &["queue"], &json!({}))
                .unwrap()
                .is_none()
        );
        let answer = json!({"one":"Alpha","many":["Beta","other"],"text":"private-text"});
        for (key, invalid) in [
            ("one", json!(["Alpha"])),
            ("one", json!("other")),
            ("many", json!("Alpha")),
            ("many", json!([])),
            ("many", json!(["Beta", "Beta"])),
            ("many", json!(["Alpha", false])),
            ("many", json!(["extra", "another"])),
            ("text", json!("   ")),
            ("text", json!(42)),
            ("extra", json!("invented")),
        ] {
            let mut invalid_answer = answer.clone();
            invalid_answer[key] = invalid;
            assert!(
                state
                    .route("POST", &path, &json!({"answer":invalid_answer}))
                    .is_err()
            );
        }
        assert!(state.route("POST", &path, &json!({"answer":{}})).is_err());
        let (command, response) = state
            .route("POST", &path, &json!({"answer":answer}))
            .unwrap()
            .unwrap();
        assert!(response.is_null());
        let Some(StdioRequest::UserInput {
            request_id,
            response,
            ..
        }) = command
        else {
            panic!()
        };
        assert_eq!(request_id, "core/form");
        assert_eq!(response.answers["one"].answers, ["Alpha"]);
        assert_eq!(response.answers["many"].answers, ["Beta", "other"]);
        assert_eq!(response.answers["text"].answers, ["private-text"]);
        assert!(state.route("DELETE", &path[..2], &json!({})).is_err());
        snapshot.user_inputs.clear();
        snapshot.seq += 1;
        state.update(&out, &snapshot);
        let closed = event(&mut rx);
        assert_eq!(closed["type"], "form.replied");
        assert_eq!(closed["data"]["id"], id);
        assert!(!closed.to_string().contains("private-text"));
    }

    #[test]
    fn protected_input_only_allows_cancellation_and_hides_all_details() {
        let (out, mut rx, mut snapshot) = fixture();
        snapshot.approvals[0].call.args = json!({"questions":[{"secret":true}]});
        snapshot.approvals[0].reason = "sensitive".into();
        let form = &mut snapshot.user_inputs[0];
        form.title = Some("sensitive".into());
        form.questions[0].is_secret = true;
        form.questions[0].id = "sensitive".into();
        let mut state = Pending::default();
        state.update(&out, &snapshot);
        for _ in 0..2 {
            assert!(!event(&mut rx).to_string().contains("sensitive"));
        }
        let permission = wire(&state, "permission");
        assert!(
            state
                .route(
                    "POST",
                    &["permission", &permission, "reply"],
                    &json!({"decision":"once"})
                )
                .is_err()
        );
        let id = wire(&state, "form");
        let path = ["form", &id, "reply"];
        let error = state
            .route("POST", &path, &json!({"answer":{"sensitive":"do-not-log"}}))
            .unwrap_err();
        assert!(!error.to_string().contains("do-not-log"));
        let (command, _) = state
            .route("POST", &path, &json!({"answer":{"decline":"decline"}}))
            .unwrap()
            .unwrap();
        assert!(
            matches!(command, Some(StdioRequest::UserInput{response,..}) if response.answers.is_empty())
        );
        state.failed(&path);
        let (command, _) = state
            .route("DELETE", &path[..2], &json!({}))
            .unwrap()
            .unwrap();
        assert!(
            matches!(command, Some(StdioRequest::UserInput{response,..}) if response.answers.is_empty())
        );
        snapshot.user_inputs.clear();
        snapshot.seq += 1;
        state.update(&out, &snapshot);
        assert_eq!(event(&mut rx)["type"], "form.cancelled");
    }

    #[test]
    fn stale_snapshot_or_reused_core_id_cannot_revive_an_old_decision() {
        let (out, _rx, mut snapshot) = fixture();
        let mut state = Pending::default();
        state.update(&out, &snapshot);
        let old = wire(&state, "permission");
        let stale = snapshot.clone();
        snapshot.approvals[0].call.args = json!({"command":"different"});
        snapshot.seq += 1;
        state.update(&out, &snapshot);
        let changed = wire(&state, "permission");
        assert_ne!(old, changed);
        state.update(&out, &stale);
        assert_eq!(wire(&state, "permission"), changed);
        let mut restart = stale.clone();
        restart.stream_id = "second".into();
        state.update(&out, &restart);
        let live = wire(&state, "permission");
        assert_ne!(live, old);
        state.update(&out, &snapshot);
        assert_eq!(wire(&state, "permission"), live);
        for id in [&old, &changed] {
            let path = ["permission", id, "reply"];
            state.failed(&path);
            assert!(
                state
                    .route("POST", &path, &json!({"decision":"once"}))
                    .is_err()
            );
        }
        restart.approvals.push(restart.approvals[0].clone());
        restart.seq += 1;
        state.update(&out, &restart);
        assert!(state.list("permission").is_empty());
    }
}
