use proteus_module_protocol::{UnaryProcessContract, UnaryProcessFamily};
use proteus_module_sdk::aggregate::Aggregate;
use std::{path::Path, sync::Arc};

pub(crate) const AGGREGATE_SLOT: &str = Aggregate::CONTRACT.authority().slot;

/// Built-in application domains opt into only their own trusted contracts.
pub(crate) fn families(config: &AppConfig) -> &'static [&'static UnaryProcessContract] {
    if config.app_server.standalone_operations.is_some() {
        &[Aggregate::CONTRACT]
    } else {
        &[]
    }
}

use proteus_contracts::{
    aggregate_lab::{AggregateAdmitted, AggregateCompleted},
    app_protocol::execution::{ExecutionResult, SubmitAggregateExecution},
};

use crate::{core::AppConfig, domain::ExecutionId, domain_observers::DomainObservers};

#[cfg(unix)]
pub(crate) mod reports;
#[cfg(unix)]
pub(crate) use unix::{read, submit};

pub(crate) fn observations()
-> impl Iterator<Item = proteus_contracts::contracts::domain_observer::ObservationDeclaration> {
    proteus_contracts::aggregate_lab::observation_declarations()
        .into_iter()
        .chain(proteus_contracts::app_protocol::execution::report_observations())
}

/// Pin the full program selection and its subscriptions together. Reads and
/// retries need only the settings, never an invocation of the producer.
pub(crate) struct Generation {
    settings: crate::core::StandaloneOperationsConfig,
    observers: DomainObservers,
    #[cfg(unix)]
    compute: crate::aggregate_execution::Selection,
}

impl Generation {
    pub(crate) fn from_config(config: &AppConfig, cwd: &Path) -> anyhow::Result<Option<Arc<Self>>> {
        let Some(settings) = &config.app_server.standalone_operations else {
            return Ok(None);
        };
        // A mixed chat profile already admitted its catalog. The common
        // built-in selection does not need a second set of process launchers.
        let catalog = if config.modules.session_storage.is_some()
            && settings.aggregate.component().is_none()
            && settings.observers.is_empty()
        {
            crate::core::ModuleCatalog::new()
        } else {
            crate::core::ModuleCatalog::from_config(config)?
        };
        Ok(Some(Arc::new(Self {
            settings: settings.clone(),
            observers: DomainObservers::bind(config, cwd, &catalog, &[])?,
            #[cfg(unix)]
            compute: crate::aggregate_execution::Selection::new(
                &settings.aggregate,
                &catalog,
                cwd,
            )?,
        })))
    }

    /// An explicit change to a running profile must handshake before it
    /// displaces a working generation. Cold reads do not require preflight.
    pub(crate) async fn preflight(&self) -> anyhow::Result<()> {
        #[cfg(unix)]
        self.compute.bind().await?;
        Ok(())
    }
}

#[derive(Debug)]
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) enum OperationError {
    Disabled,
    InvalidInput(String),
    Conflict,
    Unavailable(anyhow::Error),
}

#[cfg(not(unix))]
pub(crate) async fn submit(
    _: Option<Arc<Generation>>,
    _: Option<&Path>,
    _: SubmitAggregateExecution,
) -> Result<ExecutionResult, OperationError> {
    Err(OperationError::Disabled)
}

#[cfg(not(unix))]
pub(crate) async fn read(
    _: Option<Arc<Generation>>,
    _: Option<&Path>,
    _: ExecutionId,
    _: impl Send + 'static,
) -> Result<Option<ExecutionResult>, OperationError> {
    Err(OperationError::Disabled)
}

#[cfg(unix)]
mod unix {
    use std::{
        fs::{self, DirBuilder, File},
        io::ErrorKind,
        os::unix::fs::DirBuilderExt,
        path::PathBuf,
        sync::{LazyLock, Mutex},
    };

    use anyhow::{Context, ensure};
    use proteus_contracts::{
        aggregate_lab::AggregateBatch,
        record_store::{RecordStoreFormat, RecordStoreReceipt, execution_log::ExecutionLogRead},
    };
    use proteus_kernel::CancellationToken;

    use super::*;
    use crate::{
        aggregate_execution::{Admission, EventStore, check_directory, input_digest, stable_uuid},
        core::{StandaloneOperationsConfig, StandaloneStorage, physical_config_path},
        path_gates::PathGates,
    };

    static SUBMISSIONS: LazyLock<Mutex<PathGates>> = LazyLock::new(Mutex::default);

    impl From<anyhow::Error> for OperationError {
        fn from(error: anyhow::Error) -> Self {
            Self::Unavailable(error)
        }
    }

