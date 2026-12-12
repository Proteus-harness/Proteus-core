use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use super::{AgentAppServer, AppServerHandle, storage_launch::StorageLaunch};
use crate::core::AppConfig;
use anyhow::Result;

pub(super) async fn launch_selected(
    config: Arc<AppConfig>,
    cwd: PathBuf,
    config_path: Option<&Path>,
    resume: Option<PathBuf>,
    fresh: bool,
) -> Result<AppServerHandle> {
    anyhow::ensure!(
        !(fresh && resume.is_some()),
        "fresh session conflicts with explicit resume"
    );
    if let Some(session_dir) = resume {
        AgentAppServer::launch_resumed_shared(config, cwd, config_path, session_dir).await
    } else if fresh {
        AgentAppServer::launch_shared(config, cwd, config_path).await
    } else {
        AgentAppServer::launch_or_resume_latest_shared(config, cwd, config_path).await
    }
}

/// Select an initial HTTP handle without coupling the supervisor's default
/// workspace to a best-effort saved chat. Explicit CLI choices stay strict.
pub(super) async fn launch_http_selected(
    config: AppConfig,
    cwd: PathBuf,
    config_path: Option<&Path>,
    resume: Option<PathBuf>,
    fresh: bool,
    preferred: Option<PathBuf>,
) -> Result<(AppServerHandle, PathBuf, Option<Arc<StorageLaunch>>)> {
    anyhow::ensure!(
        !(fresh && resume.is_some()),
        "fresh session conflicts with explicit resume"
    );
    let config = Arc::new(config);
    let (storage, launch) = StorageLaunch::start(config.clone(), &cwd, config_path).await?;
    let use_session_workspace = |server: AppServerHandle| {
        let workspace = server.cwd.clone();
        (server, workspace, launch.clone())
    };
    if let Some(path) = resume {
        // Explicit choices never consult the Desktop hint or its fallback.
        drop(preferred);
        let storage =
            storage.ok_or_else(|| anyhow::anyhow!("no session storage module is selected"))?;
        return AgentAppServer::launch_resumed_with_storage(
            config,
            cwd,
            config_path,
            path,
            storage,
        )
        .await
        .map(use_session_workspace);
    }

    let preferred = preferred.filter(|p| !fresh && p.is_absolute());
    let Some(path) = preferred else {
        let server = if fresh {
            AgentAppServer::launch_http_draft(config, cwd, config_path, storage, None).await?
        } else {
            AgentAppServer::launch_or_resume_latest_with_storage(
                config,
                cwd,
                config_path,
                storage,
                true,
            )
            .await?
        };
        return Ok(use_session_workspace(server));
    };

    let storage =
        storage.ok_or_else(|| anyhow::anyhow!("no session storage module is selected"))?;
    #[cfg(feature = "memory-diagnostics")]
    crate::memory_diagnostics::point("startup.http.preferred.storage_ready", &[]);
    let attempt = async {
        let selected = storage.clone();
        let prepared = tokio::task::spawn_blocking(move || {
            let prepared = crate::core::PreparedSession::from_dir_for_http(selected, path.clone())?;
            // Desktop accepts exactly the saved directory, not a journal alias.
            anyhow::ensure!(
                prepared.session_dir() == path,
                "not the saved session directory"
            );
            Ok::<_, anyhow::Error>(prepared)
        })
        .await??;
        #[cfg(feature = "memory-diagnostics")]
        crate::memory_diagnostics::point("startup.http.preferred.session_prepared", &[]);
        AgentAppServer::launch_prepared_with_storage(
            config.clone(),
            cwd.clone(),
            config_path,
            prepared,
            storage.clone(),
            None,
        )
        .await
    }
    .await;
    let server = match attempt {
        Ok(server) => server,
        Err(error) => {
            eprintln!("warning: could not restore preferred HTTP session: {error:#}");
            AgentAppServer::launch_or_resume_latest_with_storage(
                config,
                cwd.clone(),
                config_path,
                Some(storage),
                true,
            )
            .await?
        }
    };
    Ok((server, cwd, launch))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fresh_start_ignores_previous_history_while_default_resumes() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let config = crate::test_model::config();
        let original = launch_selected(
            config.clone().into(),
            dir.path().to_owned(),
            Some(&config_path),
            None,
            true,
        )
        .await
        .unwrap();
        original
            .send_user_message("previous task".into())
            .await
            .unwrap();
        let old_id = original.session_id();
        let resumed = launch_selected(
            config.clone().into(),
            dir.path().to_owned(),
            Some(&config_path),
            None,
            false,
        )
        .await
        .unwrap();
        assert_eq!(resumed.session_id(), old_id);
        assert!(!resumed.runtime.history().await.unwrap().is_empty());
        let fresh = launch_selected(
            config.clone().into(),
            dir.path().to_owned(),
            Some(&config_path),
            None,
            true,
        )
        .await
        .unwrap();
        assert_ne!(fresh.session_id(), old_id);
        assert!(fresh.runtime.history().await.unwrap().is_empty());
        assert!(
            launch_selected(
                config.into(),
                dir.path().to_owned(),
                Some(&config_path),
                original.session_dir_path(),
                true
            )
            .await
            .is_err()
        );
    }
}
