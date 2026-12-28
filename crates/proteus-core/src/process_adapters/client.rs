use std::{path::Path, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail};
use proteus_module_protocol::v1::{
    AsyncHostRequestDispatcher, CancelCause, ComponentBroker, ComponentBrokerError,
    InvocationHandle, InvocationTerminal, NoAsyncHostRequests,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::contracts::CancellationToken;

use super::{
    ProcessExportConfig, ProcessInvocationError, ProcessInvocationFailure,
    invocation_scope::{current_parent, scoped_dispatcher},
};

mod cancellation;

use cancellation::CancellationSource;

/// Typed view of one export on a shared multiplexed process component broker.
#[derive(Clone)]
pub struct ProcessExportClient {
    target: proteus_contracts::contracts::ProcessComponentExportRef,
    timeout: Duration,
    broker: Arc<ComponentBroker>,
}

impl ProcessExportClient {
    pub fn connect(
        slot: &str,
        contract_version: &str,
        config: ProcessExportConfig,
        workspace: &Path,
        default_timeout_ms: u64,
    ) -> Result<Self> {
        config.validate_for(slot, default_timeout_ms)?;
        if config.binding().contract_version != contract_version {
            bail!(
                "component {:?} export {}/{} uses contract {:?}, expected {:?}",
                config.component_id(),
                config.slot(),
                config.module_id(),
                config.binding().contract_version,
                contract_version
            );
        }
        let timeout = config.timeout(default_timeout_ms);
        let target = config.binding().export_ref();
        let broker = config.connect(workspace)?;
        Ok(Self {
            target,
            timeout,
            broker,
        })
    }

    pub(crate) fn supports_feature(&self, feature: &str) -> bool {
        self.broker.manifest().is_ok_and(|manifest| {
            manifest.exports.iter().any(|export| {
                export.slot == self.target.slot
                    && export.module_id == self.target.module_id
                    && export.module_features.iter().any(|value| value == feature)
            })
        })
    }

    pub(crate) fn with_timeout_cap(&self, cap: Duration) -> Self {
        self.with_timeout(self.timeout.min(cap))
    }

    pub(super) fn with_timeout(&self, timeout: Duration) -> Self {
        Self {
            timeout,
            ..self.clone()
        }
    }

    pub async fn invoke<P, R>(&self, method: &str, params: &P) -> Result<R>
    where
        P: Serialize,
        R: DeserializeOwned,
    {
        let value = self.encode(method, params)?;
        self.invoke_value(method, value).await
    }

    pub(super) async fn invoke_value<R: DeserializeOwned>(
        &self,
        method: &str,
        value: Value,
    ) -> Result<R> {
        let mut handle = self
            .start(method, value, Arc::new(NoAsyncHostRequests))
            .await
            .with_context(|| self.invocation_context(method))?;
        let terminal = handle
            .result()
            .await
            .with_context(|| self.invocation_context(method))?;
        self.decode(method, terminal)
    }

    /// Owned parameters are released after encoding, before broker admission.
    pub fn invoke_with_dispatcher_and_cancel_check<P, R, F>(
        &self,
        method: &str,
        params: P,
        encode: fn(&mut P) -> serde_json::Result<Value>,
        dispatcher: Arc<dyn AsyncHostRequestDispatcher>,
        is_cancelled: F,
    ) -> impl Future<Output = Result<R>>
    where
        R: DeserializeOwned,
        F: Fn() -> bool,
    {
        self.invoke_with_cancellation_source(
            method,
            params,
            encode,
            move |_| dispatcher,
            CancellationSource::Check {
                check: is_cancelled,
                poll: None,
            },
        )
    }

    /// Reuse the invocation's token rather than waking periodically to poll it.
    /// Owned parameters are released after encoding, before broker admission.
    pub async fn invoke_with_dispatcher_and_cancellation<P, R>(
        &self,
        method: &str,
        params: P,
        dispatcher: Arc<dyn AsyncHostRequestDispatcher>,
        cancellation: &CancellationToken,
    ) -> Result<R>
    where
        P: Serialize,
        R: DeserializeOwned,
    {
        self.invoke_with_dispatcher_factory(
            method,
            params,
            |params| serde_json::to_value(params),
            move |_| dispatcher,
            cancellation,
        )
        .await
    }

    /// Encode before broker admission. A specialized encoder can transfer
    /// fields not needed by the dispatcher, which receives the remaining input.
    pub(super) async fn invoke_with_dispatcher_factory<P, R>(
        &self,
        method: &str,
        params: P,
        encode: fn(&mut P) -> serde_json::Result<Value>,
        make_dispatcher: impl FnOnce(P) -> Arc<dyn AsyncHostRequestDispatcher>,
        cancellation: &CancellationToken,
    ) -> Result<R>
    where
        R: DeserializeOwned,
    {
        self.invoke_with_cancellation_source(
            method,
            params,
            encode,
            make_dispatcher,
            CancellationSource::<fn() -> bool>::Token(cancellation),
        )
        .await
    }

    async fn invoke_with_cancellation_source<P, R, F>(
        &self,
        method: &str,
        mut params: P,
        encode: fn(&mut P) -> serde_json::Result<Value>,
        make_dispatcher: impl FnOnce(P) -> Arc<dyn AsyncHostRequestDispatcher>,
        mut cancellation: CancellationSource<'_, F>,
    ) -> Result<R>
    where
        R: DeserializeOwned,
        F: Fn() -> bool,
    {
        if cancellation.is_cancelled() {
            bail!(
                "process module {:?}: {method} was canceled",
                self.module_id()
            );
        }
        let value = encode(&mut params).with_context(|| self.encode_context(method))?;
        // Encoding a wide history can take long enough for a real Stop to
        // arrive. Before building the dispatcher or starting the broker
        // request, consult the token again. Callback-only hosts keep their
        // existing predicate polling schedule.
        if matches!(&cancellation, CancellationSource::Token(token) if token.is_cancelled()) {
            bail!(
                "process module {:?}: {method} was canceled",
                self.module_id()
            );
        }
        let dispatcher = make_dispatcher(params);
        let mut handle = {
            let start = self.start(method, value, dispatcher);
            tokio::pin!(start);
            cancellation.begin_wait();
            // Dropping pending admission closes its terminal receiver, including
            // while the broker is waiting for a restarted worker's handshake.
            loop {
                tokio::select! {
                    result = &mut start => break result,
                    canceled = cancellation.observe() => {
                        if canceled {
                            bail!("process module {:?}: {method} was canceled", self.module_id());
                        }
                    }
                }
            }
        }
        .with_context(|| self.invocation_context(method))?;
        let cancel = handle.cancel_handle();
        let mut terminal = Box::pin(handle.result());
        cancellation.begin_wait();
        let terminal = loop {
            tokio::select! {
                result = &mut terminal => break result,
                canceled = cancellation.observe() => {
                    if canceled {
                        cancel.cancel_async(CancelCause::User)
                            .await
                            .with_context(|| self.invocation_context(method))?;
                        break terminal.await;
                    }
                }
            }
        }
        .with_context(|| self.invocation_context(method))?;
        self.decode(method, terminal)
    }

    /// Used while a catalog is being built, before runtime traffic can start.
    pub fn invoke_bootstrap<P, R>(&self, method: &str, params: &P) -> Result<R>
    where
        P: Serialize,
        R: DeserializeOwned,
    {
        let value = self.encode(method, params)?;
        let terminal = self
            .broker
            .invoke_bootstrap(&self.target, method, value, self.timeout)
            .with_context(|| self.invocation_context(method))?;
        self.decode(method, terminal)
    }

    /// Used only by callback-free synchronous slot traits.
    pub fn invoke_blocking<P, R>(&self, method: &str, params: &P) -> Result<R>
    where
        P: Serialize,
        R: DeserializeOwned,
    {
        self.invoke_blocking_with(method, params, serde_json::from_value)
    }

    pub(super) fn invoke_blocking_with<P: Serialize, R>(
        &self,
        method: &str,
        params: &P,
        decode_value: impl FnOnce(Value) -> serde_json::Result<R>,
    ) -> Result<R> {
        let value = self.encode(method, params)?;
        self.invoke_blocking_value_with(method, value, decode_value)
    }

    pub(super) fn invoke_blocking_value<R: DeserializeOwned>(
        &self,
        method: &str,
        value: Value,
    ) -> Result<R> {
        self.invoke_blocking_value_with(method, value, serde_json::from_value)
    }

    fn invoke_blocking_value_with<R>(
        &self,
        method: &str,
        value: Value,
        decode_value: impl FnOnce(Value) -> serde_json::Result<R>,
    ) -> Result<R> {
        let terminal = match current_parent(&self.broker) {
            Some(parent) => self.broker.invoke_nested_blocking(
                &parent,
                &self.target,
                method,
                value,
                self.timeout,
            ),
            None => self
                .broker
                .invoke_blocking(&self.target, method, value, self.timeout),
        }
        .with_context(|| self.invocation_context(method))?;
        self.decode_with(method, terminal, decode_value)
    }

    pub fn module_id(&self) -> &str {
        &self.target.module_id
    }

    #[cfg(unix)]
    pub(super) fn pinned_generation(&self) -> Result<u64> {
        let snapshot = self.broker.snapshot()?;
        anyhow::ensure!(
            snapshot.pid.is_some(),
            "process worker exited during admission"
        );
        Ok(snapshot.generation)
    }

    pub(super) async fn invoke_for_generation<P: Serialize, R: DeserializeOwned>(
        &self,
        generation: u64,
        method: &str,
        params: &P,
    ) -> Result<R> {
        let params = self.encode(method, params)?;
        let mut invocation = self
            .broker
            .start_invocation_for_generation(
                generation,
                &self.target,
                method,
                params,
                Duration::from_secs(5),
            )
            .await?;
        self.decode(method, invocation.result().await?)
    }

    pub(super) async fn start(
        &self,
        method: &str,
        params: Value,
        dispatcher: Arc<dyn AsyncHostRequestDispatcher>,
    ) -> Result<InvocationHandle, ComponentBrokerError> {
        let dispatcher = scoped_dispatcher(&self.broker, dispatcher);
        match current_parent(&self.broker) {
            Some(parent) => {
                self.broker
                    .start_nested_invocation(
                        &parent,
                        &self.target,
                        method,
                        params,
                        self.timeout,
                        dispatcher,
                    )
                    .await
            }
            None => {
                self.broker
                    .start_invocation_with_dispatcher(
                        &self.target,
                        method,
                        params,
                        self.timeout,
                        dispatcher,
                    )
                    .await
            }
        }
    }

    pub(super) fn encode<P: Serialize>(&self, method: &str, params: &P) -> Result<Value> {
        serde_json::to_value(params).with_context(|| self.encode_context(method))
    }

    fn encode_context(&self, method: &str) -> String {
        format!(
            "process module {:?}: failed to serialize {method} request",
            self.module_id()
        )
    }

    pub(super) fn invocation_context(&self, method: &str) -> String {
        format!(
            "process component {:?} export {:?}: {method} invocation failed",
            self.broker.binding().component_id(),
            self.module_id()
        )
    }

    pub(super) fn reset(&self) {
        let _ = self.broker.reset();
    }

    pub(super) fn decode<R: DeserializeOwned>(
        &self,
        method: &str,
        terminal: InvocationTerminal,
    ) -> Result<R> {
        self.decode_with(method, terminal, serde_json::from_value)
    }

    fn decode_with<R>(
        &self,
        method: &str,
        terminal: InvocationTerminal,
        decode_value: impl FnOnce(Value) -> serde_json::Result<R>,
    ) -> Result<R> {
        let value = terminal_value(terminal, self.module_id(), method)?;
        match decode_value(value) {
            Ok(response) => Ok(response),
            Err(error) => {
                let _ = self.broker.reset();
                Err(error).with_context(|| {
                    format!(
                        "process component {:?} export {:?}: {method} returned an invalid response",
                        self.broker.binding().component_id(),
                        self.module_id()
                    )
                })
            }
        }
    }
}

fn terminal_value(terminal: InvocationTerminal, module_id: &str, method: &str) -> Result<Value> {
    let failure = match terminal {
        InvocationTerminal::Success(value) => return Ok(value),
        InvocationTerminal::ModuleError(error) => ProcessInvocationFailure::Module(error),
        InvocationTerminal::Canceled => ProcessInvocationFailure::Canceled,
        InvocationTerminal::TimedOut => ProcessInvocationFailure::TimedOut,
        InvocationTerminal::FrameTooLarge {
            bytes,
            max_frame_bytes,
        } => ProcessInvocationFailure::FrameTooLarge {
            bytes,
            max_frame_bytes,
        },
        InvocationTerminal::ComponentLost(failure) => {
            ProcessInvocationFailure::ComponentLost(failure)
        }
    };
    Err(ProcessInvocationError::new(module_id, method, failure).into())
}

#[cfg(test)]
#[path = "client/cancellation_tests.rs"]
mod cancellation_tests;

#[cfg(test)]
mod tests {
    use std::{path::Path, sync::Arc};

    use proteus_module_protocol::{
        ProcessExportBinding, ProcessModuleRpcError,
        v1::{
            AsyncHostRequestDispatcher, ComponentFailure, ComponentHostRequest, HostRequestFuture,
            InvocationTerminal,
        },
    };
    use serde_json::{Value, json};

    use super::{
        ProcessExportClient, ProcessInvocationError, ProcessInvocationFailure, terminal_value,
    };
    use crate::{
        contracts::{
            CancellationToken, PROCESS_CONTEXT_BUILD_METHOD, PROCESS_CONTEXT_CONTRACT_VERSION,
            PROCESS_CONTEXT_PROVIDER_CONTRACT_VERSION, PROCESS_CONTEXT_PROVIDER_METHOD,
            PROCESS_POLICY_CONTRACT_VERSION, PROCESS_POLICY_EVALUATE_METHOD,
        },
        process_adapters::{ProcessComponentConfig, ProcessComponentLauncher},
    };

    #[test]
    fn invocation_terminals_preserve_their_failure_class_in_adapter_errors() {
        let cases = [
            (
                InvocationTerminal::Canceled,
                ProcessInvocationFailure::Canceled,
                "was canceled",
            ),
            (
                InvocationTerminal::TimedOut,
                ProcessInvocationFailure::TimedOut,
                "timed out",
            ),
            (
                InvocationTerminal::FrameTooLarge {
                    bytes: 8498691,
                    max_frame_bytes: 8388608,
                },
                ProcessInvocationFailure::FrameTooLarge {
                    bytes: 8498691,
                    max_frame_bytes: 8388608,
                },
                "8498691 bytes exceeds transport.max_frame_bytes=8388608",
            ),
            (
                InvocationTerminal::ComponentLost(ComponentFailure::Protocol),
                ProcessInvocationFailure::ComponentLost(ComponentFailure::Protocol),
                "lost its component: Protocol",
            ),
            (
                InvocationTerminal::ModuleError(ProcessModuleRpcError::new(-32000, "broken")),
                ProcessInvocationFailure::Module(ProcessModuleRpcError::new(-32000, "broken")),
                "returned an error",
            ),
        ];

        for (terminal, expected_failure, expected_message) in cases {
            let error = terminal_value(terminal, "probe", "run")
                .expect_err("non-success terminal must remain an error");
            let typed = error
                .downcast_ref::<ProcessInvocationError>()
                .expect("terminal class remains machine-readable");
            assert_eq!(typed.module_id(), "probe");
            assert_eq!(typed.method(), "run");
            assert_eq!(typed.failure(), &expected_failure);
            assert!(format!("{error:#}").contains(expected_message), "{error:#}");
        }
    }

    struct NestedProbeDispatcher {
        search: Arc<ProcessExportClient>,
        policy: Arc<ProcessExportClient>,
    }

    impl AsyncHostRequestDispatcher for NestedProbeDispatcher {
        fn dispatch(&self, request: ComponentHostRequest) -> HostRequestFuture {
            let search = Arc::clone(&self.search);
            let outer_id = request.invocation.id().to_owned();
            let blocking: Result<Value, ProcessModuleRpcError> = self
                .policy
                .invoke_blocking(PROCESS_POLICY_EVALUATE_METHOD, &json!({"op": "lineage"}))
                .map_err(callback_error);
            Box::pin(async move {
                let asynchronous: Value = search
                    .invoke(PROCESS_CONTEXT_PROVIDER_METHOD, &json!({"op": "lineage"}))
                    .await
                    .map_err(callback_error)?;
                let blocking = blocking?;
                Ok(json!({
                    "outer_id": outer_id,
                    "asynchronous": asynchronous,
                    "blocking": blocking,
                }))
            })
        }
    }

    fn callback_error(error: anyhow::Error) -> ProcessModuleRpcError {
        ProcessModuleRpcError::new(-32_100, format!("nested probe failed: {error:#}"))
    }

    fn fixture_path() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../proteus-module-protocol/tests/fixtures/multiplex_worker.py")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn callback_reentry_preserves_lineage_for_async_and_blocking_same_broker_calls() {
        let workspace = tempfile::tempdir().expect("workspace");
        let component: ProcessComponentConfig = serde_json::from_value(json!({
            "command": "python3",
            "args": [fixture_path()],
            "handshake_timeout_ms": 3_000,
            "exports": {
                "context": {"scope.context": {"timeout_ms": 3_000}},
                "context_provider": {"scope.search": {"timeout_ms": 3_000}},
                "policy": {"scope.policy": {"timeout_ms": 3_000}}
            }
        }))
        .expect("component config");
        let bindings = [
            ProcessExportBinding::new(
                "context",
                "scope.context",
                PROCESS_CONTEXT_CONTRACT_VERSION,
                json!({}),
            )
            .expect("context binding"),
            ProcessExportBinding::new(
                "context_provider",
                "scope.search",
                PROCESS_CONTEXT_PROVIDER_CONTRACT_VERSION,
                json!({}),
            )
            .expect("search binding"),
            ProcessExportBinding::new(
                "policy",
                "scope.policy",
                PROCESS_POLICY_CONTRACT_VERSION,
                json!({}),
            )
            .expect("policy binding"),
        ];
        let binding = proteus_module_protocol::ProcessComponentBinding::new(
            "scope-probe",
            bindings,
            proteus_contracts::standard_process_authority::PROCESS_CONTRACT_AUTHORITIES,
        )
        .expect("component binding");
        let launcher = ProcessComponentLauncher::new(component, binding).expect("launcher");
        let context = Arc::new(
            ProcessExportClient::connect(
                "context",
                PROCESS_CONTEXT_CONTRACT_VERSION,
                launcher
                    .export("context", "scope.context")
                    .expect("context export"),
                workspace.path(),
                3_000,
            )
            .expect("context client"),
        );
        let search = Arc::new(
            ProcessExportClient::connect(
                "context_provider",
                PROCESS_CONTEXT_PROVIDER_CONTRACT_VERSION,
                launcher
                    .export("context_provider", "scope.search")
                    .expect("search export"),
                workspace.path(),
                3_000,
            )
            .expect("search client"),
        );
        let policy = Arc::new(
            ProcessExportClient::connect(
                "policy",
                PROCESS_POLICY_CONTRACT_VERSION,
                launcher
                    .export("policy", "scope.policy")
                    .expect("policy export"),
                workspace.path(),
                3_000,
            )
            .expect("policy client"),
        );

        let cancellation = CancellationToken::new();
        let response: Value = context
            .invoke_with_dispatcher_and_cancellation(
                PROCESS_CONTEXT_BUILD_METHOD,
                &json!({"op": "callback"}),
                Arc::new(NestedProbeDispatcher {
                    search: Arc::clone(&search),
                    policy,
                }),
                &cancellation,
            )
            .await
            .expect("outer invocation");
        let callback = &response["value"]["callback_result"];
        let outer_id = callback["outer_id"].as_str().expect("outer id");
        for kind in ["asynchronous", "blocking"] {
            let lineage = &callback[kind]["value"];
            assert_eq!(lineage["root_invocation_id"], outer_id, "{kind}");
            assert_eq!(lineage["parent_invocation_id"], outer_id, "{kind}");
            assert_eq!(lineage["depth"], 1, "{kind}");
        }

        let standalone: Value = search
            .invoke(PROCESS_CONTEXT_PROVIDER_METHOD, &json!({"op": "lineage"}))
            .await
            .expect("standalone search");
        let lineage = &standalone["value"];
        assert_eq!(lineage["parent_invocation_id"], Value::Null);
        assert_eq!(lineage["depth"], 0);
        assert!(
            lineage["root_invocation_id"]
                .as_str()
                .is_some_and(|id| id.starts_with("h:")),
            "standalone invocation must own a host-generated root id"
        );
    }
}
