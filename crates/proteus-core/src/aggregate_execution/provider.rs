//! Two deterministic child implementations; neither can receive a store binding.
#[cfg(feature = "local-aggregate-lab-pinned-fixtures")]
mod installed;

use std::{path::Path, sync::Arc};

use anyhow::{Context, Result, ensure};
use clap::ValueEnum;
use proteus_contracts::{
    aggregate_lab::{
        AUTHORITY, AggregateBatch, CONTRACT_VERSION, FEATURE, METHOD, MODULE_ID, SLOT,
    },
    contracts::{ProcessComponentExportInitialize, ProcessComponentExportManifest},
    record_store::AggregateResult,
};
use proteus_kernel::ExecutionScope;
use proteus_module_protocol::{
    ProcessComponentBinding, ProcessExportBinding, v3::NoAsyncHostRequests,
};
use proteus_module_sdk::{Export, hosts::HostBridge};
use serde_json::{Value, json};

use crate::process_adapters::{
    ProcessComponentConfig, ProcessComponentLauncher, ProcessExportClient,
};

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum Implementation {
    Fold,
    Sorted,
}

impl Implementation {
    const fn child_argument(self) -> &'static str {
        match self {
            Self::Fold => "--internal-aggregate-fold",
            Self::Sorted => "--internal-aggregate-sorted",
        }
    }

    pub(super) fn from_child_argument(value: &std::ffi::OsStr) -> Option<Self> {
        [Self::Fold, Self::Sorted]
            .into_iter()
            .find(|implementation| value == implementation.child_argument())
    }
}

struct AggregateExport(Implementation);

pub(super) fn serve(implementation: Implementation) -> Result<()> {
    proteus_module_sdk::run_local_aggregate(move |export: ProcessComponentExportInitialize| {
        ensure!(
            export
                .module_config
                .as_object()
                .is_some_and(|config| config.is_empty()),
            "aggregate worker accepts no configuration"
        );
        Ok(Box::new(AggregateExport(implementation)))
    })
}

impl Export for AggregateExport {
    fn manifest(&self) -> ProcessComponentExportManifest {
        ProcessComponentExportManifest {
            slot: SLOT.into(),
            module_id: MODULE_ID.into(),
            contract_version: CONTRACT_VERSION.into(),
            composition: AUTHORITY.composition,
            module_features: vec![FEATURE.into()],
            config_schema: None,
        }
    }

    fn invoke(&self, method: &str, params: Value, _host: &HostBridge) -> Result<Value> {
        ensure!(method == METHOD, "unsupported aggregate method");
        let mut batch: AggregateBatch = serde_json::from_value(params)?;
        batch.validate()?;
        let count = batch.values.len() as u32;
        let (sum, min, max) = match self.0 {
            Implementation::Fold => batch
                .values
                .iter()
                .fold((0_i64, i32::MAX, i32::MIN), |(sum, min, max), &value| {
                    (sum + i64::from(value), min.min(value), max.max(value))
                }),
            Implementation::Sorted => {
                batch.values.sort_unstable();
                let sum = batch
                    .values
                    .chunk_by(|left, right| left == right)
                    .map(|group| i64::from(group[0]) * group.len() as i64)
                    .sum();
                (sum, batch.values[0], batch.values[batch.values.len() - 1])
            }
        };
        Ok(serde_json::to_value(AggregateResult {
            count,
            sum,
            min,
            max,
        })?)
    }
}

pub(super) async fn invoke(
    implementation: Implementation,
    batch: AggregateBatch,
    scope: &ExecutionScope,
    store_root: &Path,
) -> Result<AggregateResult> {
    ensure!(
        !scope.cancellation.is_cancelled(),
        "canceled before compute setup"
    );
    let executable = std::env::current_exe()?.canonicalize()?;
    ensure!(
        !executable.starts_with(store_root),
        "worker executable must not live inside the store root"
    );

    // Fixed host-owned scratch, independent of invocation cwd, TMPDIR, and store.
    let scratch = tempfile::tempdir_in("/tmp").context("create isolated compute scratch")?;
    std::fs::set_permissions(scratch.path(), super::private_permissions())?;
    let cwd = scratch.path().canonicalize()?;
    ensure!(
        !cwd.starts_with(store_root) && !store_root.starts_with(&cwd),
        "compute scratch must be separate from the store root"
    );
    #[cfg(feature = "local-aggregate-lab-pinned-fixtures")]
    let (executable, args) = (
        installed::stage(implementation, &executable, &cwd)?,
        &[] as &[&str],
    );
    #[cfg(not(feature = "local-aggregate-lab-pinned-fixtures"))]
    let args = &[implementation.child_argument()];
    let executable = executable
        .to_str()
        .context("compute executable path must be UTF-8")?;
    let config: ProcessComponentConfig = serde_json::from_value(json!({
        "command": executable, "args": args,
        "env": {"PATH": ""},
        "handshake_timeout_ms": 3000,
        "exports": {(SLOT):{(MODULE_ID):{"timeout_ms":3000}}},
    }))?;
    invoke_process(config, &cwd, batch, scope).await
}

