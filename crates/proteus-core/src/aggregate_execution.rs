//! Shared admission, invocation and durable receipt for a typed calculation.
mod compute;
mod provider;
use compute::Computation;
pub(crate) use compute::Selection;

use anyhow::{Context, Result, bail, ensure};
use proteus_contracts::{
    aggregate_lab::{AggregateBatch, PROGRAM},
    domain::ExecutionId,
    record_store::{
        AcceptedRead, AggregateCandidate, AppendAccepted, LogId, ReadAccepted, RecordStoreFormat,
        RecordStoreInit, RecordStoreMode, RecordStoreReceipt,
        execution_log::{
            AggregateExecutionFact, AggregateImplementation, ExecutionLogAppend,
            ExecutionLogBinding, ExecutionLogInit, ExecutionLogRead, ExecutionLogReadRequest,
            ExecutionLogVersion, ExecutionRow, ExpectedRowIdentity,
        },
    },
};
use proteus_kernel::{AcceptanceError, AdmittedExecution, CancellationToken, ExecutionScope};
use ring::digest::{SHA256, digest};
use serde::Serialize;
use std::{
    fs::{self, DirBuilder, File},
    io::ErrorKind,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
};
use uuid::Uuid;

use crate::process_adapters::RecordStoreClient;
pub(crate) use provider::Implementation;

pub(crate) struct Admission {
    format: RecordStoreFormat,
    pub(crate) scope: Uuid,
    pub(crate) log_id: Uuid,
    pub(crate) incarnation: Uuid,
    pub(crate) operation_id: Uuid,
    pub(crate) execution_id: ExecutionId,
    pub(crate) execution_log: Option<ExecutionLogBinding>,
}

// New writes the admission in the worker's initialization transaction; Existing
// has no input and must never initialize, dispatch, or repair a reserved event.
enum OpenEvent<'a> {
    Existing,
    New {
        implementation: AggregateImplementation,
        input_sha256: &'a str,
        count: u32,
    },
}

/// One selected worker, root and deterministic event binding, even before reservation.
pub(crate) struct EventStore {
    root: PathBuf,
    worker: PathBuf,
    pub(crate) event_root: PathBuf,
    admission: Admission,
}

struct AggregateRunBinding {
    implementation: Computation,
    event_store: EventStore,
}

impl Admission {
    #[cfg(feature = "local-aggregate-lab")]
    pub(crate) fn for_event(source: &str, event: &str, format: RecordStoreFormat) -> Result<Self> {
        for value in [source, event] {
            ensure!(
                (1..=64).contains(&value.len())
                    && value
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte)),
                "source and event must use 1–64 ASCII letters, digits, dots, hyphens or underscores"
            );
        }
        // Format selects the worker, not the event: changing it must not authorize another run.
        let identity = (source, event, PROGRAM);
        let log_id = stable_uuid(&("proteus.local-aggregate.log/v1", identity))?;
        let incarnation = stable_uuid(&("proteus.local-aggregate.incarnation/v1", identity))?;
        let operation_id = stable_uuid(&("proteus.local-aggregate.accept/v1", identity))?;
        let execution_id = ExecutionId::from_uuid(stable_uuid(&(
            "proteus.local-aggregate.execution/v1",
            identity,
        ))?);
        let execution_log = if format.is_execution_log() {
            Some(ExecutionLogBinding {
                log_id: LogId::from_uuid(log_id),
                execution_id,
                generation: incarnation,
                admission: ExpectedRowIdentity {
                    record_id: stable_uuid(&(
                        "proteus.local-aggregate.admission-record/v1",
                        identity,
                    ))?,
                    operation_id: stable_uuid(&("proteus.local-aggregate.admit/v1", identity))?,
                },
                completion: ExpectedRowIdentity {
                    record_id: stable_uuid(&(
                        "proteus.local-aggregate.result-record/v1",
                        identity,
                    ))?,
                    operation_id,
                },
            })
        } else {
            None
        };
        Ok(Self {
            format,
            scope: stable_uuid(&("proteus.local-aggregate.scope/v1", source, PROGRAM))?,
            log_id,
            incarnation,
            operation_id,
            execution_id,
            execution_log,
        })
    }

    pub(crate) fn for_execution(id: ExecutionId, format: RecordStoreFormat) -> Result<Self> {
        ensure!(
            format.is_execution_log(),
            "standalone operations require ExecutionLog/v1"
        );
        let identity = id.into_uuid();
        let log_id = stable_uuid(&("proteus.operations.log/v1", identity))?;
        let incarnation = stable_uuid(&("proteus.operations.incarnation/v1", identity))?;
        let operation_id = stable_uuid(&("proteus.operations.accept/v1", identity))?;
        let execution_log = ExecutionLogBinding {
            log_id: LogId::from_uuid(log_id),
            execution_id: id,
            generation: incarnation,
            admission: ExpectedRowIdentity {
                record_id: stable_uuid(&("proteus.operations.admission-record/v1", identity))?,
                operation_id: stable_uuid(&("proteus.operations.admit/v1", identity))?,
            },
            completion: ExpectedRowIdentity {
                record_id: stable_uuid(&("proteus.operations.result-record/v1", identity))?,
                operation_id,
            },
        };
        Ok(Self {
            format,
            scope: stable_uuid(&("proteus.operations.scope/v1", PROGRAM))?,
            log_id,
            incarnation,
            operation_id,
            execution_id: id,
            execution_log: Some(execution_log),
        })
    }

    pub(crate) fn store_init(&self, mode: RecordStoreMode) -> RecordStoreInit {
        RecordStoreInit {
            scope: self.scope,
            log_id: LogId::from_uuid(self.log_id),
            incarnation: self.incarnation,
            format: self.format,
            mode,
        }
    }

    fn read_request(&self) -> ReadAccepted {
        ReadAccepted {
            operation_id: self.operation_id,
        }
    }
}

