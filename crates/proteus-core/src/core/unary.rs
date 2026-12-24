//! Admission and dispatch of typed, single-export families. The profile never
//! defines authority, payload types, callback permissions or a generic RPC.
use std::{borrow::Cow, collections::BTreeMap, marker::PhantomData, path::Path, sync::Arc};

use anyhow::{Result, ensure};
use proteus_contracts::{
    record_store,
    standard_process_authority::{
        PROCESS_CONTRACT_AUTHORITIES, current_process_contract_authority,
    },
};
use proteus_kernel::{CancellationToken, ExecutionScope};
use proteus_module_protocol::{
    ProcessComponentBinding, ProcessContractAuthority, UnaryProcessContract, UnaryProcessFamily,
    v1::NoAsyncHostRequests,
};

use super::{AppConfig, RuntimeRegistry};
use crate::process_adapters::{ProcessComponentConfig, ProcessExportClient, ProcessExportConfig};

pub(super) fn authorities(
    config: &AppConfig,
    additional: &[&'static UnaryProcessContract],
) -> Result<Cow<'static, [ProcessContractAuthority]>> {
    let mut all = Cow::Borrowed(PROCESS_CONTRACT_AUTHORITIES);
    let builtins = crate::standalone_operations::families(config);
    for contract in builtins.iter().chain(additional) {
        let authority = contract.authority();
        ensure!(
            !authority.slot.trim().is_empty()
                && !authority.contract_version.trim().is_empty()
                && !contract.method().trim().is_empty(),
            "unary contracts require a slot, version and method"
        );
        ensure!(
            !all.iter().any(|entry| entry.slot == authority.slot)
                && !matches!(
                    authority.slot,
                    record_store::SLOT
                        | record_store::conversation::SLOT
                        | proteus_contracts::aggregate_lab::SLOT
                ),
            "duplicate or reserved unary process family {:?}",
            authority.slot
        );
        all.to_mut().push(*authority);
    }
    Ok(all)
}

#[derive(Default)]
pub(crate) struct UnaryExports(BTreeMap<&'static str, BTreeMap<String, ProcessExportConfig>>);

impl UnaryExports {
    pub(super) fn insert(&mut self, slot: &'static str, export: ProcessExportConfig) {
        self.0
            .entry(slot)
            .or_default()
            .insert(export.module_id().to_owned(), export);
    }

    pub(super) fn binding_for(
        &self,
        component_id: &str,
        config: &ProcessComponentConfig,
    ) -> Option<&ProcessComponentBinding> {
        let (slot, module, _) = config.exports().next()?;
        let export = self.0.get(slot)?.get(module)?;
        if export.component_id() != component_id {
            return None;
        }
        export.binding_for(config)
    }

    /// A component is looked up by its exact slot and module ID. The catalog
    /// rejected duplicate identities before any broker could be launched.
    pub(crate) fn select<F: UnaryProcessFamily>(
        &self,
        module_id: &str,
    ) -> Result<ProcessExportConfig> {
        let expected = F::CONTRACT.authority();
        ensure!(
            current_process_contract_authority(expected.slot).is_none(),
            "standard slot {:?} requires its own adapter",
            expected.slot
        );
        let export = self
            .0
            .get(expected.slot)
            .and_then(|entries| entries.get(module_id))
            .ok_or_else(|| anyhow::anyhow!("unknown unary export {}/{module_id}", expected.slot))?;
        ensure!(
            &export.authority()? == expected,
            "unary export {}/{module_id} has a different admitted contract",
            expected.slot
        );
        Ok(export.clone())
    }
}

/// A callback-free typed client pinned to the generation that admitted it.
pub struct UnaryProcessClient<F> {
    client: ProcessExportClient,
    family: PhantomData<fn() -> F>,
}

impl<F: UnaryProcessFamily> UnaryProcessClient<F> {
    pub(crate) fn connect(
        export: ProcessExportConfig,
        cwd: &Path,
        timeout_ms: u64,
    ) -> Result<Self> {
        let contract = F::CONTRACT.authority();
        ensure!(&export.authority()? == contract, "unary contract mismatch");
        let client = ProcessExportClient::connect(
            contract.slot,
            contract.contract_version,
            export,
            cwd,
            timeout_ms,
        )?;
        Ok(Self {
            client,
            family: PhantomData,
        })
    }

    /// The scope controls this invocation only. Retiring another generation
    /// or dropping another caller never transfers its cancellation to us.
    pub async fn call(&self, request: F::Request, scope: &ExecutionScope) -> Result<F::Response> {
        ensure!(
            !scope.cancellation.is_cancelled(),
            "canceled before unary dispatch"
        );
        self.client
            .invoke_with_dispatcher_and_cancellation(
                F::CONTRACT.method(),
                request,
                Arc::new(NoAsyncHostRequests),
                &scope.cancellation,
            )
            .await
    }
}

impl RuntimeRegistry {
    /// Bind a family admitted by this registry. The blocking handshake runs
    /// away from the async executor and cannot dispatch a canceled request.
    pub async fn bind_unary_family<F: UnaryProcessFamily + 'static>(
        &self,
        module_id: &str,
        timeout_ms: u64,
        scope: &ExecutionScope,
    ) -> Result<UnaryProcessClient<F>> {
        ensure!(
            !scope.cancellation.is_cancelled(),
            "canceled before unary handshake"
        );
        let export = self.unary.select::<F>(module_id)?;
        let cwd = self.cwd.clone();
        await_unary_handshake(&scope.cancellation, move || {
            UnaryProcessClient::connect(export, &cwd, timeout_ms)
        })
        .await
    }
}

