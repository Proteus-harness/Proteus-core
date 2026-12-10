//! Explicit opt-in developer executable, not a standard CLI/API/Workflow route.
#[cfg(not(unix))]
compile_error!("the local aggregate developer lab requires Unix private directory semantics");

mod provider;

use std::{
    fs::{self, DirBuilder, File},
    io::{self, ErrorKind, Write},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Parser, Subcommand};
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
use uuid::Uuid;

use crate::process_adapters::RecordStoreClient;
use provider::Implementation;

#[derive(Parser)]
#[command(
    name = "proteus-local-aggregate",
    about = "Private developer lab for aggregate/v1"
)]
struct Options {
    #[arg(long)]
    root: PathBuf,
    #[arg(long)]
    store_worker: PathBuf,
    /// Explicit storage format. A reserved event is never retried with another format.
    #[arg(long, global = true, value_name = "sqlite|jsonl|sqlite-execution-log|jsonl-execution-log", default_value = "sqlite", value_parser = parse_store_format)]
    store_format: RecordStoreFormat,
    #[command(subcommand)]
    action: Action,
}

fn parse_store_format(value: &str) -> Result<RecordStoreFormat, String> {
    match value {
        "sqlite" => Ok(RecordStoreFormat::SqliteAggregateV1),
        "jsonl" => Ok(RecordStoreFormat::JsonlAggregateV1),
        "sqlite-execution-log" => Ok(RecordStoreFormat::SqliteExecutionLogV1),
        "jsonl-execution-log" => Ok(RecordStoreFormat::JsonlExecutionLogV1),
        _ => Err("expected sqlite, jsonl, sqlite-execution-log or jsonl-execution-log".into()),
    }
}

#[derive(Args)]
struct Event {
    #[arg(long)]
    source: String,
    #[arg(long)]
    event: String,
}

#[derive(Subcommand)]
enum Action {
    Run {
        #[command(flatten)]
        event: Event,
        #[arg(long, value_enum)]
        implementation: Implementation,
        /// Emit a JSON line after durable admission, before launching the compute worker.
        #[arg(long)]
        emit_admission: bool,
        #[arg(
            long,
            required = true,
            value_delimiter = ',',
            allow_hyphen_values = true
        )]
        values: Vec<i32>,
    },
    Show {
        #[command(flatten)]
        event: Event,
    },
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum AdmissionNotice {
    Admitted { execution_id: ExecutionId },
}

fn write_admission(mut writer: impl Write, notice: AdmissionNotice) -> Result<()> {
    writeln!(writer, "{}", serde_json::to_string(&notice)?)?;
    writer.flush()?;
    Ok(())
}

#[derive(Serialize)]
struct Output {
    source: String,
    event: String,
    contract: &'static str,
    execution_id: ExecutionId,
    receipt: RecordStoreReceipt,
}

struct Admission {
    format: RecordStoreFormat,
    scope: Uuid,
    log_id: Uuid,
    incarnation: Uuid,
    operation_id: Uuid,
    execution_id: ExecutionId,
    execution_log: Option<ExecutionLogBinding>,
}

// New writes the admission in the worker's initialization transaction; Existing
// has no input and must never initialize, dispatch, or repair a reserved event.
enum OpenEvent<'a> {
    Existing,
    New {
        implementation: Implementation,
        input_sha256: &'a str,
        count: u32,
    },
}

/// One selected worker, root and deterministic event binding, even before reservation.
struct EventStore {
    root: PathBuf,
    worker: PathBuf,
    event_root: PathBuf,
    admission: Admission,
}

struct AggregateRunBinding<'a> {
    implementation: Implementation,
    event_store: &'a EventStore,
}

