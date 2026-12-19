//! One Core display subscription per opened terminal chat. The HTTP router
//! resolves identifiers before entering this module. Neither paths nor model
//! settings from the client are used as arbitrary server commands.
use crate::{
    bridge::query,
    catalog,
    events::{Output, error, id, now, tokens},
    history,
    live::Live,
    pending::Pending,
    transcript::Transcript,
    transport::Client,
};
use anyhow::{Context, Result, bail, ensure};
mod inbox;
use futures_util::StreamExt as _;
use inbox::Item;
use proteus_contracts::{
    app_protocol::{
        AppRunStatus, AppServerEvent, AppSessionSummary, StdioRequest, config::ConfigSummary,
    },
    domain::{Event, MessageId, SessionId},
};
use serde_json::{Value, json};
use std::{
    borrow::Cow,
    collections::VecDeque,
    path::PathBuf,
    sync::{Arc, Weak},
    time::Duration,
};
use tokio::sync::{MappedMutexGuard, Mutex, MutexGuard, OnceCell, oneshot};

struct State {
    config: Arc<ConfigSummary>,
    transcript: Transcript,
    archive_ready: Option<(SessionId, bytes::Bytes)>,
    pending: Pending,
    live: Live,
    title: Option<String>,
    created: u64,
    updated: u64,
    active: Option<String>,
    submitted: VecDeque<Item>,
    outcome: Option<&'static str>,
    seen_ids: VecDeque<String>,
    answer: Option<String>,
    advance: bool,
}

// A catalog scan may discover many chats it never opens. Preserve the first
// observed seed under the same lock, but allocate execution state on demand.
enum StateSlot {
    Seed {
        config: Arc<ConfigSummary>,
        title: Option<String>,
        at: u64,
    },
    Live(Box<State>),
}

struct ChatState(Mutex<StateSlot>);

impl ChatState {
    async fn lock(&self) -> MappedMutexGuard<'_, State> {
        MutexGuard::map(self.0.lock().await, |slot| {
            if let StateSlot::Seed { config, title, at } = slot {
                *slot = StateSlot::Live(Box::new(State {
                    config: config.clone(),
                    title: title.take(),
                    created: *at,
                    updated: *at,
                    active: None,
                    outcome: None,
                    answer: None,
                    advance: false,
                    transcript: Transcript::default(),
                    archive_ready: None,
                    pending: Pending::default(),
                    live: Live::default(),
                    submitted: VecDeque::new(),
                    seen_ids: VecDeque::new(),
                }));
            }
            match slot {
                StateSlot::Live(state) => state.as_mut(),
                StateSlot::Seed { .. } => unreachable!("execution state initialized above"),
            }
        })
    }
}

fn chat_title(raw: &str) -> Option<String> {
    let first = raw.trim().lines().next()?;
    let name = crate::text::printable_prefix(first, 110);
    (!name.is_empty()).then_some(name)
}

