//! Pure UI state. Keys produce typed actions. Network completions and stream
//! events return through separate paths so approvals and stop stay responsive
//! while a turn's POST is in flight.
use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use proteus_contracts::app_protocol::{
    AppExecutionState, AppQueuedUserMessage, AppRunStatus, AppServerEvent, AppSessionSummary,
    AppTranscriptCursor, AppTranscriptPage, StdioRequest, commands::UserCommand,
    config::ConfigSummary, settings::SessionSettingUpdate,
};

use crate::{
    commands::Local,
    picker::{Choice, Picker},
    prompt::Prompt,
    queue::{Change, QueueEditor},
    text::Editor,
    transcript::Transcript,
};

pub(crate) struct Opened {
    pub dir: PathBuf,
    pub config: ConfigSummary,
}

#[derive(Clone, Copy)]
pub(crate) enum Catalog {
    Models,
    Effort,
}

pub(crate) enum Action {
    Submit {
        run_id: String,
        text: String,
        command: bool,
    },
    Cancel(String),
    Queue(Change),
    Respond(StdioRequest),
    Commands,
    Sessions,
    Catalog(Catalog),
    Setting(SessionSettingUpdate),
    Resume(PathBuf),
    New,
    Older(AppTranscriptCursor),
}

pub(crate) enum Reply {
    Sent,
    Canceled,
    QueueUpdated,
    Responded,
    Display(String, ConfigSummary),
    Commands(Vec<UserCommand>),
    Sessions(Vec<AppSessionSummary>),
    Catalog(Catalog, ConfigSummary),
    Configured(ConfigSummary),
    Opened(Opened),
    Older(AppTranscriptCursor, AppTranscriptPage),
}

pub(crate) enum Ticket {
    Request,
    Commands,
    Cancel,
    Queue,
    Response(String),
}

pub(crate) enum Panel {
    Text { title: &'static str, text: String },
    Picker(Picker),
    Tool { list: Picker, call_id: String },
    Queue(QueueEditor),
}

#[derive(Default)]
pub(crate) struct Composer {
    pub draft: Editor,
    history: VecDeque<String>,
    recall: Option<(usize, String)>,
}

impl Composer {
    fn record(&mut self, text: &str) {
        self.recall = None;
        if self.history.back().is_none_or(|previous| previous != text) {
            if self.history.len() == 64 {
                self.history.pop_front();
            }
            self.history.push_back(text.to_owned());
        }
    }

    fn arrow(&mut self, up: bool, width: usize) {
        if self.recall.is_none() && self.draft.vertical(up, width) {
            return;
        }
        let count = self.history.len();
        if count == 0 {
            return;
        }
        let (index, saved) = self
            .recall
            .take()
            .unwrap_or_else(|| (count, self.draft.take()));
        let next = if up {
            index.saturating_sub(1)
        } else {
            index + 1
        };
        if let Some(text) = self.history.get(next) {
            self.recall = Some((next, saved));
            self.draft.replace(text.clone());
        } else {
            self.draft.replace(saved);
        }
    }
}

pub(crate) struct Ui {
    pub dir: PathBuf,
    pub config: ConfigSummary,
    pub chat: Transcript,
    pub composer: Composer,
    saved: HashMap<PathBuf, Composer>,
    pub panel: Option<Panel>,
    pub suggestions: Option<Picker>,
    pub loading_commands: bool,
    pub prompt: Option<Prompt>,
    pub queued: Vec<AppQueuedUserMessage>,
    pub queue_busy: bool,
    pub scroll: usize,
    pub at_top: bool,
    pub panel_scroll: usize,
    pub expanded: bool,
    pub turn_tick: Option<usize>,
    pub notice: Option<String>,
    pub connected: bool,
    pub quit: bool,
    pub execution: AppExecutionState,
    pub busy: Option<&'static str>,
    pub replying: Option<String>,
    pub canceling: bool,
    submitted: Option<String>,
    output: Option<String>,
    pub size: (u16, u16),
    pub editor_width: usize,
}

impl Ui {
    pub fn new(opened: Opened) -> Self {
        Self {
            dir: opened.dir,
            config: opened.config,
            chat: Transcript::default(),
            composer: Composer::default(),
            saved: HashMap::new(),
            panel: None,
            suggestions: None,
            loading_commands: false,
            prompt: None,
            queued: vec![],
            queue_busy: false,
            scroll: 0,
            at_top: true,
            panel_scroll: 0,
            expanded: false,
            turn_tick: None,
            notice: None,
            connected: false,
            quit: false,
            execution: AppExecutionState::default(),
            busy: None,
            replying: None,
            canceling: false,
            submitted: None,
            output: None,
            size: (80, 24),
            editor_width: 74,
        }
    }

