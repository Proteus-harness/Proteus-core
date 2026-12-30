use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use proteus_module_protocol::{
    ProcessComponentBinding, ProcessExportBinding,
    v1::{
        COMPONENT_MAX_FRAME_BYTES_ENV, ComponentBroker, ComponentBrokerOptions,
        ComponentTransportConfig,
    },
};
use proteus_process_host::ProcessSpec;
use serde::{Deserialize, Serialize};

use crate::contracts::{ProcessComponentExportRef, ProcessComponentManifest};
use proteus_contracts::{
    domain::{ModuleConfigSchema, ProcessSandboxConfig},
    record_store::INTERNAL_WORKER_ENV,
};

use super::sandbox::{resolve_process_cwd, resolve_sandbox};

const DEFAULT_HANDSHAKE_TIMEOUT_MS: u64 = 30_000;

#[cfg(unix)]
mod record_store_client;
#[cfg(unix)]
pub(crate) use record_store_client::RecordStoreClient;
#[cfg(unix)]
mod conversation_client;
#[cfg(unix)]
pub use conversation_client::ConversationClient;
#[cfg(all(test, unix))]
mod record_store_integration;

/// Host-owned launch description for one persistent process component.
///
/// Export identities are nested as `exports.<slot>.<module_id>` so config
/// includes merge them as objects instead of replacing one descriptor array.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessComponentConfig {
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    cwd: Option<PathBuf>,
    #[serde(default)]
    env_allowlist: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "ProcessSandboxConfig::is_trusted")]
    sandbox: ProcessSandboxConfig,
    #[serde(default)]
    handshake_timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    transport: Option<ComponentTransportConfig>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    release_when_idle: bool,
    /// HTTP-only retention after a run. A session opened for reading
    /// has no live model continuation and uses the ordinary idle window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    http_model_idle_ms: Option<u32>,
    /// Cap warm, post-turn copies per connection in one HTTP server. Not a
    /// limit on concurrent requests. Absent preserves independent deadlines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    http_model_warm_limit: Option<std::num::NonZeroU16>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    release_after_discovery: bool,
    #[serde(default)]
    description: Option<String>,
    /// Opaque presentation reference; this process host never opens or fetches it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    icon: Option<String>,
    #[serde(default)]
    exports: BTreeMap<String, BTreeMap<String, ProcessExportLaunchConfig>>,
}

/// Per-export launch controls. Contract identity comes from the containing map
/// keys; opaque implementation config remains in `module_config.<slot>.<id>`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessExportLaunchConfig {
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    description: Option<String>,
}

impl ProcessExportLaunchConfig {
    pub fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }
}

impl ProcessComponentConfig {
    // The model receives the full prepared context, not only the visible
    // transcript. Keep the same effective cap on both sides of the pipe.
    fn effective_transport(&self) -> ComponentTransportConfig {
        self.transport.unwrap_or_else(|| {
            if self.exports.contains_key("model") {
                ComponentTransportConfig {
                    max_frame_bytes: 64 * 1024 * 1024,
                }
            } else {
                ComponentTransportConfig::default()
            }
        })
    }

    /// Host-created descriptors use the same launch defaults as a declaration
    /// without per-export overrides. No process is admitted or started here.
    pub(crate) fn from_exports(
        command: String,
        args: Vec<String>,
        env_allowlist: Vec<String>,
        icon: Option<String>,
        exports: BTreeMap<String, BTreeMap<String, ProcessExportLaunchConfig>>,
    ) -> Self {
        Self {
            command,
            args,
            cwd: None,
            env_allowlist,
            env: BTreeMap::new(),
            sandbox: ProcessSandboxConfig::default(),
            handshake_timeout_ms: None,
            transport: None,
            release_when_idle: false,
            http_model_idle_ms: None,
            http_model_warm_limit: None,
            release_after_discovery: false,
            description: None,
            icon,
            exports,
        }
    }

    pub fn process_spec(&self, workspace: &Path) -> Result<ProcessSpec> {
        self.validate_transport("component.transport")?;
        let workspace = std::fs::canonicalize(workspace).with_context(|| {
            format!(
                "failed to resolve component workspace {}",
                workspace.display()
            )
        })?;
        let mut spec = ProcessSpec::new(self.command.clone())
            .args(self.args.clone())
            .env_allowlist(self.env_allowlist.clone())
            .envs(self.env.clone())
            .env(
                COMPONENT_MAX_FRAME_BYTES_ENV,
                self.effective_transport().max_frame_bytes.to_string(),
            )
            .cwd(resolve_process_cwd(self.cwd.as_deref(), &workspace)?);
        self.validate_sandbox("component.sandbox")?;
        if let Some(sandbox) = resolve_sandbox(&self.sandbox, &workspace)? {
            spec = spec.sandbox(sandbox);
            spec.validate_launch()?;
        }
        Ok(spec)
    }

    pub fn command(&self) -> &str {
        &self.command
    }

    /// Replace only the executable, retaining host-owned launch/export controls.
    pub(crate) fn set_command(&mut self, command: String) {
        self.command = command;
    }

