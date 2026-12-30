use super::*;
use proteus_contracts::{app_protocol::AppSessionSummary, contracts::StorageSessionSummary};

pub(crate) fn list(
    service: StorageService,
    config_root: &Path,
    workspace_path: Option<&Path>,
    audit: bool,
) -> Result<Vec<AppSessionSummary>> {
    list_entries(service, config_root, workspace_path, audit)?
        .into_iter()
        .map(|entry| catalog_summary(entry.descriptor, entry.message_count, entry.preview))
        .collect()
}

/// Discover ordered locators for a strict audit without building display rows.
/// Opening each locator remains the caller's responsibility.
pub fn list_session_locations_for_audit(
    service: StorageService,
    config_root: &Path,
    workspace_path: Option<&Path>,
) -> Result<Vec<(SessionId, PathBuf)>> {
    list_entries(service, config_root, workspace_path, true)?
        .into_iter()
        .map(|entry| {
            let descriptor = entry.descriptor;
            Ok((
                descriptor.session.session_id,
                catalog_locator(descriptor.local_path)?,
            ))
        })
        .collect()
}

fn list_entries(
    service: StorageService,
    config_root: &Path,
    workspace_path: Option<&Path>,
    audit: bool,
) -> Result<Vec<StorageSessionSummary>> {
    let Response::Sessions { sessions } = service.execute_blocking(Request::List {
        config_root: config_root.to_owned(),
        workspace_path: workspace_path.map(Path::to_owned),
        audit,
    })?
    else {
        bail!("storage returned an unexpected catalog response")
    };
    Ok(sessions)
}

/// Keep the descriptor's creation time beside the display row until the
/// HTTP catalog has merged live sessions. It is not part of the wire DTO.
pub(crate) fn list_display(
    service: StorageService,
    config_root: &Path,
    workspace_path: Option<&Path>,
) -> Result<Vec<(Option<i64>, AppSessionSummary)>> {
    let row = |descriptor: StorageSessionDescriptor, count, preview| {
        let created = descriptor.created_at_ms;
        catalog_summary(descriptor, count, preview).map(|summary| (Some(created), summary))
    };
    if !service.supports_display_tail() {
        return list_entries(service, config_root, workspace_path, false)?
            .into_iter()
            .map(|entry| row(entry.descriptor, entry.message_count, entry.preview))
            .collect();
    }
    // Interactive catalogs tolerate absent or stale display hints. Opening
    // a session, not listing it, validates the history.
    candidates(service.clone(), config_root, workspace_path)?
        .into_iter()
        .map(|descriptor| {
            let (message_count, preview) =
                RemoteSessionStore::catalog_hint(&service, &descriptor).unwrap_or_default();
            row(descriptor, message_count, preview)
        })
        .collect()
}

fn catalog_summary(
    mut descriptor: StorageSessionDescriptor,
    message_count: usize,
    preview: Option<String>,
) -> Result<AppSessionSummary> {
    let session_dir = catalog_locator(descriptor.local_path.take())?;
    let parent = descriptor.parent_session_id;
    Ok(project_summary(
        descriptor,
        session_dir,
        parent,
        message_count,
        preview,
    ))
}

// Storage supplies shared metadata, but each caller selects its own
// display locator and inherited parent identity.
pub(super) fn project_summary(
    descriptor: StorageSessionDescriptor,
    session_dir: PathBuf,
    parent: Option<SessionId>,
    message_count: usize,
    preview: Option<String>,
) -> AppSessionSummary {
    let mut summary = AppSessionSummary::new(
        session_dir,
        descriptor.session.session_id,
        descriptor.workspace_path,
        message_count,
        u64::try_from(descriptor.updated_at_ms).ok(),
        preview,
    );
    summary.parent_session_id = parent;
    summary
}

fn catalog_locator(path: Option<PathBuf>) -> Result<PathBuf> {
    path.ok_or_else(|| anyhow!("storage catalog has no display locator"))
}