    pub fn active(&self) -> bool {
        self.submitted.is_some() || self.execution.active.is_some()
    }

    pub fn stopping(&self) -> bool {
        self.canceling
            || self
                .execution
                .active
                .as_ref()
                .is_some_and(|run| run.status == AppRunStatus::CancelRequested)
    }

    fn cancel(&mut self) -> Option<Action> {
        if self.stopping() {
            return None;
        }
        self.execution
            .active
            .as_ref()
            .map(|run| &run.run_id)
            .or(self.submitted.as_ref())
            .cloned()
            .map(Action::Cancel)
    }

    fn can_request(&mut self) -> bool {
        if !self.connected {
            self.notice = Some("Жду снимок сессии от Core".into());
        } else if self.busy.is_some() || self.active() || self.queue_busy {
            self.notice = Some("Завершите текущий запрос. Черновик сохранён".into());
        } else {
            return true;
        }
        false
    }

    pub fn begin(&mut self, action: &Action) -> Ticket {
        // Listing commands is a read, independent of any outstanding turn.
        // It cannot retire a submission or replace the active editor.
        if matches!(action, Action::Commands) {
            self.loading_commands = true;
            return Ticket::Commands;
        }
        self.notice = None;
        self.busy = Some(match action {
            Action::Submit { run_id, .. } => {
                self.submitted = Some(run_id.clone());
                self.turn_tick = None;
                self.scroll = 0;
                "Выполнение"
            }
            Action::Queue(_) => {
                self.queue_busy = true;
                return Ticket::Queue;
            }
            Action::Cancel(_) => {
                self.canceling = true;
                return Ticket::Cancel;
            }
            Action::Respond(_) => {
                let id = self.prompt.as_ref().expect("active prompt").id().to_owned();
                self.replying = Some(id.clone());
                return Ticket::Response(id);
            }
            Action::Commands => unreachable!(),
            Action::Sessions => "История",
            Action::Catalog(_) => "Каталог моделей",
            Action::Setting(_) => "Настройки",
            Action::Resume(_) | Action::New => "Открываю чат",
            Action::Older(_) => "Загружаю историю",
        });
        Ticket::Request
    }

    /// True requests a new subscription. No connection or request objects
    /// are stored in the view model.
    pub fn finish(&mut self, ticket: Ticket, result: Result<Reply, String>) -> bool {
        match ticket {
            Ticket::Commands => self.loading_commands = false,
            Ticket::Request => {
                self.busy = None;
                self.submitted = None;
            }
            Ticket::Cancel => self.canceling = false,
            Ticket::Queue => self.queue_busy = false,
            Ticket::Response(id) => {
                if self.replying.as_ref() != Some(&id) {
                    return false;
                }
                if result.is_err() {
                    self.replying = None;
                }
                // On success the next pending snapshot retires this form.
            }
        }
        match result {
            Err(error) => self.notice = Some(error),
            Ok(Reply::Sent | Reply::Responded | Reply::Canceled) => {}
            Ok(Reply::QueueUpdated) => {
                if matches!(self.panel, Some(Panel::Queue(_))) {
                    self.panel = None;
                }
                // Only the pending watch can add, change or remove actual rows.
            }
            Ok(Reply::Display(text, config)) => {
                self.config = config;
                self.details("Ответ Core", text);
            }
            Ok(Reply::Sessions(sessions)) => {
                let picker = Picker::sessions(sessions, &self.dir, |dir| {
                    let editor = if dir == self.dir {
                        Some(&self.composer)
                    } else {
                        self.saved.get(dir)
                    };
                    editor.is_some_and(|e| !e.draft.text.trim().is_empty())
                });
                self.picker(picker);
            }
            Ok(Reply::Commands(commands)) => {
                if let Some(Panel::Picker(picker)) = &mut self.panel
                    && picker.palette
                {
                    picker.add_catalog(commands);
                } else if let Some(picker) = &mut self.suggestions {
                    picker.add_catalog(commands);
                }
            }
            Ok(Reply::Catalog(kind, config)) => {
                self.config = config;
                let picker = match kind {
                    Catalog::Models => Some(Picker::models(&self.config)),
                    Catalog::Effort => Picker::effort(&self.config),
                };
                if let Some(picker) = picker.filter(|p| !p.items.is_empty()) {
                    self.picker(picker);
                } else if let Some(error) = &self.config.model_catalog_error {
                    self.details("Каталог недоступен", error.clone());
                } else {
                    self.notice = Some(
                        match kind {
                            Catalog::Models => "Нет доступных моделей",
                            Catalog::Effort => "Для этой модели нет выбора уровня рассуждения",
                        }
                        .into(),
                    );
                }
            }
            Ok(Reply::Configured(config)) => self.config = config,
            Ok(Reply::Older(cursor, page)) => {
                // Scroll only once the new rows exist. A redraw while the
                // request is in flight would clamp this to the old maximum.
                if self.at_top && self.chat.cursor.as_ref() == Some(&cursor) {
                    self.scroll = self.scroll.saturating_add(self.page_size());
                }
                self.chat.prepend(&cursor, page);
            }
            Ok(Reply::Opened(opened)) => {
                let mut saved = std::mem::take(&mut self.saved);
                saved.insert(self.dir.clone(), std::mem::take(&mut self.composer));
                let mut next = Ui::new(opened);
                next.composer = saved.remove(&next.dir).unwrap_or_default();
                next.saved = saved;
                next.expanded = self.expanded;
                next.size = self.size;
                *self = next;
                return true;
            }
        }
        false
    }