    pub fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }

    pub(crate) fn export_description<'a>(
        &'a self,
        launch: &'a ProcessExportLaunchConfig,
    ) -> Option<&'a str> {
        launch.description().or_else(|| self.description())
    }

    pub(crate) fn set_icon(&mut self, icon: String) {
        self.icon = Some(icon);
    }

    pub fn icon(&self) -> Option<&str> {
        self.icon.as_deref()
    }

    /// Icons and HTTP retention do not change the model route. They participate
    /// in profile reloads but must not invalidate existing model preferences.
    pub(crate) fn execution_identity(&self) -> impl Serialize + '_ {
        #[derive(Serialize)]
        struct Identity<'a> {
            command: &'a str,
            args: &'a [String],
            cwd: &'a Option<PathBuf>,
            env_allowlist: &'a [String],
            env: &'a BTreeMap<String, String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            sandbox: Option<&'a ProcessSandboxConfig>,
            handshake_timeout_ms: &'a Option<u64>,
            #[serde(skip_serializing_if = "Option::is_none")]
            transport: &'a Option<ComponentTransportConfig>,
            #[serde(skip_serializing_if = "std::ops::Not::not")]
            release_when_idle: bool,
            #[serde(skip_serializing_if = "std::ops::Not::not")]
            release_after_discovery: bool,
            description: &'a Option<String>,
            exports: &'a BTreeMap<String, BTreeMap<String, ProcessExportLaunchConfig>>,
        }
        Identity {
            command: &self.command,
            args: &self.args,
            cwd: &self.cwd,
            env_allowlist: &self.env_allowlist,
            env: &self.env,
            sandbox: (!self.sandbox.is_trusted()).then_some(&self.sandbox),
            handshake_timeout_ms: &self.handshake_timeout_ms,
            transport: &self.transport,
            release_when_idle: self.release_when_idle,
            release_after_discovery: self.release_after_discovery,
            description: &self.description,
            exports: &self.exports,
        }
    }

    pub fn exports(&self) -> impl Iterator<Item = (&str, &str, &ProcessExportLaunchConfig)> {
        self.exports.iter().flat_map(|(slot, modules)| {
            modules
                .iter()
                .map(move |(module_id, launch)| (slot.as_str(), module_id.as_str(), launch))
        })
    }

    pub(crate) fn remove_export(&mut self, slot: &str, id: &str) {
        if let Some(exports) = self.exports.get_mut(slot) {
            exports.remove(id);
            if exports.is_empty() {
                self.exports.remove(slot);
            }
        }
    }

    pub fn validate_for(&self, component_id: &str, path: &str) -> Result<()> {
        if component_id.trim().is_empty() {
            bail!("{path} component id must not be empty");
        }
        if self.command.trim().is_empty() {
            bail!("{path}.command must not be empty");
        }
        if self.handshake_timeout_ms == Some(0) {
            bail!("{path}.handshake_timeout_ms must be greater than zero");
        }
        if self.exports.is_empty() {
            bail!("{path}.exports must not be empty");
        }
        if self.release_after_discovery && !self.exports.keys().all(|slot| slot == "tool") {
            bail!("{path}.release_after_discovery requires a tool-only component");
        }
        if self.release_when_idle && self.exports.contains_key("session_storage") {
            bail!("{path}.release_when_idle cannot be used with session_storage exports");
        }
        if self.http_model_warm_limit.is_some() && self.http_model_idle_ms.is_none() {
            bail!("{path}.http_model_warm_limit requires http_model_idle_ms");
        }
        if let Some(delay) = self.http_model_idle_ms {
            if self.exports.len() != 1 || !self.exports.contains_key("model") {
                bail!("{path}.http_model_idle_ms requires a model-only component");
            }
            if self.release_when_idle {
                bail!("{path}.http_model_idle_ms cannot be combined with release_when_idle");
            }
            if delay == 0 {
                bail!("{path}.http_model_idle_ms must be greater than zero");
            }
        }
        for (slot, modules) in &self.exports {
            if slot.trim().is_empty() {
                bail!("{path}.exports contains an empty slot");
            }
            if modules.is_empty() {
                bail!("{path}.exports.{slot} must not be empty");
            }
            for (module_id, export) in modules {
                if module_id.trim().is_empty() {
                    bail!("{path}.exports.{slot} contains an empty module id");
                }
                if export.timeout_ms == Some(0) {
                    bail!("{path}.exports.{slot}.{module_id}.timeout_ms must be greater than zero");
                }
            }
        }
        self.validate_sandbox(&format!("{path}.sandbox"))?;
        self.validate_transport(&format!("{path}.transport"))?;
        Ok(())
    }

    fn validate_transport(&self, path: &str) -> Result<()> {
        if self.env.contains_key(COMPONENT_MAX_FRAME_BYTES_ENV) {
            bail!(
                "{path}: {COMPONENT_MAX_FRAME_BYTES_ENV} is host-owned; configure transport.max_frame_bytes instead"
            );
        }
        if self.env.contains_key(INTERNAL_WORKER_ENV)
            || self
                .env_allowlist
                .iter()
                .any(|name| name == INTERNAL_WORKER_ENV)
        {
            bail!("{path}: {INTERNAL_WORKER_ENV} is reserved for private host control");
        }
        if let Some(transport) = self.transport {
            transport.validate().with_context(|| path.to_owned())?;
        }
        Ok(())
    }

    fn validate_sandbox(&self, path: &str) -> Result<()> {
        if !self.sandbox.is_trusted() && self.exports().count() != 1 {
            bail!(
                "{path}: restricted components require exactly one export; split exports into separate components"
            );
        }
        self.sandbox.validate(path)
    }

    pub(crate) fn with_handshake_timeout_cap(mut self, max_ms: u64) -> Self {
        self.handshake_timeout_ms = Some(
            self.handshake_timeout_ms
                .unwrap_or(DEFAULT_HANDSHAKE_TIMEOUT_MS)
                .min(max_ms),
        );
        self
    }

    fn handshake_timeout(&self) -> Duration {
        Duration::from_millis(
            self.handshake_timeout_ms
                .unwrap_or(DEFAULT_HANDSHAKE_TIMEOUT_MS),
        )
    }

    pub(crate) fn export(&self, slot: &str, module_id: &str) -> Option<&ProcessExportLaunchConfig> {
        self.exports.get(slot)?.get(module_id)
    }
}

