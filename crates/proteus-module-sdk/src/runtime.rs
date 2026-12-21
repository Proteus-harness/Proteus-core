use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    marker::PhantomData,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use proteus_contracts::contracts::{
    PROCESS_COMPONENT_INITIALIZE_METHOD, PROCESS_COMPONENT_PROTOCOL_VERSION,
    PROCESS_MODULE_CANCEL_METHOD, PROCESS_MODULE_CANCELLED_CODE, ProcessComponentExportInitialize,
    ProcessComponentExportManifest, ProcessComponentExportRef, ProcessComponentInitialize,
    ProcessComponentInvocation, ProcessComponentManifest, ProcessInvocationLineage,
    ProcessModuleCancel,
};
use proteus_contracts::{record_store, standard_process_authority::process_contract_authority};
use proteus_module_protocol::{
    ProcessContractAuthority, ProcessModuleRpcError, UnaryProcessFamily,
    v1::{
        ComponentFrame, ComponentTransportConfig, WireDirection, history, parse_component_frame,
        parse_wire_id,
    },
};
use serde::Deserialize;
use serde_json::Value;

use crate::{
    Export,
    hosts::HostBridge,
    transport::{FrameReader, ModuleTransport, rpc_error, rpc_success},
};

const MAX_ACTIVE_INVOCATIONS: usize = 32;

#[derive(Clone, Copy, PartialEq, Eq)]
enum WorkerContract {
    Standard,
    RecordStore(record_store::RecordStoreFormat),
    Conversation,
    Unary(&'static ProcessContractAuthority),
    #[cfg(feature = "local-aggregate-lab")]
    LocalAggregate,
}

impl WorkerContract {
    fn authority(self, slot: &str, version: &str) -> Option<&'static ProcessContractAuthority> {
        match self {
            Self::Standard => process_contract_authority(slot, version),
            Self::RecordStore(_)
                if slot == record_store::SLOT && version == record_store::CONTRACT_VERSION =>
            {
                Some(&record_store::AUTHORITY)
            }
            Self::RecordStore(_) => None,
            Self::Unary(authority) => (slot == authority.slot
                && version == authority.contract_version)
                .then_some(authority),
            Self::Conversation => {
                let authority = &record_store::conversation::AUTHORITY;
                (slot == authority.slot && version == authority.contract_version)
                    .then_some(authority)
            }
            #[cfg(feature = "local-aggregate-lab")]
            Self::LocalAggregate => {
                let authority = &proteus_contracts::aggregate_lab::AUTHORITY;
                (slot == authority.slot && version == authority.contract_version)
                    .then_some(authority)
            }
        }
    }
}

struct ModuleExports {
    component_id: String,
    exports: BTreeMap<(String, String), BoundExport>,
}

struct BoundExport {
    implementation: Box<dyn Export>,
    authority: &'static ProcessContractAuthority,
}

#[derive(Clone)]
struct ActiveInvocation {
    cancellation: Arc<AtomicBool>,
    lineage: ProcessInvocationLineage,
}

struct ModuleRuntime {
    history_scope: Option<history::Scope>,
    stored: Mutex<Option<history::Stored>>,
    component: ModuleExports,
    transport: Arc<ModuleTransport>,
    generation: u64,
    active: Mutex<HashMap<String, ActiveInvocation>>,
    plugin_panicked: AtomicBool,
}

/// Serve newline-delimited JSON-RPC on stdin/stdout. Logs belong on stderr.
///
/// The factory only loads requested exports. It must reject unsupported identities
/// and configuration; the SDK never chooses implementations or defaults.
pub fn run(
    factory: impl Fn(ProcessComponentExportInitialize) -> Result<Box<dyn Export>>,
) -> Result<()> {
    serve_with_transport(
        std::io::BufReader::new(std::io::stdin()),
        std::io::stdout(),
        ComponentTransportConfig::from_environment()?,
        factory,
    )
}

/// Serve one explicitly selected, callback-free unary family over stdin/stdout.
///
/// The factory must accept only supported module IDs and configurations. The SDK
/// supplies the manifest and passes only the typed request to the handler. Shared
/// handlers may run concurrently. Cancellation still governs the terminal reply,
/// but the handler is not notified of cancellation while computing.
pub fn run_unary_family<F, H>(
    factory: impl Fn(&ProcessComponentExportInitialize) -> Result<H>,
) -> Result<()>
where
    F: UnaryProcessFamily + 'static,
    H: Fn(F::Request) -> Result<F::Response> + Send + Sync + 'static,
{
    serve_worker(
        std::io::BufReader::new(std::io::stdin()),
        std::io::stdout(),
        ComponentTransportConfig::from_environment()?,
        WorkerContract::Unary(F::CONTRACT.authority()),
        move |binding| -> Result<Box<dyn Export>> {
            let handle = factory(&binding)?;
            Ok(Box::new(UnaryExport::<F, H> {
                manifest: ProcessComponentExportManifest {
                    slot: binding.slot,
                    module_id: binding.module_id,
                    contract_version: binding.contract_version,
                    composition: binding.composition,
                    module_features: Vec::new(),
                    config_schema: None,
                },
                handle,
                family: PhantomData,
            }))
        },
    )
}

