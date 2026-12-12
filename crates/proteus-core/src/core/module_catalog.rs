use std::{collections::HashMap, path::Path, sync::Arc};

use anyhow::Result;
use proteus_contracts::standard_process_authority::{
    ProcessContractAuthority, current_process_contract_authority,
};

mod components;
mod tools;

use crate::{
    contracts::{ApprovalPolicy, ContextBuilder, HookHandler, Model, SessionStorage, Workflow},
    core::{AppConfig, ModelConfig},
    domain::{ModuleKind, ModuleManifest, SlotId, slot},
    process_adapters::{ProcessComponentLauncher, ProcessContextProvider, ProcessExportConfig},
};

/// The settings catalog describes tools; execution keeps the complete ToolSpec.
#[derive(Debug, Clone)]
pub(crate) struct ToolListing {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) safety: crate::domain::ToolSafety,
}

impl From<crate::domain::ToolSpec> for ToolListing {
    fn from(spec: crate::domain::ToolSpec) -> Self {
        Self {
            name: spec.name,
            description: spec.description,
            safety: spec.safety,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ModuleCatalogEntrySummary {
    pub slot: String,
    pub id: String,
    pub manifest: ModuleManifest,
}

pub struct ModuleBuildContext<'a> {
    pub config: &'a AppConfig,
    pub cwd: &'a Path,
    pub context_providers: &'a [(String, Arc<ProcessContextProvider>)],
}

pub struct PolicyBuildContext<'a> {
    pub cwd: &'a Path,
}

pub struct ModelBuildContext<'a> {
    pub config: &'a ModelConfig,
    pub cwd: &'a Path,
}

// The catalog has a fixed set of host factory slots. The process implementations
// remain independently selectable by ID, but each factory delivers its typed Arc.
type ModuleBuilder<T> =
    Box<dyn for<'a> Fn(&ModuleBuildContext<'a>) -> Result<Arc<T>> + Send + Sync>;

enum ModuleFactory {
    Model(Box<dyn for<'a> Fn(&ModelBuildContext<'a>) -> Result<Arc<dyn Model>> + Send + Sync>),
    Hook(ModuleBuilder<dyn HookHandler>),
    Context(ModuleBuilder<dyn ContextBuilder>),
    Policy(
        Box<
            dyn for<'a> Fn(&PolicyBuildContext<'a>) -> Result<Arc<dyn ApprovalPolicy>>
                + Send
                + Sync,
        >,
    ),
    SessionStorage(ModuleBuilder<dyn SessionStorage>),
    Workflow(ModuleBuilder<dyn Workflow>),
}

impl ModuleFactory {
    fn slot(&self) -> SlotId {
        match self {
            Self::Model(_) => slot::MODEL,
            Self::Hook(_) => slot::HOOK,
            Self::Context(_) => slot::CONTEXT,
            Self::Policy(_) => slot::POLICY,
            Self::SessionStorage(_) => slot::SESSION_STORAGE,
            Self::Workflow(_) => slot::WORKFLOW,
        }
    }
}

struct ModuleEntry {
    manifest: ModuleManifest,
    factory: ModuleFactory,
}

/// Единый каталог реализаций модулей. Все host-defined slot'ы хранятся в
/// одной карте, ключ — `(SlotId, module_id)`.
pub struct ModuleCatalog {
    entries: HashMap<(SlotId, String), ModuleEntry>,
    process_tools: Vec<ProcessExportConfig>,
    process_context_providers: Vec<ProcessExportConfig>,
    pub(crate) unary: super::unary::UnaryExports,
    pub(crate) domain_observers: HashMap<String, ProcessExportConfig>,
    pub(crate) agent_coordinators: HashMap<String, ProcessExportConfig>,
    pub(crate) components: Vec<Arc<ProcessComponentLauncher>>,
    pub(crate) model_exports: HashMap<String, ProcessExportConfig>,
}

pub(super) fn standard_export_authority(
    component_id: &str,
    slot: &str,
    module_id: &str,
) -> Result<ProcessContractAuthority> {
    current_process_contract_authority(slot)
        .copied()
        .ok_or_else(|| {
            anyhow::anyhow!(
                "component {component_id:?} export {slot}/{module_id} targets an unsupported component slot"
            )
        })
}

impl ModuleCatalog {
    pub fn new() -> Self {
        Self {
            entries: HashMap::new(),
            process_tools: Vec::new(),
            process_context_providers: Vec::new(),
            unary: Default::default(),
            domain_observers: HashMap::new(),
            agent_coordinators: HashMap::new(),
            components: Vec::new(),
            model_exports: HashMap::new(),
        }
    }

