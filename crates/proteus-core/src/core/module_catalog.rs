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
    process_adapters::{
        ContextProviders, ProcessApprovalPolicy, ProcessComponentLauncher, ProcessContextBuilder,
        ProcessContextProvider, ProcessExportConfig, ProcessHookAdapter, ProcessModel,
        ProcessSessionStorage, ProcessWorkflowAdapter,
    },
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

/// Immutable settings projection for one assembly. This is not the callable
/// registry. A later discovery can add display rows but grants no authority.
#[derive(Default)]
pub(crate) struct ToolInventory {
    pub(crate) rows: Vec<(crate::contracts::ToolSource, ToolListing)>,
    pub(crate) conflicts: Vec<(
        String,
        crate::contracts::ToolSource,
        crate::contracts::ToolSource,
    )>,
}

impl ToolInventory {
    /// Lookup in the ordered generation-owned inventory, not the live registry.
    pub(crate) fn by_name(
        &self,
        name: &str,
    ) -> Option<&(crate::contracts::ToolSource, ToolListing)> {
        self.rows
            .binary_search_by(|(_, row)| row.name.as_str().cmp(name))
            .ok()
            .map(|index| &self.rows[index])
    }

    pub(crate) fn new(
        registered: Vec<(crate::contracts::ToolSource, ToolListing)>,
        discovered: Vec<(crate::contracts::ToolSource, ToolListing)>,
    ) -> Self {
        // Preserve the last registered row and otherwise the first discovery.
        // Keep only the owners needed for fallback diagnostics, in offer order.
        let mut rows = std::collections::BTreeMap::new();
        for row in registered {
            rows.insert(row.1.name.clone(), row);
        }
        let mut conflicts = Vec::new();
        for (source, spec) in discovered {
            if let Some((chosen, _)) = rows.get(&spec.name) {
                if chosen.process_owner() != source.process_owner() {
                    conflicts.push((spec.name, chosen.clone(), source));
                }
            } else {
                rows.insert(spec.name.clone(), (source, spec));
            }
        }
        Self {
            rows: rows.into_values().collect(),
            conflicts,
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
}

// Production entries are admitted exports. Only tests can inject local adapters.
enum ModuleSource {
    Process(ProcessExportConfig),
    #[cfg(test)]
    Context(Arc<dyn ContextBuilder>),
    #[cfg(test)]
    Policy(Arc<dyn ApprovalPolicy>),
    #[cfg(test)]
    Workflow(Arc<dyn Workflow>),
}

struct ModuleEntry {
    manifest: ModuleManifest,
    source: ModuleSource,
}

impl ModuleEntry {
    fn process(&self) -> Result<ProcessExportConfig> {
        match &self.source {
            ModuleSource::Process(export) => Ok(export.clone()),
            #[cfg(test)]
            _ => anyhow::bail!(
                "module {} in slot {} has unexpected type",
                self.manifest.id,
                self.manifest.kind.as_str()
            ),
        }
    }
}

/// Единый каталог реализаций модулей. Все host-defined slot'ы хранятся в
/// одной карте, ключ — `(SlotId, module_id)`.
#[derive(Default)]
pub struct ModuleCatalog {
    // Default for adapters built from this catalog, not subsequent discovery.
    model_timeout_ms: u64,
    entries: HashMap<(SlotId, String), ModuleEntry>,
    process_tools: Vec<ProcessExportConfig>,
    process_context_providers: Vec<ProcessExportConfig>,
    disabled_context_providers: Vec<String>,
    pub(crate) unary: super::unary::UnaryExports,
    pub(crate) domain_observers: HashMap<String, ProcessExportConfig>,
    pub(crate) agent_coordinators: HashMap<String, ProcessExportConfig>,
    pub(crate) components: Vec<Arc<ProcessComponentLauncher>>,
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
        Self::default()
    }

    pub fn build_hooks(
        &self,
        ids: &[String],
        ctx: &ModuleBuildContext<'_>,
    ) -> Result<Vec<(String, Arc<dyn HookHandler>)>> {
        ids.iter()
            .map(|id| {
                let hook: Arc<dyn HookHandler> = Arc::new(ProcessHookAdapter::new(
                    self.entry(slot::HOOK, id)?.process()?,
                    ctx.cwd,
                    ctx.config.runtime.workflow_timeout_ms,
                )?);
                Ok((id.clone(), hook))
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
        Self::from_components(config, families)
    }

    fn insert_entry(&mut self, manifest: ModuleManifest, source: ModuleSource) {
        self.entries.insert(
            (manifest.kind.slot_id(), manifest.id.clone()),
            ModuleEntry { manifest, source },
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
    ) -> Result<ContextProviders> {
        if self.process_context_providers.is_empty() {
            return Ok(Arc::default());
        }
        self.process_context_providers
            .iter()
            .cloned()
            .map(|config| ProcessContextProvider::new(config, cwd, skills.clone()).map(Arc::new))
            .collect()
    }

    pub fn manifest(&self, kind: ModuleKind, id: &str) -> Option<&ModuleManifest> {
        // Tool kind не хранится в catalog'е как отдельный slot: builtin tools
        // регистрируются напрямую при сборке ToolRegistry.
        if matches!(kind, ModuleKind::Tool) {
            return None;
        }
        let slot_id = kind.slot_id();
        self.entries
            .get(&(slot_id, id.to_owned()))
            .map(|entry| &entry.manifest)
    }

    fn entry(&self, slot: SlotId, id: &str) -> Result<&ModuleEntry> {
        self.entries
            .get(&(slot.clone(), id.to_owned()))
            .ok_or_else(|| anyhow::anyhow!("unsupported {} module: {}", slot, id))
    }

    pub fn build_model_adapter(
        &self,
        model_config: &ModelConfig,
        cwd: &Path,
    ) -> Result<Arc<dyn Model>> {
        Ok(Arc::new(ProcessModel::new(
            self.entry(slot::MODEL, &model_config.provider)?.process()?,
            cwd,
            model_config.stream,
            self.model_timeout_ms,
            model_config.model_ref(),
        )?))
    }

    /// Once the selected adapters are built, keep every model route for discovery,
    /// including exports without a profile. Drop unrelated descriptors.
    pub(super) fn into_runtime_parts(
        self,
    ) -> (
        Vec<Arc<ProcessComponentLauncher>>,
        super::unary::UnaryExports,
        HashMap<String, ProcessExportConfig>,
    ) {
        let models = self
            .entries
            .into_iter()
            .filter_map(|((slot, id), entry)| match entry.source {
                ModuleSource::Process(export) if slot == slot::MODEL => Some((id, export)),
                _ => None,
            })
            .collect();
        (self.components, self.unary, models)
    }

    pub(crate) fn build_context(
        &self,
        module: &str,
        cwd: &Path,
        providers: ContextProviders,
    ) -> Result<Arc<dyn ContextBuilder>> {
        let entry = self.entry(slot::CONTEXT, module)?;
        #[cfg(test)]
        if let ModuleSource::Context(context) = &entry.source {
            return Ok(Arc::clone(context));
        }
        Ok(Arc::new(ProcessContextBuilder::new(
            entry.process()?,
            cwd,
            providers,
            self.disabled_context_providers.clone().into(),
        )?))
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
        Self::from_config(config)?.build_storage(id, cwd).map(Some)
    }

    /// Instantiate one admitted storage export without building other slots.
    pub(super) fn build_storage(
        &self,
        module: &str,
        cwd: &Path,
    ) -> Result<Arc<dyn SessionStorage>> {
        Ok(Arc::new(ProcessSessionStorage::new(
            self.entry(slot::SESSION_STORAGE, module)?.process()?,
            cwd,
        )?))
    }

    pub fn build_session_storage(
        &self,
        module: &str,
        ctx: &ModuleBuildContext<'_>,
    ) -> Result<Arc<dyn SessionStorage>> {
        self.build_storage(module, ctx.cwd)
    }

    pub(crate) fn build_policy(&self, module: &str, cwd: &Path) -> Result<Arc<dyn ApprovalPolicy>> {
        let entry = self.entry(slot::POLICY, module)?;
        #[cfg(test)]
        if let ModuleSource::Policy(policy) = &entry.source {
            return Ok(Arc::clone(policy));
        }
        Ok(Arc::new(ProcessApprovalPolicy::new(entry.process()?, cwd)?))
    }

    pub(crate) fn build_workflow(
        &self,
        module: &str,
        ctx: &ModuleBuildContext<'_>,
    ) -> Result<Arc<dyn Workflow>> {
        let entry = self.entry(slot::WORKFLOW, module)?;
        #[cfg(test)]
        if let ModuleSource::Workflow(workflow) = &entry.source {
            return Ok(Arc::clone(workflow));
        }
        Ok(Arc::new(ProcessWorkflowAdapter::new(
            entry.process()?,
            ctx.cwd,
            ctx.config.runtime.workflow_timeout_ms,
        )?))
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

#[cfg(test)]
impl ModuleCatalog {
    pub(crate) fn register_test_context(&mut self, id: &str, module: Arc<dyn ContextBuilder>) {
        self.insert_entry(
            ModuleManifest::builtin(id, ModuleKind::Context, &["test_only"]),
            ModuleSource::Context(module),
        );
    }

    pub(crate) fn register_test_workflow(&mut self, id: &str, module: Arc<dyn Workflow>) {
        self.insert_entry(
            ModuleManifest::builtin(id, ModuleKind::Workflow, &["test_only"]),
            ModuleSource::Workflow(module),
        );
    }

    pub(crate) fn register_test_policy(&mut self, id: &str, module: Arc<dyn ApprovalPolicy>) {
        self.insert_entry(
            ModuleManifest::builtin(id, ModuleKind::Policy, &["test_only"]),
            ModuleSource::Policy(module),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_id_selects_the_implementation_of_the_requested_slot() {
        let mut catalog = ModuleCatalog::new();
        let id = "same-id";
        let context: Arc<dyn ContextBuilder> = Arc::new(crate::stubs::EmptyContextBuilder);
        let workflow: Arc<dyn Workflow> = Arc::new(crate::stubs::NoWorkflow);
        catalog.register_test_context(id, context.clone());
        catalog.register_test_workflow(id, workflow.clone());
        let config = AppConfig::default();
        let ctx = ModuleBuildContext {
            config: &config,
            cwd: Path::new("."),
        };
        assert!(Arc::ptr_eq(
            &catalog.build_context(id, ctx.cwd, Arc::default()).unwrap(),
            &context
        ));
        assert!(Arc::ptr_eq(
            &catalog.build_workflow(id, &ctx).unwrap(),
            &workflow
        ));
        assert!(
            catalog
                .build_policy(id, ctx.cwd)
                .err()
                .unwrap()
                .to_string()
                .starts_with("unsupported ")
        );
        assert_eq!(catalog.entry_summaries().len(), 2);
    }
}