impl State {
    fn start(&mut self, out: &Output, run: String) {
        if self.active.is_none() {
            self.updated = now();
            self.outcome = None;
            self.advance = false;
            self.answer = None;
            self.live = Live::default();
            out.emit("session.execution.started", json!({}));
        }
        self.active = Some(run);
    }
    fn settle(&mut self, out: &Output, status: AppRunStatus, reason: Option<&str>) {
        if matches!(
            status,
            AppRunStatus::Running | AppRunStatus::CancelRequested
        ) || self.active.take().is_none()
        {
            return;
        }
        self.updated = now();
        let response = (!self.transcript.has_answer())
            .then_some(self.answer.take())
            .flatten();
        self.live.finish(
            out,
            &|| catalog::selection(&self.config),
            response.as_deref(),
        );
        self.outcome = Some(match status {
            AppRunStatus::Success => {
                self.advance = true;
                out.emit("session.execution.succeeded", json!({}));
                "succeeded"
            }
            AppRunStatus::Canceled | AppRunStatus::CancelRequested => {
                out.emit("session.execution.interrupted", json!({"reason":"user"}));
                "interrupted"
            }
            _ => {
                out.emit(
                    "session.execution.failed",
                    json!({"error":error(reason.unwrap_or("Ошибка хода Proteus"))}),
                );
                "failed"
            }
        });
    }
    fn user(&mut self, out: &Output, text: &str, mid: Option<MessageId>) {
        self.delivered(out, mid);
        self.name(out, text);
    }
    fn name(&mut self, out: &Output, text: &str) {
        if self.title.is_none()
            && let Some(title) = chat_title(text)
        {
            out.emit("session.renamed", json!({"title":title}));
            self.title = Some(title);
        }
    }
    fn apply(&mut self, out: &Output, incoming: AppServerEvent) {
        use AppServerEvent::*;
        match incoming {
            SessionSnapshot { snapshot } => {
                if let Some(run) = &snapshot.execution.active {
                    self.start(out, run.run_id.clone());
                } else if let Some(run) = &snapshot.execution.last
                    && self.active.as_ref() == Some(&run.run_id)
                {
                    self.settle(out, run.status, run.error.as_deref());
                }
                if self.title.is_none()
                    && snapshot
                        .history
                        .as_ref()
                        .is_none_or(|cursor| cursor.before == 0)
                    && let Some(first) = snapshot.transcript.iter().find(|row| row.role == "user")
                {
                    self.name(out, &first.text);
                }
                let session = snapshot.session_id;
                if self.transcript.replace(*snapshot) {
                    // Private to the embedded pair. A normal V2 client ignores
                    // the unknown hint, and the page endpoint still owns reads.
                    let frame = out.frame("proteus.history.archive_ready", json!({}));
                    self.archive_ready = Some((session, frame.clone()));
                    let _ = out.tx.send(frame);
                } else if self
                    .transcript
                    .cursor
                    .as_ref()
                    .is_none_or(|c| c.before == 0)
                    || self
                        .archive_ready
                        .as_ref()
                        .is_some_and(|(owner, _)| *owner != session)
                {
                    self.archive_ready = None;
                }
            }
            UserMessageSubmitted { text, images } => {
                self.user(out, &text, None);
                self.transcript.user(text, images);
            }
            ExecutionUpdated { execution } => {
                if let Some(run) = execution.active {
                    self.start(out, run.run_id);
                } else if let Some(run) = execution.last
                    && self.active.as_ref() == Some(&run.run_id)
                {
                    self.settle(out, run.status, run.error.as_deref());
                }
            }
            Runtime { envelope } => {
                let Some(admitted) = self.transcript.admit(*envelope) else {
                    return;
                };
                if let Event::SteeringDelivered {
                    message_id, text, ..
                } = admitted.event()
                {
                    self.user(out, text, Some(*message_id))
                }
                self.live
                    .apply(out, &|| catalog::selection(&self.config), admitted.event());
                self.transcript.apply_admitted(admitted);
            }
            TurnOutput { output } => self.answer = Some(output.text),
            PendingRequestsUpdated { snapshot } if self.pending.update(out, &snapshot) => {
                self.refresh_queue(out, &snapshot.queued_user_messages);
            }
            // Error also reports nonterminal diagnostics (and can precede
            // Cancelled). Only the matching execution settles a running turn.
            _ => {}
        }
    }
}

pub struct Chat {
    pub output: Output,
    pub project: String,
    api: Client,
    dir: PathBuf,
    opened: bool,
    watching: OnceCell<tokio::task::JoinHandle<()>>,
    state: ChatState,
    writes: Mutex<()>,
}

pub(crate) struct SessionCard {
    pub(crate) id: String,
    project: String,
    location: Value,
    created: u64,
    pub(crate) updated: u64,
    busy: bool,
    outcome: Option<&'static str>,
    pub(crate) title: Option<String>,
    config: Arc<ConfigSummary>,
    usage: Option<Value>,
}

impl SessionCard {
    pub(crate) fn render(self) -> Value {
        let mut time = json!({"created":self.created,"updated":self.updated});
        if self.busy {
            time["busy"] = json!(self.updated);
        } else if self.outcome.is_some() {
            time["idle"] = json!(self.updated);
        }
        let mut info = json!({"id":null,"projectID":null,"location":null,
            "agent":"proteus","model":null,"cost":0,"tokens":null,"time":time});
        info["id"] = Value::String(self.id);
        info["projectID"] = Value::String(self.project);
        info["location"] = self.location;
        info["model"] = catalog::selection(&self.config);
        info["tokens"] = self.usage.unwrap_or_else(|| tokens(0, 0));
        if let Some(title) = self.title {
            info["title"] = Value::String(title);
        }
        if let Some(outcome) = self.outcome {
            info["outcome"] = json!(outcome);
        }
        info
    }
}

impl Drop for Chat {
    fn drop(&mut self) {
        if let Some(job) = self.watching.get() {
            job.abort()
        }
    }
}

