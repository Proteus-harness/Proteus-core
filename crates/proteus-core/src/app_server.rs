use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow};
use tokio::sync::{Mutex, broadcast};

use crate::{
    contracts::{CancellationToken, EventSink},
    core::{
        AgentRuntime, AgentRuntimeBuilder, AppConfig, AssemblyPlan, ChannelApprovalTransport,
        ChannelUserInputTransport, JsonlEventStore, ModuleCatalog, PreparedAssembly,
        ReservedRunCompletion, StorageService, TopologySnapshot, UserMessageReservation,
        config_store_root, delete_workspace_session, list_session_summaries,
        list_workspace_session_summaries,
    },
    domain::{AgentOutput, PermissionMode, SessionId, new_thread_id},
};

pub mod acp;
mod addons;
mod approval_preview;
mod approvals;
mod commands;
mod config_builder;
mod handle;
mod profile;
mod profile_watch;
mod read_model;
pub use handle::{AppServerHandle, AppServerState};
mod config_summary;
mod context_map;
mod control_plane;
mod conversation;
mod events;
use events::{AppEventPublisher, RuntimeEventSink};
pub mod http;
mod model_metadata;
mod model_selection;
mod path_utils;
mod queued_messages;
mod responders;
mod runs;
mod session_behavior;
mod session_model;
mod session_selection;
mod session_settings;
pub mod stdio;
mod text_delta;
mod transcript;
mod turn_progress;
mod usage;
mod user_inputs;

pub use config_builder::{
    ConfigBuilderModelPreset, ConfigBuilderModelRole, ConfigBuilderModule,
    ConfigBuilderModuleSelection, ConfigBuilderSlot, ConfigBuilderSnapshot, ConfigBuilderTool,
    ConfigBuilderWarning,
};
use context_map::ContextMapInput;
use path_utils::paths_equal;
#[cfg(test)]
pub(crate) use transcript::journal_transcript_append_committed;
pub use transcript::{AppTranscriptMessage, AppTranscriptSubagent, AppTranscriptTool};
pub(crate) use transcript::{
    journal_transcript_append_from_source, journal_transcript_for_view,
    journal_transcript_from_source, journal_transcript_preview,
};
use transcript::{journal_transcript_for_startup, transcript_messages};
use turn_progress::TurnProgress;
mod startup;

// Публичный app-server façade экспортирует canonical wire types из contracts;
// их определения не дублируются в core.
pub use proteus_contracts::app_protocol::{
    AppApprovalId, AppApprovalPreview, AppApprovalRequest, AppContextBuildSnapshot,
    AppContextCompactionSnapshot, AppContextHistorySummary, AppContextMapSnapshot,
    AppContextToolSummary, AppContextUsageCategory, AppContextUsageSnapshot, AppHistorySummary,
    AppPendingRequests, AppQueuedUserMessage, AppRememberResult, AppServerEvent,
    AppSessionActivity, AppSessionSummary, AppUserInputRequestId, StdioOutput, StdioRequest,
};

use proteus_contracts::app_protocol::AppTranscriptPage;

// Borrow the existing event envelope in both client serializers.
#[derive(serde::Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WireEvent<'a, E = AppServerEvent> {
    Event { event: &'a E },
}

// Some(Null) is a valid command payload, distinct from an acknowledgement.
fn to_payload(value: impl serde::Serialize) -> Result<Option<serde_json::Value>> {
    Ok(Some(serde_json::to_value(value)?))
}

fn command_response(id: Option<String>, result: Result<Option<serde_json::Value>>) -> StdioOutput {
    match result {
        Ok(output) => StdioOutput::Response {
            id,
            ok: true,
            output,
            error: None,
        },
        Err(error) => StdioOutput::Response {
            id,
            ok: false,
            output: None,
            error: Some(format!("{error:#}")),
        },
    }
}

impl AppServerHandle {
    pub(crate) fn storage_service(&self) -> Result<StorageService> {
        self.storage
            .clone()
            .ok_or_else(|| anyhow!("no session storage module is selected"))
    }

    pub fn subscribe(&self) -> broadcast::Receiver<AppServerEvent> {
        self.events.subscribe()
    }

