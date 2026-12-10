//! Explicit opt-in developer executable, not a standard CLI/API/Workflow route.
#[cfg(not(unix))]
compile_error!("the local aggregate developer lab requires Unix private directory semantics");

use std::{
    io::{self, Write},
    path::PathBuf,
};

use anyhow::{Context, Result, ensure};
use clap::{Args, Parser, Subcommand};
use proteus_contracts::{
    aggregate_lab::{AggregateBatch, PROGRAM},
    domain::ExecutionId,
    record_store::{RecordStoreFormat, RecordStoreReceipt},
};
use proteus_kernel::CancellationToken;
use serde::Serialize;

use crate::aggregate_execution::{
    Admission, EventStore, Implementation, check_directory, input_digest,
};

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
    let admission = Admission::for_event(&event.source, &event.event, options.store_format)?;
    let execution_id = admission.execution_id;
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
                event_store
                    .run_reserved(
                        implementation,
                        batch,
                        sha256,
                        cancellation,
                        |execution_id| {
                            if emit_admission {
                                report_admission(AdmissionNotice::Admitted { execution_id })?;
                            }
                            Ok(())
                        },
                    )
                    .await?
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
        execution_id,
        receipt,
    })
}

/// The standalone developer binary is the only non-test caller.
pub fn main() -> Result<()> {
    let argv: Vec<_> = std::env::args_os().collect();
    if let Some(result) = crate::aggregate_execution::internal_worker() {
        return result;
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
    use crate::aggregate_execution::private_permissions;
    use proteus_contracts::record_store::{RecordStoreInit, RecordStoreMode};
    use std::{
        fs::{self, DirBuilder},
        os::unix::fs::DirBuilderExt,
    };
    use uuid::Uuid;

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
            let sqlite = Admission::for_event(&event.source, &event.event, format)?;
            assert_eq!(parse(action, Some("sqlite"))?.0, format);
            let (format, event) = parse(action, Some("jsonl"))?;
            assert_eq!(format, RecordStoreFormat::JsonlAggregateV1);
            let jsonl = Admission::for_event(&event.source, &event.event, format)?;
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
                let admission = Admission::for_event(&event.source, &event.event, selected)?;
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