impl Chat {
    pub fn new(
        api: Client,
        dir: PathBuf,
        output: Output,
        project: &str,
        cfg: &Arc<ConfigSummary>,
        summary: Option<&AppSessionSummary>,
        opened: bool,
    ) -> Self {
        let updated = summary.and_then(|v| v.updated_at_ms).unwrap_or_else(now);
        Self {
            api,
            dir,
            output,
            project: project.into(),
            opened,
            watching: OnceCell::new(),
            writes: Mutex::new(()),
            state: ChatState(Mutex::new(StateSlot::Seed {
                config: cfg.clone(),
                title: summary.and_then(|v| v.preview.as_deref().and_then(chat_title)),
                at: updated,
            })),
        }
    }
    pub async fn ready(self: &Arc<Self>) -> Result<()> {
        self.watching
            .get_or_try_init(|| async {
                if !self.opened {
                    let ready = self.api.resume(&self.dir).await?;
                    ensure!(
                        self.output.location["directory"] == json!(ready.workspace_path),
                        "Core открыл другую папку проекта"
                    );
                }
                let config: ConfigSummary = self.api.scoped(&self.dir, "/config/local").await?;
                self.state.lock().await.config = Arc::new(config);
                let (tx, rx) = oneshot::channel();
                let sender = Arc::downgrade(self);
                let job = tokio::spawn(Self::observe(
                    sender,
                    self.api.clone(),
                    self.dir.clone(),
                    tx,
                ));
                match tokio::time::timeout(Duration::from_secs(85), rx).await {
                    Ok(Ok(())) => Ok(job),
                    _ => {
                        job.abort();
                        bail!("Не получена история сессии")
                    }
                }
            })
            .await?;
        Ok(())
    }

