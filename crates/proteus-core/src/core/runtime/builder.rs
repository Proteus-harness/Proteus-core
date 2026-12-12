use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Result, anyhow};
use tokio::sync::{Mutex, RwLock};

use crate::{
    contracts::{ApprovalTransport, EventEmitter, EventSink, UserInputTransport},
    core::{
        AppConfig, CachedApprovalTransport, HeadlessApprovalTransport, HeadlessUserInputTransport,
        JsonlEventStore, ModuleCatalog, PreparedAssembly, SessionConfigSnapshot, SessionStore,
        StorageService,
    },
    domain::{SessionId, ThreadId, new_session_id, new_thread_id},
};

use super::{
    AgentRuntime, ModuleEpoch, RuntimeExecutionState, RuntimeServices, RuntimeSnapshot,
    SessionState, config_store_root, event_log_path,
};

/// Builder for `AgentRuntime`. Every slot has a sensible default
/// (headless approval, jsonl event log derived from the config, no session
/// persistence) so callers only override what they actually want to change.
pub struct AgentRuntimeBuilder {
    config: Arc<AppConfig>,
    cwd: PathBuf,
    module_catalog: Option<ModuleCatalog>,
    config_path: Option<PathBuf>,
    event_sink: Option<Arc<dyn EventSink>>,
    approval: Option<Arc<dyn ApprovalTransport>>,
    user_input: Option<Arc<dyn UserInputTransport>>,
    session_id: Option<SessionId>,
    parent_session_id: Option<SessionId>,
    thread_id: Option<ThreadId>,
    resumed_session: Option<SessionStore>,
    storage: Option<StorageService>,
    resumed_history: Option<crate::contracts::ConversationSnapshot>,
    resumed_view: Option<(u64, usize)>,
    deferred_resume_validation: bool,
}

impl AgentRuntimeBuilder {
    pub fn new(config: AppConfig, cwd: PathBuf) -> Self {
        Self::from_shared_config(config.into(), cwd)
    }

    pub(crate) fn from_shared_config(config: Arc<AppConfig>, cwd: PathBuf) -> Self {
        Self {
            config,
            cwd,
            module_catalog: None,
            config_path: None,
            event_sink: None,
            approval: None,
            user_input: None,
            session_id: None,
            parent_session_id: None,
            thread_id: None,
            resumed_session: None,
            storage: None,
            resumed_history: None,
            resumed_view: None,
            deferred_resume_validation: false,
        }
    }

    pub fn with_config_path(mut self, path: Option<&Path>) -> Self {
        self.config_path = path.map(Path::to_path_buf);
        self
    }

    pub fn with_module_catalog(mut self, catalog: ModuleCatalog) -> Self {
        self.module_catalog = Some(catalog);
        self
    }

    /// Reuse the storage selected by the host for this configuration.
    pub fn with_session_storage(mut self, storage: StorageService) -> Self {
        self.storage = Some(storage);
        self
    }

    pub fn with_event_sink(mut self, sink: Arc<dyn EventSink>) -> Self {
        self.event_sink = Some(sink);
        self
    }

    pub fn with_approval(mut self, approval: Arc<dyn ApprovalTransport>) -> Self {
        self.approval = Some(approval);
        self
    }

    pub fn with_user_input(mut self, user_input: Arc<dyn UserInputTransport>) -> Self {
        self.user_input = Some(user_input);
        self
    }

    /// Immutable origin for a newly created durable child session.
    pub fn with_parent_session_id(mut self, parent_session_id: SessionId) -> Self {
        self.parent_session_id = Some(parent_session_id);
        self
    }

    pub fn with_session_ids(mut self, session_id: SessionId, thread_id: ThreadId) -> Self {
        self.session_id = Some(session_id);
        self.thread_id = Some(thread_id);
        self
    }