/// Runtime launch handle shared by every typed adapter exported from one
/// component. A catalog owns one launcher; adapters built for the same
/// canonical workspace therefore share one persistent session and lifecycle.
pub(crate) struct ProcessComponentLauncher {
    config: ProcessComponentConfig,
    binding: ProcessComponentBinding,
    brokers: Mutex<HashMap<PathBuf, ComponentEntry>>,
    // A handshake may block while a worker starts. Preserve serialized cold
    // launches and discovery retirement without blocking ready workspace reads.
    launch_gate: Mutex<()>,
    #[cfg(unix)]
    private_store_control: Option<&'static str>,
}

pub(crate) type ComponentConfigSchemas = Vec<((String, String), ModuleConfigSchema)>;

enum ComponentEntry {
    Connected(Arc<ComponentBroker>),
    // Settings-only metadata. An empty successful discovery is still cached.
    Discovered(ComponentConfigSchemas),
}

fn component_config_schemas(manifest: ProcessComponentManifest) -> ComponentConfigSchemas {
    manifest
        .exports
        .into_iter()
        .filter_map(|export| {
            export
                .config_schema
                .map(|schema| ((export.slot, export.module_id), schema))
        })
        .collect()
}

impl std::fmt::Debug for ProcessComponentLauncher {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProcessComponentLauncher")
            .field("component_id", &self.component_id())
            .field("config", &self.config)
            .field("binding", &self.binding)
            .finish_non_exhaustive()
    }
}

impl ProcessComponentLauncher {
    // Private clients supply the closed contract and control only after
    // checking their own storage roots. No public package has this path.
    #[cfg(unix)]
    fn private_store_export(
        worker: &Path,
        component_id: &str,
        authority: proteus_module_protocol::ProcessContractAuthority,
        module_id: &str,
        init: &impl Serialize,
        control: Option<&'static str>,
    ) -> Result<ProcessExportConfig> {
        let slot = authority.slot;
        let entries =
            BTreeMap::from([(module_id.to_owned(), ProcessExportLaunchConfig::default())]);
        let config = ProcessComponentConfig::from_exports(
            worker
                .to_str()
                .context("private storage worker path must be UTF-8")?
                .to_owned(),
            Vec::new(),
            Vec::new(),
            None,
            BTreeMap::from([(slot.to_owned(), entries)]),
        );
        config.validate_for(component_id, "private record store")?;
        let export = ProcessExportBinding::new(
            slot,
            module_id,
            authority.contract_version,
            serde_json::to_value(init)?,
        )?;
        let binding = ProcessComponentBinding::new(component_id, [export], &[authority])?;
        let mut launcher = Self::new(config, binding)?;
        Arc::get_mut(&mut launcher)
            .context("private store launcher already shared")?
            .private_store_control = control;
        launcher.export(slot, module_id)
    }

    pub(crate) fn new(
        config: ProcessComponentConfig,
        binding: ProcessComponentBinding,
    ) -> Result<Arc<Self>> {
        // The immutable binding owns the authority; launch config must name
        // exactly those exports, including restricted one-export components.
        for export in binding.exports() {
            if config.export(&export.slot, &export.module_id).is_none() {
                bail!(
                    "component {:?} has no configured export {}/{}",
                    binding.component_id(),
                    export.slot,
                    export.module_id
                );
            }
        }
        if config.exports().count() != binding.exports().len() {
            for (slot, module_id, _) in config.exports() {
                if binding
                    .export(&ProcessComponentExportRef::new(slot, module_id))
                    .is_err()
                {
                    bail!(
                        "component {:?} has no bound export {slot}/{module_id}",
                        binding.component_id()
                    );
                }
            }
        }
        Ok(Arc::new(Self {
            config,
            binding,
            brokers: Mutex::new(HashMap::new()),
            launch_gate: Mutex::new(()),
            #[cfg(unix)]
            private_store_control: None,
        }))
    }

    /// Walk the admitted order once. The launch map may be in a different order.
    pub(crate) fn bound_exports(
        self: &Arc<Self>,
    ) -> impl Iterator<Item = (ProcessExportConfig, Option<&str>)> {
        (0..self.binding.exports().len()).map(|index| self.export_at(index))
    }

    fn export_at(self: &Arc<Self>, binding_index: usize) -> (ProcessExportConfig, Option<&str>) {
        let export = &self.binding.exports()[binding_index];
        // new() validated equal, immutable sets by (slot, module_id).
        let launch = &self.config.exports[&export.slot][&export.module_id];
        let config = ProcessExportConfig {
            launcher: Arc::clone(self),
            binding_index,
            timeout_ms: launch.timeout_ms,
        };
        (config, self.config.export_description(launch))
    }

