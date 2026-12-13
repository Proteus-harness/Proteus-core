//! One creation preference per physical profile and inline agent. Never fold
//! it into AppConfig: hot saves, watcher reloads and new admissions must still
//! compare the complete source binding, and must share the original service.
use std::{
    fs::File,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

use anyhow::{Context, Result, ensure};
use proteus_contracts::app_protocol::http::{SetStorageLaunchRequest, StorageLaunchSnapshot};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    core::{
        AppConfig, ModuleCatalog, StorageService, config_selection, physical_config_path,
        session_storage_binding,
    },
    digest_hex::json_sha256_hex,
    domain::ConfigValueSchema,
};

const SLOT: &str = "session_storage";
const FIELD: &str = "new_conversations";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Preference {
    revision: Uuid,
    binding_sha256: String,
    // Keep a revision after cancellation, even when following the base profile.
    new_conversations: Option<bool>,
}

pub(super) struct StorageLaunch {
    agent: Uuid,
    file: PathBuf,
    binding: String,
    module_id: String,
    // Omitted settings inherit the selected worker's declared default.
    source: Option<bool>,
    current: Option<bool>,
    worker_default: OnceLock<bool>,
}

impl StorageLaunch {
    /// Only the selected worker receives a clone with the startup choice. Even
    /// explicit resume and preferred-session fallback use that same worker.
    pub(super) async fn start(
        config: Arc<AppConfig>,
        cwd: &Path,
        path: Option<&Path>,
    ) -> Result<(Option<StorageService>, Option<Arc<Self>>)> {
        let path = path.map(Path::to_owned);
        let cwd = cwd.to_owned();
        tokio::task::spawn_blocking(move || {
            let mut settings = path
                .as_deref()
                .and_then(|path| Self::from_source(&config, path).ok());
            let mut worker = config;
            if let Some(settings) = &mut settings
                && settings.configure_worker(&mut worker, &cwd).is_err()
            {
                // A damaged optional preference must not prevent recovery of
                // existing sessions. The settings endpoint reports the error.
                eprintln!("warning: cannot apply storage launch preference, using profile");
            }
            let service = ModuleCatalog::selected_session_storage(&worker, &cwd)?;
            Ok((service, settings.map(Arc::new)))
        })
        .await
        .context("session storage startup task failed")?
    }

    fn configure_worker(&mut self, worker: &mut Arc<AppConfig>, cwd: &Path) -> Result<()> {
        let Some(value) = self
            .read()?
            .filter(|p| p.binding_sha256 == self.binding)
            .and_then(|p| p.new_conversations)
        else {
            return Ok(());
        };
        self.require_support(worker, cwd)?;
        let mut export = worker.process_export_config(SLOT, &self.module_id)?;
        export[FIELD] = value.into();
        Arc::make_mut(worker)
            .module_config
            .entry(SLOT.into())
            .or_default()
            .insert(self.module_id.clone(), export);
        self.current = Some(value);
        Ok(())
    }

    fn from_source(config: &AppConfig, path: &Path) -> Result<Self> {
        let module_id = config
            .modules
            .session_storage
            .as_deref()
            .context("no session storage module is selected")?;
        let source = config
            .process_export_config(SLOT, module_id)?
            .get(FIELD)
            .map(|v| v.as_bool().context("invalid new_conversations"))
            .transpose()?;
        let physical = physical_config_path(path).canonicalize()?;
        let selection = config_selection(path)?;
        // Non-config extension, including for directory profiles. Keep the lock
        // beside it so an atomic replacement never moves a writer's lock away.
        let suffix = if selection.is_empty() {
            String::new()
        } else {
            format!("-{}", json_sha256_hex(&selection)?)
        };
        let file = if physical.is_dir() {
            physical.join(format!(".proteus-storage-launch{suffix}"))
        } else {
            let mut name = std::ffi::OsString::from(".");
            name.push(physical.file_name().context("profile has no filename")?);
            name.push(format!(".proteus-storage-launch{suffix}"));
            physical.with_file_name(name)
        };
        let binding = json_sha256_hex(&(
            physical.as_os_str().as_encoded_bytes(),
            selection,
            session_storage_binding(config)?,
        ))?;
        Ok(Self {
            agent: Uuid::new_v4(),
            file,
            binding,
            module_id: module_id.to_owned(),
            source,
            current: source,
            worker_default: OnceLock::new(),
        })
    }

