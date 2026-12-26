use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Result;
use serde::Serialize;
use tokio::sync::{Mutex, OwnedMutexGuard, RwLock};

use crate::{
    contracts::{ApprovalTransport, EventEmitter, EventSink, ToolSource, UserInputTransport},
    core::{
        AppConfig, AssemblyPlan, PreparedAssembly, RuntimeRegistry, SessionConfigSnapshot,
        SessionStore, TopologySnapshot,
    },
    domain::{
        AgentOutput, Event, EventContext, ModelRef, PermissionMode, ReasoningConfig, SessionId,
        ThreadId, ToolSpec,
    },
    model_standard::CanonicalMessage,
};

mod admission;
mod builder;
mod checkpoint;
mod commands;
mod conversation;
mod execution;
mod execution_binding;
mod failed_history;
mod history;
mod hooks;
mod images;
mod paths;
mod reload;
mod residency;
mod resume;
mod reviewed_workflow;
mod settings;
mod steering;
mod turn;

pub use builder::AgentRuntimeBuilder;
pub use paths::{config_store_root, event_log_path};

use execution::ExecutionAdmissionSnapshot;
pub(crate) use steering::{
    PreparedUserMessage, QueuedMessagesSnapshot, SteeringQueueReceipt, UserMessageReservation,
    UserMessageReservationAttempt,
};
use steering::{SessionSteering, SteeringRunGuard};

mod terminals;

/// A name read from a menu belongs to the provider that supplied it.
/// Discovery retains the named setter's compatible effort; an explicit
/// picker choice starts from the selected model's own settings.
pub(crate) enum ModelNameScope {
    Direct,
    Discovered(String),
    Picker(String),
}

pub struct AgentRuntime {
    services: RuntimeServices,
    session: Arc<SessionState>,
}

pub(crate) struct ReservedRunCompletion {
    result: Result<AgentOutput>,
    pub(crate) canceled_during_preparation: bool,
    // Drop fields in this order: return drafts before admitting the next send.
    _reservation: Option<SteeringRunGuard>,
    _gate: OwnedMutexGuard<()>,
}

impl ReservedRunCompletion {
    #[cfg(test)]
    pub(crate) fn output(&self) -> Option<&AgentOutput> {
        self.result.as_ref().ok()
    }

    pub(crate) fn error(&self) -> Option<&anyhow::Error> {
        self.result.as_ref().err()
    }

    pub(crate) fn into_result(self) -> Result<AgentOutput> {
        self.result
    }

    pub(crate) fn map_result<T>(self, publish: impl FnOnce(Result<AgentOutput>) -> T) -> T {
        // Moving only the result keeps admission closed through publication.
        publish(self.result)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ModuleEpoch(u64);

impl ModuleEpoch {
    pub fn initial() -> Self {
        Self(0)
    }

    pub fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }

    pub fn as_u64(self) -> u64 {
        self.0
    }
}

#[derive(Clone)]
pub struct RuntimeSnapshot {
    pub epoch: ModuleEpoch,
    pub assembly_plan: AssemblyPlan,
    pub registry: RuntimeRegistry,
    pub config_snapshot: Option<SessionConfigSnapshot>,
}

/// A mode choice may change tools and instructions even when its effective
/// permissions match another choice. Retain its identity with that runtime.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BehaviorSelection {
    pub(crate) selected: Option<String>,
    pub(crate) permission_override: Option<PermissionMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) profile_permission_default: Option<PermissionMode>,
}

#[derive(Clone)]
pub(crate) struct RuntimeExecutionState {
    pub(crate) runtime: Arc<RuntimeSnapshot>,
    pub(crate) permission_mode: PermissionMode,
    pub(crate) model_ref: Option<ModelRef>,
    pub(crate) reasoning: ReasoningConfig,
    pub(crate) behavior: BehaviorSelection,
}