    pub(crate) fn subscribe_session(&self) -> events::AppSubscription {
        self.events.subscribe_session()
    }

    pub fn cwd_path(&self) -> &Path {
        &self.cwd
    }

    pub fn session_dir_path(&self) -> Option<PathBuf> {
        self.runtime.session_dir().map(Path::to_path_buf)
    }

    pub fn session_id(&self) -> SessionId {
        self.runtime.session_id()
    }

    pub async fn start_session(&self) -> Result<()> {
        self.runtime.start_session().await
    }

    pub async fn send_user_message(&self, text: String) -> Result<AgentOutput> {
        self.send_user_message_with_cancellation(text, CancellationToken::new())
            .await
    }

    pub async fn send_user_message_with_cancellation(
        &self,
        text: String,
        cancellation: CancellationToken,
    ) -> Result<AgentOutput> {
        match self
            .admit_user_message(None, text, Default::default(), cancellation, false)
            .await?
        {
            runs::SendDispatch::Started(rx) => {
                rx.await.map_err(|_| anyhow!("run ended without result"))?
            }
            runs::SendDispatch::Queued(_) => Err(anyhow!("message queued behind active run")),
        }
    }

    #[cfg(test)]
    pub(crate) async fn reserve_user_message(
        &self,
        input: impl Into<crate::domain::UserMessageInput>,
        options: crate::domain::RunOptions,
    ) -> Result<UserMessageReservation> {
        let reservation = self
            .runtime
            .reserve_user_message_with_options(input, options)
            .await?;
        self.publish_user_message_reservation(&reservation);
        Ok(reservation)
    }

    pub(super) fn publish_user_message_reservation(&self, reservation: &UserMessageReservation) {
        if self.events.projects_transcript()
            && let UserMessageReservation::Start(reserved) = reservation
        {
            let _ = self.events.send(AppServerEvent::UserMessageSubmitted {
                text: reserved.text.clone(),
                images: reserved.message.image_refs().cloned().collect(),
            });
        }
    }

    fn publish_turn_completion(
        &self,
        completion: Result<ReservedRunCompletion>,
        reply: bool,
    ) -> Result<Option<AgentOutput>> {
        let publish = |result: Result<AgentOutput>| match result {
            Ok(output) if self.events.projects_transcript() => {
                let (published, response) = if reply {
                    (output.clone(), Some(output))
                } else {
                    (output, None)
                };
                let _ = self.events.send(AppServerEvent::TurnOutput {
                    output: Box::new(published),
                });
                Ok(response)
            }
            Ok(output) => Ok(reply.then_some(output)),
            Err(error) => {
                if self.events.projects_transcript() {
                    let _ = self.events.send(AppServerEvent::Error {
                        message: format!("{error:#}"),
                    });
                }
                Err(error)
            }
        };
        match completion {
            Ok(completion) => completion.map_result(publish),
            Err(error) => publish(Err(error)),
        }
    }

    pub(crate) async fn history_summary(&self) -> AppHistorySummary {
        AppHistorySummary::new(self.runtime.history_len().await)
    }

    pub async fn set_permission_mode(&self, mode: PermissionMode) -> Result<()> {
        self.set_behavior_permission(session_behavior::PermissionUpdate::Session(mode))
            .await
    }

    pub async fn permission_mode(&self) -> PermissionMode {
        self.runtime.permission_mode().await
    }

    pub async fn set_model_name(&self, model: String) -> Result<()> {
        self.update_selection(session_selection::SelectionUpdate::Model {
            model,
            scope: crate::core::ModelNameScope::Direct,
        })
        .await
    }

    pub async fn set_reasoning_enabled(&self, enabled: bool) -> Result<()> {
        self.update_selection(session_selection::SelectionUpdate::ReasoningEnabled(
            enabled,
        ))
        .await
    }

    pub async fn set_reasoning_effort(&self, effort: Option<String>) -> Result<()> {
        self.update_selection(session_selection::SelectionUpdate::ReasoningEffort(effort))
            .await
    }

    pub async fn topology_snapshot(&self) -> TopologySnapshot {
        self.runtime.topology_snapshot().await
    }

    pub async fn assembly_plan(&self) -> AssemblyPlan {
        self.runtime.assembly_plan().await
    }