/// Provisional display discovery. Canonical validation happens after selection.
pub(crate) fn candidates(
    service: StorageService,
    config_root: &Path,
    workspace_path: Option<&Path>,
) -> Result<Vec<proteus_contracts::contracts::StorageSessionDescriptor>> {
    let Response::Candidates { sessions } = service.execute_blocking(Request::ListCandidates {
        config_root: config_root.to_owned(),
        workspace_path: workspace_path.map(Path::to_owned),
    })?
    else {
        bail!("storage returned an unexpected candidate response")
    };
    Ok(sessions)
}

fn updates() -> &'static tokio::sync::watch::Sender<u64> {
    static UPDATES: std::sync::OnceLock<tokio::sync::watch::Sender<u64>> =
        std::sync::OnceLock::new();
    UPDATES.get_or_init(|| tokio::sync::watch::channel(0).0)
}

pub(crate) fn subscribe_updates() -> tokio::sync::watch::Receiver<u64> {
    updates().subscribe()
}
pub(super) fn notify_update() {
    updates().send_modify(|revision| *revision = revision.wrapping_add(1));
}

impl RemoteSessionStore {
    pub(crate) fn validate_owned_delete_scope(
        &self,
        config_root: &Path,
        workspace: &Path,
    ) -> Result<()> {
        let workspace = std::fs::canonicalize(workspace)?;
        ensure!(
            self.descriptor.workspace_path == workspace,
            "session belongs to another workspace"
        );
        let root = crate::core::canonicalize_session_dir_path(config_root.to_owned())?;
        if self.created_root.as_ref() == Some(&root) {
            return Ok(());
        }
        let present = if self.service.supports_display_tail() {
            candidates(self.service.clone(), &root, Some(&workspace))?
                .iter()
                .any(|entry| {
                    entry.session == self.descriptor.session
                        && entry.local_path == self.descriptor.local_path
                })
        } else {
            list(self.service.clone(), &root, Some(&workspace), false)?
                .iter()
                .any(|entry| {
                    entry.session_id == self.session_id() && entry.session_dir == self.session_dir()
                })
        };
        ensure!(
            present,
            "session is outside the configured workspace catalog"
        );
        Ok(())
    }

    pub(crate) async fn delete_owned(&self, config_root: &Path, workspace: &Path) -> Result<bool> {
        let store = self.clone();
        let root = config_root.to_owned();
        let workspace = workspace.to_owned();
        tokio::task::spawn_blocking(move || store.validate_owned_delete_scope(&root, &workspace))
            .await??;
        self.delete(true).await?;
        Ok(true)
    }
}

pub(crate) async fn delete(
    service: StorageService,
    config_root: &Path,
    workspace: Option<&Path>,
    path: PathBuf,
) -> Result<bool> {
    let root = config_root.to_owned();
    let cwd = workspace.map(Path::to_owned);
    let store = tokio::task::spawn_blocking(move || {
        let root = crate::core::canonicalize_session_dir_path(root)?;
        let store = RemoteSessionStore::open(service, path)?;
        if let Some(cwd) = cwd {
            ensure!(
                store.descriptor.workspace_path == std::fs::canonicalize(cwd)?,
                "session belongs to another workspace"
            );
        }
        if !store.service.supports_delete_closed() {
            store.validate_owned_delete_scope(&root, &store.descriptor.workspace_path)?;
        }
        Ok::<_, anyhow::Error>((root, store))
    })
    .await?;
    match store {
        Ok((root, store)) => {
            if store.service.supports_delete_closed() {
                let response = store
                    .service
                    .execute(Request::DeleteClosed {
                        config_root: root,
                        session: store.descriptor.session.clone(),
                        operation_id: uuid::Uuid::new_v4(),
                    })
                    .await?;
                ensure!(
                    matches!(response, Response::Done),
                    "storage returned an unexpected deletion response"
                );
                notify_update();
            } else {
                store.delete(false).await?;
            }
            Ok(true)
        }
        Err(error)
            if error.downcast_ref::<proteus_contracts::contracts::SessionStorageFailure>()
                == Some(&proteus_contracts::contracts::SessionStorageFailure::MissingSession) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}