    pub(crate) fn export(
        self: &Arc<Self>,
        slot: &str,
        module_id: &str,
    ) -> Result<ProcessExportConfig> {
        self.binding
            .exports()
            .iter()
            .position(|export| export.slot == slot && export.module_id == module_id)
            .map(|index| self.export_at(index).0)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "component {:?} has no configured export {slot}/{module_id}",
                    self.component_id()
                )
            })
    }

    fn connect(&self, workspace: &Path) -> Result<Arc<ComponentBroker>> {
        let workspace = std::fs::canonicalize(workspace).with_context(|| {
            format!(
                "failed to resolve component {:?} workspace {}",
                self.component_id(),
                workspace.display()
            )
        })?;
        if let Some(broker) = self.cached_broker(&workspace)? {
            return Ok(broker);
        }
        let _launch = self.launch_guard()?;
        // Another caller may have installed this worker while we waited.
        if let Some(broker) = self.cached_broker(&workspace)? {
            return Ok(broker);
        }
        let broker = Arc::new(self.start_broker(&workspace)?);
        let retired = self
            .broker_cache()?
            .insert(workspace, ComponentEntry::Connected(Arc::clone(&broker)));
        drop(retired);
        Ok(broker)
    }

    fn broker_cache(&self) -> Result<MutexGuard<'_, HashMap<PathBuf, ComponentEntry>>> {
        self.brokers.lock().map_err(|_| {
            anyhow::anyhow!("component {:?} broker cache poisoned", self.component_id())
        })
    }

    fn launch_guard(&self) -> Result<MutexGuard<'_, ()>> {
        self.launch_gate.lock().map_err(|_| {
            anyhow::anyhow!("component {:?} launch gate poisoned", self.component_id())
        })
    }

    fn start_broker(&self, workspace: &Path) -> Result<ComponentBroker> {
        let process = self.config.process_spec(workspace)?;
        #[cfg(unix)]
        let process = if let Some(control) = self.private_store_control {
            process.env(INTERNAL_WORKER_ENV, control)
        } else {
            process
        };
        ComponentBroker::connect(
            process,
            self.binding.clone(),
            self.config
                .effective_transport()
                .apply(ComponentBrokerOptions {
                    handshake_timeout: self.config.handshake_timeout(),
                    ..ComponentBrokerOptions::default()
                })?,
        )
    }

    pub(crate) fn component_id(&self) -> &str {
        self.binding.component_id()
    }

    /// Project already-admitted metadata without starting a broker.
    pub(crate) fn binding_for(
        &self,
        config: &ProcessComponentConfig,
    ) -> Option<&ProcessComponentBinding> {
        (&self.config == config).then_some(&self.binding)
    }

    pub(crate) fn releases_when_idle(&self) -> bool {
        self.config.release_when_idle || self.config.http_model_idle_ms.is_some()
    }

    pub(crate) fn http_model_warm_limit(&self) -> Option<std::num::NonZeroU16> {
        self.config.http_model_warm_limit
    }

    pub(crate) fn http_model_idle_timeout(&self) -> Option<Duration> {
        self.config
            .http_model_idle_ms
            .map(|ms| Duration::from_millis(u64::from(ms)))
    }

    pub(crate) async fn release_idle_broker(&self, workspace: &Path) -> Result<bool> {
        let Some(broker) = self.cached_broker(workspace)? else {
            return Ok(false);
        };
        broker.release_if_idle().await.with_context(|| {
            format!(
                "release idle worker for component {:?}",
                self.component_id()
            )
        })
    }

    pub(crate) fn discovery_config_schemas(
        &self,
        workspace: &Path,
    ) -> Result<ComponentConfigSchemas> {
        let launch = self.launch_guard()?;
        let connected = {
            let brokers = self.broker_cache()?;
            match brokers.get(workspace) {
                Some(ComponentEntry::Connected(broker)) => Some(Arc::clone(broker)),
                Some(ComponentEntry::Discovered(schemas)) => return Ok(schemas.clone()),
                None => None,
            }
        };
        if let Some(broker) = connected {
            return broker.discovery_manifest().map(component_config_schemas);
        }
        let broker = self.start_broker(workspace)?;
        let schemas = component_config_schemas(broker.manifest()?);
        self.broker_cache()?.insert(
            workspace.to_owned(),
            ComponentEntry::Discovered(schemas.clone()),
        );
        drop(launch);
        drop(broker);
        Ok(schemas)
    }

    pub(crate) fn release_discovery_brokers(&self) -> Result<()> {
        let park_tools = self.config.release_after_discovery
            || (self.config.release_when_idle
                && self.config.exports.keys().all(|slot| slot == "tool"));
        let released: Vec<_> = {
            let _launch = self.launch_guard()?;
            let mut brokers = self.broker_cache()?;
            // The cache is the only source of new broker owners. A sole
            // cached owner means no runtime adapter retained this worker.
            let mut released = Vec::new();
            for entry in brokers.values_mut() {
                let ComponentEntry::Connected(broker) = entry else {
                    continue;
                };
                if Arc::strong_count(broker) == 1 {
                    let schemas = component_config_schemas(broker.discovery_manifest()?);
                    let metadata = ComponentEntry::Discovered(schemas);
                    released.push(std::mem::replace(entry, metadata));
                } else if park_tools {
                    broker.release_after_discovery()?;
                }
            }
            released
        };
        // Worker shutdown can wait for the broker thread. Drop outside the lock.
        drop(released);
        Ok(())
    }

    fn cached_broker(&self, workspace: &Path) -> Result<Option<Arc<ComponentBroker>>> {
        let brokers = self.broker_cache()?;
        Ok(match brokers.get(workspace) {
            Some(ComponentEntry::Connected(broker)) => Some(Arc::clone(broker)),
            _ => None,
        })
    }
}