    pub fn session_summaries(&self) -> Result<Vec<AppSessionSummary>> {
        self.stored_session_summaries(None)
    }

    pub fn workspace_session_summaries(&self) -> Result<Vec<AppSessionSummary>> {
        self.stored_session_summaries(Some(&self.cwd))
    }

    fn stored_session_summaries(&self, workspace: Option<&Path>) -> Result<Vec<AppSessionSummary>> {
        let (Some(config_path), Some(storage)) =
            (self.config_path.as_deref(), self.storage.as_ref())
        else {
            return Ok(Vec::new());
        };
        let storage = storage.clone();
        let root = config_store_root(config_path);
        match workspace {
            Some(cwd) => list_workspace_session_summaries(storage, &root, cwd),
            None => list_session_summaries(storage, &root),
        }
    }

    pub async fn delete_workspace_session(&self, session_dir: PathBuf) -> Result<bool> {
        let Some(config_path) = self.config_path.as_deref() else {
            return Ok(false);
        };
        if self.is_session_dir(&session_dir) {
            let store = self
                .runtime
                .session_store()
                .ok_or_else(|| anyhow!("session has no storage"))?;
            let checked = store.clone();
            let root = config_store_root(config_path);
            let cwd = self.cwd.clone();
            tokio::task::spawn_blocking(move || checked.validate_owned_delete_scope(&root, &cwd))
                .await??;
            // Inline: cancellation before settlement must not detach shutdown or
            // remove storage underneath admitted runtime work.
            self.shutdown().await;
            return self.delete_closed_session().await;
        }
        // A path alone never authorizes taking another local runtime's lease.
        delete_workspace_session(
            self.storage_service()?,
            &config_store_root(config_path),
            &self.cwd,
            session_dir,
        )
        .await
    }

    pub(crate) async fn delete_closed_session(&self) -> Result<bool> {
        // A settings write owns session metadata and any last-used rollback
        // until it publishes. Retire storage only after that owner settles.
        let _settings = self.settings_transition.lock().await;
        let Some(config_path) = self.config_path.as_deref() else {
            return Ok(false);
        };
        let Some(store) = self.runtime.session_store() else {
            return Ok(false);
        };
        store
            .delete_owned(&config_store_root(config_path), &self.cwd)
            .await
    }

    pub fn is_session_dir(&self, session_dir: &Path) -> bool {
        let Some(active_dir) = self.runtime.session_dir() else {
            return false;
        };
        paths_equal(active_dir, session_dir)
            || self
                .runtime
                .session_store()
                .is_some_and(|store| paths_equal(&store.journal_path(), session_dir))
    }

    pub async fn transcript(&self) -> Result<Vec<AppTranscriptMessage>> {
        self.project_transcript(
            events::TranscriptParts::into_rows,
            |store, _revision, tail| {
                #[cfg(unix)]
                if let Some(revision) = _revision {
                    let mut rows = read_model::transcript_at_revision(store, revision)?;
                    rows.reserve_exact(tail.len());
                    rows.extend(tail);
                    return Ok(rows);
                }
                debug_assert!(tail.is_empty());
                read_model::current_transcript(store)
            },
        )
        .await
    }

    #[cfg(unix)]
    fn archived_source(
        &self,
        history: &read_model::CompletedTranscript,
    ) -> Result<Option<(crate::core::SessionStore, String)>> {
        let Some(revision) = history.archived_revision() else {
            return Ok(None);
        };
        let store = self
            .runtime
            .session_store()
            .cloned()
            .ok_or_else(|| anyhow!("paged history has no session store"))?;
        Ok(Some((store, revision.to_owned())))
    }