    fn require_support(&self, config: &AppConfig, cwd: &Path) -> Result<()> {
        if self.worker_default.get().is_some() {
            return Ok(());
        }
        let owner = config
            .components
            .iter()
            .find(|(_, component)| {
                component
                    .exports()
                    .any(|(slot, id, _)| slot == SLOT && id == self.module_id)
            })
            .context("storage export is unavailable")?
            .0;
        let catalog = ModuleCatalog::from_config(config)?;
        let manifest = catalog
            .components
            .iter()
            .find(|c| c.component_id() == owner)
            .context("storage component is unavailable")?
            .discovery_manifest(&cwd.canonicalize()?)?;
        let schema = manifest
            .exports
            .iter()
            .find(|e| e.slot == SLOT && e.module_id == self.module_id)
            .and_then(|e| e.config_schema.as_ref());
        let default = schema
            .and_then(|s| s.fields.iter().find(|field| field.key == FIELD))
            .filter(|field| matches!(field.value, ConfigValueSchema::Boolean {}))
            .and_then(|field| field.default.as_ref()?.as_bool())
            .context("storage does not offer a new chat format")?;
        let _ = self.worker_default.set(default);
        Ok(())
    }

    fn read(&self) -> Result<Option<Preference>> {
        let metadata = match self.file.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            other => other?,
        };
        ensure!(
            metadata.is_file() && metadata.len() <= 4096,
            "invalid storage launch preference"
        );
        Ok(Some(serde_json::from_slice(&std::fs::read(&self.file)?)?))
    }

    fn profile_value(&self) -> Result<bool> {
        self.source
            .or_else(|| self.worker_default.get().copied())
            .context("storage format has not been discovered")
    }

    fn snapshot(&self, saved: Option<&Preference>) -> Result<StorageLaunchSnapshot> {
        let stale = saved
            .is_some_and(|p| p.new_conversations.is_some() && p.binding_sha256 != self.binding);
        let source = self.profile_value()?;
        Ok(StorageLaunchSnapshot {
            module_id: self.module_id.clone(),
            current_new_conversations: self.current.unwrap_or(source),
            next_new_conversations: saved
                .filter(|_| !stale)
                .and_then(|p| p.new_conversations)
                .unwrap_or(source),
            stale,
            revision: json_sha256_hex(&(self.agent, saved))?,
        })
    }

    /// None means a stale client. The stable file lock also serializes agents
    /// in distinct processes. Readers see either complete revision by rename.
    fn update(&self, command: SetStorageLaunchRequest) -> Result<Option<StorageLaunchSnapshot>> {
        let mut lock = self.file.as_os_str().to_owned();
        lock.push(".lock");
        let lock = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(lock)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
        let previous = self.read()?;
        let current = self.snapshot(previous.as_ref())?;
        if command.expected_revision != current.revision {
            return Ok(None);
        }
        if !current.stale && command.new_conversations == current.next_new_conversations {
            return Ok(Some(current));
        }
        let next = Preference {
            revision: Uuid::new_v4(),
            binding_sha256: self.binding.clone(),
            new_conversations: (command.new_conversations != self.profile_value()?)
                .then_some(command.new_conversations),
        };
        let parent = self.file.parent().context("missing profile directory")?;
        let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
        temporary.write_all(&serde_json::to_vec(&next)?)?;
        temporary.as_file().sync_all()?;
        temporary.persist(&self.file)?;
        #[cfg(unix)]
        File::open(parent)?.sync_all()?;
        Ok(Some(self.snapshot(Some(&next))?))
    }

    pub(super) async fn settings(
        self: &Arc<Self>,
        path: &Path,
        cwd: &Path,
        command: Option<SetStorageLaunchRequest>,
    ) -> Result<Option<StorageLaunchSnapshot>> {
        let guard = super::config_builder::path_lock(path)?.lock_owned().await;
        let profile = AppConfig::load(Some(path)).await?;
        let this = self.clone();
        let path = path.to_owned();
        let cwd = cwd.to_owned();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let fresh = Self::from_source(&profile, &path)?;
            ensure!(
                fresh.file == this.file && fresh.binding == this.binding,
                "storage profile changed; restart the agent before changing the new chat format"
            );
            this.require_support(&profile, &cwd)?;
            match command {
                Some(command) => this.update(command),
                None => Ok(Some(this.snapshot(this.read()?.as_ref())?)),
            }
        })
        .await?
    }
}