impl RuntimeSnapshot {
    pub fn new(
        epoch: ModuleEpoch,
        assembly: PreparedAssembly,
        config_snapshot: Option<SessionConfigSnapshot>,
    ) -> Self {
        let (assembly_plan, registry) = assembly.into_parts();
        Self {
            epoch,
            assembly_plan,
            registry,
            config_snapshot,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct RuntimeReloadReport {
    pub old_epoch: u64,
    pub new_epoch: u64,
    pub tool_names: Vec<String>,
}

struct RuntimeServices {
    terminals: Arc<terminals::TerminalRegistry>,
    images: images::ImageStore,
    storage: Option<super::StorageService>,
    cwd: PathBuf,
    execution_state: RwLock<RuntimeExecutionState>,
    reload_lock: Mutex<()>,
    events: Arc<EventEmitter>,
    approval: Arc<dyn ApprovalTransport>,
    user_input: Arc<dyn UserInputTransport>,
}

// The outer Arc shares the revision lock with readers and recorders. The
// inner Arc pins the opening rows for a turn until a checkpoint replaces
// them. In-place writers detach only when the opening snapshot is still live.
type ResidentHistory = Arc<Mutex<Arc<Vec<CanonicalMessage>>>>;

struct SessionState {
    session_id: SessionId,
    thread_id: ThreadId,
    run_lock: Arc<Mutex<()>>,
    session_started: Mutex<bool>,
    history: ResidentHistory,
    cold_history_read: Arc<Mutex<()>>,
    // Serialize owned canonical resident copies even after the history mutex
    // is released or the caller disconnects.
    owned_history_read: Arc<Mutex<()>>,
    pages: residency::SessionPages,
    history_resident: Arc<std::sync::atomic::AtomicBool>,
    writer_retirement_pending: std::sync::atomic::AtomicBool,
    history_count: std::sync::atomic::AtomicUsize,
    history_revision: Arc<std::sync::atomic::AtomicU64>,
    history_turn: Arc<Mutex<Option<crate::domain::TurnId>>>,
    model_context: Arc<Mutex<super::model_context::ModelContextState>>,
    // Only sessions without durable storage read their interruption anchors here.
    interrupted_turns: Arc<Mutex<Vec<crate::contracts::WorkflowHistoryInterruption>>>,
    session_store: Option<SessionStore>,
    deferred_resume_validation: Arc<Mutex<bool>>,
    // The writer's immutable display boundary before the first admitted turn.
    initial_display: std::sync::OnceLock<Option<String>>,
    steering: Arc<SessionSteering>,
    // The root execution recorder owns these facts only while the turn runs.
    live_usage: std::sync::Mutex<
        std::sync::Weak<std::sync::Mutex<proteus_session_semantics::UsageProjection>>,
    >,
    visibility: super::projection::Visibility,
}

impl SessionState {
    fn new(
        session_id: SessionId,
        thread_id: ThreadId,
        session_store: Option<SessionStore>,
        mut history: Vec<CanonicalMessage>,
        session_started: bool,
    ) -> Self {
        let pages = residency::SessionPages::default();
        pages.cool(&mut history);
        Self {
            session_id,
            thread_id,
            run_lock: Default::default(),
            session_started: Mutex::new(session_started),
            history_count: std::sync::atomic::AtomicUsize::new(history.len()),
            history_resident: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            writer_retirement_pending: Default::default(),
            history: Arc::new(Mutex::new(Arc::new(history))),
            cold_history_read: Default::default(),
            owned_history_read: Default::default(),
            pages,
            history_revision: Default::default(),
            history_turn: Default::default(),
            model_context: Default::default(),
            interrupted_turns: Default::default(),
            session_store,
            deferred_resume_validation: Default::default(),
            initial_display: Default::default(),
            steering: Arc::new(SessionSteering::default()),
            live_usage: Default::default(),
            visibility: Default::default(),
        }
    }
}

impl AgentRuntime {
    /// Entry-point for composing a runtime from replaceable parts without
    /// accumulating constructor overloads. Start with
    /// `AgentRuntime::builder(config, cwd)` and chain `.with_*` methods.
    pub fn builder(config: AppConfig, cwd: PathBuf) -> AgentRuntimeBuilder {
        AgentRuntimeBuilder::new(config, cwd)
    }

    pub(crate) fn approval_available(&self) -> bool {
        self.services.approval.can_request_approval()
    }

    pub fn new(config: AppConfig, cwd: PathBuf) -> Result<Self> {
        let config_path = AppConfig::default_user_config_path();
        Self::builder(config, cwd)
            .with_config_path(config_path.as_deref())
            .build()
    }

    pub fn new_with_config_path(
        config: AppConfig,
        cwd: PathBuf,
        config_path: Option<&std::path::Path>,
    ) -> Result<Self> {
        Self::builder(config, cwd)
            .with_config_path(config_path)
            .build()
    }

    pub fn new_with_config_path_and_approval_transport(
        config: AppConfig,
        cwd: PathBuf,
        config_path: Option<&std::path::Path>,
        approval: Arc<dyn ApprovalTransport>,
    ) -> Result<Self> {
        Self::builder(config, cwd)
            .with_config_path(config_path)
            .with_approval(approval)
            .build()
    }

    pub fn with_event_sink(
        config: AppConfig,
        cwd: PathBuf,
        event_sink: Arc<dyn EventSink>,
    ) -> Result<Self> {
        Self::builder(config, cwd)
            .with_event_sink(event_sink)
            .build()
    }

    pub fn with_event_sink_and_approval_transport(
        config: AppConfig,
        cwd: PathBuf,
        event_sink: Arc<dyn EventSink>,
        approval: Arc<dyn ApprovalTransport>,
    ) -> Result<Self> {
        Self::builder(config, cwd)
            .with_event_sink(event_sink)
            .with_approval(approval)
            .build()
    }

    pub async fn set_permission_mode(&self, mode: PermissionMode) {
        let _guard = self.services.reload_lock.lock().await;
        self.services.execution_state.write().await.permission_mode = mode;
    }

    pub async fn permission_mode(&self) -> PermissionMode {
        self.services.execution_state.read().await.permission_mode
    }

    pub async fn tool_entries(&self) -> Vec<(ToolSource, ToolSpec)> {
        self.snapshot().await.registry.tools.entries()
    }

    pub async fn module_epoch(&self) -> ModuleEpoch {
        self.services.execution_state.read().await.runtime.epoch
    }

    pub async fn assembly_plan(&self) -> AssemblyPlan {
        self.services
            .execution_state
            .read()
            .await
            .runtime
            .assembly_plan
            .clone()
    }

    pub async fn assembly_observation(
        &self,
    ) -> (ModuleEpoch, AssemblyPlan, Vec<(ToolSource, ToolSpec)>) {
        let state = self.services.execution_state.read().await;
        (
            state.runtime.epoch,
            state.runtime.assembly_plan.clone(),
            state.runtime.registry.tools.entries(),
        )
    }

    pub(crate) async fn topology_snapshot(&self) -> TopologySnapshot {
        // Capture settings and registry at the same publication boundary.
        // Project after dropping the state lock; the immutable snapshot stays alive.
        let (runtime, permission_mode, model_ref) = {
            let state = self.services.execution_state.read().await;
            (
                state.runtime.clone(),
                state.permission_mode,
                state.model_ref.clone(),
            )
        };
        super::topology::build_snapshot(
            &runtime.assembly_plan,
            super::topology::ToolRows::Live(&runtime.registry.tools),
            runtime.epoch,
            permission_mode,
            model_ref,
            Vec::new(),
        )
    }

    pub(crate) async fn snapshot(&self) -> Arc<RuntimeSnapshot> {
        self.services.execution_state.read().await.runtime.clone()
    }

    // Some transport tests deliberately inject invalid or stale editor
    // input without executing a real (and correctly rejected) reload.
    #[cfg(test)]
    pub(crate) async fn edit_authored_for_test(&self, edit: impl FnOnce(&mut AppConfig)) {
        let mut state = self.services.execution_state.write().await;
        let plan = &mut Arc::make_mut(&mut state.runtime).assembly_plan;
        let mut input = Arc::clone(plan.authored_config());
        edit(Arc::make_mut(&mut input));
        plan.bind_authored_config(&input);
    }

    pub async fn start_session(&self) -> Result<()> {
        // Opening an event stream is not execution admission. Snapshot only
        // the model carried by SessionStarted, before acquiring the start gate.
        let model = self.model_ref().await;
        self.ensure_session_started_with_model(move || model).await
    }

    async fn ensure_session_started_with_model(
        &self,
        model: impl FnOnce() -> Option<ModelRef>,
    ) -> Result<()> {
        let mut started = self.session.session_started.lock().await;
        if *started {
            return Ok(());
        }

        self.services
            .events
            .emit(
                EventContext::new(self.session.session_id, self.session.thread_id, None),
                Event::SessionStarted {
                    session_id: self.session.session_id,
                    cwd: self.services.cwd.clone(),
                    model: model(),
                    session_dir: self.session_dir().map(|path| path.to_path_buf()),
                },
            )
            .await?;
        *started = true;
        Ok(())
    }

    async fn persist_config_snapshot_for_session(&self, snapshot: Option<&SessionConfigSnapshot>) {
        let (Some(session_store), Some(snapshot)) = (self.session.session_store.as_ref(), snapshot)
        else {
            return;
        };
        // TurnOpened already owns this turn's exact snapshot. Rewriting
        // identical inspection metadata only creates another durable CAS receipt.
        let result: Result<()> = async {
            let key = crate::core::CONFIG_SNAPSHOT_FILE;
            let value = serde_json::to_value(snapshot)?;
            let previous = session_store.read_metadata_document(key).await?;
            if previous.as_ref().is_some_and(|doc| doc.value == value) {
                return Ok(());
            }
            session_store
                .compare_exchange_metadata(
                    key.to_owned(),
                    previous.map(|doc| doc.etag),
                    Some(value),
                )
                .await?;
            Ok(())
        }
        .await;
        if let Err(error) = result {
            eprintln!("warning: failed to persist session config snapshot: {error:#}");
        }
    }

    pub async fn clear_history(&self) -> Result<()> {
        let guard = self.session.run_lock.clone().lock_owned().await;
        self.validate_cached_resume().await?;
        let session = self.session.clone();
        // The admitted worker owns durable mutation, reconciliation and unloading.
        tokio::spawn(async move {
            let _run_guard = guard;
            let result = async {
                if let Some(store) = &session.session_store {
                    if let Err(error) = store.clear_history(session.thread_id).await {
                        let recovery_store = store.clone();
                        let state = tokio::task::spawn_blocking(move || {
                            crate::core::session_journal::ValidatedJournalRead::open(
                                recovery_store,
                            ).map(|read| read.into_resume_state())
                        }).await.map_err(|recovery| {
                            anyhow::anyhow!("{error:#}; additionally failed to recover history after clear: {recovery:#}")
                        })?.map_err(|recovery| {
                            anyhow::anyhow!("{error:#}; additionally failed to recover history after clear: {recovery:#}")
                        })?;
                        session.install_clear_recovery(state).await?;
                        return Err(error);
                    }
                }
                session.steering.abort().await;
                session.clear_live_conversation().await;
                session.pages.rotate();
                session.interrupted_turns.lock().await.clear();
                Ok(())
            }.await;
            session.release_history().await;
            result
        }).await.map_err(|error| anyhow::anyhow!("clear history task failed: {error}"))?
    }

    pub(crate) fn excluded_context(&self) -> Arc<super::projection::Excluded> {
        self.session.visibility.snapshot()
    }

    pub async fn history_len(&self) -> usize {
        use std::sync::atomic::Ordering::SeqCst;

        let resident = || self.session.history_resident.load(SeqCst);
        if resident() {
            let history = self.session.history.lock().await;
            // History may have been released while we waited for the lock.
            if resident() {
                return history.len();
            }
        }
        // The cold count is already available; do not wait for a concurrent
        // complete snapshot to finish reading storage.
        self.session.history_count.load(SeqCst)
    }

    pub async fn history(&self) -> Result<Vec<CanonicalMessage>> {
        let admission = match conversation::owned_history_read(
            &self.session.history,
            &self.session.history_resident,
            &self.session.cold_history_read,
            &self.session.owned_history_read,
        )
        .await
        {
            conversation::OwnedHistoryRead::Resident(history, _owned_read) => {
                return Ok(history.to_vec());
            }
            conversation::OwnedHistoryRead::Cold(admission) => admission,
        };
        conversation::read_pinned_conversation(self.session.session_store.clone(), admission)
            .await
            .map(|snapshot| snapshot.messages)
    }

    pub fn session_storage(&self) -> Option<super::StorageService> {
        self.services.storage.clone()
    }

    pub(crate) fn session_store(&self) -> Option<&SessionStore> {
        self.session.session_store.as_ref()
    }

    pub(crate) fn subscribe_queued_user_messages(
        &self,
    ) -> tokio::sync::watch::Receiver<QueuedMessagesSnapshot> {
        self.session.steering.subscribe_queue()
    }

    #[cfg(test)]
    pub(crate) async fn queued_user_messages(&self) -> Vec<(crate::domain::MessageId, String)> {
        self.session.steering.queued_messages().await
    }

    pub fn session_id(&self) -> crate::domain::SessionId {
        self.session.session_id
    }

    pub async fn usage_snapshot(&self) -> Result<Option<crate::domain::SessionUsageSnapshot>> {
        match &self.session.session_store {
            Some(store) => store.usage_snapshot().await.map(Some),
            None => Ok(None),
        }
    }

    pub fn session_dir(&self) -> Option<&std::path::Path> {
        self.session
            .session_store
            .as_ref()
            .map(|store| store.session_dir())
    }

    pub fn cwd(&self) -> &Path {
        &self.services.cwd
    }
}

impl SessionState {
    async fn install_clear_recovery(
        &self,
        state: crate::contracts::StorageResumeState,
    ) -> Result<()> {
        use std::sync::atomic::Ordering::SeqCst;

        let context = super::model_context::ModelContextState::from_snapshot(
            state.conversation.model_context,
        );
        // Recovery and resume publish rows, context and turn identity together.
        // Do not expose an intermediate recovery while the reader gate waits.
        let mut history = self.history.lock().await;
        let mut model_context = self.model_context.lock().await;
        let mut history_turn = self.history_turn.lock().await;
        history::refresh_committed_history(
            Arc::make_mut(&mut *history),
            state.conversation.messages,
        )?;
        let retired_context = std::mem::replace(&mut *model_context, context);
        *history_turn = state.last_history_turn;
        self.history_revision
            .store(state.conversation.revision.history_revision, SeqCst);
        drop(history_turn);
        drop(model_context);
        drop(history);
        drop(retired_context);
        Ok(())
    }

    async fn clear_live_conversation(&self) {
        use std::sync::atomic::Ordering::SeqCst;

        let mut history = self.history.lock().await;
        let mut context = self.model_context.lock().await;
        let mut turn = self.history_turn.lock().await;
        self.visibility.publish(None, &[]);
        let retired_history = std::mem::take(&mut *history);
        let retired_context = std::mem::take(&mut *context);
        *turn = None;
        // An in-memory clear is also a new conversation revision.
        if self.session_store.is_none() {
            self.history_revision.fetch_add(1, SeqCst);
        }
        drop(turn);
        drop(context);
        drop(history);
        drop(retired_history);
        drop(retired_context);
    }
}

#[cfg(test)]
mod tests;

pub(crate) use turn::turn_settlement_status;