    // Capture the transcript state once. Full exports can copy or encode large
    // payloads even without storage reads, so nonempty projections use the
    // blocking pool; only structural callers need a complete row vector.
    async fn project_transcript<T: Send + 'static>(
        &self,
        resident: impl FnOnce(events::TranscriptParts) -> T + Send + 'static,
        stored: impl FnOnce(
            &crate::core::SessionStore,
            Option<&str>,
            Vec<AppTranscriptMessage>,
        ) -> Result<T>
        + Send
        + 'static,
    ) -> Result<T> {
        if self.events.history_is_provisional() {
            self.wait_for_display_refresh().await?;
        }
        let Some(parts) = self.events.confirmed_transcript_parts()? else {
            let store = self
                .runtime
                .session_store()
                .cloned()
                .context("missing preview source")?;
            return tokio::task::spawn_blocking(move || stored(&store, None, Vec::new())).await?;
        };
        #[cfg(unix)]
        if let Some((store, revision)) = self.archived_source(&parts.history)? {
            // A named archive covers the completed page. Keep only the live
            // tail so a concurrent refresh can release the old page during I/O.
            let overlap = parts.history.archived_rows;
            let tail = parts.into_rows_after(overlap);
            return tokio::task::spawn_blocking(move || stored(&store, Some(&revision), tail))
                .await?;
        }
        if parts.rows().next().is_none() {
            return Ok(resident(parts));
        }
        Ok(tokio::task::spawn_blocking(move || resident(parts)).await?)
    }

    async fn wait_for_display_refresh(
        &self,
    ) -> Result<Option<crate::core::session_read_cache::SourceFingerprint>> {
        let Some(refresh) = self.display_refresh.as_ref() else {
            return Ok(None);
        };
        let mut status = refresh.subscribe();
        let ready = status.wait_for(Option::is_some).await?;
        match ready.as_ref() {
            Some(Ok(receipt)) => Ok(receipt.clone()),
            Some(Err(error)) => anyhow::bail!("{}", error.message),
            None => Ok(None),
        }
    }

    pub(in crate::app_server) async fn transcript_summary(
        &self,
    ) -> Result<(usize, Option<String>)> {
        let parts = self.events.transcript_summary_parts()?;
        #[cfg(unix)]
        if let Some((store, revision)) = self.archived_source(&parts.history)? {
            let archive = tokio::task::spawn_blocking(move || {
                read_model::transcript_summary_at_revision(&store, &revision)
            })
            .await??;
            return Ok(parts.finish(archive));
        }
        Ok(parts.finish(Default::default()))
    }

    pub async fn context_map_snapshot(
        &self,
        activity: Option<AppSessionActivity>,
    ) -> Result<AppContextMapSnapshot> {
        let session_dir = self.session_dir_path();
        let session_id = self.runtime.session_id();
        // Desktop refreshes context on each session snapshot. The preview
        // already has its rows, but its context is available on the next snapshot.
        if self.events.history_is_provisional() {
            let mut snapshot = AppContextMapSnapshot::new(
                session_dir,
                Some(session_id),
                Some(self.cwd.clone()),
                Default::default(),
                Default::default(),
            );
            snapshot.activity = activity;
            return Ok(snapshot);
        }
        #[cfg(unix)]
        let summary = match self.runtime.session_store().cloned() {
            Some(store) => {
                tokio::task::spawn_blocking(move || store.fresh_context_summary()).await?
            }
            None => None,
        };
        #[cfg(not(unix))]
        let summary = None;
        let history = match summary {
            Some(summary) => summary,
            None => self.runtime.context_history_summary().await?,
        };
        let event_log_path = self.live_event_log_path.clone();
        let workspace_path = Some(self.cwd.clone());
        tokio::task::spawn_blocking(move || {
            context_map::build_context_map_snapshot(ContextMapInput {
                session_dir,
                session_id,
                workspace_path,
                activity,
                history,
                event_log_path,
            })
        })
        .await
        .map_err(|error| anyhow!("context map task failed: {error}"))?
    }

    async fn context_usage_snapshot(&self) -> Result<Option<AppContextUsageSnapshot>> {
        if self.events.history_is_provisional() {
            return Ok(None);
        }
        let event_log_path = self.live_event_log_path.clone();
        let session_id = self.runtime.session_id();
        tokio::task::spawn_blocking(move || context_map::latest_usage(&event_log_path, session_id))
            .await
            .map_err(|error| anyhow!("context usage task failed: {error}"))?
    }

    pub async fn context_map_snapshot_for_session_dir(
        &self,
        session_dir: PathBuf,
        activity: Option<AppSessionActivity>,
    ) -> Result<AppContextMapSnapshot> {
        let session_dir = crate::core::canonicalize_session_dir_path(session_dir)?;
        let event_log_config_path = self.authored_profile().await.event_log.path.clone();
        let config_path = self.config_path.clone();
        let storage = self.storage_service()?;
        tokio::task::spawn_blocking(move || {
            context_map::stored_snapshot(
                crate::core::SessionStore::open(storage, session_dir.clone())?,
                session_dir,
                &event_log_config_path,
                config_path.as_deref(),
                activity,
            )
        })
        .await
        .map_err(|error| anyhow!("context map task failed: {error}"))?
    }
}