impl Admission {
    fn new(event: &Event, format: RecordStoreFormat) -> Result<Self> {
        for value in [&event.source, &event.event] {
            ensure!(
                (1..=64).contains(&value.len())
                    && value
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte)),
                "source and event must use 1–64 ASCII letters, digits, dots, hyphens or underscores"
            );
        }
        // Format selects the worker, not the event: changing it must not authorize another run.
        let identity = (&event.source, &event.event, PROGRAM);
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
            scope: stable_uuid(&("proteus.local-aggregate.scope/v1", &event.source, PROGRAM))?,
            log_id,
            incarnation,
            operation_id,
            execution_id,
            execution_log,
        })
    }

    fn store_init(&self, mode: RecordStoreMode) -> RecordStoreInit {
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

fn stable_uuid(value: &impl Serialize) -> Result<Uuid> {
    let hashed = digest(&SHA256, &serde_json::to_vec(value)?);
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&hashed.as_ref()[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x80; // RFC custom UUID v8.
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(Uuid::from_bytes(bytes))
}

fn input_digest(batch: &AggregateBatch) -> Result<String> {
    Ok(digest(&SHA256, &serde_json::to_vec(batch)?)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn private_permissions() -> fs::Permissions {
    fs::Permissions::from_mode(0o700)
}

fn check_directory(path: &Path) -> Result<()> {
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
    fn new(root: PathBuf, worker: PathBuf, admission: Admission) -> Self {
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
                    implementation: match implementation {
                        Implementation::Fold => AggregateImplementation::Fold,
                        Implementation::Sorted => AggregateImplementation::Sorted,
                    },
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

    /// A durable one-shot admission for this lab; no file contents or second log.
    /// Existing event directories are read-only, even if their store vanished.
    fn reserve(&self) -> Result<bool> {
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

    async fn read(&self, expected_input_sha256: Option<&str>) -> Result<RecordStoreReceipt> {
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
            Ok(_) => Err(failed_append).context("stored result conflicts with this append; no retry"),
            Err(read_error) => Err(failed_append).context(format!(
                "event reserved; result commit unconfirmed; use show, do not retry ({read_error:#})"
            )),
        }
    }
}

async fn execute(
    options: Options,
    cancellation: CancellationToken,
    report_admission: impl FnOnce(AdmissionNotice) -> Result<()>,
) -> Result<Output> {
    ensure!(
        !cancellation.is_cancelled(),
        "canceled before event admission"
    );
    if matches!(
        &options.action,
        Action::Run {
            emit_admission: true,
            ..
        }
    ) {
        ensure!(
            options.store_format.is_execution_log(),
            "--emit-admission requires an ExecutionLog/v1 store format"
        );
    }
    check_directory(&options.root)?;
    ensure!(
        options.store_worker.is_absolute(),
        "store worker must be an explicit absolute path"
    );
    let worker = options
        .store_worker
        .canonicalize()
        .context("open approved store worker")?;
    ensure!(
        worker.is_file() && !worker.starts_with(&options.root),
        "store worker must live outside the private state root"
    );
    let (event, run) = match options.action {
        Action::Run {
            event,
            implementation,
            emit_admission,
            values,
        } => {
            let batch = AggregateBatch { values };
            batch.validate()?;
            (event, Some((implementation, batch, emit_admission)))
        }
        Action::Show { event } => (event, None),
    };
    let admission = Admission::new(&event, options.store_format)?;
    let event_store = EventStore::new(options.root, worker, admission);
    let receipt = match run {
        None => event_store.read(None).await?,
        Some((implementation, batch, emit_admission)) => {
            let sha256 = input_digest(&batch)?;
            ensure!(
                !cancellation.is_cancelled(),
                "canceled before event reservation"
            );
            if event_store.reserve()? {
                ensure!(
                    !cancellation.is_cancelled(),
                    "event reserved; canceled before dispatch; no retry"
                );
                check_directory(&event_store.event_root)?;
                let admitted = AdmittedExecution::new(
                    ExecutionScope::new(event_store.admission.execution_id, cancellation),
                    AggregateRunBinding {
                        implementation,
                        event_store: &event_store,
                    },
                );
                let binding = admitted.binding();
                let open = OpenEvent::New {
                    implementation: binding.implementation,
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
                if emit_admission {
                    // Only CreateNew's successful initialize proves the durable H1.
                    // An output error leaves that admission intact without dispatch.
                    report_admission(AdmissionNotice::Admitted {
                        execution_id: admitted.scope().execution_id,
                    })
                    .context(
                        "event admitted; could not write admission notice; no dispatch or retry",
                    )?;
                }
                let result = provider::invoke(
                    binding.implementation,
                    batch,
                    admitted.scope(),
                    &binding.event_store.root,
                )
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
                        binding.event_store.accept_or_reconcile(store, candidate).await
                    })
                    .await
                {
                    Ok(receipt) => receipt,
                    Err(AcceptanceError::Cancelled) => {
                        bail!("event reserved; canceled before result acceptance; no retry")
                    }
                    Err(AcceptanceError::Domain(error)) => return Err(error),
                }
            } else {
                let receipt = event_store.read(Some(&sha256)).await?;
                ensure!(
                    receipt.accepted.input_sha256 == sha256,
                    "event identity conflicts with the committed input"
                );
                receipt
            }
        }
    };
    Ok(Output {
        source: event.source,
        event: event.event,
        contract: PROGRAM,
        execution_id: event_store.admission.execution_id,
        receipt,
    })
}

/// The standalone developer binary is the only non-test caller.
pub fn main() -> Result<()> {
    let argv: Vec<_> = std::env::args_os().collect();
    if let [_, mode] = argv.as_slice() {
        if let Some(implementation) = Implementation::from_child_argument(mode) {
            return provider::serve(implementation);
        }
    }
    let options = Options::parse_from(argv);
    // Handshakes are synchronous. Let the registered SIGINT watcher run
    // independently while the caller is connecting or syncing an event.
    let output = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?
        .block_on(async {
            use tokio::signal::unix::{SignalKind, signal};
            let mut sigint = signal(SignalKind::interrupt()).context("register SIGINT watcher")?;
            let cancellation = CancellationToken::new();
            let watcher_token = cancellation.clone();
            let watcher = tokio::spawn(async move {
                if sigint.recv().await.is_some() {
                    watcher_token.cancel();
                }
            });
            let output = execute(options, cancellation, |notice| {
                write_admission(io::stdout().lock(), notice)
            })
            .await;
            watcher.abort();
            output
        })?;
    println!("{}", serde_json::to_string(&output)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_selection_routes_run_and_show_without_creating_a_second_event_identity() -> Result<()>
    {
        fn parse(action: &[&str], format: Option<&str>) -> Result<(RecordStoreFormat, Event)> {
            let mut args = vec!["lab", "--root", "/private", "--store-worker", "/worker"];
            if let Some(format) = format {
                args.extend(["--store-format", format]);
            }
            args.extend_from_slice(action);
            args.extend(["--source", "fixture", "--event", "same"]);
            let opts = Options::try_parse_from(args)?;
            let event = match opts.action {
                Action::Run { event, .. } | Action::Show { event } => event,
            };
            Ok((opts.store_format, event))
        }
        for action in [
            &["run", "--implementation", "fold", "--values=1"][..],
            &["show"][..],
        ] {
            let (format, event) = parse(action, None)?;
            assert_eq!(format, RecordStoreFormat::SqliteAggregateV1);
            let sqlite = Admission::new(&event, format)?;
            assert_eq!(parse(action, Some("sqlite"))?.0, format);
            let (format, event) = parse(action, Some("jsonl"))?;
            assert_eq!(format, RecordStoreFormat::JsonlAggregateV1);
            let jsonl = Admission::new(&event, format)?;
            assert_eq!(sqlite.operation_id, jsonl.operation_id);
            assert_eq!(sqlite.execution_id, jsonl.execution_id);
            for mode in [RecordStoreMode::CreateNew, RecordStoreMode::OpenExisting] {
                let init = sqlite.store_init(mode);
                assert_eq!(init.format, RecordStoreFormat::SqliteAggregateV1);
                assert_eq!(jsonl.store_init(mode), RecordStoreInit { format, ..init });
            }
            assert!(sqlite.execution_log.is_none() && jsonl.execution_log.is_none());
            let mut logged = None;
            for (name, format) in [
                (
                    "sqlite-execution-log",
                    RecordStoreFormat::SqliteExecutionLogV1,
                ),
                (
                    "jsonl-execution-log",
                    RecordStoreFormat::JsonlExecutionLogV1,
                ),
            ] {
                let (selected, event) = parse(action, Some(name))?;
                assert_eq!(selected, format);
                let admission = Admission::new(&event, selected)?;
                let binding = admission.execution_log.expect("explicit execution log");
                assert_eq!(binding.log_id.into_uuid(), sqlite.log_id);
                assert_eq!(binding.execution_id, sqlite.execution_id);
                assert_eq!(binding.generation, sqlite.incarnation);
                assert_eq!(binding.completion.operation_id, sqlite.operation_id);
                assert_eq!(admission.scope, sqlite.scope);
                if let Some(other) = logged.replace(binding) {
                    assert_eq!(other, binding);
                }
            }
            assert!(parse(action, Some("auto")).is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn admission_notice_requires_logged_format_and_confirmed_create() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let worker = temporary.path().join("not-executable");
        fs::write(&worker, b"not an executable")?;
        for (format, expected, reserved) in [
            ("sqlite", "--emit-admission requires", false),
            ("jsonl", "--emit-admission requires", false),
            ("sqlite-execution-log", "store init unconfirmed", true),
            ("jsonl-execution-log", "store init unconfirmed", true),
        ] {
            let root = temporary.path().join(format);
            DirBuilder::new().mode(0o700).create(&root)?;
            let root = root.canonicalize()?;
            let opts = Options::try_parse_from([
                "lab",
                "--root",
                root.to_str().unwrap(),
                "--store-worker",
                worker.to_str().unwrap(),
                "--store-format",
                format,
                "run",
                "--source",
                "test",
                "--event",
                "notice",
                "--implementation",
                "fold",
                "--values=1",
                "--emit-admission",
            ])?;
            let Err(error) = execute(opts, CancellationToken::new(), |_| {
                panic!("unconfirmed creation reported admission")
            })
            .await
            else {
                panic!("execution returned a result for {format}");
            };
            assert!(error.to_string().contains(expected), "{error:#}");
            assert_eq!(fs::read_dir(root)?.count(), usize::from(reserved));
        }
        Ok(())
    }

    #[test]
    fn admission_notice_has_its_own_json_line() -> Result<()> {
        let mut bytes = Vec::new();
        let execution_id = ExecutionId::from_uuid(Uuid::from_u128(1));
        write_admission(&mut bytes, AdmissionNotice::Admitted { execution_id })?;
        let expected = serde_json::json!({"kind": "admitted", "execution_id": execution_id});
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes)?,
            expected
        );
        assert_eq!(bytes.iter().filter(|&&byte| byte == b'\n').count(), 1);
        assert_eq!(bytes.last(), Some(&b'\n'));
        Ok(())
    }

    #[tokio::test]
    async fn pre_canceled_run_never_reserves_an_event() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let root = temporary.path().canonicalize()?;
        fs::set_permissions(&root, private_permissions())?;
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        let result = execute(
            Options {
                root: root.clone(),
                store_worker: root.join("not-a-worker"),
                store_format: RecordStoreFormat::SqliteAggregateV1,
                action: Action::Run {
                    event: Event {
                        source: "test".into(),
                        event: "pre-canceled".into(),
                    },
                    implementation: Implementation::Fold,
                    emit_admission: true,
                    values: vec![2],
                },
            },
            cancellation,
            |_| panic!("pre-canceled execution reported admission"),
        )
        .await;
        let Err(error) = result else {
            panic!("pre-canceled operation returned a result");
        };
        assert!(
            error.to_string().contains("before event admission"),
            "{error:#}"
        );
        assert!(fs::read_dir(root)?.next().is_none());
        Ok(())
    }
}