    pub fn disconnected(&mut self, error: String) {
        self.connected = false;
        // Don't route keystrokes from an interrupted question into the chat.
        // A replacement pending snapshot decides which form is still live.
        if let Some(Prompt::Approval { allow, .. }) = &mut self.prompt {
            *allow = false;
        }
        self.notice = Some(error);
    }

    pub fn event(&mut self, event: AppServerEvent) {
        use AppServerEvent::*;
        match event {
            SessionSnapshot { snapshot } => {
                if !self.connected {
                    self.notice = None;
                }
                self.connected = true;
                let mut snapshot = *snapshot;
                self.update_execution(std::mem::take(&mut snapshot.execution));
                self.chat.replace(snapshot);
                // A workflow may return a result without adding an assistant
                // message. Keep it available without duplicating chat items.
                if self.execution.active.is_none()
                    && let Some(text) = self.output.take()
                    && !self.chat.has_answer()
                    && !text.trim().is_empty()
                {
                    self.details("Результат", text);
                }
            }
            TurnOutput { output } => self.output = Some(output.text),
            UserMessageSubmitted { text, images } if self.connected => self.chat.user(text, images),
            Runtime { envelope } if self.connected => self.chat.apply(*envelope),
            ExecutionUpdated { execution } => self.update_execution(execution),
            PendingRequestsUpdated { mut snapshot } => {
                self.queued = std::mem::take(&mut snapshot.queued_user_messages);
                let old = self.prompt.as_ref().map(|p| p.id().to_owned());
                Prompt::update(&mut self.prompt, *snapshot);
                if self.prompt.as_ref().map(Prompt::id) != old.as_deref() {
                    self.panel_scroll = if matches!(self.prompt, Some(Prompt::Input(_))) {
                        usize::MAX
                    } else {
                        0
                    };
                    self.replying = None;
                }
            }
            Error { message }
            | ProfileReloadStatus {
                error: Some(message),
            } => self.notice = Some(message),
            EventStreamLagged { .. } => self.disconnected("Восстанавливаю историю…".into()),
            Shutdown => self.quit = true,
            // Pending has its own complete watch. The request and resolution
            // events may arrive after a newer watch state, so never replay them.
            _ => {}
        }
    }

    fn update_execution(&mut self, execution: AppExecutionState) {
        if let Some(last) = &execution.last
            && execution.active.is_none()
            && self.execution.last.as_ref().map(|r| &r.run_id) != Some(&last.run_id)
        {
            self.notice = match last.status {
                AppRunStatus::Canceled => Some("Ход остановлен".into()),
                AppRunStatus::Timeout => Some("Время ожидания истекло".into()),
                AppRunStatus::Error => last.error.clone(),
                _ => self.notice.take(),
            };
        }
        self.execution = execution;
    }

    fn picker(&mut self, picker: Picker) {
        self.panel_scroll = 0;
        self.panel = Some(Panel::Picker(picker));
    }