async fn selected_storage(config: Arc<AppConfig>, cwd: &Path) -> Result<Option<StorageService>> {
    let cwd = cwd.to_owned();
    tokio::task::spawn_blocking(move || ModuleCatalog::selected_session_storage(&config, &cwd))
        .await
        .context("session storage startup task failed")?
}

pub struct AgentAppServer;
type ResumePreview = Box<dyn FnOnce(&Path, AppTranscriptPage) -> AppTranscriptPage + Send>;

enum ResumeSource {
    Path {
        dir: PathBuf,
        provisional_tail: bool,
    },
    GatedHttpStore(crate::core::SessionStore),
}

// Only child sessions can forward process-peer events. The child can still
// use the ordinary session bridge when the parent did not request forwarding.
struct StdioChild<'a> {
    parent: SessionId,
    peer_output: Option<&'a tokio::sync::mpsc::Sender<stdio::WriterOutput>>,
}

impl AgentAppServer {
    pub async fn launch(
        config: AppConfig,
        cwd: PathBuf,
        config_path: Option<&Path>,
    ) -> Result<AppServerHandle> {
        Self::launch_fresh(config.into(), cwd, config_path, None).await
    }

    async fn launch_fresh(
        config: Arc<AppConfig>,
        cwd: PathBuf,
        config_path: Option<&Path>,
        child: Option<&StdioChild<'_>>,
    ) -> Result<AppServerHandle> {
        Box::pin(Self::launch_inner(
            config,
            cwd,
            config_path,
            None,
            None,
            child,
            None,
            None,
            false,
        ))
        .await
    }

    pub async fn launch_or_resume_latest(
        config: AppConfig,
        cwd: PathBuf,
        config_path: Option<&Path>,
    ) -> Result<AppServerHandle> {
        Self::launch_or_resume_latest_shared(config.into(), cwd, config_path).await
    }

    async fn launch_or_resume_latest_shared(
        config: Arc<AppConfig>,
        cwd: PathBuf,
        config_path: Option<&Path>,
    ) -> Result<AppServerHandle> {
        let storage = selected_storage(config.clone(), &cwd).await?;
        Self::launch_or_resume_latest_with_storage(config, cwd, config_path, storage, false).await
    }

    pub(crate) async fn launch_or_resume_latest_with_storage(
        config: Arc<AppConfig>,
        cwd: PathBuf,
        config_path: Option<&Path>,
        storage: Option<StorageService>,
        interactive_http: bool,
    ) -> Result<AppServerHandle> {
        let resumed = if let (Some(config_path), Some(storage)) = (config_path, storage.clone()) {
            let root = config_store_root(config_path);
            let workspace = cwd.clone();
            tokio::task::spawn_blocking(move || {
                crate::core::prepare_latest_workspace_session(
                    storage,
                    &root,
                    &workspace,
                    interactive_http,
                )
            })
            .await
            .map_err(|error| anyhow!("session lookup task failed: {error}"))??
        } else {
            None
        };
        if interactive_http && resumed.is_none() {
            return Self::launch_http_draft(config, cwd, config_path, storage, None).await;
        }
        Box::pin(Self::launch_inner(
            config,
            cwd,
            config_path,
            None,
            resumed,
            None,
            storage,
            None,
            interactive_http,
        ))
        .await
    }

    pub async fn launch_resumed(
        config: AppConfig,
        cwd: PathBuf,
        config_path: Option<&Path>,
        session_dir: PathBuf,
    ) -> Result<AppServerHandle> {
        Self::launch_resumed_shared(config.into(), cwd, config_path, session_dir).await
    }