/// One typed module export plus a shared component launcher.
#[derive(Debug, Clone)]
pub(crate) struct ProcessExportConfig {
    launcher: Arc<ProcessComponentLauncher>,
    // Index into this launcher's immutable binding, not the sorted config.
    binding_index: usize,
    timeout_ms: Option<u64>,
}

impl ProcessExportConfig {
    pub(crate) fn binding_for(
        &self,
        config: &ProcessComponentConfig,
    ) -> Option<&ProcessComponentBinding> {
        self.launcher.binding_for(config)
    }

    pub(crate) fn authority(&self) -> Result<proteus_module_protocol::ProcessContractAuthority> {
        self.launcher
            .binding
            .authority(&self.binding().export_ref())
    }

    pub(crate) fn execution_key(&self, workspace: &Path) -> Result<[u8; 32]> {
        let launch = &self.launcher.config;
        let spec = launch.process_spec(workspace)?;
        let binding = self.binding();
        let digest = crate::digest_hex::json_digest(&(
            workspace,
            &spec.cwd,
            self.component_id(),
            launch.execution_identity(),
            spec.resolved_environment()?,
            binding.module_id.as_str(),
            &binding.contract_version,
            &binding.module_config,
        ))?;
        Ok(digest.as_ref().try_into().expect("SHA-256 digest length"))
    }

    pub(crate) fn releases_when_idle(&self) -> bool {
        self.launcher.releases_when_idle()
    }

    pub(crate) fn component_id(&self) -> &str {
        self.launcher.component_id()
    }

    pub(crate) fn module_id(&self) -> &str {
        &self.binding().module_id
    }

    pub(crate) fn slot(&self) -> &str {
        &self.binding().slot
    }

    pub(crate) fn timeout(&self, default_timeout_ms: u64) -> Duration {
        Duration::from_millis(self.timeout_ms.unwrap_or(default_timeout_ms))
    }

    pub(crate) fn validate_for(&self, slot: &str, default_timeout_ms: u64) -> Result<()> {
        if self.slot() != slot {
            bail!(
                "component {:?} export {:?} declares slot {:?}, expected {:?}",
                self.component_id(),
                self.module_id(),
                self.slot(),
                slot
            );
        }
        if default_timeout_ms == 0 && self.timeout_ms.is_none() {
            bail!(
                "component {:?} export {}/{} requires timeout_ms",
                self.component_id(),
                self.slot(),
                self.module_id()
            );
        }
        Ok(())
    }

    pub(crate) fn binding(&self) -> &ProcessExportBinding {
        &self.launcher.binding.exports()[self.binding_index]
    }