struct UnaryExport<F, H> {
    manifest: ProcessComponentExportManifest,
    handle: H,
    family: PhantomData<fn() -> F>,
}

impl<F, H> Export for UnaryExport<F, H>
where
    F: UnaryProcessFamily,
    H: Fn(F::Request) -> Result<F::Response> + Send + Sync,
{
    fn manifest(&self) -> ProcessComponentExportManifest {
        self.manifest.clone()
    }

    fn invoke(&self, _method: &str, params: Value, _host: &HostBridge) -> Result<Value> {
        // ModuleExports::dispatch already admits only the single family method.
        let request = serde_json::from_value(params).context("invalid unary family request")?;
        let response = (self.handle)(request)?;
        serde_json::to_value(response).context("invalid unary family response")
    }
}

/// Fixed host-only storage worker entry; never selected by the SDK's default run.
#[doc(hidden)]
pub fn run_record_store(
    factory: impl Fn(ProcessComponentExportInitialize) -> Result<Box<dyn Export>>,
) -> Result<()> {
    run_fixed_record_store(record_store::RecordStoreFormat::SqliteAggregateV1, factory)
}

/// Fixed sibling entry, not an SDK-supplied choice of path, authority, or callback.
#[doc(hidden)]
pub fn run_jsonl_record_store(
    factory: impl Fn(ProcessComponentExportInitialize) -> Result<Box<dyn Export>>,
) -> Result<()> {
    run_fixed_record_store(record_store::RecordStoreFormat::JsonlAggregateV1, factory)
}

/// Opt-in private SQLite execution log. The launcher must select this exact layout.
#[doc(hidden)]
pub fn run_sqlite_execution_log(
    factory: impl Fn(ProcessComponentExportInitialize) -> Result<Box<dyn Export>>,
) -> Result<()> {
    run_fixed_execution_log(
        record_store::RecordStoreFormat::SqliteExecutionLogV1,
        factory,
    )
}

/// Opt-in private JSONL execution log. Never infer the layout from the incoming request.
#[doc(hidden)]
pub fn run_jsonl_execution_log(
    factory: impl Fn(ProcessComponentExportInitialize) -> Result<Box<dyn Export>>,
) -> Result<()> {
    run_fixed_execution_log(
        record_store::RecordStoreFormat::JsonlExecutionLogV1,
        factory,
    )
}

/// Start the exact callback-free conversation writer selected by the host.
#[doc(hidden)]
pub fn run_conversation_store(
    factory: impl Fn(ProcessComponentExportInitialize) -> Result<Box<dyn Export>>,
) -> Result<()> {
    let control = std::env::var_os(record_store::INTERNAL_WORKER_ENV);
    anyhow::ensure!(
        control.as_deref()
            == Some(std::ffi::OsStr::new(
                record_store::conversation::WORKER_CONTROL
            )),
        "conversation worker requires its exact private launch mode"
    );
    serve_worker(
        std::io::BufReader::new(std::io::stdin()),
        std::io::stdout(),
        ComponentTransportConfig::from_environment()?,
        WorkerContract::Conversation,
        factory,
    )
}

fn run_fixed_execution_log(
    format: record_store::RecordStoreFormat,
    factory: impl Fn(ProcessComponentExportInitialize) -> Result<Box<dyn Export>>,
) -> Result<()> {
    let control = std::env::var_os(record_store::INTERNAL_WORKER_ENV);
    anyhow::ensure!(
        control.as_deref() == Some(std::ffi::OsStr::new(format.worker_control())),
        "execution log worker requires its exact private launch mode"
    );
    run_fixed_record_store(format, factory)
}

fn run_fixed_record_store(
    format: record_store::RecordStoreFormat,
    factory: impl Fn(ProcessComponentExportInitialize) -> Result<Box<dyn Export>>,
) -> Result<()> {
    serve_worker(
        std::io::BufReader::new(std::io::stdin()),
        std::io::stdout(),
        ComponentTransportConfig::from_environment()?,
        WorkerContract::RecordStore(format),
        factory,
    )
}

#[cfg(feature = "local-aggregate-lab")]
#[doc(hidden)]
pub fn run_local_aggregate(
    factory: impl Fn(ProcessComponentExportInitialize) -> Result<Box<dyn Export>>,
) -> Result<()> {
    serve_worker(
        std::io::BufReader::new(std::io::stdin()),
        std::io::stdout(),
        ComponentTransportConfig::from_environment()?,
        WorkerContract::LocalAggregate,
        factory,
    )
}