fn execution_row(
    binding: ExecutionLogBinding,
    fact: AggregateExecutionFact,
) -> ExecutionRow<AggregateExecutionFact> {
    let (sequence, id) = match &fact {
        AggregateExecutionFact::Admitted { .. } => (1, binding.admission),
        AggregateExecutionFact::ResultAccepted { .. } => (2, binding.completion),
    };
    ExecutionRow {
        schema: ExecutionLogVersion::V1,
        log_id: binding.log_id,
        execution_id: binding.execution_id,
        generation: binding.generation,
        record_id: id.record_id,
        operation_id: id.operation_id,
        sequence,
        fact,
    }
}

pub(crate) fn stable_uuid(value: &impl Serialize) -> Result<Uuid> {
    let hashed = digest(&SHA256, &serde_json::to_vec(value)?);
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&hashed.as_ref()[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x80; // RFC custom UUID v8.
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(Uuid::from_bytes(bytes))
}

pub(crate) fn input_digest(batch: &AggregateBatch) -> Result<String> {
    Ok(digest(&SHA256, &serde_json::to_vec(batch)?)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

pub(crate) fn private_permissions() -> fs::Permissions {
    fs::Permissions::from_mode(0o700)
}

pub(crate) fn check_directory(path: &Path) -> Result<()> {
    ensure!(
        path.is_absolute(),
        "private directory path must be absolute"
    );
    let meta =
        fs::symlink_metadata(path).context("private directory is not admitted or readable")?;
    ensure!(
        meta.is_dir() && meta.permissions().mode() & 0o077 == 0 && path.canonicalize()? == path,
        "private directory must be canonical, not a symlink, and not accessible by group/other"
    );
    Ok(())
}

impl EventStore {
    pub(crate) fn new(root: PathBuf, worker: PathBuf, admission: Admission) -> Self {
        let event_root = root.join(format!("aggregate-event-{}", admission.log_id));
        Self {
            root,
            worker,
            event_root,
            admission,
        }
    }

    fn connect(&self, event: OpenEvent<'_>) -> Result<RecordStoreClient> {
        let mode = match &event {
            OpenEvent::Existing => RecordStoreMode::OpenExisting,
            OpenEvent::New { .. } => RecordStoreMode::CreateNew,
        };
        let Some(binding) = self.admission.execution_log else {
            return RecordStoreClient::connect(
                &self.worker,
                &self.event_root,
                self.admission.store_init(mode),
                true,
            );
        };
        let admission = match event {
            OpenEvent::Existing => None,
            OpenEvent::New {
                implementation,
                input_sha256,
                count,
            } => Some(execution_row(
                binding,
                AggregateExecutionFact::Admitted {
                    implementation,
                    completion: binding.completion,
                    input_sha256: input_sha256.into(),
                    count,
                },
            )),
        };
        RecordStoreClient::connect_execution(
            &self.worker,
            &self.event_root,
            ExecutionLogInit {
                scope: self.admission.scope,
                format: self.admission.format,
                binding,
                mode,
                admission,
            },
        )
    }

    /// A durable one-shot reservation; no file contents or second log.
    /// Existing event directories are read-only, even if their store vanished.
    pub(crate) fn reserve(&self) -> Result<bool> {
        match DirBuilder::new().mode(0o700).create(&self.event_root) {
            Ok(()) => {
                File::open(&self.root)?
                    .sync_all()
                    .context("sync one-shot event reservation before dispatch")?;
                Ok(true)
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(error).context("could not reserve event; nothing dispatched"),
        }
    }

    pub(crate) async fn read(
        &self,
        expected_input_sha256: Option<&str>,
    ) -> Result<RecordStoreReceipt> {
        check_directory(&self.event_root)?;
        let store = self
            .connect(OpenEvent::Existing)
            .context("cannot verify event store; no compute or repair attempted")?;
        if self.admission.execution_log.is_some() {
            let request = ExecutionLogReadRequest {
                operation_id: self.admission.operation_id,
                expected_input_sha256: expected_input_sha256.map(str::to_owned),
            };
            return match store.read_execution(request).await? {
                ExecutionLogRead::InputConflict {} => {
                    bail!("event identity conflicts with the committed input")
                }
                ExecutionLogRead::Unconfirmed {} => {
                    bail!("event already reserved; outcome unconfirmed; no retry")
                }
                ExecutionLogRead::VerifiedAccepted { receipt } => Ok(receipt),
            };
        }
        match store.accepted(self.admission.read_request()).await? {
            AcceptedRead::VerifiedAbsent {} => {
                bail!("event already reserved; outcome unconfirmed; no retry")
            }
            AcceptedRead::VerifiedAccepted { receipt } => {
                ensure!(
                    receipt.sequence == 1,
                    "unexpected sequence for a one-result event"
                );
                Ok(receipt)
            }
        }
    }

    pub(crate) async fn read_result(
        self,
        expected_input_sha256: Option<String>,
    ) -> Result<ExecutionLogRead> {
        // Starting a cold reader can wait for a process handshake. It must not
        // stall delivery or cancellation of rows already in the report FIFO.
        let operation_id = self.admission.operation_id;
        let store = tokio::task::spawn_blocking(move || {
            check_directory(&self.event_root)?;
            self.connect(OpenEvent::Existing)
        })
        .await
        .context("open execution reader")??;
        store
            .read_execution(ExecutionLogReadRequest {
                operation_id,
                expected_input_sha256,
            })
            .await
    }

    async fn accept_or_reconcile(
        &self,
        store: RecordStoreClient,
        candidate: AggregateCandidate,
    ) -> Result<RecordStoreReceipt> {
        // Keep the exact typed result for a cold comparison if the write acknowledgement is lost.
        let append = if let Some(binding) = self.admission.execution_log {
            store
                .append_execution(&ExecutionLogAppend {
                    expected_sequence: 1,
                    row: execution_row(
                        binding,
                        AggregateExecutionFact::ResultAccepted {
                            admission_record: binding.admission.record_id,
                            candidate: candidate.clone(),
                        },
                    ),
                })
                .await
        } else {
            store
                .append_accepted(&AppendAccepted {
                    operation_id: self.admission.operation_id,
                    expected_sequence: 0,
                    accepted: candidate.clone(),
                })
                .await
        };
        let failed_append = match append {
            Ok(receipt) => return Ok(receipt),
            Err(error) => error,
        };
        // Drop the sole private writer broker and join its child before opening for status.
        drop(store);
        // A dispatched append may have committed. Inspect the exact reserved
        // event without opening a writer or retrying the operation.
        match self.read(None).await {
            Ok(receipt) if receipt.accepted == candidate => Ok(receipt),
            Ok(_) => {
                Err(failed_append).context("stored result conflicts with this append; no retry")
            }
            Err(read_error) => Err(failed_append).context(format!(
                "event reserved; result commit unconfirmed; use show, do not retry ({read_error:#})"
            )),
        }
    }
}

impl EventStore {
    pub(crate) async fn run_reserved(
        self,
        implementation: impl Into<Computation>,
        batch: AggregateBatch,
        sha256: String,
        cancellation: CancellationToken,
        report_admission: impl FnOnce(ExecutionId) -> Result<()>,
    ) -> Result<RecordStoreReceipt> {
        ensure!(
            !cancellation.is_cancelled(),
            "event reserved; canceled before dispatch; no retry"
        );
        check_directory(&self.event_root)?;
        let admitted = AdmittedExecution::new(
            ExecutionScope::new(self.admission.execution_id, cancellation),
            AggregateRunBinding {
                implementation: implementation.into(),
                event_store: self,
            },
        );
        let binding = admitted.binding();
        let open = OpenEvent::New {
            implementation: binding.implementation.identity(),
            input_sha256: &sha256,
            count: u32::try_from(batch.values.len())?,
        };
        let store = binding
            .event_store
            .connect(open)
            .context("event reserved; store init unconfirmed; no dispatch or retry")?;
        ensure!(
            !admitted.scope().cancellation.is_cancelled(),
            "event reserved; canceled before dispatch; no retry"
        );
        // A successful CreateNew records admission before invocation. A failed
        // notice leaves this admission intact without dispatching the worker.
        report_admission(admitted.scope().execution_id)
            .context("event admitted; could not write admission notice; no dispatch or retry")?;
        let result = binding
            .implementation
            .invoke(batch, admitted.scope(), &binding.event_store.root)
            .await
            .context("event already reserved; compute outcome unconfirmed; no retry")?;
        let candidate = AggregateCandidate {
            schema_version: 1,
            contract: PROGRAM.into(),
            input_sha256: sha256,
            result,
        };
        // This consumes the admission, even if acceptance is canceled or unconfirmed.
        match admitted
            .accept_candidate(candidate, async |binding, candidate| {
                binding
                    .event_store
                    .accept_or_reconcile(store, candidate)
                    .await
            })
            .await
        {
            Ok(receipt) => Ok(receipt),
            Err(AcceptanceError::Cancelled) => {
                bail!("event reserved; canceled before result acceptance; no retry")
            }
            Err(AcceptanceError::Domain(error)) => Err(error),
        }
    }
}

#[doc(hidden)]
pub fn internal_worker() -> Option<Result<()>> {
    let mut args = std::env::args_os().skip(1);
    let mode = args.next()?;
    if args.next().is_some() {
        return None;
    }
    Implementation::from_child_argument(&mode).map(provider::serve)
}
