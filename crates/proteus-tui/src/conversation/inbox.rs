//! OpenCode's delivery intent is independent from Core's immediate receipt.
//! Enter steers the active turn. A queued item waits for a successful idle
//! boundary, or for an explicit "send now". Never auto-retry a retained input.
use super::*;
use crate::attachments;
use proteus_contracts::app_protocol::{
    AppQueuedUserMessage,
    commands::CommandOutput,
    http::{ResendRetainedMessageRequest, SendRequest},
};
use proteus_contracts::domain::ImageAttachment;
use tokio::time::timeout;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Delivery {
    Held,
    Starting,
    Steering(MessageId),
    Retained(MessageId),
}

impl Delivery {
    fn name(self) -> &'static str {
        match self {
            Self::Held | Self::Retained(_) => "queue",
            Self::Starting | Self::Steering(_) => "steer",
        }
    }
    fn core_id(self) -> Option<MessageId> {
        match self {
            Self::Steering(mid) | Self::Retained(mid) => Some(mid),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
enum Submission {
    Prompt,
    Command,
    QueuedItem,
}

impl Submission {
    fn reply(self, inbox: &Value) -> Value {
        match self {
            Self::Prompt => json!({"data":inbox}),
            Self::Command | Self::QueuedItem => Value::Null,
        }
    }
}

#[derive(Clone)]
pub(super) struct Item {
    pub(super) inbox: Value,
    command: Option<String>,
    delivery: Delivery,
    bytes: usize,
}

/// Charge the existing compact JSON representation without retaining it.
fn compact_json_len(value: &Value) -> usize {
    use std::fmt::{self, Write as _};

    #[derive(Default)]
    struct Count(usize);
    impl fmt::Write for Count {
        fn write_str(&mut self, chunk: &str) -> fmt::Result {
            self.0 += chunk.len();
            Ok(())
        }
    }
    let mut count = Count::default();
    write!(&mut count, "{value}").expect("Value must format as compact JSON");
    count.0
}

impl Item {
    fn prepare(
        input: &Value,
        command: bool,
        session: &str,
    ) -> Result<(Self, String, Vec<ImageAttachment>)> {
        let key = input["id"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| id("msg"));
        ensure!(
            key.starts_with("msg_")
                && key.len() <= 96
                && key
                    .bytes()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == b'_'),
            "Неверный идентификатор сообщения"
        );
        ensure!(
            input["agents"].as_array().is_none_or(Vec::is_empty)
                && input["skills"].as_array().is_none_or(Vec::is_empty),
            "Для навыков и агентов используйте команды профиля"
        );
        let delivery = match input["delivery"].as_str().unwrap_or("steer") {
            "queue" => Delivery::Held,
            "steer" => Delivery::Starting,
            _ => bail!("Неизвестный способ отправки"),
        };
        let command = if command {
            let name = input["name"]
                .as_str()
                .context("Не указана команда")?
                .trim_start_matches('/');
            ensure!(
                !name.is_empty()
                    && !matches!(name, "help" | "clear" | "exit" | "quit" | "q")
                    && !name
                        .chars()
                        .any(|c| c.is_whitespace() || c == '/' || c.is_control()),
                "Команда доступна только в интерфейсе терминала"
            );
            Some(name.to_owned())
        } else {
            None
        };
        let args = input["text"].as_str().unwrap_or_default();
        let title = command
            .as_ref()
            .map(|c| format!("/{c} {args}").trim_end().to_owned())
            .unwrap_or_else(|| args.to_owned());
        ensure!(title.len() <= 256 * 1024, "Слишком длинное сообщение");
        let mut text = title.clone();
        let (images, files) = attachments::parse(input, &mut text)?;
        ensure!(
            !text.trim().is_empty() || !images.is_empty(),
            "Введите сообщение"
        );
        let bytes = title.len() + compact_json_len(&files);
        let inbox = json!({"id":key,"sessionID":session,"type":"user","time":{"created":now()},
            "delivery":delivery.name(),"payload":{"text":title,"files":files,"agents":[]}});
        Ok((
            Self {
                inbox,
                delivery,
                command,
                bytes,
            },
            text,
            images,
        ))
    }

    fn set(&mut self, out: &Output, delivery: Delivery) {
        let prior = self.delivery.name();
        self.delivery = delivery;
        if prior != delivery.name() {
            self.inbox["delivery"] = json!(delivery.name());
            out.emit(
                "session.inbox.delivery.changed",
                json!({"inboxID":self.inbox["id"],"delivery":delivery.name()}),
            );
        }
    }

    fn payload(&self) -> Result<(String, Vec<ImageAttachment>)> {
        let mut text = self.inbox["payload"]["text"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let images = attachments::parse_for_delivery(&self.inbox["payload"], &mut text)?;
        Ok((text, images))
    }
}

impl State {
    fn index(&self, key: &str) -> Result<usize> {
        self.submitted
            .iter()
            .position(|i| i.inbox["id"] == key)
            .context("Сообщение уже обработано")
    }
    fn validate(&self, item: &Item) -> Result<()> {
        let key = item.inbox["id"].as_str().unwrap_or_default();
        ensure!(
            !self.seen_ids.iter().any(|v| v == key) && self.index(key).is_err(),
            "Сообщение уже принято"
        );
        ensure!(
            self.submitted.len() < 32
                && self.submitted.iter().map(|i| i.bytes).sum::<usize>() + item.bytes
                    <= 16 * 1024 * 1024,
            "Очередь заполнена. Отправьте или удалите ожидающие сообщения."
        );
        Ok(())
    }
    fn enqueue(&mut self, out: &Output, item: Item) {
        let key = item.inbox["id"].as_str().unwrap().to_owned();
        self.seen_ids.push_back(key.clone());
        if self.seen_ids.len() > 1024 {
            self.seen_ids.pop_front();
        }
        out.emit(
            "session.inbox.enqueued",
            json!({"inboxID":key,"item":{
                "type":"user","payload":item.inbox["payload"],"delivery":item.delivery.name()
            }}),
        );
        self.submitted.push_back(item);
    }
    pub(super) fn delivered(&mut self, out: &Output, mid: Option<MessageId>) {
        // Unsteered user echoes have no Core message ID. They can only
        // resolve the first accepted, immediately started submission.
        let expected = mid.map_or(Delivery::Starting, Delivery::Steering);
        if let Some(index) = self.submitted.iter().position(|i| i.delivery == expected) {
            let item = self.submitted.remove(index).unwrap();
            out.emit(
                "session.inbox.delivered",
                json!({"inboxID":item.inbox["id"]}),
            );
        }
    }

    pub(super) fn refresh_queue(&mut self, out: &Output, entries: &[AppQueuedUserMessage]) {
        for queued in entries {
            let mid = queued.message_id;
            let delivery = if queued.retained {
                Delivery::Retained(mid)
            } else {
                Delivery::Steering(mid)
            };
            if let Some(item) = self
                .submitted
                .iter_mut()
                .find(|i| i.delivery.core_id() == Some(mid))
            {
                if queued.retained {
                    item.set(out, delivery);
                }
                continue;
            }
            // A pending snapshot may cross a prior delivery or deletion.
            // Only recover explicitly retained Core drafts after reconnect.
            if !queued.retained {
                continue;
            }
            let key = crate::events::stable("msg", &format!("{}-{mid}", out.id));
            if self.seen_ids.contains(&key) {
                continue;
            }
            let inbox = json!({"id":key,"sessionID":out.id,"type":"user","time":{"created":now()},
                "delivery":"queue","payload":{"text":queued.text,"files":[],"agents":[]}});
            self.enqueue(
                out,
                Item {
                    inbox,
                    delivery,
                    command: None,
                    bytes: queued.text.len(),
                },
            );
        }
    }

    pub(super) fn next_held(&self) -> Option<String> {
        if self.active.is_some() || self.outcome != Some("succeeded") {
            return None;
        }
        self.submitted
            .iter()
            .find(|i| i.delivery == Delivery::Held)?
            .inbox["id"]
            .as_str()
            .map(str::to_owned)
    }
}

impl Chat {
    pub(super) async fn submit(&self, input: &Value, command: bool) -> Result<Value> {
        let _write = self.writes.lock().await;
        let (item, text, images) = Item::prepare(input, command, &self.output.id)?;
        let mut state = self.state.lock().await;
        state.validate(&item)?;
        let submission = if command {
            Submission::Command
        } else {
            Submission::Prompt
        };
        if item.delivery == Delivery::Held {
            let reply = submission.reply(&item.inbox);
            state.enqueue(&self.output, item);
            Ok(reply)
        } else {
            drop(state);
            self.send_item(item, text, images, submission).await
        }
    }

    async fn send_item(
        &self,
        mut item: Item,
        mut text: String,
        images: Vec<ImageAttachment>,
        submission: Submission,
    ) -> Result<Value> {
        let existing = matches!(submission, Submission::QueuedItem);
        let run = id("run");
        let key = item.inbox["id"].as_str().unwrap().to_owned();
        let mut display = None;
        let mut selection = None;
        if let Some(name) = item.command.as_deref() {
            // The command itself may publish a run and wait for a permission.
            // Keep the event reader live. A successful reply is definitive,
            // even if the final execution event is still in transit.
            let request = StdioRequest::ExecuteCommand {
                id: Some(run.clone()),
                text: text.clone(),
            };
            let config = matches!(name, "status" | "mode" | "model");
            let reply = if config {
                self.api.config_command(&self.dir, &request).await?
            } else {
                self.api.command(&self.dir, &request).await?
            };
            match command_reply(reply, config)? {
                CommandReply::Prompt(prompt) => {
                    text = prompt;
                    if !existing {
                        item.inbox["payload"]["text"] = json!(text);
                    }
                    item.command = None;
                }
                CommandReply::Config(cfg) => {
                    display = Some(summary(&cfg, name));
                    selection = Some(cfg);
                }
                CommandReply::Display(reply) => {
                    display = Some(if name == "usage" {
                        usage_summary(&reply)
                    } else {
                        reply
                    });
                }
            }
        }
        let mut state = self.state.lock().await;
        let position = if existing {
            Some(state.index(&key)?)
        } else {
            None
        };
        let mut retained = false;
        let delivery = if let Delivery::Retained(message_id) = item.delivery {
            ensure!(
                state.active.is_none(),
                "Завершите текущий ход для повтора сохранённого сообщения"
            );
            let resend = ResendRetainedMessageRequest {
                id: Some(run.clone()),
                session_dir: self.dir.clone(),
                message_id,
            };
            timeout(
                Duration::from_secs(90),
                self.api.post("/queue/resend", &resend),
            )
            .await??;
            retained = true;
            Delivery::Starting
        } else if display.is_some() {
            Delivery::Starting
        } else {
            let request = SendRequest {
                id: Some(run.clone()),
                session_dir: self.dir.clone(),
                text: text.clone(),
                images,
                options: Default::default(),
            };
            let receipt = timeout(
                Duration::from_secs(90),
                self.api.post("/send-async", &request),
            )
            .await??;
            ensure!(receipt["accepted"] == true, "Сервер отклонил сообщение");
            if receipt["queued"] == true {
                Delivery::Steering(serde_json::from_value(receipt["message_id"].clone())?)
            } else {
                Delivery::Starting
            }
        };
        let out = &self.output;
        let response = if let Some(pos) = position {
            let prior = &mut state.submitted[pos];
            prior.set(out, delivery);
            if item.command.is_none() {
                prior.command = None;
            }
            Value::Null
        } else {
            item.delivery = delivery;
            item.inbox["delivery"] = json!(delivery.name());
            let response = submission.reply(&item.inbox);
            state.enqueue(out, item);
            response
        };
        if let Some(config) = selection {
            let previous = catalog::selection(&state.config);
            let model = catalog::selection(&config);
            state.config = config;
            if previous != model {
                out.emit(
                    "session.model.selected",
                    json!({"model":model,"previous":previous}),
                );
            }
        }
        if delivery == Delivery::Starting && state.active.is_none() {
            state.start(out, run.clone());
        }
        // The retained path reuses the journal entry, so there is no fresh
        // UserMessageSubmitted echo. Never leave a second copy in the dock.
        if retained || display.is_some() {
            state.user(out, &text, None);
        }
        if let Some(reply) = display {
            let State { config, live, .. } = &mut *state;
            live.finish(out, &|| catalog::selection(config), Some(&reply));
            if state.active.as_ref() == Some(&run) {
                state.settle(out, AppRunStatus::Success, None);
            }
        }
        Ok(response)
    }

    pub(super) async fn update_item(&self, key: &str, requested: Option<&str>) -> Result<()> {
        let _write = self.writes.lock().await;
        self.change_delivery(key, requested).await
    }

    async fn change_delivery(&self, key: &str, requested: Option<&str>) -> Result<()> {
        let mut state = self.state.lock().await;
        let position = state.index(key)?;
        let item = &state.submitted[position];
        if requested == Some(item.delivery.name()) {
            return Ok(());
        }
        if requested == Some("steer") {
            let next = item.clone();
            drop(state);
            let (text, images) = next.payload()?;
            self.send_item(next, text, images, Submission::QueuedItem)
                .await?;
            return Ok(());
        }
        ensure!(
            requested.is_none() || requested == Some("queue"),
            "Неизвестный способ отправки"
        );
        if item.delivery != Delivery::Held {
            let message_id = item
                .delivery
                .core_id()
                .context("Сообщение уже доставлено")?;
            self.api
                .command(
                    &self.dir,
                    &StdioRequest::DeleteQueuedMessage {
                        id: None,
                        message_id,
                    },
                )
                .await?;
        }
        if requested.is_none() {
            state.submitted.remove(position);
            self.output
                .emit("session.inbox.cancelled", json!({"inboxID":key}));
        } else {
            state.submitted[position].set(&self.output, Delivery::Held);
        }
        Ok(())
    }

    pub(super) async fn deliver_one(&self) {
        let _write = self.writes.lock().await;
        let Some(key) = self.state.lock().await.next_held() else {
            return;
        };
        if let Err(error) = self.change_delivery(&key, Some("steer")).await {
            self.output.emit(
                "session.execution.failed",
                json!({"error":crate::events::error(&error.to_string())}),
            );
        }
    }
}

fn usage_summary(value: &str) -> String {
    use proteus_contracts::domain::SessionUsageSnapshot;
    let Ok(snapshot) = serde_json::from_str::<SessionUsageSnapshot>(value) else {
        return "Статистика пока недоступна".into();
    };
    let mut input = 0_u64;
    let mut output = 0_u64;
    let mut reported = 0;
    for usage in snapshot
        .requests
        .iter()
        .filter_map(|call| call.usage.as_ref())
    {
        reported += 1;
        input += u64::from(usage.input_tokens);
        output += u64::from(usage.output_tokens);
    }
    let total = snapshot.requests.len();
    if reported == 0 {
        return format!("Запросов · {total}\n\nПровайдер пока не сообщил расход токенов.");
    }
    format!(
        "Токены · {input} на входе · {output} на выходе\n\nДанные получены для {reported} из {total} запросов"
    )
}

enum CommandReply {
    Prompt(String),
    Display(String),
    Config(Arc<ConfigSummary>),
}

fn command_reply(reply: Value, wants_config: bool) -> Result<CommandReply> {
    #[derive(serde::Deserialize)]
    #[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
    enum TypedReply {
        Config { config: ConfigSummary },
    }

    // This is a reply after a potentially committed command. An invalid
    // structured receipt is an error, never a reason to send the command again.
    if wants_config && reply.get("kind").and_then(Value::as_str) == Some("config") {
        let TypedReply::Config { config } = serde_json::from_value(reply)?;
        return Ok(CommandReply::Config(Arc::new(config)));
    }
    Ok(match serde_json::from_value(reply)? {
        CommandOutput::Prompt { text } => CommandReply::Prompt(text),
        CommandOutput::Display { text } => {
            if wants_config && let Ok(config) = serde_json::from_str(&text) {
                CommandReply::Config(Arc::new(config))
            } else {
                CommandReply::Display(text)
            }
        }
    })
}

fn summary(cfg: &ConfigSummary, name: &str) -> String {
    let model = cfg
        .model
        .as_ref()
        .map(|m| format!("{}/{}", m.provider, m.name))
        .unwrap_or_else(|| "—".to_owned());
    let level = cfg.reasoning.effort.as_deref().unwrap_or("по умолчанию");
    match name {
        "mode" => format!(
            "Разрешения · {}\n\n`/mode plan` · `/mode normal` · `/mode auto` · `/mode full_access`",
            cfg.permission_mode
        ),
        "model" => format!("Модель · {model} · {level}"),
        _ => format!(
            "**{model}** · {level}\n\nПроект · {}\n\nРазрешения · {}  \nИнструментов · {}",
            cfg.cwd,
            cfg.permission_mode,
            cfg.registered_tools.len()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proteus_contracts::app_protocol::{AppExecutionState, AppRun};
    use tokio::sync::broadcast;

    fn chat() -> Chat {
        Chat::new(
            Client::new("127.0.0.1:1".parse().unwrap(), "fixture".into()),
            "synthetic".into(),
            Output {
                children: Default::default(),
                id: "ses_one".into(),
                location: json!({}),
                tx: broadcast::channel(32).0,
                sequence: Default::default(),
            },
            "project",
            &Arc::new(ConfigSummary::default()),
            None,
            true,
        )
    }

    #[tokio::test]
    async fn archive_hint_follows_only_same_chat_gaining_an_older_page() {
        use proteus_contracts::app_protocol::{AppSessionSnapshot, AppTranscriptCursor};
        use tokio::sync::broadcast::error::TryRecvError;

        let chat = chat();
        let mut output = chat.output.tx.subscribe();
        let mut state = chat.state.lock().await;
        let first = "00000000-0000-0000-0000-000000000101".parse().unwrap();
        let second = "00000000-0000-0000-0000-000000000102".parse().unwrap();
        let mut seq = 0;
        let mut next = |session_id, before: Option<usize>| {
            seq += 1;
            AppServerEvent::SessionSnapshot {
                snapshot: Box::new(AppSessionSnapshot {
                    session_id,
                    stream_id: "fixture".into(),
                    seq,
                    root_thread_id: None,
                    transcript: vec![],
                    history: before.map(|before| AppTranscriptCursor {
                        revision: format!("revision-{seq}"),
                        before,
                        base: None,
                    }),
                    execution: Default::default(),
                }),
            }
        };
        for event in [next(first, None), next(first, Some(0))] {
            state.apply(&chat.output, event);
            assert_eq!(output.try_recv(), Err(TryRecvError::Empty));
        }
        state.apply(&chat.output, next(first, Some(40)));
        assert_eq!(state.transcript.cursor.as_ref().unwrap().before, 40);
        let bytes = output.try_recv().unwrap();
        let event: Value = serde_json::from_slice(bytes.strip_prefix(b"data: ").unwrap()).unwrap();
        assert_eq!(event["type"], "proteus.history.archive_ready");
        assert_eq!(event["data"], json!({"sessionID":"ses_one"}));
        assert!(event.get("durable").is_none());

        // Neither another confirmed revision nor an unrelated first
        // snapshot should manufacture a new history refresh.
        for event in [
            next(first, Some(41)),
            next(second, Some(80)),
            next(second, None),
        ] {
            state.apply(&chat.output, event);
            assert_eq!(output.try_recv(), Err(TryRecvError::Empty));
        }
    }

    #[tokio::test]
    async fn late_archive_hint_enables_an_exact_older_page_in_the_same_chat() {
        use proteus_contracts::app_protocol::{AppSessionSnapshot, AppTranscriptCursor};
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
            time::timeout,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut chat = chat();
        chat.api = Client::new(listener.local_addr().unwrap(), "fixture".into());
        let row = |text: &str| {
            json!({
                "message_id":null,"timestamp_ms":null,"phase":null,
                "role":"user","text":text,"images":[],"tool":null,"subagent":null,
                "streaming":false,"turn_metrics":null
            })
        };
        let newest = row("mounted tail");
        let page = json!({"revision":"confirmed","start":1,"total":3,"messages":[row("older row")],"base":null});
        let server = tokio::spawn(async move {
            let (mut conn, _) = timeout(Duration::from_secs(2), listener.accept())
                .await
                .unwrap()
                .unwrap();
            let mut request = Vec::new();
            let mut bytes = [0u8; 512];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = conn.read(&mut bytes).await.unwrap();
                assert!(n != 0 && request.len() < 4096);
                request.extend_from_slice(&bytes[..n]);
            }
            let request = String::from_utf8(request).unwrap();
            let target = request
                .lines()
                .next()
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap();
            assert!(target.starts_with("/history/page?"));
            assert!(
                target.contains("&revision=confirmed&before=2&limit=1"),
                "{target}"
            );
            let payload = page.to_string();
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            conn.write_all(reply.as_bytes()).await.unwrap();
        });
        let mut output = chat.output.tx.subscribe();
        let event = |seq, history| AppServerEvent::SessionSnapshot {
            snapshot: Box::new(AppSessionSnapshot {
                session_id: "00000000-0000-0000-0000-000000000101".parse().unwrap(),
                stream_id: "same-open-chat".into(),
                seq,
                root_thread_id: None,
                transcript: vec![serde_json::from_value(newest.clone()).unwrap()],
                history,
                execution: Default::default(),
            }),
        };
        chat.state.lock().await.apply(&chat.output, event(1, None));
        assert!(chat.page("", 1).await.unwrap()["cursor"]["next"].is_null());
        // A provisional user row may also supply the initial chat title.
        while output.try_recv().is_ok() {}
        chat.state.lock().await.apply(
            &chat.output,
            event(
                2,
                Some(AppTranscriptCursor {
                    revision: "confirmed".into(),
                    before: 2,
                    base: None,
                }),
            ),
        );
        let hint = output
            .try_recv()
            .expect("mounted reader was not told that the archive became available");
        assert!(String::from_utf8_lossy(&hint).contains("\"proteus.history.archive_ready\""));
        assert_eq!(chat.archive_hint().await.as_ref(), Some(&hint));
        let current = chat.page("", 1).await.unwrap();
        assert_eq!(current["data"][0]["text"], "mounted tail");
        let cursor = current["cursor"]["next"].as_str().unwrap();
        assert!(cursor.starts_with("db_2.n"));
        let old = chat.page(&format!("cursor={cursor}"), 1).await.unwrap();
        assert_eq!(old["data"][0]["text"], "older row");
        assert_ne!(old["data"][0]["id"], current["data"][0]["id"]);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_provisional_cut_cannot_read_different_named_rows_after_confirmation() {
        use proteus_contracts::app_protocol::{AppSessionSnapshot, AppTranscriptCursor};
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
            time::timeout,
        };
        let sock = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut chat = chat();
        chat.api = Client::new(sock.local_addr().unwrap(), "fixture".into());
        let row = |n: usize| -> Value {
            json!({
                "message_id":null,"timestamp_ms":null,"phase":null,
                "role":"user","text":format!("row-{n}"),"images":[],"tool":null,"subagent":null,
                "streaming":false,"turn_metrics":null
            })
        };
        let apply = |seq, history, end: usize| AppServerEvent::SessionSnapshot {
            snapshot: Box::new(AppSessionSnapshot {
                session_id: "00000000-0000-0000-0000-000000000101".parse().unwrap(),
                stream_id: "same-open-chat".into(),
                seq,
                root_thread_id: None,
                transcript: (4..end)
                    .map(|n| serde_json::from_value(row(n)).unwrap())
                    .collect(),
                history,
                execution: Default::default(),
            }),
        };
        let result_rows = |page: &Value| -> Vec<String> {
            page["data"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|item| item["text"].as_str().map(str::to_owned))
                .collect()
        };

        chat.state
            .lock()
            .await
            .apply(&chat.output, apply(1, None, 8));
        let old_head = chat.page("", 2).await.unwrap();
        assert_eq!(result_rows(&old_head), ["row-7", "row-6"]);
        let old = old_head["cursor"]["next"].as_str().unwrap();
        let old_query = format!("cursor={old}");
        let adjacent = chat.page(&old_query, 2).await.unwrap();
        assert_eq!(result_rows(&adjacent), ["row-5", "row-4"]);

        // The provisional tail growing by appending a row does not move its cuts.
        chat.state
            .lock()
            .await
            .apply(&chat.output, apply(2, None, 9));
        assert_eq!(chat.page(&old_query, 2).await.unwrap(), adjacent);
        chat.state.lock().await.apply(
            &chat.output,
            apply(
                3,
                Some(AppTranscriptCursor {
                    revision: "sealed".into(),
                    before: 4,
                    base: None,
                }),
                9,
            ),
        );
        let (stale, unexpected) = tokio::select! {
            response = chat.page(&old_query,2) => (Some(response),None),
            listener = sock.accept() => (None,Some(listener)),
        };
        assert!(unexpected.is_none(), "stale cursor reached named storage");
        assert!(
            stale
                .unwrap()
                .unwrap_err()
                .is::<crate::history::StaleCursor>()
        );

        let fresh = chat.page("", 3).await.unwrap();
        assert_eq!(result_rows(&fresh), ["row-8", "row-7", "row-6"]);
        let fresh_cut = fresh["cursor"]["next"].as_str().unwrap();
        let adjacent = chat.page(&format!("cursor={fresh_cut}"), 2).await.unwrap();
        assert_eq!(result_rows(&adjacent), ["row-5", "row-4"]);
        let archived_cut = adjacent["cursor"]["next"].as_str().unwrap();
        let response =
            json!({"revision":"sealed","start":2,"total":4,"messages":[row(2),row(3)],"base":null})
                .to_string();
        let witness = tokio::spawn(async move {
            let (mut conn, _) = timeout(Duration::from_secs(2), sock.accept())
                .await
                .unwrap()
                .unwrap();
            let mut req = Vec::new();
            let mut bytes = [0u8; 512];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = conn.read(&mut bytes).await.unwrap();
                assert!(n != 0 && req.len() < 4096);
                req.extend_from_slice(&bytes[..n]);
            }
            let text = String::from_utf8(req).unwrap();
            let target = text
                .lines()
                .next()
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap();
            assert!(
                target.starts_with("/history/page?")
                    && target.contains("&revision=sealed&before=4&limit=2"),
                "{target}"
            );
            conn.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                    response.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        });
        let older = chat
            .page(&format!("cursor={archived_cut}"), 2)
            .await
            .unwrap();
        assert_eq!(result_rows(&older), ["row-3", "row-2"]);
        witness.await.unwrap();
    }

    #[tokio::test]
    async fn in_flight_named_page_is_rejected_only_when_its_coordinate_space_changes() {
        use proteus_contracts::app_protocol::{AppSessionSnapshot, AppTranscriptCursor};
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
            sync::Notify,
            time::timeout,
        };
        for rebase in [false, true] {
            timeout(Duration::from_secs(5), async {
                let sock = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let mut chat = chat();
                chat.api = Client::new(sock.local_addr().unwrap(), "fixture".into());
                let chat = Arc::new(chat);
                let row = |n: usize| -> Value { json!({
                    "message_id":null,"timestamp_ms":null,"phase":null,"role":"user","text":format!("held-{n}"),
                    "images":[],"tool":null,"subagent":null,"streaming":false,"turn_metrics":null
                }) };
                let snap = |seq, named, end: usize|AppServerEvent::SessionSnapshot {
                    snapshot: Box::new(AppSessionSnapshot{
                        session_id:"00000000-0000-0000-0000-000000000101".parse().unwrap(),
                        stream_id:"first-stream".into(),seq,root_thread_id:None,
                        transcript:(4..end).map(|n|serde_json::from_value(row(n)).unwrap()).collect(),
                        history:if named {Some(AppTranscriptCursor{revision:"sealed".into(),before:4,base:None})}else{None},
                        execution:Default::default(),
                    }),
                };
                chat.state.lock().await.apply(&chat.output,snap(1,true,8));
                let head = chat.page("",4).await.unwrap();
                let query = format!("cursor={}",head["cursor"]["next"].as_str().unwrap());
                let submitted=Arc::new(Notify::new());
                let release=Arc::new(Notify::new());
                let page=json!({"revision":"sealed","start":2,"total":4,"messages":[row(2),row(3)],"base":null}).to_string();
                let waiter=Arc::clone(&submitted);
                let gate=Arc::clone(&release);
                let peer=tokio::spawn(async move {
                    let (mut socket,_)=sock.accept().await.unwrap();
                    let mut req=Vec::new();
                    let mut bytes=[0;512];
                    while !req.windows(4).any(|v|v==b"\r\n\r\n") {
                        let n=socket.read(&mut bytes).await.unwrap();
                        assert!(n>0&&req.len()<4096);
                        req.extend_from_slice(&bytes[..n]);
                    }
                    assert!(String::from_utf8_lossy(&req).contains("&revision=sealed&before=4&limit=2"));
                    waiter.notify_one();
                    gate.notified().await;
                    let wire=format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",page.len());
                    socket.write_all(wire.as_bytes()).await.unwrap();
                });
                let request = Arc::clone(&chat);
                let read=tokio::spawn(async move {request.page(&query,2).await});
                submitted.notified().await;
                chat.state.lock().await.apply(&chat.output,snap(2,!rebase,9));
                release.notify_one();
                let result=read.await.unwrap();
                if rebase {
                    assert!(result.unwrap_err().is::<crate::history::StaleCursor>());
                } else {
                    let older=result.unwrap();
                    assert_eq!(older["data"][0]["text"],"held-3");
                    assert_eq!(older["data"][1]["text"],"held-2");
                }
                peer.await.unwrap();
            }).await.unwrap();
        }
    }

    #[tokio::test]
    async fn named_replacement_retires_a_cut_but_a_proved_append_keeps_it() {
        use proteus_contracts::app_protocol::{
            AppSessionSnapshot, AppTranscriptBase, AppTranscriptCursor,
        };
        let chat = chat();
        let row = |n: usize, edited| {
            json!({
                "message_id":null,"timestamp_ms":null,"phase":null,"role":"user",
                "text":if n==5 && edited {String::from("replacement-5")} else {format!("row-{n}")},
                "images":[],"tool":null,"subagent":null,"streaming":false,"turn_metrics":null
            })
        };
        let get_text = |page: Value| {
            page["data"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|r| r["text"].as_str().map(ToOwned::to_owned))
                .collect::<Vec<_>>()
        };
        let snap = |seq, rev: &str, extent, edited, base: Option<(&str, usize)>| {
            AppServerEvent::SessionSnapshot {
                snapshot: Box::new(AppSessionSnapshot {
                    session_id: "00000000-0000-0000-0000-000000000101".parse().unwrap(),
                    stream_id: "same-stream".into(),
                    seq,
                    root_thread_id: None,
                    transcript: (4..extent)
                        .map(|n| serde_json::from_value(row(n, edited)).unwrap())
                        .collect(),
                    history: Some(AppTranscriptCursor {
                        revision: rev.into(),
                        before: 4,
                        base: base.map(|(prev, prefix)| AppTranscriptBase {
                            revision: prev.into(),
                            common_prefix: prefix,
                        }),
                    }),
                    execution: Default::default(),
                }),
            }
        };
        chat.state
            .lock()
            .await
            .apply(&chat.output, snap(1, "complete-r", 8, false, None));
        let head = chat.page("", 2).await.unwrap();
        let old = head["cursor"]["next"].as_str().unwrap();
        let old_query = format!("cursor={old}");
        assert_eq!(
            get_text(chat.page(&old_query, 2).await.unwrap()),
            ["row-5", "row-4"]
        );

        // Appending from the exact referenced, verified whole prior projection
        // must not expire its already-issued cuts.
        chat.state.lock().await.apply(
            &chat.output,
            snap(2, "append-s", 9, false, Some(("complete-r", 8))),
        );
        assert_eq!(
            get_text(chat.page(&old_query, 2).await.unwrap()),
            ["row-5", "row-4"]
        );
        let head = chat.page("", 3).await.unwrap();
        let issued = head["cursor"]["next"].as_str().unwrap();
        let stale = format!("cursor={issued}");

        // The archive cut (4) and row count (9) are unchanged. The base only
        // confirms the first five rows, NOT the previously published tail.
        chat.state.lock().await.apply(
            &chat.output,
            snap(3, "replace-t", 9, true, Some(("append-s", 5))),
        );
        let rejected = chat
            .page(&stale, 2)
            .await
            .expect_err("old named offset opened replacement rows");
        assert!(rejected.is::<crate::history::StaleCursor>());
        let current = chat.page("", 3).await.unwrap();
        let current_cut = current["cursor"]["next"].as_str().unwrap();
        assert_ne!(issued, current_cut);
        let current = chat
            .page(&format!("cursor={current_cut}"), 2)
            .await
            .unwrap();
        assert_eq!(get_text(current), ["replacement-5", "row-4"]);
    }

    #[tokio::test]
    async fn held_named_page_survives_a_proved_append_but_not_an_unproved_replacement() {
        use proteus_contracts::app_protocol::{
            AppSessionSnapshot, AppTranscriptBase, AppTranscriptCursor,
        };
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
            sync::Notify,
            time::timeout,
        };
        for rebase in [false, true] {
            timeout(Duration::from_secs(5), async {
                let sock = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let mut chat = chat();
                chat.api = Client::new(sock.local_addr().unwrap(), "fixture".into());
                let chat = Arc::new(chat);
                let row = |n: usize| -> Value { json!({
                    "message_id":null,"timestamp_ms":null,"phase":null,"role":"user","text":format!("held-{n}"),
                    "images":[],"tool":null,"subagent":null,"streaming":false,"turn_metrics":null
                }) };
                let snap = |seq, revision: &str, end: usize, proof: Option<usize>|AppServerEvent::SessionSnapshot {
                    snapshot: Box::new(AppSessionSnapshot{
                        session_id:"00000000-0000-0000-0000-000000000101".parse().unwrap(),
                        stream_id:"first-stream".into(),seq,root_thread_id:None,
                        transcript:(4..end).map(|n|serde_json::from_value(row(n)).unwrap()).collect(),
                        history:Some(AppTranscriptCursor{revision:revision.into(),before:4,base:proof.map(|n| AppTranscriptBase{revision:"sealed".into(),common_prefix:n})}),
                        execution:Default::default(),
                    }),
                };
                chat.state.lock().await.apply(&chat.output,snap(1,"sealed",8,None));
                let head = chat.page("",4).await.unwrap();
                let query = format!("cursor={}",head["cursor"]["next"].as_str().unwrap());
                let submitted=Arc::new(Notify::new());
                let release=Arc::new(Notify::new());
                let page=json!({"revision":"sealed","start":2,"total":4,"messages":[row(2),row(3)],"base":null}).to_string();
                let waiter=Arc::clone(&submitted);
                let gate=Arc::clone(&release);
                let peer=tokio::spawn(async move {
                    let (mut socket,_)=sock.accept().await.unwrap();
                    let mut req=Vec::new();
                    let mut bytes=[0;512];
                    while !req.windows(4).any(|v|v==b"\r\n\r\n") {
                        let n=socket.read(&mut bytes).await.unwrap();
                        assert!(n>0&&req.len()<4096);
                        req.extend_from_slice(&bytes[..n]);
                    }
                    assert!(String::from_utf8_lossy(&req).contains("&revision=sealed&before=4&limit=2"));
                    waiter.notify_one();
                    gate.notified().await;
                    let wire=format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",page.len());
                    socket.write_all(wire.as_bytes()).await.unwrap();
                });
                let request = Arc::clone(&chat);
                let read=tokio::spawn(async move {request.page(&query,2).await});
                submitted.notified().await;
                chat.state.lock().await.apply(&chat.output,snap(2,"next",9,Some(if rebase {3} else {8})));
                release.notify_one();
                let result=read.await.unwrap();
                if rebase {
                    assert!(result.unwrap_err().is::<crate::history::StaleCursor>());
                } else {
                    let older=result.unwrap();
                    assert_eq!(older["data"][0]["text"],"held-3");
                    assert_eq!(older["data"][1]["text"],"held-2");
                }
                peer.await.unwrap();
            }).await.unwrap();
        }
    }

    #[tokio::test]
    async fn dormant_catalog_reads_and_promotion_keep_same_card() {
        use super::super::StateSlot;
        use std::mem::size_of;
        let chat = chat();
        assert!(size_of::<StateSlot>() < size_of::<State>());
        assert!(matches!(
            &*chat.state.0.lock().await,
            StateSlot::Seed { .. }
        ));
        // Catalog reads never allocate execution state or open the fixture.
        let cold = chat.info().await;
        assert_eq!(cold["time"]["updated"], chat.updated().await);
        assert!(!chat.running().await);
        assert!(chat.requests("form").await.is_empty());
        assert!(chat.requests("permission").await.is_empty());
        assert!(matches!(
            &*chat.state.0.lock().await,
            StateSlot::Seed { .. }
        ));
        let read_address = || async { (&*chat.state.lock().await as *const State) as usize };
        let (first, second) = tokio::join!(read_address(), read_address());
        assert_eq!(first, second);
        assert!(matches!(&*chat.state.0.lock().await, StateSlot::Live(_)));
        assert_eq!(
            serde_json::to_vec(&cold).unwrap(),
            serde_json::to_vec(&chat.info().await).unwrap()
        );
        assert!(!chat.running().await);
        eprintln!(
            "state sizes: eager={} slot={} chat={}",
            size_of::<State>(),
            size_of::<StateSlot>(),
            size_of::<Chat>()
        );
    }

    #[tokio::test]
    async fn finite_sse_streams_deliver_queued_events_and_shutdown_in_order() {
        use proteus_contracts::app_protocol::{AppSessionSnapshot, StdioOutput};
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };
        let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = socket.local_addr().unwrap();
        let snapshot = AppSessionSnapshot {
            session_id: "00000000-0000-0000-0000-000000000102".parse().unwrap(),
            stream_id: "fixture".into(),
            seq: 0,
            root_thread_id: None,
            transcript: vec![],
            history: None,
            execution: Default::default(),
        };
        let wire = |event| {
            format!(
                "data: {}\n\n",
                serde_json::to_string(&StdioOutput::Event {
                    event: Box::new(event)
                })
                .unwrap()
            )
        };
        let submitted = |text: &str| AppServerEvent::UserMessageSubmitted {
            text: text.into(),
            images: vec![],
        };
        let first = wire(submitted("retained across EOF"));
        let last = format!(
            "{}{}{}",
            wire(AppServerEvent::SessionSnapshot {
                snapshot: Box::new(snapshot)
            }),
            wire(AppServerEvent::Shutdown),
            wire(submitted("ignored after shutdown"))
        );
        let config = serde_json::to_string(&ConfigSummary::default()).unwrap();
        let server = tokio::spawn(async move {
            for (path, body) in [
                ("/config/local", config),
                ("/events", first),
                ("/events", last),
            ] {
                let (mut stream, _) = socket.accept().await.unwrap();
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                while !buf.windows(4).any(|x| x == b"\r\n\r\n") {
                    let len = stream.read(&mut chunk).await.unwrap();
                    assert!(len > 0 && buf.len() + len <= 4096);
                    buf.extend_from_slice(&chunk[..len]);
                }
                let line = std::str::from_utf8(buf.split(|b| *b == b'\n').next().unwrap()).unwrap();
                assert_eq!(
                    line.split_ascii_whitespace()
                        .nth(1)
                        .unwrap()
                        .split('?')
                        .next()
                        .unwrap(),
                    path
                );
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let chat = Arc::new(Chat::new(
            Client::new(address, "fixture".into()),
            "synthetic".into(),
            Output {
                children: Default::default(),
                id: "ses_finite".into(),
                location: json!({}),
                tx: broadcast::channel(32).0,
                sequence: Default::default(),
            },
            "project",
            &Arc::new(ConfigSummary::default()),
            None,
            true,
        ));
        tokio::time::timeout(Duration::from_secs(3), async {
            chat.ready().await.unwrap();
            server.await.unwrap();
            while !chat.watching.get().unwrap().is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("finite stream must deliver the snapshot and then stop");
        assert_eq!(chat.info().await["title"], "retained across EOF");
        assert!(chat.state.lock().await.transcript.rows.is_empty());
    }

    #[tokio::test]
    async fn session_card_keeps_model_and_usage_from_its_snapshot() {
        use proteus_contracts::app_protocol::config::ConfigModel;
        let chat = chat();
        let dormant = chat.session_card().await;
        let mut cfg = ConfigSummary {
            model: Some(ConfigModel {
                provider: "fixture".into(),
                name: "old model".into(),
                ..Default::default()
            }),
            config_path: Some("not present in frontend card".into()),
            ..Default::default()
        };
        cfg.reasoning.effort = Some("future-effort".into());
        {
            let mut state = chat.state.lock().await;
            state.config = Arc::new(cfg);
            state.live.usage = Some(Value::Null);
        }
        let live = chat.session_card().await;
        {
            let mut state = chat.state.lock().await;
            state.config = Arc::new(ConfigSummary::default());
            state.live.usage = Some(json!({"input":99}));
        }
        let old = dormant.render();
        let captured = live.render();
        assert_eq!(old["tokens"]["input"], 0);
        assert!(old["model"].is_null());
        assert_eq!(
            captured["model"],
            json!({"providerID":"fixture","id":"old model","variant":"future-effort"})
        );
        assert!(captured["tokens"].is_null());
        assert!(
            !captured
                .to_string()
                .contains("not present in frontend card")
        );
        assert_eq!(chat.info().await["tokens"], json!({"input":99}));
    }

    #[tokio::test]
    async fn config_command_receipts_are_opt_in_and_never_retry_after_a_reply() {
        use proteus_contracts::app_protocol::{StdioOutput, config::ConfigModel};
        use tokio::{
            io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
            net::TcpListener,
        };

        let socket = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = socket.local_addr().unwrap();
        let mut chat = chat();
        chat.api = Client::new(addr, "fixture".into());
        let mut events = chat.output.tx.subscribe();
        let config = |name: &str| ConfigSummary {
            model: Some(ConfigModel {
                provider: "test".into(),
                name: name.into(),
                label: name.into(),
            }),
            ..ConfigSummary::default()
        };
        let server = tokio::spawn(async move {
            for (name, args, output, error) in [
                (
                    "model",
                    "typed",
                    json!({"kind":"config","config":config("typed")}),
                    None,
                ),
                (
                    "model",
                    "legacy",
                    json!({"kind":"display","text":serde_json::to_string_pretty(&config("legacy")).unwrap()}),
                    None,
                ),
                (
                    "model",
                    "raw",
                    json!({"kind":"display","text":"raw display"}),
                    None,
                ),
                ("model", "bad", json!({"kind":"config","config":{}}), None),
                (
                    "model",
                    "refused",
                    Value::Null,
                    Some("duplicate command: /other"),
                ),
                (
                    "custom",
                    "",
                    json!({"kind":"display","text":"custom display"}),
                    None,
                ),
            ] {
                let (tcp, _) = socket.accept().await.unwrap();
                let mut stream = BufReader::new(tcp);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let expected = if name == "model" { "&tui_config=1" } else { "" };
                assert_eq!(
                    line,
                    format!("POST /request?session_dir=synthetic{expected} HTTP/1.1\r\n")
                );
                let mut len = None;
                let mut authorized = false;
                loop {
                    line.clear();
                    if stream.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    let (key, value) = line.split_once(':').unwrap();
                    if key.eq_ignore_ascii_case("content-length") {
                        len = Some(value.trim().parse::<usize>().unwrap());
                    }
                    if key.eq_ignore_ascii_case("authorization") {
                        authorized = value.trim() == "Bearer fixture";
                    }
                }
                assert!(authorized);
                let mut body = vec![0; len.unwrap()];
                stream.read_exact(&mut body).await.unwrap();
                let StdioRequest::ExecuteCommand { id, text } =
                    serde_json::from_slice(&body).unwrap()
                else {
                    panic!("expected one ExecuteCommand");
                };
                assert_eq!(text, format!("/{name} {args}").trim_end());
                let body = serde_json::to_string(&StdioOutput::Response {
                    id,
                    ok: error.is_none(),
                    output: Some(output),
                    error: error.map(str::to_owned),
                })
                .unwrap();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream
                    .get_mut()
                    .write_all(response.as_bytes())
                    .await
                    .unwrap();
            }
        });

        timeout(Duration::from_secs(4), async {
            for name in ["typed", "legacy", "raw", "bad", "refused", "custom"] {
                let input = if name == "custom" {
                    json!({"name":"custom", "id":"msg_custom"})
                } else {
                    json!({"name":"model", "id":format!("msg_{name}"), "text":name})
                };
                let actual = chat.submit(&input, true).await;
                let mut emitted = Vec::new();
                while let Ok(frame) = events.try_recv() {
                    let data: Value = serde_json::from_slice(&frame[b"data: ".len()..]).unwrap();
                    emitted.push(data["type"].as_str().unwrap().to_owned());
                }
                if matches!(name, "bad" | "refused") {
                    let error = actual.unwrap_err().to_string();
                    if name == "refused" {
                        assert_eq!(error, "duplicate command: /other");
                    }
                    assert!(emitted.is_empty());
                } else {
                    assert!(actual.is_ok());
                    assert_eq!(
                        emitted.first().map(String::as_str),
                        Some("session.inbox.enqueued")
                    );
                    if matches!(name, "typed" | "legacy") {
                        assert_eq!(
                            &emitted[1..3],
                            ["session.model.selected", "session.execution.started"]
                        );
                    } else {
                        assert!(!emitted.iter().any(|e| e == "session.model.selected"));
                    }
                }
                let expected_model = if name == "typed" { "typed" } else { "legacy" };
                assert_eq!(chat.info().await["model"]["id"], expected_model);
            }
            server.await.unwrap();
        })
        .await
        .unwrap();
        assert!(matches!(
            command_reply(json!({"kind":"prompt","text":"expanded"}), true).unwrap(),
            CommandReply::Prompt(text) if text == "expanded"
        ));
    }

    fn test_item(id: &str) -> Item {
        Item::prepare(
            &json!({"id":id,"text":"повтор","delivery":"queue"}),
            false,
            "ses_one",
        )
        .unwrap()
        .0
    }

    #[tokio::test]
    async fn held_routes_preserve_compact_attachment_weight_and_echoes() {
        const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
        let chat = chat();
        let mut events = chat.output.tx.subscribe();
        let text = "Привет 🧪";
        let mention = json!({"start":0.0,"end":4.0,"text":"«я»"});
        let files = json!([
            {"uri":"data:text/plain,a%20b%2Bc","name":"ёлка \"a\".txt",
                "description":"описание\\путь","mention":mention},
            {"uri":format!("data:image/png;base64,{PNG}"),"name":"clipboard"},
        ]);
        let expected = json!([
            {"source":{"type":"inline"},"name":"ёлка \"a\".txt",
                "description":"описание\\путь","mention":mention,"mime":"text/plain","data":"YSBiK2M="},
            {"source":{"type":"inline"},"name":"clipboard","mime":"image/png","data":PNG},
        ]);
        let prompt = json!({"id":"msg_weight_prompt","delivery":"queue","text":text,"files":files});
        let response = chat
            .route("POST", &["prompt"], "", prompt.clone())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response["data"]["payload"]["text"], text);
        assert_eq!(
            response["data"]["payload"]["files"].to_string(),
            expected.to_string()
        );
        let command = json!({"id":"msg_weight_command","delivery":"queue",
            "name":"/synthetic","text":"привет  ","files":files});
        let response = chat.route("POST", &["command"], "", command).await.unwrap();
        assert_eq!(response, Some(Value::Null));
        assert!(!chat.running().await);
        {
            let state = chat.state.lock().await;
            assert_eq!(state.submitted.len(), 2);
            for (i, title) in [text, "/synthetic привет"].into_iter().enumerate() {
                let item = &state.submitted[i];
                assert_eq!(item.inbox["payload"]["text"], title);
                assert_eq!(
                    item.inbox["payload"]["files"].to_string(),
                    expected.to_string()
                );
                assert_eq!(item.bytes, title.len() + expected.to_string().len());
                let frame = events.try_recv().unwrap();
                let event: Value =
                    serde_json::from_slice(frame.strip_prefix(b"data: ").unwrap()).unwrap();
                assert_eq!(event["type"], "session.inbox.enqueued");
                assert_eq!(event["data"]["item"]["payload"], item.inbox["payload"]);
                assert_eq!(event["data"]["inboxID"], item.inbox["id"]);
            }
        }
        let duplicate = chat
            .route("POST", &["prompt"], "", prompt)
            .await
            .unwrap_err();
        assert_eq!(duplicate.to_string(), "Сообщение уже принято");
        let malformed = json!({"id":"msg_bad","delivery":"queue","text":text,
            "files":[{"uri":"data:,one"},{"uri":"data:text/plain;base64,!"}]});
        let error = chat
            .route("POST", &["prompt"], "", malformed)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "Некорректное вложение base64");
        assert_eq!(chat.state.lock().await.submitted.len(), 2);
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn held_aggregate_cap_counts_exact_normalized_bytes_and_keeps_duplicate_precedence() {
        const CAP: usize = 16 * 1024 * 1024;
        let input = json!({"id":"msg_cap","text":"тест","delivery":"queue",
            "files":[{"uri":"data:,a","name":"ё.txt"}]});
        let expected = json!([{"source":{"type":"inline"},"name":"ё.txt",
            "mime":"text/plain","data":"YQ=="}]);
        let charge = "тест".len() + expected.to_string().len();
        for (headroom, accepted) in [(charge + 1, true), (charge, true), (charge - 1, false)] {
            let chat = chat();
            {
                let mut state = chat.state.lock().await;
                let mut prior = test_item("msg_existing");
                // Threshold arithmetic only. No large payload or network call.
                prior.bytes = CAP - headroom;
                state.enqueue(&chat.output, prior);
            }
            let result = chat.route("POST", &["prompt"], "", input.clone()).await;
            if accepted {
                assert!(result.is_ok());
                assert_eq!(chat.state.lock().await.submitted[1].bytes, charge);
            } else {
                assert_eq!(
                    result.unwrap_err().to_string(),
                    "Очередь заполнена. Отправьте или удалите ожидающие сообщения."
                );
                assert_eq!(chat.state.lock().await.submitted.len(), 1);
                let mut duplicate = input.clone();
                duplicate["id"] = json!("msg_existing");
                let error = chat
                    .route("POST", &["prompt"], "", duplicate)
                    .await
                    .unwrap_err();
                assert_eq!(error.to_string(), "Сообщение уже принято");
            }
        }
        let chat = chat();
        for n in 0..=32 {
            let tiny = json!({"id":format!("msg_tiny_{n}"),"delivery":"queue","text":"x"});
            let result = chat.route("POST", &["prompt"], "", tiny).await;
            assert_eq!(result.is_ok(), n < 32);
        }
        assert_eq!(chat.state.lock().await.submitted.len(), 32);
        assert!(!chat.running().await);
    }

    #[tokio::test]
    async fn idle_queue_and_command_do_not_start_core_and_delete_is_final() {
        // Any accidental transport to Core will fail at the unused fixture address.
        let chat = chat();
        let q = json!({"text":"оставить","id":"msg_first","delivery":"queue"});
        let result = chat.submit(&q, false).await.unwrap();
        assert_eq!(result["data"]["delivery"], "queue");
        assert!(chat.submit(&q, false).await.is_err());
        chat.submit(
            &json!({"name":"synthetic","text":"аргументы","id":"msg_second","delivery":"queue"}),
            true,
        )
        .await
        .unwrap();
        assert!(!chat.running().await);
        chat.update_item("msg_first", None).await.unwrap();
        assert!(chat.update_item("msg_first", None).await.is_err());
        assert!(
            chat.update_item("msg_second", Some("broken"))
                .await
                .is_err()
        );
        let state = chat.state.lock().await;
        assert_eq!(state.submitted.len(), 1);
        assert_eq!(
            state.submitted[0].inbox["payload"]["text"],
            "/synthetic аргументы"
        );
        assert!(state.next_held().is_none());
    }

    #[tokio::test]
    async fn equal_user_text_cannot_deliver_a_different_message_or_wake_a_retained_one() {
        let chat = chat();
        let out = &chat.output;
        let mut state = chat.state.lock().await;
        state.enqueue(out, test_item("msg_held"));
        let mid = MessageId::from_u128(2);
        let mut second = test_item("msg_steer");
        second.set(out, Delivery::Steering(mid));
        state.enqueue(out, second);
        state.user(out, "повтор", Some(MessageId::from_u128(6)));
        assert_eq!(state.submitted.len(), 2);
        let mut retained = AppQueuedUserMessage::new(mid, "повтор");
        retained.retained = true;
        state.refresh_queue(out, &[retained]);
        assert_eq!(state.submitted[1].inbox["delivery"], "queue");
        state.outcome = Some("succeeded");
        assert_eq!(state.next_held().as_deref(), Some("msg_held"));
        state.submitted[1].set(out, Delivery::Steering(mid));
        state.user(out, "повтор", Some(mid));
        assert_eq!(state.submitted.len(), 1);
        assert_eq!(state.submitted[0].inbox["id"], "msg_held");
    }

    #[tokio::test]
    async fn only_the_matching_terminal_execution_can_advance_the_queue() {
        let chat = chat();
        let out = &chat.output;
        let mut state = chat.state.lock().await;
        state.enqueue(out, test_item("msg_next"));
        state.start(out, "run_a".into());
        let finished = |run: &str, status| AppServerEvent::ExecutionUpdated {
            execution: AppExecutionState {
                active: None,
                last: Some(AppRun {
                    run_id: run.to_owned(),
                    status,
                    options: Default::default(),
                    error: None,
                }),
            },
        };
        state.apply(
            out,
            AppServerEvent::Error {
                message: "unrelated".into(),
            },
        );
        state.apply(out, finished("run_b", AppRunStatus::Success));
        state.apply(out, finished("run_a", AppRunStatus::CancelRequested));
        assert_eq!(state.active.as_deref(), Some("run_a"));
        state.apply(out, finished("run_a", AppRunStatus::Canceled));
        assert_eq!(state.outcome, Some("interrupted"));
        assert!(state.next_held().is_none());
        state.start(out, "run_c".into());
        state.apply(out, finished("run_c", AppRunStatus::Success));
        assert_eq!(state.next_held().as_deref(), Some("msg_next"));
    }
}
