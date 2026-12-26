use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{
    domain::{ModelRef, ModuleKind, PermissionMode, ReasoningConfig},
    model_standard::{InstructionBlock, InstructionKind},
};

pub(crate) const CONFIG_BUILDER_OVERLAY: &str = "config-builder.toml";

mod behavior_modes;
mod commands;
mod components;
pub use components::DisabledComponent;
mod files;
mod inputs;
mod loading;
mod model_settings;
#[doc(hidden)]
pub use behavior_modes::BehaviorSourceMetadata;
mod models;
pub(crate) use model_settings::{ModelSourceEdits, RoleTargetError};
#[doc(hidden)]
pub use model_settings::{ModelSourceMetadata, SourceModelRole};
mod reference;
mod validation;
pub use commands::PromptCommandConfig;
pub(crate) use files::config_files;
pub(crate) use inputs::ConfigInputs;

pub use crate::domain::{ConfiguredMcpServerConfig, ProcessEnvironmentConfig};
pub use loading::expand_user_path;
pub(super) use loading::expand_user_path_from;
pub(crate) use reference::with_config_selection;
pub use reference::{
    config_reference, config_selection, physical_config_path, selected_config_value_mut,
};

// Create absent profile sections without overwriting a malformed entry.
pub(crate) fn json_child<'a>(
    map: &'a mut Map<String, Value>,
    key: &str,
) -> Option<&'a mut Map<String, Value>> {
    map.entry(key)
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppConfig {
    /// Source ownership and exact model references; never part of serialized config.
    #[doc(hidden)]
    #[serde(skip)]
    pub model_source: ModelSourceMetadata,
    #[doc(hidden)]
    #[serde(skip)]
    pub behavior_source: BehaviorSourceMetadata,
    /// Effective-only behavior tool boundary; never accepted from source config.
    #[doc(hidden)]
    #[serde(skip)]
    pub behavior_tools: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub modes: BTreeMap<String, crate::domain::BehaviorModeDefinition>,
    #[serde(default)]
    pub commands: BTreeMap<String, PromptCommandConfig>,
    #[serde(default)]
    pub profile: ProfileConfig,
    #[serde(default)]
    pub active_provider: Option<String>,
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderProfileConfig>,
    #[serde(default)]
    pub instructions: Vec<InstructionSourceConfig>,
    #[serde(default)]
    pub modules: ModulesConfig,
    #[serde(default)]
    pub module_config: BTreeMap<String, BTreeMap<String, serde_json::Value>>,
    /// Host-owned persistent process components keyed by component id.
    /// Module-owned export configuration remains separate in `module_config`.
    #[serde(default)]
    pub components: BTreeMap<String, crate::process_adapters::ProcessComponentConfig>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_components: Vec<DisabledComponent>,
    /// Model export IDs, not preset aliases or entire process owners.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub disabled_model_connections: BTreeSet<String>,
    #[serde(default)]
    pub tools: ToolsConfig,
    #[serde(default)]
    pub addons: crate::domain::AddonConfig,
    #[serde(default)]
    pub agent_control: AgentControlConfig,
    #[serde(default)]
    pub permissions: PermissionsConfig,
    #[serde(default)]
    pub app_server: AppServerConfig,
    #[serde(default)]
    pub runtime: RuntimeConfig,
    #[serde(default)]
    pub event_log: EventLogConfig,
}