async fn invoke_process(
    config: ProcessComponentConfig,
    cwd: &Path,
    batch: AggregateBatch,
    scope: &ExecutionScope,
) -> Result<AggregateResult> {
    ensure!(
        !scope.cancellation.is_cancelled(),
        "canceled before compute handshake"
    );
    config.validate_for("local-aggregate", "private aggregate launcher")?;
    let export = ProcessExportBinding::new(SLOT, MODULE_ID, CONTRACT_VERSION, json!({}))?;
    let binding = ProcessComponentBinding::new("local-aggregate", [export], &[AUTHORITY])?;
    let launcher = ProcessComponentLauncher::new(config, binding)?;
    let client = ProcessExportClient::connect(
        SLOT,
        CONTRACT_VERSION,
        launcher.export(SLOT, MODULE_ID)?,
        cwd,
        3000,
    )?;
    // A signal may have arrived during the synchronous handshake. Do not
    // submit the computation after a cancellation already seen by the owner.
    ensure!(
        !scope.cancellation.is_cancelled(),
        "canceled before compute dispatch"
    );
    let count = batch.values.len() as u32;
    let result: AggregateResult = client
        .invoke_with_dispatcher_and_cancellation(
            METHOD,
            batch,
            Arc::new(NoAsyncHostRequests),
            &scope.cancellation,
        )
        .await?;
    ensure!(
        result.count == count,
        "aggregate result count differs from admitted input"
    );
    Ok(result)
}

#[cfg(test)]
mod tests {
    use std::{path::PathBuf, time::Duration};

    use proteus_contracts::domain::ExecutionId;
    use proteus_kernel::CancellationToken;
    use uuid::Uuid;

    use super::*;
    use crate::process_adapters::{ProcessInvocationError, ProcessInvocationFailure};

    fn fixture(mode: &str, invocation_timeout_ms: u64) -> ProcessComponentConfig {
        let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/local_aggregate_cancel_worker.py");
        serde_json::from_value(json!({
            "command":"python3",
            "args":[script,mode],
            "handshake_timeout_ms":4000,
            "exports":{(SLOT):{(MODULE_ID):{"timeout_ms":invocation_timeout_ms}}},
        }))
        .unwrap()
    }

    fn scope() -> ExecutionScope {
        ExecutionScope::new(
            ExecutionId::from_uuid(Uuid::new_v4()),
            CancellationToken::new(),
        )
    }

    fn batch() -> AggregateBatch {
        AggregateBatch {
            values: vec![5, -4, 10, 0],
        }
    }

    async fn witness(root: &Path, name: &str) -> Result<String> {
        let path = root.join(name);
        tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                match std::fs::read_to_string(&path) {
                    Ok(contents) => return Ok(contents),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        tokio::time::sleep(Duration::from_millis(4)).await;
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        })
        .await
        .with_context(|| format!("aggregate worker did not provide witness {name}"))?
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancellation_before_and_during_handshake_never_dispatches() -> Result<()> {
        let workspace = tempfile::tempdir()?;
        let canceled = scope();
        canceled.cancellation.cancel();
        let error = invoke_process(
            fixture("ordinary", 3000),
            workspace.path(),
            batch(),
            &canceled,
        )
        .await
        .unwrap_err();
        assert!(
            error.to_string().contains("before compute handshake"),
            "{error:#}"
        );
        assert!(!workspace.path().join("handshake").exists());
        let root = workspace.path().to_owned();
        let pending = scope();
        let token = pending.cancellation.clone();
        let call = tokio::spawn(async move {
            invoke_process(fixture("hold-handshake", 3000), &root, batch(), &pending).await
        });
        assert!(!witness(workspace.path(), "handshake").await?.is_empty());
        token.cancel();
        std::fs::write(workspace.path().join("release"), b"resume handshake")?;
        let error = call.await?.unwrap_err();
        assert!(
            error.to_string().contains("before compute dispatch"),
            "{error:#}"
        );
        assert!(!workspace.path().join("dispatch").exists());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dispatched_aggregate_observes_targeted_cancel_and_deadline() -> Result<()> {
        for (cause, expected) in [
            ("user", ProcessInvocationFailure::Canceled),
            ("timeout", ProcessInvocationFailure::TimedOut),
        ] {
            let workspace = tempfile::tempdir()?;
            let root = workspace.path().to_owned();
            let pending = scope();
            let token = pending.cancellation.clone();
            let call = tokio::spawn(async move {
                invoke_process(fixture("ordinary", 1500), &root, batch(), &pending).await
            });
            let invocation_id = witness(workspace.path(), "dispatch").await?;
            assert!(!invocation_id.is_empty());
            if cause == "user" {
                token.cancel();
            }
            assert_eq!(witness(workspace.path(), "cancellation").await?, cause);
            let error = call.await?.unwrap_err();
            let terminal = error
                .downcast_ref::<ProcessInvocationError>()
                .unwrap_or_else(|| panic!("expected classified terminal for {cause}: {error:#}"));
            assert_eq!(terminal.failure(), &expected);
        }
        Ok(())
    }
}