async fn await_unary_handshake<T: Send + 'static>(
    cancellation: &CancellationToken,
    connect: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let mut handshake = tokio::task::spawn_blocking(connect);
    let result = tokio::select! {
        biased;
        _ = cancellation.cancelled() => {
            // This prevents a queued handshake from starting. One already
            // running can finish on the blocking pool, but no client is
            // delivered and no request is dispatched by this handshake.
            handshake.abort();
            anyhow::bail!("canceled during unary handshake");
        }
        result = &mut handshake => result,
    };
    let client = result??;
    ensure!(
        !cancellation.is_cancelled(),
        "canceled during unary handshake"
    );
    Ok(client)
}

#[cfg(test)]
mod handshake_lifecycle_tests {
    use super::*;

    #[tokio::test]
    async fn stop_releases_the_waiter_while_the_handshake_is_still_blocked() {
        use std::time::Duration;

        let cancellation = CancellationToken::new();
        let stop = cancellation.clone();
        let (started, running) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let waiter = tokio::spawn(async move {
            await_unary_handshake(&cancellation, move || {
                started.send(()).unwrap();
                let _ = wait.recv();
                Ok(42)
            })
            .await
        });
        running.await.unwrap();
        stop.cancel();
        let canceled = tokio::time::timeout(Duration::from_millis(250), waiter).await;
        drop(release);
        assert_eq!(
            canceled
                .expect("Stop must not wait for the blocking handshake")
                .unwrap()
                .unwrap_err()
                .to_string(),
            "canceled during unary handshake"
        );
    }