/// Serve the same protocol over owned streams, useful for worker integration tests.
/// stdin must have a single reader; invocation threads share the synchronized writer.
pub fn serve(
    reader: impl std::io::BufRead + 'static,
    writer: impl std::io::Write + Send + 'static,
    factory: impl Fn(ProcessComponentExportInitialize) -> Result<Box<dyn Export>>,
) -> Result<()> {
    serve_with_transport(reader, writer, ComponentTransportConfig::default(), factory)
}

/// Embed a worker with the same explicit per-component budget as its launcher.
/// `run` reads the launch environment; `serve` keeps ordinary defaults.
pub fn serve_with_transport(
    reader: impl std::io::BufRead + 'static,
    writer: impl std::io::Write + Send + 'static,
    transport: ComponentTransportConfig,
    factory: impl Fn(ProcessComponentExportInitialize) -> Result<Box<dyn Export>>,
) -> Result<()> {
    serve_worker(reader, writer, transport, WorkerContract::Standard, factory)
}

fn serve_worker(
    reader: impl std::io::BufRead + 'static,
    writer: impl std::io::Write + Send + 'static,
    transport: ComponentTransportConfig,
    contract: WorkerContract,
    factory: impl Fn(ProcessComponentExportInitialize) -> Result<Box<dyn Export>>,
) -> Result<()> {
    transport.validate()?;
    let mut reader = FrameReader::new(reader, transport.max_frame_bytes);
    let initialize_value = reader
        .read()?
        .ok_or_else(|| anyhow!("missing initialize request"))?;
    let ComponentFrame::Request {
        id: initialize_id,
        method,
        params,
    } = parse_component_frame(initialize_value)?
    else {
        bail!("first frame must be a JSON-RPC initialize request");
    };
    if method != PROCESS_COMPONENT_INITIALIZE_METHOD {
        bail!("first request must be JSON-RPC initialize");
    }
    let initialize_wire_id = parse_wire_id(&initialize_id)?;
    if initialize_wire_id.direction != WireDirection::Host || initialize_wire_id.sequence != 0 {
        bail!("initialize request must use host id sequence zero");
    }
    let binding: ProcessComponentInitialize =
        serde_json::from_value(params).context("invalid process component initialize params")?;
    validate_initialize(&binding, contract)?;

    let mut exports = BTreeMap::new();
    let mut manifests = Vec::with_capacity(binding.exports.len());
    for export in binding.exports {
        // Keep only the handshake metadata needed to check the manifest. The
        // implementation takes ownership of the original configuration.
        let key = (export.slot.clone(), export.module_id.clone());
        let contract_version = export.contract_version.clone();
        let composition = export.composition;
        let host_features = export.host_features.clone();
        let implementation = factory(export)?;
        let manifest = implementation.manifest();
        if (&manifest.slot, &manifest.module_id) != (&key.0, &key.1)
            || manifest.contract_version != contract_version
            || manifest.composition != composition
        {
            bail!("export factory changed requested identity or contract");
        }
        let mut seen = BTreeSet::new();
        for feature in &manifest.module_features {
            if !host_features.contains(feature) || !seen.insert(feature) {
                bail!("export confirmed an unoffered or duplicate feature {feature:?}");
            }
        }
        let authority = contract
            .authority(&manifest.slot, &manifest.contract_version)
            .expect("validated export authority");
        exports.insert(
            key,
            BoundExport {
                implementation,
                authority,
            },
        );
        manifests.push(manifest);
    }
    // Preserve the map's wire order without rebuilding the validated manifests.
    manifests.sort_unstable_by(|a, b| (&a.slot, &a.module_id).cmp(&(&b.slot, &b.module_id)));
    let chunks = binding
        .metadata
        .0
        .get(history::chunks::FEATURE)
        .and_then(Value::as_bool)
        == Some(true);
    let history_scope = binding
        .metadata
        .0
        .get(history::REF_FEATURE)
        .and_then(history::Scope::from_offer)
        .filter(|_| chunks);
    let mut manifest = ProcessComponentManifest {
        protocol_version: PROCESS_COMPONENT_PROTOCOL_VERSION.to_owned(),
        component_id: binding.component_id.clone(),
        exports: manifests,
        metadata: proteus_contracts::extension_metadata::ExtensionMetadata(BTreeMap::from([
            (history::FEATURE.into(), Value::Bool(true)),
            (
                proteus_contracts::contracts::PROCESS_INVOCATION_BUDGET_METADATA.into(),
                Value::Bool(true),
            ),
        ])),
    };
    if chunks {
        manifest
            .metadata
            .0
            .insert(history::chunks::FEATURE.into(), Value::Bool(true));
    }
    if let Some(scope) = history_scope {
        manifest
            .metadata
            .0
            .insert(history::REF_FEATURE.into(), scope.offer());
    }
    let transport = Arc::new(ModuleTransport::new(
        initialize_wire_id.generation,
        writer,
        transport.max_frame_bytes,
        chunks,
    ));
    transport.write(rpc_success(&initialize_id, serde_json::to_value(manifest)?))?;

    let runtime = Arc::new(ModuleRuntime {
        history_scope,
        stored: Mutex::new(None),
        component: ModuleExports {
            component_id: binding.component_id,
            exports,
        },
        transport,
        generation: initialize_wire_id.generation,
        active: Mutex::new(HashMap::new()),
        plugin_panicked: AtomicBool::new(false),
    });

    // EOF and every `?` failure must release cooperative work and callbacks,
    // including when this library is embedded rather than the process exiting.
    let _shutdown = RuntimeShutdown(Arc::clone(&runtime));
    let mut history = None;
    let mut incoming = history::chunks::Receiver::default();
    while let Some(value) = reader.read()? {
        let value = if chunks {
            let Some(frame) = incoming.receive(value)? else {
                continue;
            };
            frame
        } else {
            value
        };
        match parse_component_frame(value)? {
            ComponentFrame::Request { id, method, params } => {
                runtime.start_invocation(id, method, params, &mut history)?;
            }
            ComponentFrame::Notification { method, params } => runtime.cancel(method, params)?,
            ComponentFrame::Response { id, result } => {
                runtime.complete_callback(id, result)?;
            }
        }
    }
    incoming.finish()
}

