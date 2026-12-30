use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex as StdMutex, OnceLock},
    time::Duration,
};

use bytes::Bytes;
use tokio::sync::{Mutex, OwnedMutexGuard, broadcast};

use crate::{
    core::{AppConfig, model_residency::WarmModels},
    path_gates::PathGates,
};

use super::super::profile_watch::operations::Operations;
use super::{AppServerEvent, AppServerHandle, security::HttpSecurity};

const WORKER_IDLE_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone)]
pub(super) struct HttpLaunchContext {
    pub(super) config: Arc<AppConfig>,
    pub(super) cwd: PathBuf,
    pub(super) config_path: Option<PathBuf>,
    pub(super) profile_was_present: bool,
    pub(super) initial_session_dir: Option<PathBuf>,
}

#[derive(Clone)]
pub(super) struct HttpAppState {
    pub(super) launch: Arc<HttpLaunchContext>,
    pub(super) storage: Option<crate::core::StorageService>,
    pub(super) operations: Operations,
    pub(super) usage_summaries: Arc<super::sessions::SummaryReads>,
    pub(super) operations_only: bool,
    pub(super) managed_tui: bool,
    // Only operations on the same session must wait for terminal settlement.
    // Owners/waiters keep gates alive; the registry keeps only weak references.
    session_lifecycle: Arc<StdMutex<PathGates>>,
    warm_models: WarmModels,
    pub(super) session_servers: Arc<Mutex<SessionServers>>,
    activity_events: broadcast::Sender<Arc<PublishedActivity>>,
    watched_sessions: Arc<StdMutex<HashSet<Arc<Path>>>>,
    pub(super) shutdown: broadcast::Sender<()>,
    pub(super) security: HttpSecurity,
}

/// Closing and registration share a lock; no new handle can appear after the
/// shutdown owner takes its snapshot.
#[derive(Default)]
pub(super) struct SessionServers {
    pub(super) by_dir: HashMap<Arc<Path>, AppServerHandle>,
    closing: bool,
}

impl HttpAppState {
    pub(super) fn storage_service(&self) -> anyhow::Result<crate::core::StorageService> {
        self.storage
            .clone()
            .ok_or_else(|| anyhow::anyhow!("no session storage module is selected"))
    }

    #[cfg(test)]
    pub(super) async fn new(
        server: AppServerHandle,
        shutdown: broadcast::Sender<()>,
        security: HttpSecurity,
    ) -> Self {
        let workspace = server.cwd.clone();
        Self::new_for_workspace(server, workspace, shutdown, security)
            .await
            .unwrap()
    }

    pub(super) async fn new_for_workspace(
        server: AppServerHandle,
        cwd: PathBuf,
        shutdown: broadcast::Sender<()>,
        security: HttpSecurity,
    ) -> anyhow::Result<Self> {
        let launch = HttpLaunchContext {
            config: server.authored_profile().await,
            cwd,
            config_path: server.config_path.clone(),
            profile_was_present: server
                .config_path
                .as_ref()
                .is_some_and(|path| path.exists()),
            initial_session_dir: server.session_dir_path(),
        };
        Self::with_launch(launch, Some(server), shutdown, security)
    }

    /// No AgentRuntime, draft, session lease or saved-chat lookup is involved.
    pub(super) fn standalone(
        config: AppConfig,
        cwd: PathBuf,
        config_path: Option<PathBuf>,
        shutdown: broadcast::Sender<()>,
        security: HttpSecurity,
    ) -> anyhow::Result<Self> {
        let launch = HttpLaunchContext {
            config: Arc::new(config),
            cwd,
            profile_was_present: config_path.as_ref().is_some_and(|path| path.exists()),
            config_path,
            initial_session_dir: None,
        };
        Self::with_launch(launch, None, shutdown, security)
    }

    fn with_launch(
        launch: HttpLaunchContext,
        server: Option<AppServerHandle>,
        shutdown: broadcast::Sender<()>,
        security: HttpSecurity,
    ) -> anyhow::Result<Self> {
        let operations =
            Operations::start(&launch.config, &launch.cwd, launch.config_path.as_deref())?;
        let initial = server
            .as_ref()
            .zip(launch.initial_session_dir.as_deref())
            .map(|(server, dir)| (server, Arc::<Path>::from(session_key_ref(dir).as_ref())));
        let mut session_servers = HashMap::new();
        if let Some((server, key)) = &initial {
            session_servers.insert(key.clone(), (*server).clone());
        }
        let (activity_events, _) = broadcast::channel(1024);
        let state = Self {
            launch: Arc::new(launch),
            storage: server.as_ref().and_then(|server| server.storage.clone()),
            operations,
            usage_summaries: Arc::default(),
            operations_only: server.is_none(),
            managed_tui: false,
            session_lifecycle: Arc::default(),
            warm_models: WarmModels::default(),
            session_servers: Arc::new(Mutex::new(SessionServers {
                by_dir: session_servers,
                closing: false,
            })),
            activity_events,
            watched_sessions: Arc::new(StdMutex::new(HashSet::new())),
            shutdown,
            security,
        };
        if let Some((server, key)) = initial {
            state.watch_server(server, key);
        }
        Ok(state)
    }