    pub(crate) fn connect(&self, workspace: &Path) -> Result<Arc<ComponentBroker>> {
        self.launcher.connect(workspace)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn cached_workspace_does_not_wait_on_another_handshake() -> Result<()> {
        use proteus_contracts::contracts::PROCESS_MODEL_CATALOG_METHOD;
        use proteus_module_protocol::v1::InvocationTerminal;
        use std::{fs, sync::mpsc, thread, time::Instant};

        let directory = tempfile::tempdir()?;
        let warm = directory.path().join("warm");
        let cold = directory.path().join("cold");
        fs::create_dir(&warm)?;
        fs::create_dir(&cold)?;
        fs::write(cold.join("first"), [])?;
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/process_model.py");
        let config: ProcessComponentConfig = serde_json::from_value(serde_json::json!({
            "command":"python3",
            "args":["-B", fixture],
            "handshake_timeout_ms": 7_000,
            "exports":{"model":{"fixture":{}}}
        }))?;
        let binding = ProcessComponentBinding::new(
            "fixture-model",
            [ProcessExportBinding::new(
                "model",
                "fixture",
                "v1",
                serde_json::json!({
                    "pid_marker":"starts",
                    "catalog":{"models":[]},
                    "test_restart_gate":{"first":"first", "ready":"ready", "release":"release"}
                }),
            )?],
            proteus_contracts::standard_process_authority::PROCESS_CONTRACT_AUTHORITIES,
        )?;
        let launcher = ProcessComponentLauncher::new(config, binding)?;
        let ready = launcher.connect(&warm)?;
        let cold_launcher = Arc::clone(&launcher);
        let cold_path = cold.clone();
        let pending = thread::spawn(move || cold_launcher.connect(&cold_path));

        let began = Instant::now();
        while !cold.join("ready").exists() && began.elapsed() < Duration::from_secs(4) {
            thread::sleep(Duration::from_millis(5));
        }
        if !cold.join("ready").exists() {
            fs::write(cold.join("release"), [])?;
            let _ = pending.join();
            bail!("cold worker did not reach its handshake gate");
        }

        let same_launcher = Arc::clone(&launcher);
        let same_path = cold.clone();
        let sibling = thread::spawn(move || same_launcher.connect(&same_path));
        let (done_tx, done_rx) = mpsc::channel();
        let warm_launcher = Arc::clone(&launcher);
        let warm_path = warm.clone();
        let cached = thread::spawn(move || {
            let result = (|| -> Result<_> {
                let broker = warm_launcher.connect(&warm_path)?;
                let target = ProcessComponentExportRef::new("model", "fixture");
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                runtime.block_on(async {
                    let mut request = broker
                        .start_invocation(
                            &target,
                            PROCESS_MODEL_CATALOG_METHOD,
                            serde_json::Value::Null,
                            Duration::from_secs(2),
                        )
                        .await?;
                    let InvocationTerminal::Success(value) = request.result().await? else {
                        bail!("ready worker did not return its catalog");
                    };
                    assert_eq!(value, serde_json::json!({"models":[]}));
                    Ok::<_, anyhow::Error>(())
                })?;
                Ok(broker)
            })();
            let _ = done_tx.send(result);
        });
        let before_cold = done_rx.recv_timeout(Duration::from_millis(1_000));
        // Release and join both handshakes even on the pre-fix failure path.
        fs::write(cold.join("release"), [])?;
        let first = pending.join().expect("first cold caller")?;
        let second = sibling.join().expect("second cold caller")?;
        cached.join().expect("warm caller");
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(fs::read_to_string(cold.join("starts"))?.lines().count(), 1);
        assert_eq!(fs::read_to_string(warm.join("starts"))?.lines().count(), 1);
        let fetched = before_cold.expect("cached workspace waited for an unrelated handshake")?;
        assert!(Arc::ptr_eq(&ready, &fetched));

        // Once live callers release their leases, the same discovery cleanup
        // leaves schemas without retaining the runtime worker.
        drop((ready, fetched, first, second));
        launcher.release_discovery_brokers()?;
        let warm = fs::canonicalize(warm)?;
        assert!(launcher.cached_broker(&warm)?.is_none());
        assert!(launcher.discovery_config_schemas(&warm)?.is_empty());
        assert_eq!(fs::read_to_string(warm.join("starts"))?.lines().count(), 1);
        fs::write(warm.join("release"), [])?;
        let resumed = launcher.connect(&warm)?;
        assert_eq!(fs::read_to_string(warm.join("starts"))?.lines().count(), 2);
        assert!(Arc::ptr_eq(&resumed, &launcher.connect(&warm)?));
        Ok(())
    }

    #[test]
    fn parked_discovery_keeps_schema_order_and_distinguishes_empty_forms() {
        let manifest: ProcessComponentManifest = serde_json::from_value(serde_json::json!({
            "protocol_version": "proteus.component/v1",
            "component_id": "fixture",
            "exports": [
                {"slot":"tool","module_id":"later","contract_version":"v1",
                 "composition":"ordered_many","module_features":[],"config_schema":{"fields":[]}},
                {"slot":"model","module_id":"without-form","contract_version":"v1",
                 "composition":"select_one","module_features":[],"config_schema":null},
                {"slot":"hook","module_id":"earlier","contract_version":"v1",
                 "composition":"ordered_many","module_features":[],"config_schema":{"fields":[]}}
            ]
        }))
        .expect("metadata fixture");
        assert_eq!(
            component_config_schemas(manifest),
            vec![
                (
                    ("tool".into(), "later".into()),
                    ModuleConfigSchema::default()
                ),
                (
                    ("hook".into(), "earlier".into()),
                    ModuleConfigSchema::default()
                ),
            ],
        );
    }

    #[test]
    fn component_config_is_strict_and_exports_are_nested_by_identity() {
        let config: ProcessComponentConfig = serde_json::from_value(serde_json::json!({
            "command": "worker",
            "description": "fixture",
            "exports": {
                "context_provider": {
                    "fixture": {"timeout_ms": 1000}
                }
            }
        }))
        .expect("valid config");
        config
            .validate_for("fixture-component", "components.fixture-component")
            .expect("valid component");
        assert_eq!(
            config
                .exports()
                .map(|(slot, id, _)| (slot, id))
                .collect::<Vec<_>>(),
            [("context_provider", "fixture")]
        );

        serde_json::from_value::<ProcessComponentConfig>(serde_json::json!({
            "command": "worker",
            "legacy_slot": "context_provider",
            "exports": {"context_provider": {"fixture": {}}}
        }))
        .expect_err("unknown launch fields must fail");
    }

    #[test]
    fn launcher_rejects_any_difference_between_configured_and_admitted_exports() {
        use proteus_contracts::{
            contracts::PROCESS_POLICY_CONTRACT_VERSION,
            standard_process_authority::PROCESS_CONTRACT_AUTHORITIES,
        };

        let config: ProcessComponentConfig = serde_json::from_value(serde_json::json!({
            "command": "never-launched",
            "description": "default",
            "exports": {"policy": {"one": {"timeout_ms": 13}, "two": {"description": "custom"}}}
        }))
        .unwrap();
        let build_binding = |ids: &[&str]| {
            ProcessComponentBinding::new(
                "probe",
                ids.iter().map(|id| {
                    ProcessExportBinding::new(
                        "policy",
                        *id,
                        PROCESS_POLICY_CONTRACT_VERSION,
                        serde_json::json!({}),
                    )
                    .unwrap()
                }),
                PROCESS_CONTRACT_AUTHORITIES,
            )
            .unwrap()
        };

        let exact = ProcessComponentLauncher::new(config.clone(), build_binding(&["two", "one"]))
            .expect("binding order does not affect the configured export set");
        assert_eq!(exact.component_id(), "probe");
        let rows = exact.bound_exports().collect::<Vec<_>>();
        assert_eq!(rows.len(), 2);
        for (index, id) in ["two", "one"].into_iter().enumerate() {
            let (row, description) = &rows[index];
            assert_eq!(*description, Some(["custom", "default"][index]));
            assert_eq!(row.timeout(77).as_millis(), [77, 13][index]);
            let export = exact.export("policy", id).unwrap();
            assert!(std::ptr::eq(row.binding(), export.binding()));
            assert_eq!(export.module_id(), id);
            assert!(std::ptr::eq(
                export.clone().binding(),
                &exact.binding.exports()[index]
            ));
        }
        for (ids, expected) in [
            (&["one"][..], "has no bound export policy/two"),
            (
                &["one", "other"][..],
                "has no configured export policy/other",
            ),
            (
                &["one", "two", "other"][..],
                "has no configured export policy/other",
            ),
        ] {
            let error = ProcessComponentLauncher::new(config.clone(), build_binding(ids))
                .expect_err("the launcher must not be formed from mismatching exports");
            assert_eq!(error.to_string(), format!("component \"probe\" {expected}"));
        }
    }

    #[tokio::test]
    async fn launcher_consumes_a_preadmitted_nonstandard_binding() -> Result<()> {
        use crate::contracts::ProcessModuleComposition;
        use proteus_module_protocol::{
            ProcessContractAuthority,
            v1::{ComponentBrokerErrorKind, InvocationTerminal},
        };
        use serde_json::json;

        let workspace = tempfile::tempdir()?;
        let marker = workspace.path().join("started");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../proteus-module-protocol/tests/fixtures/neutral_calculation.py");
        let config: ProcessComponentConfig = serde_json::from_value(json!({
            "command": "python3",
            "args": ["-B", fixture, marker, "yes"],
            "handshake_timeout_ms": 3000,
            "exports": {"calculations":{"fixture":{}}},
        }))?;
        let authority = ProcessContractAuthority {
            slot: "calculations",
            contract_version: "v1",
            composition: ProcessModuleComposition::SelectOne,
            module_methods: &["calculation.aggregate"],
            module_method_features: &[("calculation.aggregate", "typed_sums")],
            host_methods: &[],
            host_features: &["typed_sums"],
            required_features: &["typed_sums"],
        };
        let export = ProcessExportBinding::new("calculations", "fixture", "v1", json!({}))?;
        let target = export.export_ref();
        let binding = ProcessComponentBinding::new("neutral", [export], &[authority])?;
        let launcher = ProcessComponentLauncher::new(config, binding)?;
        assert!(
            !marker.exists(),
            "constructing a launcher must not start a worker"
        );
        let configured = launcher.export("calculations", "fixture")?;
        let broker = configured.connect(workspace.path())?;
        assert!(Arc::ptr_eq(
            &broker,
            &configured.connect(&workspace.path().join("."))?,
        ));
        assert_eq!(broker.authority(&target)?, authority);

        let wait = Duration::from_secs(3);
        let denied = broker
            .start_invocation(&target, "calculation.other", json!({}), wait)
            .await;
        assert!(
            matches!(denied, Err(error) if error.kind == ComponentBrokerErrorKind::InvalidInput)
        );
        assert_eq!(std::fs::read_to_string(&marker)?, "started\n");

        let mut invocation = broker
            .start_invocation(
                &target,
                "calculation.aggregate",
                json!({"values": [-3, 5, 4]}),
                wait,
            )
            .await?;
        let InvocationTerminal::Success(value) = invocation.result().await? else {
            bail!("expected inert arithmetic result");
        };
        assert_eq!(value, json!({"count":3,"sum":6}));
        assert_eq!(std::fs::read_to_string(marker)?, "started\ndispatch\n");
        Ok(())
    }

    #[test]
    fn component_icon_is_retained_only_as_source_presentation_metadata() {
        let mut source = serde_json::json!({"command":"worker","exports":{"model":{"fixture":{}}}});
        let original: ProcessComponentConfig = serde_json::from_value(source.clone()).unwrap();
        assert_eq!(
            serde_json::to_vec(&original).unwrap(),
            serde_json::to_vec(&original.execution_identity()).unwrap()
        );
        source["icon"] = serde_json::json!("assets/model.svg");
        let decorated: ProcessComponentConfig = serde_json::from_value(source).unwrap();
        assert_eq!(decorated.icon(), Some("assets/model.svg"));
        assert_eq!(
            serde_json::to_value(&decorated).unwrap()["icon"],
            "assets/model.svg"
        );
        assert_eq!(
            serde_json::to_vec(&original.execution_identity()).unwrap(),
            serde_json::to_vec(&decorated.execution_identity()).unwrap()
        );
    }

    #[test]
    fn idle_release_is_preserved_in_execution_identity_and_excludes_storage() {
        let config = serde_json::json!({
            "command": "worker",
            "release_when_idle": true,
            "exports": {"tool": {"fixture": {}}}
        });
        let component: ProcessComponentConfig = serde_json::from_value(config).unwrap();
        component
            .validate_for("fixture", "components.fixture")
            .unwrap();
        assert_eq!(
            serde_json::to_value(&component).unwrap()["release_when_idle"],
            true
        );
        assert_eq!(
            serde_json::to_value(component.execution_identity()).unwrap()["release_when_idle"],
            true
        );
        let storage: ProcessComponentConfig = serde_json::from_value(serde_json::json!({
            "command": "worker",
            "release_when_idle": true,
            "exports": {"tool": {"fixture": {}}, "session_storage": {"jsonl": {}}}
        }))
        .unwrap();
        assert!(
            storage
                .validate_for("fixture", "components.fixture")
                .unwrap_err()
                .to_string()
                .contains("cannot be used with session_storage")
        );
    }

    #[test]
    fn http_model_idle_is_explicit_and_excludes_mixed_components() {
        let valid = serde_json::json!({
            "command":"fixture", "exports":{"model":{"local":{}}},
            "http_model_idle_ms":300_000
        });
        let check = |config| {
            serde_json::from_value::<ProcessComponentConfig>(config)
                .unwrap()
                .validate_for("fixture", "components.fixture")
        };
        check(valid.clone()).unwrap();
        for invalid in [
            serde_json::json!({"http_model_idle_ms":0}),
            serde_json::json!({"release_when_idle":true}),
            serde_json::json!({"exports":{"tool":{"test":{}}}}),
            serde_json::json!({"exports":{"model":{"local":{}},"session_storage":{"test":{}}}}),
        ] {
            let mut config = valid.clone();
            config
                .as_object_mut()
                .unwrap()
                .extend(invalid.as_object().unwrap().clone());
            assert!(
                check(config)
                    .unwrap_err()
                    .to_string()
                    .contains("http_model_idle_ms")
            );
        }
    }

    #[test]
    fn warm_limit_is_a_positive_count_and_requires_http_model_retirement() {
        let mut input = serde_json::json!({
            "command":"fixture", "exports":{"model":{"local":{}}},
            "http_model_warm_limit":1
        });
        let parse = |value| serde_json::from_value::<ProcessComponentConfig>(value);
        let check = |value| {
            parse(value)
                .unwrap()
                .validate_for("fixture", "components.fixture")
        };
        assert!(
            check(input.clone())
                .unwrap_err()
                .to_string()
                .contains("http_model_idle_ms")
        );
        input["http_model_idle_ms"] = 300_000.into();
        check(input.clone()).unwrap();
        for bad in [0, -1, 65536] {
            input["http_model_warm_limit"] = bad.into();
            assert!(parse(input.clone()).is_err());
        }
    }

    #[test]
    fn component_config_rejects_empty_exports_and_zero_timeouts() {
        let empty: ProcessComponentConfig = serde_json::from_value(serde_json::json!({
            "command": "worker",
            "exports": {}
        }))
        .expect("shape");
        empty
            .validate_for("fixture", "components.fixture")
            .expect_err("empty exports must fail");

        let zero: ProcessComponentConfig = serde_json::from_value(serde_json::json!({
            "command": "worker",
            "exports": {"context_provider": {"fixture": {"timeout_ms": 0}}}
        }))
        .expect("shape");
        zero.validate_for("fixture", "components.fixture")
            .expect_err("zero export timeout must fail");
    }

    #[test]
    fn component_transport_budget_is_explicit_host_owned_and_execution_identity() {
        let source = serde_json::json!({"command":"worker", "exports":{"model":{"fixture":{}}}});
        let ordinary: ProcessComponentConfig = serde_json::from_value(source.clone()).unwrap();
        let mut raised = source.clone();
        raised["transport"] = serde_json::json!({"max_frame_bytes":134217728});
        let raised: ProcessComponentConfig = serde_json::from_value(raised).unwrap();
        raised
            .validate_for("fixture", "components.fixture")
            .unwrap();
        let workspace = std::env::current_dir().unwrap();
        assert_eq!(
            ordinary.process_spec(&workspace).unwrap().env[COMPONENT_MAX_FRAME_BYTES_ENV],
            "67108864"
        );
        let other: ProcessComponentConfig = serde_json::from_value(
            serde_json::json!({"command":"worker","exports":{"tool":{"fixture":{}}}}),
        )
        .unwrap();
        assert_eq!(other.effective_transport().max_frame_bytes, 8 * 1024 * 1024);
        let mut limited = source.clone();
        limited["transport"] = serde_json::json!({"max_frame_bytes":1024});
        let limited: ProcessComponentConfig = serde_json::from_value(limited).unwrap();
        assert_eq!(
            limited.process_spec(&workspace).unwrap().env[COMPONENT_MAX_FRAME_BYTES_ENV],
            "1024"
        );
        assert_eq!(
            raised.process_spec(&workspace).unwrap().env[COMPONENT_MAX_FRAME_BYTES_ENV],
            "134217728"
        );
        assert_ne!(
            serde_json::to_value(ordinary.execution_identity()).unwrap(),
            serde_json::to_value(raised.execution_identity()).unwrap()
        );
        for value in [0, 134217729] {
            let mut invalid = source.clone();
            invalid["transport"] = serde_json::json!({"max_frame_bytes":value});
            let invalid: ProcessComponentConfig = serde_json::from_value(invalid).unwrap();
            assert!(
                invalid
                    .validate_for("fixture", "components.fixture")
                    .is_err()
            );
        }
        let mut conflict = source;
        conflict["env"] = serde_json::json!({"PROTEUS_MODULE_MAX_FRAME_BYTES":"134217728"});
        let conflict: ProcessComponentConfig = serde_json::from_value(conflict).unwrap();
        assert!(
            conflict
                .validate_for("fixture", "components.fixture")
                .is_err()
        );
    }
}