    pub(crate) async fn submit(
        generation: Option<Arc<Generation>>,
        config_path: Option<&Path>,
        request: SubmitAggregateExecution,
    ) -> Result<ExecutionResult, OperationError> {
        let generation = generation.ok_or(OperationError::Disabled)?;
        let settings = &generation.settings;
        if request.submission_id.is_nil() {
            return Err(OperationError::InvalidInput(
                "submission ID must not be nil".into(),
            ));
        }
        let batch = AggregateBatch {
            values: request.values,
        };
        batch
            .validate()
            .map_err(|error| OperationError::InvalidInput(error.to_string()))?;
        let id = ExecutionId::from_uuid(stable_uuid(&(
            "proteus.operations.aggregate.submission/v1",
            request.submission_id,
        ))?);
        let digest = input_digest(&batch)?;
        let store = open_store(settings, config_path, id)?;
        let gate = SUBMISSIONS
            .lock()
            .map_err(|_| anyhow::anyhow!("standalone submission lock poisoned"))?
            .gate(store.event_root.clone());

        // A disconnected client may retry with its original key. Keep this bounded
        // operation alive after the response future is dropped.
        tokio::spawn(async move {
            let submission = gate.lock_owned().await;
            // A repeat never needs a working provider. Handshake before the
            // reservation so a missing executable cannot strand a submission.
            let computation = if present(&store.event_root)? {
                None
            } else {
                Some(generation.compute.bind().await?)
            };
            if let Some(computation) = computation
                && store.reserve()?
            {
                let count = batch.values.len() as u32;
                let receipt = store
                    .run_reserved(
                        computation,
                        batch,
                        digest,
                        CancellationToken::new(),
                        |execution_id| {
                            generation.observers.publish(|| AggregateAdmitted {
                                execution_id,
                                count,
                            });
                            Ok(())
                        },
                    )
                    .await?;
                drop(submission);
                generation.observers.publish(|| AggregateCompleted {
                    execution_id: id,
                    result: receipt.accepted.result.clone(),
                });
                return Ok(completed(id, receipt));
            }
            match store.read_result(Some(digest.clone()), ()).await? {
                ExecutionLogRead::InputConflict {} => Err(OperationError::Conflict),
                ExecutionLogRead::Unconfirmed {} => {
                    Ok(ExecutionResult::Pending { execution_id: id })
                }
                ExecutionLogRead::VerifiedAccepted { receipt }
                    if receipt.accepted.input_sha256 == digest =>
                {
                    Ok(completed(id, receipt))
                }
                ExecutionLogRead::VerifiedAccepted { .. } => Err(OperationError::Conflict),
            }
        })
        .await
        .context("standalone submission task failed")?
    }

    pub(crate) async fn read(
        generation: Option<Arc<Generation>>,
        config_path: Option<&Path>,
        id: ExecutionId,
        admission_guard: impl Send + 'static,
    ) -> Result<Option<ExecutionResult>, OperationError> {
        let generation = generation.ok_or(OperationError::Disabled)?;
        let settings = &generation.settings;
        let root = resolve_root(settings, config_path)?;
        if !present(&root)? {
            return Ok(None);
        }
        check_directory(&root)?;
        let store = bind_store(settings, config_path, root, id)?;
        if !present(&store.event_root)? {
            return Ok(None);
        }
        let gate = SUBMISSIONS
            .lock()
            .map_err(|_| anyhow::anyhow!("standalone submission lock poisoned"))?
            .gate(store.event_root.clone());
        let _submission = gate.lock_owned().await;
        Ok(Some(
            match store.read_result(None, admission_guard).await? {
                ExecutionLogRead::InputConflict {} => {
                    return Err(OperationError::Unavailable(anyhow::anyhow!(
                        "unexpected input conflict"
                    )));
                }
                ExecutionLogRead::Unconfirmed {} => ExecutionResult::Pending { execution_id: id },
                ExecutionLogRead::VerifiedAccepted { receipt } => completed(id, receipt),
            },
        ))
    }

    fn completed(id: ExecutionId, receipt: RecordStoreReceipt) -> ExecutionResult {
        ExecutionResult::Completed {
            execution_id: id,
            result: receipt.accepted.result,
        }
    }

    fn open_store(
        settings: &StandaloneOperationsConfig,
        config_path: Option<&Path>,
        id: ExecutionId,
    ) -> anyhow::Result<EventStore> {
        let root = resolve_root(settings, config_path)?;
        let parent = root
            .parent()
            .context("standalone operation root requires a parent")?;
        match DirBuilder::new().mode(0o700).create(&root) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error).context("create standalone operation root"),
        }
        check_directory(&root)?;
        File::open(parent)?
            .sync_all()
            .context("sync standalone operation root")?;
        bind_store(settings, config_path, root, id)
    }

    fn bind_store(
        settings: &StandaloneOperationsConfig,
        config_path: Option<&Path>,
        root: PathBuf,
        id: ExecutionId,
    ) -> anyhow::Result<EventStore> {
        let worker = match &settings.store_worker {
            Some(worker) => resolve_profile_path(worker, config_path)?,
            None => std::env::current_exe()?.with_file_name("proteus-session-storage-module"),
        }
        .canonicalize()
        .context("resolve standalone operation storage worker")?;
        ensure!(
            !worker.starts_with(&root),
            "storage worker must be outside its operation root"
        );
        let format = match settings.storage {
            StandaloneStorage::Jsonl => RecordStoreFormat::JsonlExecutionLogV1,
            StandaloneStorage::Sqlite => RecordStoreFormat::SqliteExecutionLogV1,
        };
        Ok(EventStore::new(
            root,
            worker,
            Admission::for_execution(id, format)?,
        ))
    }

    pub(super) fn resolve_root(
        settings: &StandaloneOperationsConfig,
        config_path: Option<&Path>,
    ) -> anyhow::Result<PathBuf> {
        let path = resolve_profile_path(&settings.root, config_path)?;
        let name = path
            .file_name()
            .context("standalone operation root requires a directory name")?;
        let parent = path
            .parent()
            .context("standalone operation root requires a parent")?;
        Ok(parent.canonicalize()?.join(name))
    }

    fn resolve_profile_path(path: &Path, config_path: Option<&Path>) -> anyhow::Result<PathBuf> {
        if path.is_absolute() {
            return Ok(path.to_path_buf());
        }
        let config = physical_config_path(
            config_path.context("relative operation paths require a profile file")?,
        );
        let config = config
            .canonicalize()
            .context("resolve standalone operation profile")?;
        let directory = config
            .parent()
            .context("standalone operation profile has no parent")?;
        Ok(directory.join(path))
    }

    pub(super) fn present(path: &Path) -> anyhow::Result<bool> {
        match fs::symlink_metadata(path) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error).context("inspect standalone operation storage"),
        }
    }
}