struct RuntimeShutdown(Arc<ModuleRuntime>);

impl Drop for RuntimeShutdown {
    fn drop(&mut self) {
        if let Ok(active) = self.0.active.lock() {
            for invocation in active.values() {
                invocation.cancellation.store(true, Ordering::SeqCst);
            }
        }
        self.0.transport.close();
    }
}

impl ModuleRuntime {
    fn start_invocation(
        self: &Arc<Self>,
        request_id: String,
        method: String,
        params: Value,
        previous: &mut Option<history::Base>,
    ) -> Result<()> {
        // The host supplied remaining time. Preparing this invocation's
        // envelope/history consumes that time as much as running the export.
        let received_at = Instant::now();
        if method == PROCESS_COMPONENT_INITIALIZE_METHOD {
            bail!("invalid component invocation method {method:?}");
        }
        self.validate_invocation_id(&request_id)?;
        let ProcessComponentInvocation {
            export,
            lineage,
            budget_ms,
            mut params,
        } = serde_json::from_value(params)
            .context("invalid process component invocation params")?;
        // Read order, not thread scheduling or completion order, defines the
        // next base. This also covers a subsequent capacity rejection.
        let history = history::Base::receive_scoped(
            self.history_scope,
            previous.as_ref(),
            &request_id,
            &export,
            &method,
            &mut params,
        )?;
        if let Some(base) = history.as_ref().and_then(history::Base::connection_base) {
            *previous = Some(base);
        }
        let cancellation = Arc::new(AtomicBool::new(false));
        {
            let mut active = self
                .active
                .lock()
                .map_err(|_| anyhow!("active invocation map poisoned"))?;
            if active.contains_key(&request_id) {
                bail!("invocation id was reused: {request_id}");
            }
            validate_lineage(&request_id, &lineage, &active, self.generation)?;
            if active.len() >= MAX_ACTIVE_INVOCATIONS {
                drop(active);
                self.transport.write(rpc_error(
                    &request_id,
                    ProcessModuleRpcError::new(
                        -32014,
                        "component active invocation capacity is exhausted",
                    ),
                ))?;
                return Ok(());
            }
            active.insert(
                request_id.clone(),
                ActiveInvocation {
                    cancellation: Arc::clone(&cancellation),
                    lineage,
                },
            );
        }

        let runtime = Arc::clone(self);
        let invocation_id = request_id;
        let thread_id = invocation_id.replace(':', "-");
        let invocation_id_for_thread = invocation_id.clone();
        let deadline =
            budget_ms.and_then(|ms| received_at.checked_add(Duration::from_millis(ms)));
        match thread::Builder::new()
            .name(format!("component-invocation-{thread_id}"))
            .spawn(move || {
                runtime.execute_invocation(
                    invocation_id_for_thread,
                    history,
                    method,
                    export,
                    params,
                    cancellation,
                    deadline,
                );
            }) {
            Ok(handle) => drop(handle),
            Err(error) => {
                let response = rpc_error(
                    &invocation_id,
                    ProcessModuleRpcError::new(
                        -32015,
                        format!("failed to start invocation task: {error}"),
                    ),
                );
                self.transport.write(response)?;
                self.finish_invocation(&invocation_id)?;
            }
        }
        Ok(())
    }