    fn details(&mut self, title: &'static str, text: String) {
        self.panel_scroll = 0;
        self.panel = Some(Panel::Text { title, text });
    }

    fn local(&mut self, action: Local) -> Option<Action> {
        if action.idle_only() && !self.can_request() {
            return None;
        }
        match action {
            Local::New => return Some(Action::New),
            Local::Sessions => return Some(Action::Sessions),
            Local::Models => return Some(Action::Catalog(Catalog::Models)),
            Local::Effort => return Some(Action::Catalog(Catalog::Effort)),
            Local::Settings => self.picker(Picker::settings(&self.config)),
            Local::Help => self.details("Справка", HELP.into()),
            Local::Info => {
                let text = self
                    .notice
                    .clone()
                    .unwrap_or_else(|| self.config.display_text.clone());
                self.details("Подробности", text);
            }
            Local::Tools => self.picker(Picker::tools(&self.chat.rows)),
            Local::Expand => self.expanded = !self.expanded,
            Local::Queue if !self.queue_busy => {
                if let Some(item) = self.queued.first() {
                    self.notice = None;
                    self.panel = Some(Panel::Queue(QueueEditor::new(item)));
                } else {
                    self.notice = Some("Очередь пуста".into());
                }
            }
            Local::Queue => {}
        }
        None
    }

    fn choose(&mut self, choice: Choice) -> Option<Action> {
        match choice {
            Choice::Local(action) => {
                if action.idle_only() && !self.can_request() {
                    return None;
                }
                if self.slash_prefix().is_some() {
                    self.composer.draft.take();
                }
                return self.local(action);
            }
            // A command from the list is always staged for review. Preserve
            // an existing argument or an ordinary draft, including newlines.
            Choice::Command(name) => {
                let draft = &mut self.composer.draft;
                let text = draft.take();
                let args = if text.starts_with('/') && !text.starts_with("//") {
                    text.split_once(char::is_whitespace)
                        .map_or("", |(_, tail)| tail)
                } else {
                    &text
                };
                draft.replace(format!("/{name} {args}"));
            }
            Choice::Tool(_) => unreachable!("handled in the tool list"),
            _ if !self.can_request() => {}
            Choice::Session(dir) if dir != self.dir => return Some(Action::Resume(dir)),
            Choice::Session(_) => {}
            Choice::Setting(setting) => return Some(Action::Setting(setting)),
            Choice::Options(setting) if setting.id == "model" => return self.local(Local::Models),
            Choice::Options(setting) if setting.id == "reasoning_effort" => {
                return self.local(Local::Effort);
            }
            Choice::Options(setting) => self.picker(Picker::choices(setting)),
        }
        None
    }

    fn slash_prefix(&self) -> Option<&str> {
        self.composer
            .draft
            .text
            .strip_prefix('/')
            .filter(|s| !s.starts_with('/') && !s.contains(char::is_whitespace))
    }

    fn palette(&mut self) -> Option<Action> {
        let active = self.active() || self.busy.is_some() || !self.connected;
        let mut picker = Picker::commands(false, active, self.expanded);
        if let Some(prefix) = self.slash_prefix() {
            picker.filter.replace(prefix.to_owned());
            picker.refresh();
        }
        self.suggestions = None;
        self.picker(picker);
        (!active && !self.loading_commands).then_some(Action::Commands)
    }

    fn suggest(&mut self) -> Option<Action> {
        let Some(prefix) = self
            .slash_prefix()
            .filter(|_| self.connected && self.busy.is_none() && !self.active())
        else {
            self.suggestions = None;
            return None;
        };
        let prefix = prefix.to_owned();
        let fresh = self.suggestions.is_none();
        let picker = self
            .suggestions
            .get_or_insert_with(|| Picker::commands(true, false, self.expanded));
        if picker.filter.text != prefix {
            picker.filter.replace(prefix);
            picker.refresh();
        }
        (fresh && !self.loading_commands).then_some(Action::Commands)
    }