    pub(super) fn activity_source(&self) -> broadcast::Sender<Arc<PublishedActivity>> {
        self.activity_events.clone()
    }

    /// `session_dir` is the canonical identity, including unmaterialized paths.
    /// A delete keeps this gate through settlement and storage removal, so a
    /// resume cannot reopen its retiring generation. Other sessions stay usable.
    pub(super) async fn lock_session_lifecycle(&self, session_dir: &Path) -> OwnedMutexGuard<()> {
        let gate = self
            .session_lifecycle
            .lock()
            .expect("session lifecycle lock")
            .gate(session_dir);
        gate.lock_owned().await
    }

    pub(super) async fn ensure_session_admission(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.session_servers.lock().await.closing,
            "HTTP service is shutting down"
        );
        Ok(())
    }

    pub(super) async fn remember_server(&self, server: AppServerHandle) -> anyhow::Result<()> {
        if let Some(session_dir) = server.session_dir_path() {
            let key = Arc::<Path>::from(session_key(session_dir));
            let mut sessions = self.session_servers.lock().await;
            if sessions.closing {
                drop(sessions);
                // A preparation that started earlier can lose the registration
                // race. Close that private handle; it never entered the service.
                server.shutdown().await;
                anyhow::bail!("HTTP service is shutting down");
            }
            sessions.by_dir.insert(key.clone(), server.clone());
            self.watch_server(&server, key.clone());
            drop(sessions);
            self.emit_session_activity_for_dir(&key).await;
        }
        Ok(())
    }

    /// Resolve caller spelling through live descriptors first. This also works
    /// before an admitted session has materialized its storage directory.
    pub(super) async fn resolve_session_dir(&self, path: PathBuf) -> anyhow::Result<PathBuf> {
        Ok(self.resolve_session_read(path).await?.0)
    }

    /// A successful cold Open supplies both the canonical path and the
    /// generation-bound reader. Read-only callers can use it after routing.
    pub(super) async fn resolve_session_read(
        &self,
        path: PathBuf,
    ) -> anyhow::Result<(PathBuf, Option<crate::core::SessionStore>)> {
        let key = session_key(path.clone());
        {
            let servers = self.session_servers.lock().await;
            if servers.by_dir.contains_key(key.as_path()) {
                return Ok((key, None));
            }
            // The journal locator is a compatibility alias, not a registry key.
            for (dir, server) in &servers.by_dir {
                if server
                    .runtime
                    .session_store()
                    .is_some_and(|store| session_key(store.journal_path()) == key)
                {
                    return Ok((dir.to_path_buf(), None));
                }
            }
        }
        let Some(storage) = self.storage.clone() else {
            return Ok((key, None));
        };
        let opened =
            tokio::task::spawn_blocking(move || crate::core::SessionStore::open(storage, path))
                .await?;
        // Missing/deleted paths still need their lifecycle gate before resume
        // or delete determines the authoritative outcome.
        Ok(match opened {
            Ok(store) => (session_key(store.session_dir().to_owned()), Some(store)),
            Err(_) => (key, None),
        })
    }

    pub(super) async fn remove_session_server(
        &self,
        session_dir: &Path,
    ) -> Option<AppServerHandle> {
        let key = session_key(session_dir.to_path_buf());
        self.watched_sessions
            .lock()
            .expect("session watcher lock")
            .remove(key.as_path());
        self.session_servers
            .lock()
            .await
            .by_dir
            .remove(key.as_path())
    }

    pub(super) async fn server_for_session_dir(
        &self,
        session_dir: &Path,
    ) -> Option<AppServerHandle> {
        self.server_for_key(&session_key_ref(session_dir)).await
    }

    async fn server_for_key(&self, key: &Path) -> Option<AppServerHandle> {
        self.session_servers.lock().await.by_dir.get(key).cloned()
    }

    pub(super) async fn close_session_admission(&self) -> Vec<AppServerHandle> {
        let mut sessions = self.session_servers.lock().await;
        sessions.closing = true;
        sessions.by_dir.values().cloned().collect()
    }

    #[cfg(test)]
    pub(super) async fn all_servers(&self) -> Vec<AppServerHandle> {
        self.session_servers
            .lock()
            .await
            .by_dir
            .values()
            .cloned()
            .collect()
    }

    pub(super) async fn emit_session_activity_for_dir(&self, session_dir: &Path) {
        // Label the publication with the same key that selected the server.
        let key = session_key_ref(session_dir);
        if let Some(server) = self.server_for_key(&key).await {
            publish_activity(&self.activity_events, &server, key.into_owned()).await;
        }
    }

    pub(super) async fn emit_session_activity_for_server(&self, server: &AppServerHandle) {
        if let Some(session_dir) = server.session_dir_path() {
            self.emit_session_activity_for_dir(&session_dir).await;
        }
    }

    // The watcher follows the registered key, not a new resolution of the
    // caller's locator. Activity and retirement use this same registry entry.
    fn watch_server(&self, server: &AppServerHandle, session_dir: Arc<Path>) {
        {
            let mut watched = self
                .watched_sessions
                .lock()
                .expect("watched session lock poisoned");
            if !watched.insert(session_dir.clone()) {
                return;
            }
        }

        let registry = Arc::downgrade(&self.session_servers);
        let watched = Arc::downgrade(&server.inner);
        let mut warm = self.warm_models.watch();
        let activity = self.activity_events.clone();
        let mut shutdown = self.shutdown.subscribe();
        let mut events = server.events.subscribe_events();
        tokio::spawn(async move {
            let registered_server = async || {
                let registry = registry.upgrade()?;
                let servers = registry.lock().await;
                servers
                    .by_dir
                    .get(session_dir.as_ref())
                    .filter(|server| Arc::as_ptr(&server.inner) == watched.as_ptr())
                    .cloned()
            };
            let Some(server) = registered_server().await else {
                return;
            };
            let mut idle = server.watch_worker_idle().await;
            drop(server);
            let first_deadline = |since: tokio::time::Instant| (since, since + WORKER_IDLE_TIMEOUT);
            let mut reclaim = idle.borrow_and_update().map(first_deadline);
            loop {
                let wait_until_idle = async {
                    match reclaim {
                        Some((_, deadline)) => warm.wait_until(deadline).await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    biased;
                    _ = shutdown.recv() => break,
                    changed = idle.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        warm.clear();
                        reclaim = idle.borrow_and_update().map(first_deadline);
                    }
                    _ = wait_until_idle => {
                        let (since, _) = reclaim.take().expect("idle deadline");
                        let Some(server) = registered_server().await else {
                            break;
                        };
                        // Recheck under the normal admission lock even on displacement.
                        // No other watcher may directly retire this chat's workers.
                        warm.clear();
                        match server.retire_workers(Some(since), Some(&mut warm)).await {
                            Ok((_, next)) => reclaim = next.map(|deadline| (since, deadline)),
                            Err(error) => {
                                warm.clear();
                                eprintln!("warning: could not release idle component workers: {error:#}");
                            }
                        }
                    }
                    received = events.recv() => {
                        let (update, stop, reloaded) = match received {
                            Ok(event) => (
                                app_event_affects_session_activity(&event.event),
                                matches!(&*event.event, AppServerEvent::Shutdown),
                                matches!(&*event.event, AppServerEvent::ModulesReloaded { .. }),
                            ),
                            Err(broadcast::error::RecvError::Lagged(_)) => (true, false, true),
                            Err(broadcast::error::RecvError::Closed) => break,
                        };
                        if update || reloaded {
                            let Some(server) = registered_server().await else {
                                break;
                            };
                            if reloaded {
                                // A replacement starts fresh workers even if an old
                                // idle deadline already elapsed. Observe publication
                                // outside the profile and settings locks.
                                server.rearm_idle_worker_retirement().await;
                            }
                            if update {
                                publish_activity(&activity, &server, session_dir.to_path_buf()).await;
                            }
                        }
                        if stop {
                            break;
                        }
                    }
                }
            }
        });
    }
}