    fn execute_invocation(
        self: Arc<Self>,
        invocation_id: String,
        mut history: Option<history::Base>,
        method: String,
        export: ProcessComponentExportRef,
        mut params: Value,
        cancellation: Arc<AtomicBool>,
        deadline: Option<Instant>,
    ) {
        let mut bridge = HostBridge::new(
            Arc::clone(&self.transport),
            invocation_id.clone(),
            Arc::clone(&cancellation),
            deadline,
        );
        if export.slot == "workflow" {
            bridge.history = history.take().map(|base| Arc::new(Mutex::new(base)));
        }
        let mut read = if export.slot == "session_storage" {
            history::Read::negotiate_scoped(
                self.history_scope,
                self.stored.lock().unwrap().as_ref(),
                &export,
                &method,
                &mut params,
                false,
            )
        } else {
            None
        };
        let result = if self.plugin_panicked.load(Ordering::Acquire) {
            Err(anyhow!("component unavailable after a panic"))
        } else {
            // An export may share mutable state with other exports. Catch the
            // unwind only to settle the request; never resume plugin dispatch
            // in this worker after observing it.
            match catch_unwind(AssertUnwindSafe(|| {
                self.component.dispatch(export, &method, params, &bridge)
            })) {
                Err(_payload) => {
                    self.plugin_panicked.store(true, Ordering::Release);
                    Err(anyhow!("module invocation panicked"))
                }
                Ok(_) if self.plugin_panicked.load(Ordering::Acquire) => {
                    Err(anyhow!("component unavailable after a panic"))
                }
                Ok(result) => result,
            }
        };
        let response = if cancellation.load(Ordering::SeqCst) {
            drop(result);
            rpc_error(
                &invocation_id,
                ProcessModuleRpcError::new(PROCESS_MODULE_CANCELLED_CODE, "canceled"),
            )
        } else {
            match result {
                Ok(mut result) => {
                    if let Some(base) = &history {
                        base.hook_reply(&mut result, true)
                            .expect("encoding existing JSON");
                    }
                    if let Some(read) = read.take()
                        && let Some(stored) = read.send(&invocation_id, &mut result)
                    {
                        *self.stored.lock().unwrap() = Some(stored);
                    }
                    rpc_success(&invocation_id, result)
                }
                Err(error) => rpc_error(&invocation_id, terminal_error(&error)),
            }
        };
        // Dispatch and reply encoding are done. Don't pin this invocation's
        // input or old reply base behind stdout backpressure; any connection
        // base or newly published reply retains its own independent owner.
        drop((bridge, history, read));
        if !self.transport.is_closed()
            && let Err(error) = self.transport.write(response)
            && !self.transport.is_closed()
        {
            eprintln!("proteus-module-sdk: failed to write invocation response: {error:#}");
            std::process::exit(1);
        }
        if let Err(error) = self.finish_invocation(&invocation_id) {
            eprintln!("proteus-module-sdk: failed to settle invocation: {error:#}");
            std::process::exit(1);
        }
    }

    fn cancel(&self, method: String, params: Value) -> Result<()> {
        if method != PROCESS_MODULE_CANCEL_METHOD {
            bail!("unsupported component notification {method:?}");
        }
        let cancel: ProcessModuleCancel =
            serde_json::from_value(params).context("invalid cancellation params")?;
        self.validate_invocation_id(&cancel.invocation_id)?;
        let active = self
            .active
            .lock()
            .map_err(|_| anyhow!("active invocation map poisoned"))?;
        if let Some(invocation) = active.get(&cancel.invocation_id) {
            invocation.cancellation.store(true, Ordering::SeqCst);
        }
        // A terminal response and an already-sent cancellation may cross on
        // the duplex transport. Unknown completed ids are therefore harmless.
        Ok(())
    }

    fn complete_callback(
        &self,
        id: String,
        result: Result<Value, ProcessModuleRpcError>,
    ) -> Result<()> {
        let wire_id = parse_wire_id(&id)?;
        if wire_id.direction != WireDirection::Module
            || wire_id.generation != self.generation
            || wire_id.sequence == 0
        {
            bail!("callback response id has wrong direction or generation: {id:?}");
        }
        self.transport.complete_callback(&id, result)
    }

    fn validate_invocation_id(&self, id: &str) -> Result<()> {
        let wire_id = parse_wire_id(id)?;
        if wire_id.direction != WireDirection::Host
            || wire_id.generation != self.generation
            || wire_id.sequence == 0
        {
            bail!("invocation id has wrong direction or generation: {id:?}");
        }
        Ok(())
    }

    fn finish_invocation(&self, id: &str) -> Result<()> {
        self.active
            .lock()
            .map_err(|_| anyhow!("active invocation map poisoned"))?
            .remove(id)
            .ok_or_else(|| anyhow!("invocation {id:?} settled more than once"))?;
        Ok(())
    }
}

fn terminal_error(error: &anyhow::Error) -> ProcessModuleRpcError {
    if let Some(failure) =
        error.downcast_ref::<proteus_contracts::contracts::SessionStorageFailure>()
    {
        return ProcessModuleRpcError::new(-32_000, format!("{error:#}"))
            .with_data(serde_json::json!(failure));
    }
    let failure = error
        .downcast_ref::<proteus_contracts::process_module::ProcessModuleError>()
        .and_then(|error| error.model_failure.as_ref())
        .or_else(|| error.downcast_ref::<proteus_contracts::model_standard::ModelFailure>());
    let rpc = ProcessModuleRpcError::new(-32_000, format!("{error:#}"));
    match failure {
        Some(failure) => match serde_json::to_value(failure) {
            Ok(data) => rpc.with_data(data),
            Err(error) => ProcessModuleRpcError::new(
                -32603,
                format!("failed to serialize model failure: {error}"),
            ),
        },
        None => rpc,
    }
}