    async fn launch_resumed_shared(
        config: Arc<AppConfig>,
        cwd: PathBuf,
        config_path: Option<&Path>,
        session_dir: PathBuf,
    ) -> Result<AppServerHandle> {
        let storage = selected_storage(config.clone(), &cwd)
            .await?
            .ok_or_else(|| anyhow!("no session storage module is selected"))?;
        Self::launch_resumed_with_storage(config, cwd, config_path, session_dir, storage).await
    }

    pub(crate) async fn launch_http_draft(
        config: Arc<AppConfig>,
        cwd: PathBuf,
        config_path: Option<&Path>,
        storage: Option<StorageService>,
        fallback_permission: Option<PermissionMode>,
    ) -> Result<AppServerHandle> {
        let server = Box::pin(Self::launch_inner(
            config,
            cwd,
            config_path,
            None,
            None,
            None,
            storage,
            None,
            true,
        ))
        .await?;
        server
            .set_behavior_permission(session_behavior::PermissionUpdate::Inherit(
                fallback_permission,
            ))
            .await?;
        Ok(server)
    }

    pub(crate) async fn launch_resumed_with_storage(
        config: Arc<AppConfig>,
        cwd: PathBuf,
        config_path: Option<&Path>,
        session_dir: PathBuf,
        storage: StorageService,
    ) -> Result<AppServerHandle> {
        Self::launch_resumed_with_preview(
            config,
            cwd,
            config_path,
            session_dir,
            storage,
            None,
            false,
        )
        .await
    }

    async fn launch_resumed_with_preview(
        config: Arc<AppConfig>,
        cwd: PathBuf,
        config_path: Option<&Path>,
        session_dir: PathBuf,
        storage: StorageService,
        preview: Option<ResumePreview>,
        provisional_tail: bool,
    ) -> Result<AppServerHandle> {
        Self::launch_resume_source(
            config,
            cwd,
            config_path,
            storage,
            preview,
            ResumeSource::Path {
                dir: session_dir,
                provisional_tail,
            },
        )
        .await
    }

    async fn launch_resume_source(
        config: Arc<AppConfig>,
        cwd: PathBuf,
        config_path: Option<&Path>,
        storage: StorageService,
        preview: Option<ResumePreview>,
        source: ResumeSource,
    ) -> Result<AppServerHandle> {
        let selected = storage.clone();
        let resumed = tokio::task::spawn_blocking(move || match source {
            ResumeSource::GatedHttpStore(store) => {
                crate::core::PreparedSession::from_store_for_http(store)
            }
            ResumeSource::Path {
                dir,
                provisional_tail: true,
            } => crate::core::PreparedSession::from_dir_for_http(selected, dir),
            ResumeSource::Path {
                dir,
                provisional_tail: false,
            } => crate::core::PreparedSession::from_dir(selected, dir),
        })
        .await
        .map_err(|error| anyhow!("session restore task failed: {error}"))??;
        Self::launch_prepared_with_storage(config, cwd, config_path, resumed, storage, preview)
            .await
    }

    async fn launch_prepared_with_storage(
        config: Arc<AppConfig>,
        cwd: PathBuf,
        config_path: Option<&Path>,
        resumed: crate::core::PreparedSession,
        storage: StorageService,
        preview: Option<ResumePreview>,
    ) -> Result<AppServerHandle> {
        Box::pin(Self::launch_inner(
            config,
            cwd,
            config_path,
            None,
            Some(resumed),
            None,
            Some(storage),
            preview,
            false,
        ))
        .await
    }

    #[cfg(test)]
    pub(crate) async fn launch_with_module_catalog(
        config: AppConfig,
        cwd: PathBuf,
        config_path: Option<&Path>,
        module_catalog: ModuleCatalog,
    ) -> Result<AppServerHandle> {
        Box::pin(Self::launch_inner(
            config.into(),
            cwd,
            config_path,
            Some(module_catalog),
            None,
            None,
            None,
            None,
            false,
        ))
        .await
    }

