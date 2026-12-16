use super::{
    approvals::PendingApprovalResponders, events::AppEventPublisher, runs::RunRegistry,
    user_inputs::PendingUserInputResponders,
};
use crate::{
    contracts::CancellationToken,
    core::{AgentRuntime, AppConfig},
};
use std::{ops::Deref, path::PathBuf, sync::Arc};
use tokio::sync::{Mutex, RwLock};

#[derive(Clone)]
pub struct AppServerHandle {
    pub(super) inner: Arc<AppServerState>,
}

/// Shared session state; fields remain app-server-owned.
#[doc(hidden)]
pub struct AppServerState {
    pub(super) runtime: Arc<AgentRuntime>,
    pub(super) storage: Option<crate::core::StorageService>,
    pub(super) config_path: Option<PathBuf>,
    pub(super) cwd: PathBuf,
    // The live event sink keeps its launch path across profile publication.
    pub(super) live_event_log_path: PathBuf,
    pub(super) events: AppEventPublisher,
    pub(super) display_refresh: Option<super::read_model::DisplayRefresh>,
    pub(super) pending_approvals: PendingApprovalResponders,
    pub(super) pending_user_inputs: PendingUserInputResponders,
    pub(super) runs: Mutex<RunRegistry>,
    pub(super) message_admission: Mutex<()>,
    pub(super) profile_stop: CancellationToken,
    pub(super) profile_error: Mutex<Option<String>>,
    pub(super) settings_transition: Mutex<super::session_selection::ModelEfforts>,
    pub(super) fresh_http_session: bool,
}

impl AppServerHandle {
    // Capture the immutable source of this generation, not its session overlay.
    pub(super) async fn authored_profile(&self) -> Arc<AppConfig> {
        let snapshot = self.runtime.snapshot().await;
        Arc::clone(snapshot.assembly_plan.authored_config())
    }
}

impl Deref for AppServerHandle {
    type Target = AppServerState;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}