impl ModuleExports {
    fn dispatch(
        &self,
        target: ProcessComponentExportRef,
        method: &str,
        params: Value,
        bridge: &HostBridge,
    ) -> Result<Value> {
        let key = (target.slot, target.module_id);
        let export = self.exports.get(&key).ok_or_else(|| {
            anyhow!(
                "component {:?} has no export {}/{}",
                self.component_id,
                key.0,
                key.1
            )
        })?;
        if !export.authority.allows_module_method(method) {
            bail!(
                "method {method:?} is not allowed for slot {}",
                export.authority.slot
            );
        }
        export.implementation.invoke(method, params, bridge)
    }
}

fn validate_lineage(
    id: &str,
    lineage: &ProcessInvocationLineage,
    active: &HashMap<String, ActiveInvocation>,
    generation: u64,
) -> Result<()> {
    validate_lineage_id(&lineage.root_invocation_id, generation)?;
    if lineage.depth == 0 {
        if lineage.root_invocation_id != id || lineage.parent_invocation_id.is_some() {
            bail!("root invocation has inconsistent lineage");
        }
        return Ok(());
    }
    let parent_id = lineage
        .parent_invocation_id
        .as_deref()
        .ok_or_else(|| anyhow!("nested invocation is missing parent_invocation_id"))?;
    validate_lineage_id(parent_id, generation)?;
    let parent = active
        .get(parent_id)
        .ok_or_else(|| anyhow!("nested invocation names inactive parent {parent_id:?}"))?;
    if lineage.root_invocation_id != parent.lineage.root_invocation_id
        || lineage.depth != parent.lineage.depth.saturating_add(1)
    {
        bail!("nested invocation has inconsistent lineage");
    }
    Ok(())
}

fn validate_lineage_id(id: &str, generation: u64) -> Result<()> {
    let wire_id = parse_wire_id(id)?;
    if wire_id.direction != WireDirection::Host
        || wire_id.generation != generation
        || wire_id.sequence == 0
    {
        bail!("lineage contains wrong-generation invocation id {id:?}");
    }
    Ok(())
}