    pub fn build_hooks(
        &self,
        ids: &[String],
        ctx: &ModuleBuildContext<'_>,
    ) -> Result<Vec<(String, Arc<dyn HookHandler>)>> {
        ids.iter()
            .map(|id| {
                let ModuleFactory::Hook(build) = self.factory(slot::HOOK, id)? else {
                    return Err(factory_type_mismatch(slot::HOOK, id));
                };
                Ok((id.clone(), build(ctx)?))
            })
            .collect()
    }

    pub fn from_config(config: &AppConfig) -> Result<Self> {
        Self::from_config_with_unary_families(config, &[])
    }

    /// Extend a trusted Rust composition root. A profile cannot register
    /// contracts, change an existing slot or opt into private worker modes.
    pub fn from_config_with_unary_families(
        config: &AppConfig,
        families: &[&'static proteus_module_protocol::UnaryProcessContract],
    ) -> Result<Self> {
        let mut catalog = Self::new();
        catalog.register_process_components(config, families)?;
        Ok(catalog)
    }

    fn insert_entry(&mut self, module_id: &str, manifest: ModuleManifest, factory: ModuleFactory) {
        self.entries.insert(
            (factory.slot(), module_id.to_owned()),
            ModuleEntry { manifest, factory },
        );
    }

    pub fn manifests(&self) -> Vec<ModuleManifest> {
        sorted_manifests(self.entries.values().map(|entry| entry.manifest.clone()))
    }

    /// Consume the catalog and return its manifests in the same listing order.
    pub fn into_manifests(self) -> Vec<ModuleManifest> {
        sorted_manifests(self.entries.into_values().map(|entry| entry.manifest))
    }

    pub fn entry_summaries(&self) -> Vec<ModuleCatalogEntrySummary> {
        let mut entries = self
            .entries
            .iter()
            .map(|((slot, id), entry)| ModuleCatalogEntrySummary {
                slot: slot.to_string(),
                id: id.clone(),
                manifest: entry.manifest.clone(),
            })
            .collect::<Vec<_>>();
        entries.sort_by(|left, right| {
            left.slot
                .cmp(&right.slot)
                .then_with(|| left.id.cmp(&right.id))
        });
        entries
    }

    pub fn manifests_by_kind(&self, kind: ModuleKind) -> Vec<ModuleManifest> {
        self.manifests()
            .into_iter()
            .filter(|manifest| manifest.kind == kind)
            .collect()
    }

    pub(crate) fn build_context_providers(
        &self,
        cwd: &Path,
        skills: &crate::domain::SkillRuntimeSettings,
    ) -> Result<Vec<(String, Arc<ProcessContextProvider>)>> {
        self.process_context_providers
            .iter()
            .cloned()
            .map(|config| {
                let id = config.module_id().to_owned();
                let provider = Arc::new(ProcessContextProvider::new(config, cwd, skills.clone())?);
                Ok((id, provider))
            })
            .collect()
    }

    pub fn manifest(&self, kind: ModuleKind, id: &str) -> Option<&ModuleManifest> {
        // Tool kind не хранится в catalog'е как отдельный slot: builtin tools
        // приходят через BuiltinToolProvider при сборке ToolRegistry.
        if matches!(kind, ModuleKind::Tool) {
            return None;
        }
        let slot_id = kind.slot_id();
        self.entries
            .get(&(slot_id, id.to_owned()))
            .map(|entry| &entry.manifest)
    }

    fn factory(&self, slot: SlotId, id: &str) -> Result<&ModuleFactory> {
        self.entries
            .get(&(slot.clone(), id.to_owned()))
            .map(|entry| &entry.factory)
            .ok_or_else(|| anyhow::anyhow!("unsupported {} module: {}", slot, id))
    }

    pub fn build_model_adapter(
        &self,
        model_config: &ModelConfig,
        cwd: &Path,
    ) -> Result<Arc<dyn Model>> {
        let provider = model_config.provider.as_str();
        let ModuleFactory::Model(build) = self.factory(slot::MODEL, provider)? else {
            return Err(factory_type_mismatch(slot::MODEL, provider));
        };
        build(&ModelBuildContext {
            config: model_config,
            cwd,
        })
    }

    pub(crate) fn build_context(
        &self,
        module: &str,
        ctx: &ModuleBuildContext<'_>,
    ) -> Result<Arc<dyn ContextBuilder>> {
        let ModuleFactory::Context(build) = self.factory(slot::CONTEXT, module)? else {
            return Err(factory_type_mismatch(slot::CONTEXT, module));
        };
        build(ctx)
    }

    /// Build only the explicitly selected persistence service. This bootstrap
    /// path registers other exports but never instantiates their implementations.
    pub fn selected_session_storage(
        config: &AppConfig,
        cwd: &Path,
    ) -> Result<Option<Arc<dyn SessionStorage>>> {
        let Some(id) = config.modules.session_storage.as_deref() else {
            return Ok(None);
        };
        Self::from_config(config)?
            .build_bootstrap_storage(id, config, cwd)
            .map(Some)
    }

    /// This only instantiates the selected store from this catalog's admitted declarations.
    pub(super) fn build_bootstrap_storage(
        &self,
        id: &str,
        config: &AppConfig,
        cwd: &Path,
    ) -> Result<Arc<dyn SessionStorage>> {
        let ctx = ModuleBuildContext {
            config,
            cwd,
            context_providers: &[],
        };
        self.build_session_storage(id, &ctx)
    }

    pub fn build_session_storage(
        &self,
        module: &str,
        ctx: &ModuleBuildContext<'_>,
    ) -> Result<Arc<dyn SessionStorage>> {
        let ModuleFactory::SessionStorage(build) = self.factory(slot::SESSION_STORAGE, module)?
        else {
            return Err(factory_type_mismatch(slot::SESSION_STORAGE, module));
        };
        build(ctx)
    }

    pub(crate) fn build_policy(
        &self,
        module: &str,
        ctx: &PolicyBuildContext<'_>,
    ) -> Result<Arc<dyn ApprovalPolicy>> {
        let ModuleFactory::Policy(build) = self.factory(slot::POLICY, module)? else {
            return Err(factory_type_mismatch(slot::POLICY, module));
        };
        build(ctx)
    }

    pub(crate) fn build_workflow(
        &self,
        module: &str,
        ctx: &ModuleBuildContext<'_>,
    ) -> Result<Arc<dyn Workflow>> {
        let ModuleFactory::Workflow(build) = self.factory(slot::WORKFLOW, module)? else {
            return Err(factory_type_mismatch(slot::WORKFLOW, module));
        };
        build(ctx)
    }
}

fn sorted_manifests(items: impl Iterator<Item = ModuleManifest>) -> Vec<ModuleManifest> {
    let mut manifests: Vec<_> = items.collect();
    manifests.sort_by(|left, right| {
        left.kind
            .cmp(&right.kind)
            .then_with(|| left.id.cmp(&right.id))
    });
    manifests
}

fn factory_type_mismatch(slot: SlotId, id: &str) -> anyhow::Error {
    anyhow::anyhow!("module {} in slot {} has unexpected type", id, slot)
}

impl Default for ModuleCatalog {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
impl ModuleCatalog {
    pub(crate) fn register_test_context(&mut self, id: &str, module: Arc<dyn ContextBuilder>) {
        let factory = move |_ctx: &ModuleBuildContext<'_>| Ok(Arc::clone(&module));
        self.insert_entry(
            id,
            ModuleManifest::builtin(id, ModuleKind::Context, &["test_only"]),
            ModuleFactory::Context(Box::new(factory)),
        );
    }