    fn submit(&mut self) -> Option<Action> {
        let text = self.composer.draft.text.trim();
        if text.is_empty() {
            return None;
        }
        if matches!(text, "/quit" | "/exit") {
            self.quit = true;
            return None;
        }
        if text != "/help" && !self.can_request() {
            return None;
        }
        let text = self.composer.draft.text.trim();
        if let Some(picker) = self.suggestions.take()
            && let Some(item) = picker.current()
            && (picker.moved || (text != "/" && item.title != text && item.title.starts_with(text)))
        {
            return self.choose(picker.take()?);
        }
        let text = self.composer.draft.take();
        let input = text.trim();
        self.composer.record(&text);
        if matches!(input, "/" | "/commands") {
            return self.palette();
        }
        if let Some(action) = Local::parse(input) {
            return self.local(action);
        }
        let command = input.starts_with('/') && !input.starts_with("//");
        let text = if command {
            input.into()
        } else if let Some(literal) = input.strip_prefix("//") {
            format!("/{literal}")
        } else {
            text
        };
        Some(Action::Submit {
            run_id: uuid::Uuid::new_v4().to_string(),
            text,
            command,
        })
    }

    fn enqueue(&mut self) -> Option<Action> {
        if self.queue_busy || self.composer.draft.text.trim().is_empty() {
            return None;
        }
        if !self.connected
            || self.canceling
            || !self
                .execution
                .active
                .as_ref()
                .is_some_and(|run| run.status == AppRunStatus::Running)
        {
            self.notice = Some("Нет активного хода. Enter отправит сообщение".into());
            return None;
        }
        if self.composer.draft.text.trim_start().starts_with('/') {
            self.notice = Some("В очередь можно добавить обычный текст".into());
            return None;
        }
        let text = self.composer.draft.take();
        self.composer.record(&text);
        Some(Action::Queue(Change::Add(text)))
    }

    pub fn paste(&mut self, text: &str) {
        if let Some(prompt) = &mut self.prompt {
            if self.replying.is_none() {
                prompt.paste(text);
                if matches!(prompt, Prompt::Input(_)) {
                    self.panel_scroll = usize::MAX;
                }
            }
        } else if let Some(Panel::Picker(picker)) = &mut self.panel {
            picker.filter.paste(text);
            picker.refresh();
        } else if let Some(Panel::Queue(panel)) = &mut self.panel {
            if !self.queue_busy && !panel.confirming {
                panel.draft.paste(text);
            }
        } else if self.panel.is_none() {
            self.composer.recall = None;
            self.suggestions = None;
            self.composer.draft.paste(text);
        }
    }

    pub fn too_small(&self) -> bool {
        self.size.0 < 22 || self.size.1 < 7
    }

    fn page_size(&self) -> usize {
        usize::from(self.size.1.saturating_sub(8)).max(1)
    }