    async fn launch_inner(
        config: Arc<AppConfig>,
        mut cwd: PathBuf,
        config_path: Option<&Path>,
        module_catalog: Option<ModuleCatalog>,
        resumed_session: Option<crate::core::PreparedSession>,
        child: Option<&StdioChild<'_>>,
        storage: Option<StorageService>,
        preview: Option<ResumePreview>,
        defer_fresh_session: bool,
    ) -> Result<AppServerHandle> {
        if let Some(session_store) = resumed_session.as_ref() {
            cwd = session_store.workspace_path()?;
        }

        let selection_is_new = resumed_session.is_none();
        let config_path_snapshot = config_path.map(Path::to_path_buf);
        let cwd_snapshot = cwd.clone();
        let runtime_events = Arc::new(RuntimeEventSink::default());
        let event_log_path = crate::core::event_log_path(&config.event_log.path, config_path, &cwd);
        let event_sink: Arc<dyn EventSink> = Arc::new(JsonlEventStore::new(
            event_log_path.clone(),
            config.event_log.persist_deltas,
            Some(runtime_events.clone()),
        ));

        let approval_timeout = Duration::from_millis(config.app_server.approval_timeout_ms);
        let (approval_transport, approval_rx) = ChannelApprovalTransport::new(32);
        let (user_input_transport, user_input_rx) = ChannelUserInputTransport::new(32);
        let mut builder = AgentRuntimeBuilder::from_shared_config(config.clone(), cwd)
            .with_config_path(config_path)
            .with_event_sink(event_sink)
            .with_approval(Arc::new(approval_transport))
            .with_user_input(Arc::new(user_input_transport));
        if let Some(storage) = storage {
            builder = builder.with_session_storage(storage);
        }
        if let Some(child) = child {
            builder = builder.with_parent_session_id(child.parent);
        }
        let mut display_restore = None;
        let initial_transcript = if let Some(prepared) = resumed_session {
            #[cfg(feature = "memory-diagnostics")]
            crate::memory_diagnostics::point("startup.session.display.begin", &[]);
            let (session_store, mut model, cached_source) =
                tokio::task::spawn_blocking(move || {
                    let result = prepared.into_startup_view(
                        journal_transcript_for_startup,
                        journal_transcript_preview,
                    );
                    crate::release_unused_allocator_pages();
                    result
                })
                .await
                .map_err(|error| anyhow!("session transcript task failed: {error}"))??;
            #[cfg(feature = "memory-diagnostics")]
            crate::memory_diagnostics::point("startup.session.display.ready", &[]);
            if let Some(preview) = preview
                && let Some(cursor) = &model.cursor
                && !model.transcript.is_empty()
            {
                let page = AppTranscriptPage {
                    revision: cursor.revision.clone(),
                    start: cursor.before,
                    total: cursor.before + model.transcript.len(),
                    messages: model.transcript,
                    base: cursor.base.clone(),
                };
                model.transcript = preview(session_store.session_dir(), page).messages;
            }
            display_restore = cached_source;
            builder = builder.resume_from_session_view(
                session_store,
                model.revision,
                model.summary.message_count,
                new_thread_id(),
            );
            Some(read_model::CompletedTranscript::from_projection(
                model,
                display_restore
                    .as_ref()
                    .is_some_and(crate::core::DisplayRestore::is_preview),
            ))
        } else {
            None
        };
        if let Some(module_catalog) = module_catalog {
            builder = builder.with_module_catalog(module_catalog);
        }
        let runtime = Arc::new(builder.build_async().await?);
        let fresh_http_session = selection_is_new && defer_fresh_session;
        if fresh_http_session && let Some(store) = runtime.session_store() {
            store.defer_new_session_metadata().await;
        }
        #[cfg(feature = "memory-diagnostics")]
        crate::memory_diagnostics::point("startup.runtime.built", &[]);
        let inherited_model =
            session_selection::restore(&runtime, &config, config_path, selection_is_new).await?;
        let (events, refresh) = match child.and_then(|child| child.peer_output) {
            // Process peers only forward events. They have no display history to refresh.
            Some(output) => (AppEventPublisher::for_process_peer(output), None),
            None => {
                let events = AppEventPublisher::new(
                    1024,
                    runtime.session_id(),
                    Some(runtime.subscribe_queued_user_messages()),
                );
                let transcript = match initial_transcript {
                    Some(transcript) => transcript,
                    None if fresh_http_session => read_model::CompletedTranscript::default(),
                    None => completed_transcript(runtime.clone()).await?,
                };
                events.attach_runtime(&runtime, transcript);
                let refresh = display_restore.and_then(|restore| {
                    events
                        .completed_history_identity()
                        .map(|baseline| (restore, baseline))
                });
                (events, refresh)
            }
        };
        let pending_approvals = Arc::new(Mutex::new(HashMap::new()));
        let pending_user_inputs = Arc::new(Mutex::new(HashMap::new()));
        assert!(runtime_events.0.set(events.clone()).is_ok());
        approvals::spawn_approval_forwarder(
            approval_rx,
            events.clone(),
            pending_approvals.clone(),
            approval_timeout,
        );
        user_inputs::spawn_user_input_forwarder(
            user_input_rx,
            events.clone(),
            pending_user_inputs.clone(),
            approval_timeout,
        );

        let display_refresh = refresh
            .as_ref()
            .map(|_| tokio::sync::watch::channel(None).0);
        let storage = runtime.session_storage();
        let handle = AppServerHandle {
            inner: Arc::new(AppServerState {
                runtime,
                storage,
                config_path: config_path_snapshot,
                cwd: cwd_snapshot,
                live_event_log_path: event_log_path,
                events,
                display_refresh,
                pending_approvals,
                pending_user_inputs,
                runs: Mutex::new(runs::RunRegistry::default()),
                message_admission: Mutex::new(()),
                profile_stop: CancellationToken::new(),
                profile_error: Mutex::new(None),
                settings_transition: Mutex::default(),
                fresh_http_session,
            }),
        };
        session_model::restore(&handle, selection_is_new, inherited_model).await?;
        Box::pin(session_behavior::restore(&handle, selection_is_new)).await?;
        handle.command_catalog().await?;
        #[cfg(feature = "memory-diagnostics")]
        crate::memory_diagnostics::point("startup.runtime.settings_ready", &[]);
        profile_watch::start(&handle).await;
        if let Some((restore, baseline)) = refresh {
            read_model::refresh_in_background(&handle, restore, baseline);
        }
        Ok(handle)
    }
}