    pub fn resume_from_session_dir(
        self,
        session_dir: impl Into<PathBuf>,
        thread_id: ThreadId,
    ) -> Result<Self> {
        let storage = match (
            &self.storage,
            &self.module_catalog,
            self.config.modules.session_storage.as_deref(),
        ) {
            (Some(storage), _, _) => storage.clone(),
            (None, Some(catalog), Some(id)) => {
                catalog.build_bootstrap_storage(id, &self.config, &self.cwd)?
            }
            // The stock resolver rejects a missing selection before building any catalog.
            (None, _, _) => crate::core::configured_session_storage(&self.config, &self.cwd)?,
        };
        let session_store = SessionStore::open(storage, session_dir.into())?;
        Ok(self.resume_from_session_store(session_store, thread_id))
    }

    pub(crate) fn resume_from_session_store(
        mut self,
        session_store: SessionStore,
        thread_id: ThreadId,
    ) -> Self {
        self.thread_id = Some(thread_id);
        self.resumed_session = Some(session_store);
        self.resumed_history = None;
        self.resumed_view = None;
        self.deferred_resume_validation = true;
        self
    }

    /// A display snapshot may be shown before its canonical writer is opened.
    /// Its first continuation must validate and reconcile under the writer lease.
    #[cfg(test)]
    pub(crate) fn resume_from_session_snapshot(
        self,
        session_store: SessionStore,
        history: crate::contracts::ConversationSnapshot,
        thread_id: ThreadId,
        deferred_validation: bool,
    ) -> Self {
        let mut builder = self.resume_from_session_store(session_store, thread_id);
        builder.resumed_history = Some(history);
        builder.deferred_resume_validation = deferred_validation;
        builder
    }

    pub(crate) fn resume_from_session_view(
        self,
        store: SessionStore,
        revision: u64,
        count: usize,
        thread: ThreadId,
    ) -> Self {
        let mut builder = self.resume_from_session_store(store, thread);
        builder.resumed_view = Some((revision, count));
        builder.deferred_resume_validation = true;
        builder
    }

    /// Builds a runtime without running synchronous module factories on a
    /// Tokio worker. Process-backed modules may spawn and handshake during
    /// registry construction, so async entrypoints must use this method.
    pub async fn build_async(self) -> Result<AgentRuntime> {
        tokio::task::spawn_blocking(move || self.build())
            .await
            .map_err(|error| anyhow!("runtime builder blocking task failed: {error}"))?
    }