impl Default for AppConfig {
    fn default() -> Self {
        let active_provider = "fake".to_owned();
        Self {
            model_source: ModelSourceMetadata::default(),
            behavior_source: BehaviorSourceMetadata::default(),
            behavior_tools: None,
            modes: BTreeMap::new(),
            commands: BTreeMap::new(),
            profile: ProfileConfig::default(),
            providers: BTreeMap::from([(
                active_provider.clone(),
                ProviderProfileConfig::default(),
            )]),
            active_provider: Some(active_provider),
            instructions: Vec::new(),
            modules: ModulesConfig::default(),
            module_config: BTreeMap::new(),
            components: BTreeMap::new(),
            disabled_components: Vec::new(),
            disabled_model_connections: BTreeSet::new(),
            tools: ToolsConfig::default(),
            addons: crate::domain::AddonConfig::default(),
            agent_control: AgentControlConfig::default(),
            permissions: PermissionsConfig::default(),
            app_server: AppServerConfig::default(),
            runtime: RuntimeConfig::default(),
            event_log: EventLogConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentControlSurface {
    #[default]
    Task,
    Collaboration,
    None,
}

impl AgentControlSurface {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Task => "task",
            Self::Collaboration => "collaboration",
            Self::None => "none",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentControlConfig {
    pub surface: AgentControlSurface,
    pub roles: Vec<AgentProfileConfig>,
    /// Explicit opt-in to one serialized, non-parallel role on the collaboration surface.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_editor: Option<String>,
    /// Optional approval-free scheduling choice for already eligible task batches.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coordinator: Option<String>,
    /// Resolved model presets in this source scope, available to agent calls.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub model_presets: BTreeMap<String, ProviderProfileConfig>,
    /// Baseline supplies transport options; the admitted turn supplies the
    /// current model and reasoning when a child inherits its parent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_defaults: Option<ModelConfig>,
    /// Бинарь process peer. По умолчанию используется текущий executable.
    pub binary: Option<PathBuf>,
    pub max_depth: u64,
    pub cancel_grace_ms: u64,
    pub max_parallel: usize,
    pub max_idle_processes: usize,
}

impl Default for AgentControlConfig {
    fn default() -> Self {
        Self {
            surface: AgentControlSurface::default(),
            roles: Vec::new(),
            shared_editor: None,
            coordinator: None,
            model_presets: BTreeMap::new(),
            model_defaults: None,
            binary: None,
            max_depth: 1,
            cancel_grace_ms: 5_000,
            max_parallel: 8,
            max_idle_processes: 8,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentProfileConfig {
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "AgentProfileExecution::is_session")]
    pub execution: AgentProfileExecution,
    /// Opt in to the parent turn's permission mode for process Send only.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inherit_permission_mode: bool,
    /// Named child config, путь или нормализованная ссылка на inline-role.
    /// Source loader принимает также объект полного child AppConfig и заменяет
    /// его ссылкой на ту же секцию исходного файла перед десериализацией.
    pub config: String,
    /// An explicit source choice. None means inherit the parent's current
    /// model at fresh-task admission, even if loading supplied a boot route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelConfig>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub parallel_safe: bool,
    #[serde(default)]
    pub isolation: Option<String>,
    #[serde(default)]
    pub max_processes: Option<usize>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub max_summary_bytes: Option<usize>,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentProfileExecution {
    #[default]
    Session,
    Workflow,
}

impl AgentProfileExecution {
    fn is_session(&self) -> bool {
        *self == Self::Session
    }
}

impl AgentProfileConfig {
    pub(crate) fn effective_max_processes(&self) -> usize {
        match self.max_processes {
            Some(max_processes) => max_processes.max(1),
            None if self.parallel_safe || self.isolation.is_some() => 4,
            None => 1,
        }
    }
}

impl AppConfig {
    /// Exactly the exports that belong to the standalone operation generation.
    /// A hook or a coordinator with the same ID must not cause its restart.
    pub(crate) fn uses_operation_export(&self, slot: &str, id: &str) -> bool {
        use proteus_contracts::contracts::domain_observer::DOMAIN_OBSERVER_SLOT;

        self.app_server
            .standalone_operations
            .as_ref()
            .is_some_and(|settings| match slot {
                crate::standalone_operations::AGGREGATE_SLOT => {
                    settings.aggregate.component() == Some(id)
                }
                DOMAIN_OBSERVER_SLOT => {
                    settings.observers.values().flatten().any(|name| name == id)
                }
                _ => false,
            })
    }

    pub fn active_model_config(&self) -> Result<ModelConfig> {
        self.selected_model_config()?
            .context("no active model is configured")
    }

    pub fn selected_model_config(&self) -> Result<Option<ModelConfig>> {
        self.selected_provider_profile()?
            .map(ProviderProfileConfig::to_model_config)
            .transpose()
    }

    /// Resolve the configured alias without cloning its execution settings.
    pub(crate) fn selected_provider_profile(&self) -> Result<Option<&ProviderProfileConfig>> {
        let Some(active_provider) = &self.active_provider else {
            return Ok(None);
        };
        if active_provider.trim().is_empty() {
            bail!("active_provider must not be empty");
        }
        self.providers
            .get(active_provider)
            .with_context(|| {
                format!(
                    "active_provider '{}' is not defined in providers",
                    active_provider
                )
            })
            .map(Some)
    }

    /// Look up an exact (slot, id) in each component's export map. Keep all
    /// owners in key order: callers differ on missing or ambiguous exports.
    pub(crate) fn export_owners(
        &self,
        slot: &str,
        id: &str,
    ) -> impl Iterator<Item = (&String, &crate::process_adapters::ProcessComponentConfig)> {
        self.components
            .iter()
            .filter(move |(_, component)| component.export(slot, id).is_some())
    }

    /// Connections are declared by model exports. A new connection can have
    /// a discoverable catalog before the user creates its first named model.
    pub(crate) fn declared_model_connections(&self) -> impl Iterator<Item = &str> {
        self.components
            .iter()
            .filter(|(id, _)| self.component_enabled(id))
            .flat_map(|(_, component)| component.exports())
            .filter_map(|(slot, id, _)| (slot == "model").then_some(id))
    }

    pub(crate) fn model_connections(&self) -> impl Iterator<Item = &str> {
        self.declared_model_connections()
            .filter(|id| self.model_enabled(id))
    }

    pub(crate) fn model_enabled(&self, id: &str) -> bool {
        !self.disabled_model_connections.contains(id)
    }

    /// Execution inputs shared by the two independent model preference bindings.
    pub(crate) fn model_route_identity<'a>(
        &'a self,
        provider: &str,
    ) -> (Option<&'a serde_json::Value>, impl Serialize + 'a + use<'a>) {
        let route = self.module_config_entry("model", provider);
        let components = self
            .export_owners("model", provider)
            .map(|(id, component)| (id, component.execution_identity()))
            .collect::<Vec<_>>();
        (route, components)
    }

    fn module_config_entry(&self, slot: &str, id: &str) -> Option<&serde_json::Value> {
        self.module_config.get(slot)?.get(id)
    }

    pub fn module_config_or<T>(&self, kind: ModuleKind, id: &str, fallback: T) -> Result<T>
    where
        T: DeserializeOwned,
    {
        let key = kind.as_str();
        let Some(value) = self.module_config_entry(key, id) else {
            return Ok(fallback);
        };
        serde_json::from_value(value.clone())
            .with_context(|| format!("failed to parse module_config.{key}.{id}"))
    }

    pub fn module_config_value(&self, kind: ModuleKind, id: &str) -> serde_json::Value {
        self.module_config_entry(kind.as_str(), id)
            .cloned()
            .unwrap_or(serde_json::Value::Null)
    }

    pub fn process_export_config(&self, slot: &str, id: &str) -> Result<serde_json::Value> {
        match self.module_config_entry(slot, id) {
            None => Ok(serde_json::json!({})),
            Some(value) if value.is_object() => Ok(value.clone()),
            Some(_) => bail!("module_config.{slot}.{id} must be an object"),
        }
    }

    /// Собирает contract-level `InstructionBlock` list из уже резолвленных
    /// entries (`file` прочитан в `text` при load).
    pub fn instruction_blocks(&self) -> Vec<InstructionBlock> {
        self.instructions
            .iter()
            .map(|entry| {
                InstructionBlock::new(
                    entry.kind.clone(),
                    entry.text.clone().unwrap_or_default(),
                    entry.priority,
                )
            })
            .collect()
    }
}

/// Config-уровневый source для `InstructionBlock`: либо inline `text`,
/// либо `file` с prompt-текстом (резолвится при load).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstructionSourceConfig {
    pub kind: InstructionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<PathBuf>,
    pub priority: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProviderProfileConfig {
    #[serde(default = "default_model_provider")]
    pub provider: String,
    #[serde(default = "default_model_name")]
    pub model: String,
    #[serde(default = "default_model_stream")]
    pub stream: bool,
    #[serde(default)]
    pub reasoning: ReasoningConfig,
    #[serde(default)]
    pub reasoning_efforts: Vec<String>,
}

impl Default for ProviderProfileConfig {
    fn default() -> Self {
        Self {
            provider: default_model_provider(),
            model: default_model_name(),
            stream: default_model_stream(),
            reasoning: ReasoningConfig::default(),
            reasoning_efforts: Vec::new(),
        }
    }
}

impl ProviderProfileConfig {
    pub fn to_model_config(&self) -> Result<ModelConfig> {
        Ok(ModelConfig {
            provider: self.provider.clone(),
            model: self.model.clone(),
            stream: self.stream,
            reasoning: self.reasoning.clone(),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileConfig {
    #[serde(default = "default_profile_name")]
    pub name: String,
}

impl Default for ProfileConfig {
    fn default() -> Self {
        Self {
            name: default_profile_name(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelConfig {
    #[serde(default = "default_model_provider")]
    pub provider: String,
    #[serde(default = "default_model_name")]
    pub model: String,
    #[serde(default = "default_model_stream")]
    pub stream: bool,
    #[serde(default)]
    pub reasoning: ReasoningConfig,
}

impl ModelConfig {
    pub fn model_ref(&self) -> ModelRef {
        ModelRef::new(self.provider.clone(), self.model.clone())
    }
}

impl Default for ModelConfig {
    fn default() -> Self {
        Self {
            provider: default_model_provider(),
            model: default_model_name(),
            stream: default_model_stream(),
            reasoning: ReasoningConfig::default(),
        }
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModulesConfig {
    /// Explicit durable session storage. Absence means no persistent session backend.
    pub session_storage: Option<String>,
    /// Explicit execution order of process hook contributions.
    pub hooks: Vec<String>,
    /// Optional event lists keyed by hook id. Unlisted hooks receive every event.
    #[serde(skip_serializing_if = "HookSubscriptions::is_empty")]
    pub hook_events: HookSubscriptions,
    pub workflow: Option<String>,
    pub context: Option<String>,
    pub policy: Option<String>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct HookSubscriptions(BTreeMap<String, Vec<crate::contracts::HookEventKind>>);

impl HookSubscriptions {
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn includes(&self, id: &str, event: crate::contracts::HookEventKind) -> bool {
        self.0.get(id).is_none_or(|events| events.contains(&event))
    }
}

impl ModulesConfig {
    pub fn validate_hooks(&self) -> Result<()> {
        let mut seen = std::collections::BTreeSet::new();
        for id in &self.hooks {
            if id.trim().is_empty() {
                bail!("modules.hooks contains a blank id");
            }
            if !seen.insert(id) {
                bail!("modules.hooks contains duplicate id: {id}");
            }
        }
        Ok(())
    }

    // The public iteration order is independent of the topology display order.
    const SLOTS: [ModuleKind; 4] = [
        ModuleKind::SessionStorage,
        ModuleKind::Workflow,
        ModuleKind::Context,
        ModuleKind::Policy,
    ];

    pub(crate) fn selection_slot(slot: &str) -> Option<ModuleKind> {
        Self::SLOTS.into_iter().find(|kind| kind.as_str() == slot)
    }

    pub fn iter(&self) -> impl Iterator<Item = (ModuleKind, &str)> {
        Self::SLOTS
            .into_iter()
            .filter_map(|kind| self.get(kind).map(|id| (kind, id)))
    }

    pub fn get(&self, kind: ModuleKind) -> Option<&str> {
        match kind {
            ModuleKind::SessionStorage => self.session_storage.as_deref(),
            ModuleKind::Workflow => self.workflow.as_deref(),
            ModuleKind::Context => self.context.as_deref(),
            ModuleKind::Policy => self.policy.as_deref(),
            ModuleKind::Model | ModuleKind::Tool => None,
            _ => None,
        }
    }

    pub(crate) fn set_by_slot_id(&mut self, slot: &str, module_id: String) -> bool {
        let Some(kind) = Self::selection_slot(slot) else {
            return false;
        };
        match kind {
            ModuleKind::SessionStorage => self.session_storage = Some(module_id),
            ModuleKind::Workflow => self.workflow = Some(module_id),
            ModuleKind::Context => self.context = Some(module_id),
            ModuleKind::Policy => self.policy = Some(module_id),
            ModuleKind::Model | ModuleKind::Tool => return false,
            _ => return false,
        }
        true
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ToolsConfig {
    pub enabled: Vec<String>,
    /// Optional binding for a selected tool whose name is offered by one or more exports.
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub owners: std::collections::BTreeMap<String, crate::contracts::ProcessToolOwner>,
    pub mcp_servers: Vec<ConfiguredMcpServerConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PermissionsConfig {
    #[serde(default)]
    pub mode: PermissionMode,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventLogConfig {
    #[serde(default = "default_event_log_path")]
    pub path: PathBuf,
    /// Писать ли streaming-delta события (`AssistantTextDelta` etc.) в
    /// durable JSONL лог. По умолчанию — нет: при длинных ответах это
    /// пишет сотни строк за turn и ломает читабельность журнала. Дельты
    /// всё равно приходят подписчикам через broadcast (UI видит их).
    #[serde(default)]
    pub persist_deltas: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AppServerConfig {
    pub approval_timeout_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub standalone_operations: Option<StandaloneOperationsConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StandaloneOperationsConfig {
    /// Private operation root, relative to the profile or absolute.
    pub root: PathBuf,
    /// Approved stock worker, relative to the profile or absolute.
    /// If omitted the server uses the worker beside its own executable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_worker: Option<PathBuf>,
    #[serde(default)]
    pub storage: StandaloneStorage,
    /// The selected built-in compute implementation or a typed process export.
    #[serde(default, skip_serializing_if = "StandaloneAggregate::is_default")]
    pub aggregate: StandaloneAggregate,
    /// Explicit ordered subscriptions by exact domain point and export ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub observers: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StandaloneAggregate {
    #[default]
    Fold,
    Sorted,
    Component(String),
}

impl StandaloneAggregate {
    fn is_default(&self) -> bool {
        matches!(self, Self::Fold)
    }

    pub(crate) fn component(&self) -> Option<&str> {
        match self {
            Self::Component(id) => Some(id),
            Self::Fold | Self::Sorted => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StandaloneStorage {
    #[default]
    Jsonl,
    Sqlite,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RuntimeConfig {
    pub model_timeout_ms: u64,
    pub context_timeout_ms: u64,
    pub workflow_timeout_ms: u64,
}

impl Default for EventLogConfig {
    fn default() -> Self {
        Self {
            path: default_event_log_path(),
            persist_deltas: false,
        }
    }
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            model_timeout_ms: 10_800_000,
            context_timeout_ms: 30_000,
            workflow_timeout_ms: 14_400_000,
        }
    }
}

fn default_profile_name() -> String {
    "dev-basic".to_owned()
}

fn default_model_provider() -> String {
    "fake".to_owned()
}

fn default_model_name() -> String {
    "fake-tool-model".to_owned()
}

fn default_model_stream() -> bool {
    true
}

fn default_event_log_path() -> PathBuf {
    PathBuf::from(".proteus/events.jsonl")
}

#[cfg(test)]
mod inline_tests;
#[cfg(test)]
mod tests;