fn validate_initialize(
    binding: &ProcessComponentInitialize,
    contract: WorkerContract,
) -> Result<()> {
    if binding.protocol_version != PROCESS_COMPONENT_PROTOCOL_VERSION {
        bail!("unsupported process component protocol version");
    }
    if binding.component_id.trim().is_empty() {
        bail!("process component id must not be empty");
    }
    if binding.exports.is_empty() {
        bail!("process component must declare exports");
    }
    if matches!(contract, WorkerContract::Unary(_)) {
        anyhow::ensure!(
            matches!(&binding.exports[..], [export] if export.host_features.is_empty()),
            "unary family worker requires one export without host features"
        );
    }
    if let WorkerContract::RecordStore(format) = contract {
        anyhow::ensure!(
            matches!(&binding.exports[..], [export]
                if export.module_id == format.module_id() && export.host_features.is_empty()
                    && export.module_config.get("format")
                        .and_then(|v| record_store::RecordStoreFormat::deserialize(v).ok()) == Some(format)),
            "record store worker requires one exact callback-free export"
        );
    }
    if contract == WorkerContract::Conversation {
        let [export] = &binding.exports[..] else {
            bail!("conversation worker requires exactly one export");
        };
        anyhow::ensure!(
            export.module_id == record_store::conversation::MODULE_ID
                && export.host_features.is_empty(),
            "conversation worker requires the exact callback-free export"
        );
        record_store::conversation::Launch::deserialize(&export.module_config)?.validate()?;
    }
    #[cfg(feature = "local-aggregate-lab")]
    if contract == WorkerContract::LocalAggregate {
        use proteus_contracts::aggregate_lab::{FEATURE, MODULE_ID};
        anyhow::ensure!(
            matches!(&binding.exports[..], [export]
                if export.module_id == MODULE_ID && export.host_features == [FEATURE]),
            "aggregate worker requires one exact callback-free typed export"
        );
    }
    let mut seen = BTreeSet::new();
    for export in &binding.exports {
        if !export.module_config.is_object() {
            bail!(
                "process component export {}/{} config must be an object",
                export.slot,
                export.module_id
            );
        }
        if !seen.insert((export.slot.as_str(), export.module_id.as_str())) {
            bail!(
                "duplicate process component export {}/{}",
                export.slot,
                export.module_id
            );
        }
        let authority = contract
            .authority(&export.slot, &export.contract_version)
            .ok_or_else(|| {
                anyhow!(
                    "unknown process contract {}/{}",
                    export.slot,
                    export.contract_version
                )
            })?;
        if export.composition != authority.composition {
            bail!(
                "composition mismatch for {}/{}",
                export.slot,
                export.module_id
            );
        }
        let mut features = BTreeSet::new();
        for feature in &export.host_features {
            if feature.trim().is_empty() || !features.insert(feature.as_str()) {
                bail!(
                    "empty or duplicate host feature for {}/{}",
                    export.slot,
                    export.module_id
                );
            }
        }
        if authority
            .required_features
            .iter()
            .any(|feature| !features.contains(feature))
        {
            bail!(
                "host omitted a required feature for {}/{}",
                export.slot,
                export.module_id
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod unary_family_tests {
    use super::*;
    use proteus_contracts::contracts::ProcessModuleComposition;
    use proteus_module_protocol::UnaryProcessContract;
    use serde_json::json;

    #[test]
    fn unary_family_admits_only_one_exact_callback_free_binding() {
        static CONTRACT: UnaryProcessContract =
            UnaryProcessContract::new("test_unary", "v1", &["evaluate"]);
        let worker = WorkerContract::Unary(CONTRACT.authority());
        let export = ProcessComponentExportInitialize::new(
            "test_unary",
            "fixture",
            "v1",
            ProcessModuleComposition::SelectOne,
            json!({}),
            Vec::<String>::new(),
        );
        let bind = |e| ProcessComponentInitialize::new("fixture", [e]);
        assert!(validate_initialize(&bind(export.clone()), worker).is_ok());
        assert!(validate_initialize(&bind(export.clone()), WorkerContract::Standard).is_err());
        for other in [
            ProcessComponentExportInitialize {
                slot: "model".into(),
                ..export.clone()
            },
            ProcessComponentExportInitialize {
                contract_version: "v2".into(),
                ..export.clone()
            },
            ProcessComponentExportInitialize {
                composition: ProcessModuleComposition::OrderedMany,
                ..export.clone()
            },
            ProcessComponentExportInitialize {
                host_features: vec!["extra".into()],
                ..export.clone()
            },
        ] {
            assert!(validate_initialize(&bind(other), worker).is_err());
        }
        let mut sibling = export.clone();
        sibling.module_id = "other".into();
        let multiple = ProcessComponentInitialize::new("fixture", [export, sibling]);
        assert!(validate_initialize(&multiple, worker).is_err());
    }
}

#[cfg(test)]
mod fixed_record_store_tests {
    use super::*;
    use record_store::RecordStoreFormat::{
        JsonlAggregateV1, JsonlExecutionLogV1, SqliteAggregateV1, SqliteExecutionLogV1,
    };
    use serde_json::json;

    #[test]
    fn fixed_storage_entries_do_not_admit_each_other_or_standard_workers() {
        let cases = [
            (SqliteAggregateV1, "sqlite-aggregate/v1", "1"),
            (JsonlAggregateV1, "jsonl-aggregate/v1", "jsonl-v1"),
            (
                SqliteExecutionLogV1,
                "sqlite-execution-log/v1",
                "sqlite-execution-log-v1",
            ),
            (
                JsonlExecutionLogV1,
                "jsonl-execution-log/v1",
                "jsonl-execution-log-v1",
            ),
        ];
        for (format, wire, control) in cases {
            assert_eq!(serde_json::to_value(format).unwrap(), wire);
            assert_eq!(format.worker_control(), control);
            let export = ProcessComponentExportInitialize::new(
                record_store::SLOT,
                format.module_id(),
                record_store::CONTRACT_VERSION,
                record_store::AUTHORITY.composition,
                json!({"format": wire}),
                Vec::<String>::new(),
            );
            let bind = |export| ProcessComponentInitialize::new("fixture", [export]);
            let own = WorkerContract::RecordStore(format);
            assert!(validate_initialize(&bind(export.clone()), own).is_ok());
            assert!(validate_initialize(&bind(export.clone()), WorkerContract::Standard).is_err());
            for (other, _, _) in cases {
                if other == format {
                    continue;
                }
                // In particular, legacy and ExecutionLog share a physical module id.
                assert!(
                    validate_initialize(&bind(export.clone()), WorkerContract::RecordStore(other))
                        .is_err()
                );
                let mut invalid = export.clone();
                invalid.module_config = json!({"format":other});
                assert!(validate_initialize(&bind(invalid), own).is_err());
            }
            let other_module = if format.module_id() == "sqlite" {
                "jsonl"
            } else {
                "sqlite"
            };
            for (module_id, config, features) in [
                (other_module, json!({"format":format}), vec![]),
                (format.module_id(), json!({}), vec![]),
                (
                    format.module_id(),
                    json!({"format":format}),
                    vec!["extra".to_owned()],
                ),
            ] {
                let mut invalid = export.clone();
                invalid.module_id = module_id.to_owned();
                invalid.module_config = config;
                invalid.host_features = features;
                assert!(validate_initialize(&bind(invalid), own).is_err());
            }
            assert!(
                validate_initialize(
                    &ProcessComponentInitialize::new("fixture", [export.clone(), export]),
                    own
                )
                .is_err()
            );
        }
    }
}

#[cfg(test)]
mod terminal_history_tests {
    use super::*;
    use proteus_contracts::{
        contracts::PROCESS_WORKFLOW_CONTRACT_VERSION,
        model_standard::{CanonicalMessage, MessageRole},
    };
    use serde_json::json;
    use std::{
        io::{self, Write},
        sync::Weak,
    };

    #[derive(Default)]
    struct Witness {
        history: Option<Weak<Mutex<history::Base>>>,
        retained_at_write: Vec<bool>,
        bytes: Vec<u8>,
    }

    struct ObserveWrite(Arc<Mutex<Witness>>);

    impl Write for ObserveWrite {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let mut witness = self.0.lock().unwrap();
            let retained = witness.history.as_ref().unwrap().strong_count() != 0;
            witness.retained_at_write.push(retained);
            witness.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct Workflow(Arc<Mutex<Witness>>, bool);

    impl Export for Workflow {
        fn manifest(&self) -> ProcessComponentExportManifest {
            unreachable!("this test calls the admitted runtime directly")
        }

        fn invoke(&self, method: &str, params: Value, host: &HostBridge) -> Result<Value> {
            assert_eq!(method, "run");
            assert_eq!(
                params
                    .pointer("/history/0/parts/0/payload/Text/text")
                    .and_then(Value::as_str)
                    .map(str::len),
                Some(600 * 1024)
            );
            self.0.lock().unwrap().history = Some(Arc::downgrade(host.history.as_ref().unwrap()));
            if self.1 {
                bail!("ordinary workflow error");
            }
            Ok(json!({"answer":"completed"}))
        }
    }

    #[test]
    fn releases_run_scoped_history_before_publishing_its_terminal_frame() {
        let id = "h:1:1";
        let mut observed = Vec::new();
        for (failed, canceled) in [(false, false), (true, false), (false, true)] {
            let target = ProcessComponentExportRef::new("workflow", "probe");
            let scope = history::Scope::new().unwrap();
            let mut params = json!({
                "history": [CanonicalMessage::text(MessageRole::User, "x".repeat(600 * 1024))]
            });
            let sender =
                history::Base::send_scoped(Some(scope), None, id, &target, "run", &mut params)
                    .expect("reference history fixture");
            let base =
                history::Base::receive_scoped(Some(scope), None, id, &target, "run", &mut params)
                    .unwrap()
                    .expect("received reference history");
            // Reference-mode workflow history is owned by this run only.
            assert!(base.connection_base().is_none());
            drop(sender);
            let witness = Arc::new(Mutex::new(Witness::default()));
            let authority =
                process_contract_authority("workflow", PROCESS_WORKFLOW_CONTRACT_VERSION).unwrap();
            let cancellation = Arc::new(AtomicBool::new(canceled));
            let runtime = Arc::new(ModuleRuntime {
                history_scope: Some(scope),
                stored: Mutex::new(None),
                component: ModuleExports {
                    component_id: "probe".into(),
                    exports: BTreeMap::from([(
                        (target.slot.clone(), target.module_id.clone()),
                        BoundExport {
                            implementation: Box::new(Workflow(witness.clone(), failed)),
                            authority,
                        },
                    )]),
                },
                transport: Arc::new(ModuleTransport::new(
                    1,
                    ObserveWrite(witness.clone()),
                    4096,
                    false,
                )),
                generation: 1,
                plugin_panicked: AtomicBool::new(false),
                active: Mutex::new(HashMap::from([(
                    id.into(),
                    ActiveInvocation {
                        cancellation: cancellation.clone(),
                        lineage: ProcessInvocationLineage::root(id),
                    },
                )])),
            });
            runtime.clone().execute_invocation(
                id.into(),
                Some(base),
                "run".into(),
                target,
                params,
                cancellation,
                None,
            );
            assert!(runtime.active.lock().unwrap().is_empty());
            let witness = witness.lock().unwrap();
            assert!(!witness.retained_at_write.is_empty());
            let frame: Value = serde_json::from_slice(&witness.bytes).unwrap();
            assert_eq!(frame["id"], id);
            if canceled {
                assert_eq!(frame["error"]["code"], PROCESS_MODULE_CANCELLED_CODE);
            } else if failed {
                assert_eq!(frame["error"]["message"], "ordinary workflow error");
            } else {
                assert_eq!(frame["result"]["answer"], "completed");
            }
            observed.push(witness.retained_at_write.iter().any(|retained| *retained));
        }
        eprintln!("retained_at_terminal_write(success/error/cancel)={observed:?}");
        assert_eq!(observed, [false, false, false]);
    }
}