    pub fn key(&mut self, key: KeyEvent) -> Option<Action> {
        use KeyCode::*;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.kind == KeyEventKind::Repeat && (ctrl || matches!(key.code, Enter | Esc)) {
            return None;
        }
        let page = self.page_size();
        if ctrl && key.code == Char('q') {
            self.quit = true;
            return None;
        }
        if ctrl && key.code == Char('c') && self.active() {
            return self.cancel();
        }
        if self.too_small() {
            return None;
        }
        if let Some(prompt) = &mut self.prompt {
            if !self.connected || self.replying.is_some() {
                return None;
            }
            match key.code {
                PageUp => self.panel_scroll = self.panel_scroll.saturating_sub(page),
                PageDown => self.panel_scroll = self.panel_scroll.saturating_add(page),
                _ => {
                    if matches!(prompt, Prompt::Input(_)) {
                        self.panel_scroll = usize::MAX;
                    }
                    return prompt.key(key).map(Action::Respond);
                }
            }
            return None;
        }
        let idle = !self.active() && self.busy.is_none();
        if let Some(panel) = &mut self.panel {
            if key.code == Esc || (ctrl && key.code == Char('c')) {
                self.panel = match self.panel.take() {
                    Some(Panel::Tool { list, .. }) => Some(Panel::Picker(list)),
                    _ => None,
                };
                return None;
            }
            match panel {
                Panel::Queue(panel) => {
                    if !self.connected || self.queue_busy {
                        return None;
                    }
                    self.notice = None;
                    match panel.key(
                        key,
                        &self.queued,
                        idle,
                        usize::from(self.size.0.min(96) - 4),
                    ) {
                        Ok(change) => return change.map(Action::Queue),
                        Err(error) => self.notice = Some(error.into()),
                    }
                }
                Panel::Picker(picker) if key.code == Enter && picker.current().is_none() => {}
                Panel::Picker(_) if key.code == Enter => {
                    if let Some(Panel::Picker(picker)) = self.panel.take() {
                        if let Some(Choice::Tool(call_id)) =
                            picker.current().map(|item| &item.choice)
                        {
                            self.panel_scroll = 0;
                            self.panel = Some(Panel::Tool {
                                call_id: call_id.clone(),
                                list: picker,
                            });
                        } else if let Some(choice) = picker.take() {
                            return self.choose(choice);
                        }
                    }
                }
                Panel::Picker(picker) => picker.key(key),
                Panel::Text { .. } | Panel::Tool { .. } => match key.code {
                    Up => self.panel_scroll = self.panel_scroll.saturating_sub(1),
                    Down => self.panel_scroll = self.panel_scroll.saturating_add(1),
                    PageUp => self.panel_scroll = self.panel_scroll.saturating_sub(page),
                    PageDown => self.panel_scroll = self.panel_scroll.saturating_add(page),
                    Home => self.panel_scroll = 0,
                    End => self.panel_scroll = usize::MAX,
                    F(1) | Enter => self.panel = None,
                    _ => {}
                },
            }
            return None;
        }

        if let Some(action) = Local::key(key) {
            self.suggestions = None;
            return self.local(action);
        }
        match key.code {
            Char('s') if ctrl => return self.enqueue(),
            Char('c') if ctrl && self.composer.draft.text.is_empty() => self.quit = true,
            Char('c') if ctrl => {
                self.suggestions = None;
                self.composer.draft.take();
                self.composer.recall = None;
            }
            Char('d') if ctrl && self.composer.draft.text.is_empty() && !self.active() => {
                self.quit = true
            }
            Char('p') if ctrl => return self.palette(),
            Tab if self.composer.draft.text.starts_with('/') => return self.palette(),
            Esc if self.suggestions.is_some() => self.suggestions = None,
            Esc if self.active() => return self.cancel(),
            Esc => {
                self.notice = None;
                self.scroll = 0;
            }
            PageUp => {
                if self.at_top
                    && self.busy.is_none()
                    && self.connected
                    && let Some(cursor) = &self.chat.cursor
                    && cursor.before > 0
                {
                    return Some(Action::Older(cursor.clone()));
                }
                self.scroll = self.scroll.saturating_add(page);
            }
            PageDown => {
                self.at_top = false;
                self.scroll = self.scroll.saturating_sub(page);
            }
            End if ctrl => {
                self.at_top = false;
                self.scroll = 0;
            }
            Home if ctrl => self.scroll = usize::MAX,
            Up | Down => {
                if let Some(picker) = &mut self.suggestions
                    && picker.current().is_some()
                {
                    picker.key(key);
                } else {
                    self.suggestions = None;
                    self.composer.arrow(key.code == Up, self.editor_width);
                }
            }
            Enter
                if !key
                    .modifiers
                    .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
            {
                return self.submit();
            }
            _ => {
                self.composer.recall = None;
                if self.composer.draft.key(key) {
                    return self.suggest();
                }
            }
        }
        None
    }
}

const HELP: &str = "\
Enter          Отправить сообщение
Alt+Enter      Новая строка
↑ ↓            Строки и история ввода
Ctrl+A / E     Начало и конец строки
Ctrl+W         Удалить слово слева
Ctrl+U / K     Удалить до начала / конца
PgUp / PgDn    Листать чат, загрузить ранее
Ctrl+Home/End  К началу / концу
Ctrl+S         Уточнить задачу во время хода
Ctrl+Y         Очередь и остановленные черновики
F2             Найти вызов инструмента и его результат
Ctrl+T         Детали всех инструментов и рассуждений
Ctrl+G         Подробности ошибки или профиля
Ctrl+C         Остановить ход, очистить ввод или выйти
Ctrl+Q         Выйти

Ctrl+N         /new       Новый чат
Ctrl+O         /sessions  Чаты проекта
Ctrl+L         /model     Выбор модели
Ctrl+R         Уровень рассуждения модели
Ctrl+P         /commands  Поиск команд и клавиш
/              Подсказки, ↑ ↓ выбор, Tab весь список
/settings      Параметры сессии
//путь         Отправить текст с начальным /
/quit          Выйти

Разрешения действуют один раз. Стрелками выберите ответ и нажмите Enter.
Для нескольких вариантов нажмите Пробел. Shift+Tab возвращает предыдущий вопрос.
Esc закрывает меню, отклоняет запрос или останавливает текущий ход.";