/// One publication is shared by all SSE subscriptions. It needs no wire
/// buffer unless a receiver actually polls it.
pub(super) struct PublishedActivity {
    event: AppServerEvent,
    frame: OnceLock<Bytes>,
}

impl PublishedActivity {
    pub(super) fn sse_frame(&self, encode: impl FnOnce(&AppServerEvent) -> Bytes) -> Bytes {
        self.frame.get_or_init(|| encode(&self.event)).clone()
    }
}

async fn publish_activity(
    activity_events: &broadcast::Sender<Arc<PublishedActivity>>,
    server: &AppServerHandle,
    session_dir: PathBuf,
) {
    let activity = server.current_session_activity().await;
    let _ = activity_events.send(Arc::new(PublishedActivity {
        event: AppServerEvent::SessionActivityUpdated {
            session_dir,
            activity,
        },
        frame: OnceLock::new(),
    }));
}

fn app_event_affects_session_activity(event: &AppServerEvent) -> bool {
    matches!(
        event,
        AppServerEvent::UserMessageSubmitted { .. }
            | AppServerEvent::ExecutionUpdated { .. }
            | AppServerEvent::TurnOutput { .. }
            | AppServerEvent::ApprovalRequested { .. }
            | AppServerEvent::ApprovalResolved { .. }
            | AppServerEvent::UserInputRequested { .. }
            | AppServerEvent::UserInputResolved { .. }
            | AppServerEvent::Error { .. }
            | AppServerEvent::Shutdown
    )
}

pub(super) fn session_key(session_dir: PathBuf) -> PathBuf {
    match session_key_ref(&session_dir) {
        Cow::Owned(canonical) => canonical,
        Cow::Borrowed(_) => session_dir,
    }
}

pub(super) fn session_key_ref(session_dir: &Path) -> Cow<'_, Path> {
    crate::core::canonicalize_session_dir_ref(session_dir)
        .map_or(Cow::Borrowed(session_dir), Cow::Owned)
}