    pub(crate) fn register_test_workflow(&mut self, id: &str, module: Arc<dyn Workflow>) {
        let factory = move |_ctx: &ModuleBuildContext<'_>| Ok(Arc::clone(&module));
        self.insert_entry(
            id,
            ModuleManifest::builtin(id, ModuleKind::Workflow, &["test_only"]),
            ModuleFactory::Workflow(Box::new(factory)),
        );
    }

    pub(crate) fn register_test_policy(&mut self, id: &str, module: Arc<dyn ApprovalPolicy>) {
        let factory = move |_ctx: &PolicyBuildContext<'_>| Ok(Arc::clone(&module));
        self.insert_entry(
            id,
            ModuleManifest::builtin(id, ModuleKind::Policy, &["test_only"]),
            ModuleFactory::Policy(Box::new(factory)),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_id_selects_the_factory_of_the_requested_slot() {
        let mut catalog = ModuleCatalog::new();
        let id = "same-id";
        catalog.insert_entry(
            id,
            ModuleManifest::builtin(id, ModuleKind::Context, &["test_only"]),
            ModuleFactory::Context(Box::new(|_| anyhow::bail!("context fixture"))),
        );
        catalog.insert_entry(
            id,
            ModuleManifest::builtin(id, ModuleKind::Workflow, &["test_only"]),
            ModuleFactory::Workflow(Box::new(|_| anyhow::bail!("workflow fixture"))),
        );
        let config = AppConfig::default();
        let ctx = ModuleBuildContext {
            config: &config,
            cwd: Path::new("."),
            context_providers: &[],
        };
        assert_eq!(
            catalog.build_context(id, &ctx).err().unwrap().to_string(),
            "context fixture"
        );
        assert_eq!(
            catalog.build_workflow(id, &ctx).err().unwrap().to_string(),
            "workflow fixture"
        );
        assert!(
            catalog
                .build_policy(id, &PolicyBuildContext { cwd: ctx.cwd })
                .err()
                .unwrap()
                .to_string()
                .starts_with("unsupported ")
        );
        assert_eq!(catalog.entry_summaries().len(), 2);
    }
}