    async fn observe(weak: Weak<Self>, api: Client, dir: PathBuf, ready: oneshot::Sender<()>) {
        let mut ready = Some(ready);
        loop {
            {
                let events = api.events(&dir);
                tokio::pin!(events);
                // Consume each decoded event before polling for EOF or an error.
                while let Some(Ok(message)) = events.next().await {
                    let Some(chat) = weak.upgrade() else { return };
                    if matches!(*message, AppServerEvent::Shutdown) {
                        return;
                    }
                    let snapshot = matches!(*message, AppServerEvent::SessionSnapshot { .. });
                    let advance = {
                        let mut state = chat.state.lock().await;
                        state.apply(&chat.output, *message);
                        std::mem::take(&mut state.advance) && state.next_held().is_some()
                    };
                    if advance {
                        let worker = Arc::downgrade(&chat);
                        tokio::spawn(async move {
                            if let Some(chat) = worker.upgrade() {
                                chat.deliver_one().await;
                            }
                        });
                    }
                    if snapshot && let Some(ready) = ready.take() {
                        let _ = ready.send(());
                    }
                }
            }
            if weak.strong_count() == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    pub async fn model(&self, requested: &Value) -> Result<()> {
        let _write = self.writes.lock().await;
        let cfg = self.state.lock().await.config.clone();
        // Model and effort are separate writes. Publish the last acknowledged
        // summary even if the following write failed.
        let mut confirmed = Cow::Borrowed(cfg.as_ref());
        let result = catalog::select(&self.api, &self.dir, &mut confirmed, requested).await;
        let Cow::Owned(updated) = confirmed else {
            return result;
        };
        let prior = catalog::selection(&cfg);
        let next = catalog::selection(&updated);
        self.state.lock().await.config = Arc::new(updated);
        if next != prior {
            self.output.emit(
                "session.model.selected",
                json!({"model":next,"previous":prior}),
            );
        }
        result
    }

    pub(crate) async fn session_card(&self) -> SessionCard {
        let slot = self.state.0.lock().await;
        let (config, title, created, updated, busy, outcome, usage) = match &*slot {
            StateSlot::Seed { config, title, at } => (config, title, *at, *at, false, None, None),
            StateSlot::Live(state) => (
                &state.config,
                &state.title,
                state.created,
                state.updated,
                state.active.is_some(),
                state.outcome,
                state.live.usage.as_ref(),
            ),
        };
        SessionCard {
            id: self.output.id.clone(),
            project: self.project.clone(),
            location: self.output.location.clone(),
            created,
            updated,
            busy,
            outcome,
            title: title.clone(),
            config: config.clone(),
            usage: usage.cloned(),
        }
    }

    pub async fn info(&self) -> Value {
        self.session_card().await.render()
    }

    pub async fn updated(&self) -> u64 {
        match &*self.state.0.lock().await {
            StateSlot::Seed { at, .. } => *at,
            StateSlot::Live(state) => state.updated,
        }
    }

    pub(crate) fn watching(&self) -> bool {
        self.watching.get().is_some()
    }

    /// Close the gap between the first HEAD read and /event subscription.
    /// Retain only the hint, never a history page or an archive grant.
    pub(crate) async fn archive_hint(&self) -> Option<bytes::Bytes> {
        match &*self.state.0.lock().await {
            StateSlot::Seed { .. } => None,
            StateSlot::Live(state) => state.archive_ready.as_ref().map(|(_, hint)| hint.clone()),
        }
    }

    pub async fn running(&self) -> bool {
        matches!(&*self.state.0.lock().await, StateSlot::Live(state) if state.active.is_some())
    }
    pub async fn requests(&self, kind: &str) -> Vec<Value> {
        match &*self.state.0.lock().await {
            StateSlot::Seed { .. } => Vec::new(),
            StateSlot::Live(state) => state.pending.list(kind),
        }
    }
    async fn page(&self, qs: &str, limit: usize) -> Result<Value> {
        // Snapshot only this window and release the session before HTTP.
        let (scope, window, model, idle, revision, rows) = {
            let mut state = self.state.lock().await;
            let source = &mut state.transcript;
            let cursor = source.cursor.as_ref();
            let base = cursor.map_or(0, |c| c.before);
            let scope = source.cursor_scope;
            let window = history::Window::new_scoped(qs, base + source.rows.len(), limit, scope)?;
            let revision = cursor
                .filter(|_| window.start < base)
                .map(|c| c.revision.clone());
            let rows = source.rows[window.resident(base)].to_vec();
            let idle = source.activity.is_none();
            source.own_page(window.total);
            let model = catalog::selection(&state.config);
            (scope, window, model, idle, revision, rows)
        };
        let rows = if let Some(revision) = revision {
            let archived = window
                .load_older(&self.api, &self.dir, &revision, rows)
                .await;
            // A coordinate change can also invalidate a failed archive read.
            scope.require(self.state.lock().await.transcript.cursor_scope)?;
            archived?
        } else {
            rows
        };
        let page = history::page(
            &self.output.id,
            rows,
            &model,
            window,
            idle,
            &self.output.children,
        );
        scope.require(self.state.lock().await.transcript.cursor_scope)?;
        Ok(page)
    }
    pub async fn export(&self) -> Result<Value> {
        let mut page = self.page("order=asc", usize::MAX).await?;
        let mut export = json!({"data":{"info":self.info().await}});
        export["data"]["messages"] = page["data"].take();
        Ok(export)
    }

    pub async fn route(
        &self,
        method: &str,
        path: &[&str],
        qs: &str,
        input: Value,
    ) -> Result<Option<Value>> {
        let result = match (method, path) {
            ("GET", ["message"]) => {
                let limit = query(qs, "limit")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(100usize)
                    .clamp(1, 200);
                self.page(qs, limit).await?
            }
            ("GET", ["inbox"]) => {
                let state = self.state.lock().await;
                json!({"data":state.submitted.iter().map(|item|&item.inbox).collect::<Vec<_>>()})
            }
            ("POST", ["model"]) => {
                self.model(&input["model"]).await?;
                Value::Null
            }
            ("POST", ["agent"]) if input["agent"] == "proteus" => Value::Null,
            ("POST", ["view"]) => Value::Null,
            ("POST", ["prompt"]) => self.submit(&input, false).await?,
            ("POST", ["command"]) => self.submit(&input, true).await?,
            ("POST", ["interrupt"]) => {
                let target = self.state.lock().await.active.clone();
                if let Some(target_id) = target.as_ref() {
                    self.api
                        .command(
                            &self.dir,
                            &StdioRequest::Cancel {
                                id: None,
                                target_id: target_id.clone(),
                            },
                        )
                        .await?;
                }
                json!({"interrupted":target.is_some()})
            }
            ("DELETE", ["inbox", id]) => {
                self.update_item(id, None).await?;
                Value::Null
            }
            ("PATCH", ["inbox", id]) => {
                self.update_item(
                    id,
                    Some(
                        input["delivery"]
                            .as_str()
                            .context("Не указан способ отправки")?,
                    ),
                )
                .await?;
                Value::Null
            }
            _ => {
                let Some((action, response)) = self
                    .state
                    .lock()
                    .await
                    .pending
                    .route(method, path, &input)?
                else {
                    return Ok(None);
                };
                if let Some(request) = action
                    && let Err(err) = self.api.command(&self.dir, &request).await
                {
                    self.state.lock().await.pending.failed(path);
                    return Err(err);
                }
                response
            }
        };
        Ok(Some(result))
    }
}