/// Build the completed transcript once per committed turn. The journal is the
/// authority for persisted sessions; disk replay and projection run outside
/// the event and admission locks and off the async executor.
async fn completed_transcript(
    runtime: Arc<AgentRuntime>,
) -> Result<read_model::CompletedTranscript> {
    if runtime.session_dir().is_none() {
        return Ok(runtime.project_history(transcript_messages).await?.into());
    }
    tokio::task::spawn_blocking(move || {
        let store = runtime
            .session_store()
            .ok_or_else(|| anyhow!("persisted session has no store"))?;
        read_model::project_completed_transcript(store)
    })
    .await
    .map_err(|error| anyhow!("transcript projection task failed: {error}"))?
}

async fn reload_tools_config(
    config_path: Option<&Path>,
    mut config: Arc<AppConfig>,
) -> Result<Arc<AppConfig>> {
    if let Some(path) = config_path {
        let loaded = AppConfig::load(Some(path)).await?;
        Arc::make_mut(&mut config).tools = loaded.tools;
    }
    Ok(config)
}

impl AppServerHandle {
    /// Reconfiguration must keep the session's bound storage service. Building
    /// a fresh one and overwriting it at publication strands the new process
    /// in the component launcher's broker cache for the whole generation.
    async fn prepare_assembly(&self, config: Arc<AppConfig>) -> Result<PreparedAssembly> {
        let previous = self.authored_profile().await;
        let storage = self.storage.clone();
        let cwd = self.cwd.clone();
        let config_path = self.config_path.clone();
        tokio::task::spawn_blocking(move || {
            // Check before reusing the service. Publication rechecks the
            // binding under the runtime reload lock.
            anyhow::ensure!(
                crate::core::session_storage_binding(&previous)?
                    == crate::core::session_storage_binding(&config)?,
                "changing session storage requires opening a new runtime"
            );
            PreparedAssembly::from_catalog_with_storage(
                config,
                cwd,
                config_path.as_deref(),
                None,
                storage,
            )
        })
        .await
        .map_err(|error| anyhow!("assembly builder blocking task failed: {error}"))?
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod ownership_tests;