    #[tokio::test]
    async fn uncanceled_handshake_preserves_success_and_failure() {
        let cancellation = CancellationToken::new();
        assert_eq!(
            await_unary_handshake(&cancellation, || Ok(42))
                .await
                .unwrap(),
            42
        );
        assert_eq!(
            await_unary_handshake::<()>(&cancellation, || anyhow::bail!("closed pipe"))
                .await
                .unwrap_err()
                .to_string(),
            "closed pipe"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{AssemblyPlan, ModuleCatalog};
    use serde_json::json;

    struct Span;
    impl UnaryProcessFamily for Span {
        type Request = Vec<i32>;
        type Response = [i32; 2];
        const CONTRACT: &'static UnaryProcessContract =
            &UnaryProcessContract::new("span", "v1", &["span.measure"]);
    }

    #[tokio::test]
    async fn only_an_explicit_host_family_admits_settings_and_a_typed_export() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("profile.json");
        std::fs::write(
            &path,
            json!({
                "components": { "calculator": {
                    "command": "must-not-start-during-planning",
                    "exports": { "span": { "linear": {} } }
                } },
                "module_config": { "span": { "linear": { "mode": "bounded" } } }
            })
            .to_string(),
        )
        .unwrap();
        assert!(AppConfig::load(Some(&path)).await.is_err());
        let families = &[Span::CONTRACT];
        let config = AppConfig::load_with_unary_families(Some(&path), families)
            .await
            .unwrap();
        assert!(ModuleCatalog::from_config(&config).is_err());
        let catalog = ModuleCatalog::from_config_with_unary_families(&config, families).unwrap();
        assert!(catalog.unary.select::<Span>("linear").is_ok());
        assert!(catalog.unary.select::<Span>("absent").is_err());
        struct Other;
        impl UnaryProcessFamily for Other {
            type Request = Vec<i32>;
            type Response = [i32; 2];
            const CONTRACT: &'static UnaryProcessContract =
                &UnaryProcessContract::new("span", "v1", &["other.method"]);
        }
        assert!(catalog.unary.select::<Other>("linear").is_err());
        let mut invalid = config.clone();
        invalid
            .module_config
            .get_mut("span")
            .unwrap()
            .insert("absent".into(), json!({}));
        assert!(invalid.validate_with_unary_families(families).is_err());
        let plan =
            AssemblyPlan::resolve(config, Some(&path), root.path().into(), &catalog).unwrap();
        assert_eq!(
            plan.components[0].exports[0].module_methods,
            ["span.measure"]
        );
        assert!(plan.components[0].exports[0].host_methods.is_empty());
    }

    #[test]
    fn resume_reuses_the_host_catalog_without_starting_other_exports() {
        let root = tempfile::tempdir().unwrap();
        let config: AppConfig = serde_json::from_value(json!({
            "modules": {"session_storage": "not-installed"},
            "components": {"calculator": {
                "command": "unrelated-unary-worker-must-not-start",
                "exports": { "span": { "linear": {} } }
            }}
        }))
        .unwrap();
        assert!(ModuleCatalog::selected_session_storage(&config, root.path()).is_err());
        let catalog =
            ModuleCatalog::from_config_with_unary_families(&config, &[Span::CONTRACT]).unwrap();
        let failed = crate::core::AgentRuntimeBuilder::new(config, root.path().into())
            .with_module_catalog(catalog)
            .resume_from_session_dir(root.path().join("1"), crate::domain::new_thread_id())
            .err()
            .expect("no such storage export");
        assert_eq!(
            failed.to_string(),
            "unsupported session_storage module: not-installed"
        );
    }

    #[tokio::test]
    async fn retained_runtime_snapshot_invokes_the_original_typed_family_after_reload() -> Result<()>
    {
        use crate::core::{AgentRuntime, PreparedAssembly};
        use proteus_kernel::CancellationToken;
        let root = tempfile::tempdir()?;
        let worker = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/unary_span.py");
        let prepare = |generation: &str| -> Result<_> {
            let config: AppConfig = serde_json::from_value(json!({
                "components": { "calculator": {
                    "command": "python3", "args": [&worker],
                    "exports": { "span": { "linear": {} } }
                } },
                "module_config": { "span": { "linear": { "generation": generation } } }
            }))?;
            let catalog =
                ModuleCatalog::from_config_with_unary_families(&config, &[Span::CONTRACT])?;
            Ok((config, catalog))
        };
        let (config, catalog) = prepare("A")?;
        let runtime = AgentRuntime::builder(config, root.path().into())
            .with_module_catalog(catalog)
            .build_async()
            .await?;
        let old = runtime.snapshot().await;
        let scope = ExecutionScope::fresh(CancellationToken::new());
        let a = old
            .registry
            .bind_unary_family::<Span>("linear", 3000, &scope)
            .await?;
        assert_eq!(a.call(vec![6, -9, 12], &scope).await?, [-9, 12]);

        let next = |version| -> Result<PreparedAssembly> {
            let (config, catalog) = prepare(version)?;
            PreparedAssembly::from_catalog(config, root.path().into(), None, catalog)
        };
        runtime.reload_assembly(next("B")?, None).await?;
        let failed = runtime
            .reload_assembly_with_commit(
                next("never-published")?,
                None,
                None,
                None,
                None,
                || async { anyhow::bail!("synthetic publication failure") },
            )
            .await;
        assert!(failed.is_err());
        let current = runtime.snapshot().await;
        let b = current
            .registry
            .bind_unary_family::<Span>("linear", 3000, &scope)
            .await?;
        assert_eq!(b.call(vec![-3, 4], &scope).await?, [-3, 4]);
        let cancelled = scope.child_cancellation_scope();
        cancelled.cancellation.cancel();
        assert!(b.call(vec![1, 2], &cancelled).await.is_err());
        let retained = old
            .registry
            .bind_unary_family::<Span>("linear", 3000, &scope)
            .await?;
        assert_eq!(retained.call(vec![-11, 1], &scope).await?, [-11, 1]);
        assert_eq!(
            std::fs::read_to_string(root.path().join("span-calls"))?,
            "A\nB\nA\n"
        );
        assert!(!root.path().join("sessions").exists());
        Ok(())
    }

    #[test]
    fn reserved_duplicate_and_shared_unary_slots_are_not_admitted() {
        static ALIAS: UnaryProcessContract = UnaryProcessContract::new("tool", "v1", &["span"]);
        static PRIVATE: UnaryProcessContract =
            UnaryProcessContract::new(record_store::SLOT, "v1", &["span"]);
        let config = AppConfig::default();
        for families in [
            &[&ALIAS][..],
            &[&PRIVATE],
            &[Span::CONTRACT, Span::CONTRACT],
        ] {
            assert!(ModuleCatalog::from_config_with_unary_families(&config, families).is_err());
        }
        for exports in [
            json!({"span": {"a": {}, "b": {}}}),
            json!({"span": {"a": {}}, "model": {"unrelated": {}}}),
        ] {
            let mut config = config.clone();
            config.components.insert(
                "calculator".into(),
                serde_json::from_value(json!({"command": "must-not-run", "exports": exports}))
                    .unwrap(),
            );
            assert!(
                ModuleCatalog::from_config_with_unary_families(&config, &[Span::CONTRACT]).is_err()
            );
        }
    }
}