    pub fn build(self) -> Result<AgentRuntime> {
        let Self {
            config,
            cwd,
            module_catalog,
            config_path,
            event_sink,
            approval,
            user_input,
            session_id,
            parent_session_id,
            thread_id,
            resumed_session,
            storage,
            resumed_history,
            resumed_view,
            deferred_resume_validation,
        } = self;

        anyhow::ensure!(
            parent_session_id.is_none() || resumed_session.is_none(),
            "parent session can only be set for a new session"
        );
        let cwd = match resumed_session.as_ref() {
            Some(store) => store.workspace_path()?,
            None => cwd,
        };
        let storage = resumed_session
            .as_ref()
            .map(|store| store.storage_service())
            .or(storage);
        let assembly = PreparedAssembly::from_catalog_with_storage(
            config,
            cwd.clone(),
            config_path.as_deref(),
            module_catalog,
            storage,
        )?;
        let config = assembly.plan().config();
        let registry = assembly.registry();
        let permission_mode = assembly.plan().permission_mode;
        let event_sink: Arc<dyn EventSink> = event_sink.unwrap_or_else(|| {
            let event_log_path =
                event_log_path(&config.event_log.path, config_path.as_deref(), &cwd);
            let raw: Arc<dyn EventSink> = Arc::new(JsonlEventStore::new(event_log_path));
            if config.event_log.persist_deltas {
                raw
            } else {
                // Фильтруем дельты из durable JSONL. Кастомный `event_sink`
                // (выставленный через builder) не трогаем — пользователь
                // может сам управлять что записывать, например в
                // AppServer'е где нужно и broadcast без фильтра.
                Arc::new(crate::contracts::FilteredEventSink::new(raw, |event| {
                    !crate::contracts::is_streaming_delta(event)
                }))
            }
        });
        let events = Arc::new(EventEmitter::new(event_sink));
        let approval: Arc<dyn ApprovalTransport> = Arc::new(CachedApprovalTransport::new(
            approval.unwrap_or_else(|| Arc::new(HeadlessApprovalTransport)),
        ));
        let user_input: Arc<dyn UserInputTransport> =
            user_input.unwrap_or_else(|| Arc::new(HeadlessUserInputTransport));
        let session_id = resumed_session
            .as_ref()
            .map(SessionStore::session_id)
            .or(session_id)
            .unwrap_or_else(new_session_id);
        let thread_id = thread_id.unwrap_or_else(new_thread_id);
        let resume_history = resumed_session.is_some();
        let session_store = if let Some(session_store) = resumed_session {
            Some(session_store)
        } else {
            match (config_path.as_deref(), registry.session_storage.as_ref()) {
                (Some(path), Some(service)) => Some(SessionStore::new_with_parent(
                    service.clone(),
                    &config_store_root(path),
                    &cwd,
                    session_id,
                    parent_session_id,
                )?),
                _ => None,
            }
        };
        let storage = registry.session_storage.clone();
        let config_snapshot = session_store.as_ref().map(|_| {
            SessionConfigSnapshot::from_runtime_config(
                &config,
                &registry,
                permission_mode,
                approval.can_request_approval(),
            )
        });
        let mut resume_context = None;
        let history = if resumed_view.is_some() {
            Vec::new()
        } else if resume_history {
            match resumed_history {
                Some(history) => {
                    resume_context = Some((history.revision, history.model_context));
                    history.messages
                }
                None => session_store
                    .as_ref()
                    .map(SessionStore::load_messages)
                    .transpose()?
                    .unwrap_or_default(),
            }
        } else {
            Vec::new()
        };
        let session_started =
            resume_history && resumed_view.map_or(!history.is_empty(), |(_, count)| count > 0);
        let model_ref = registry.model_config.as_ref().map(|cfg| cfg.model_ref());
        let reasoning = registry
            .model_config
            .as_ref()
            .map(|cfg| cfg.reasoning.clone())
            .unwrap_or_default();
        let images = super::images::ImageStore::new(
            config_path
                .as_deref()
                .map(config_store_root)
                .unwrap_or_else(|| cwd.clone())
                .join("images"),
        );

        let mut session = SessionState::new(
            session_id,
            thread_id,
            session_store,
            history,
            session_started,
        );
        session.deferred_resume_validation = Mutex::new(deferred_resume_validation);
        if let Some((revision, count)) = resumed_view {
            session
                .history_resident
                .store(false, std::sync::atomic::Ordering::SeqCst);
            session
                .history_count
                .store(count, std::sync::atomic::Ordering::SeqCst);
            session
                .history_revision
                .store(revision, std::sync::atomic::Ordering::SeqCst);
        }
        if let Some((revision, observations)) = resume_context {
            session
                .history_revision
                .store(revision, std::sync::atomic::Ordering::SeqCst);
            session.model_context = Arc::new(Mutex::new(
                crate::core::model_context::ModelContextState::from_snapshot(observations),
            ));
        }

        Ok(AgentRuntime {
            services: RuntimeServices {
                terminals: Arc::default(),
                images,
                storage,
                cwd,
                execution_state: RwLock::new(RuntimeExecutionState {
                    runtime: Arc::new(RuntimeSnapshot::new(
                        ModuleEpoch::initial(),
                        assembly,
                        config_snapshot,
                    )),
                    permission_mode,
                    model_ref,
                    reasoning,
                }),
                reload_lock: Mutex::new(()),
                events,
                approval,
                user_input,
            },
            session: Arc::new(session),
        })
    }
}
