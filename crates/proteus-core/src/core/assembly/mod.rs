use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Result, bail};
use proteus_contracts::contracts::{
    agent_coordination::SLOT as AGENT_COORDINATION_SLOT, domain_observer::DOMAIN_OBSERVER_SLOT,
};

use crate::{
    core::{
        AppConfig, ModuleCatalog, ModuleCatalogEntrySummary, RuntimeRegistry, config_files,
        core_slots::CORE_SLOT_DESCRIPTORS, module_catalog::standard_export_authority,
    },
    domain::ModuleKind,
};
use proteus_module_protocol::ProcessContractAuthority;

mod render;
mod types;

pub use render::render_assembly_plan;
pub use types::*;

impl AssemblyPlan {
    pub fn resolve(
        config: AppConfig,
        config_path: Option<&Path>,
        cwd: PathBuf,
        catalog: &ModuleCatalog,
    ) -> Result<Self> {
        Self::resolve_shared(config.into(), config_path, cwd, catalog)
    }

    fn resolve_shared(
        config: Arc<AppConfig>,
        config_path: Option<&Path>,
        cwd: PathBuf,
        catalog: &ModuleCatalog,
    ) -> Result<Self> {
        let catalog_entries = catalog.entry_summaries();
        let mut checks = Vec::new();
        let model_config = match config.selected_model_config() {
            Ok(model) => model,
            Err(error) => {
                checks.push(AssemblyCheck::error(
                    "model_config",
                    format!("active model config is invalid: {error:#}"),
                ));
                None
            }
        };
        let model = model_config.as_ref().map(|model| AssemblyModelPlan {
            profile_id: config.active_provider.clone().expect("selected provider"),
            provider: model.provider.clone(),
            name: model.model.clone(),
            stream: model.stream,
        });

        let mut active_modules = BTreeMap::new();
        if let Some(model) = &model {
            active_modules.insert(
                ModuleKind::Model.as_str().to_owned(),
                model.provider.clone(),
            );
        }
        active_modules.extend(
            config
                .modules
                .iter()
                .map(|(kind, id)| (kind.as_str().to_owned(), id.to_owned())),
        );

        let mut slots = CORE_SLOT_DESCRIPTORS
            .iter()
            .map(|descriptor| {
                let slot_id = descriptor.kind.as_str();
                let module_id = active_modules.get(slot_id).cloned();
                let entry = module_id
                    .as_ref()
                    .and_then(|id| known_catalog_entry(&catalog_entries, slot_id, id));
                if let Some(module_id) = &module_id
                    && entry.is_none()
                {
                    checks.push(AssemblyCheck::error(
                        "module_not_registered",
                        format!("active module is not registered: {slot_id}/{module_id}"),
                    ));
                }
                let source = module_id.as_ref().map(|_| {
                    entry
                        .map(catalog_module_source)
                        .unwrap_or(AssemblyModuleSource::Unknown)
                });
                AssemblySlotPlan {
                    id: slot_id.to_owned(),
                    title: descriptor.title.to_owned(),
                    responsibility: descriptor.responsibility.to_owned(),
                    required: descriptor.required,
                    category: descriptor.category.to_owned(),
                    order: descriptor.order,
                    module_id,
                    source,
                    component_id: None,
                }
            })
            .collect::<Vec<_>>();

        if let Err(error) = config.modules.validate_hooks() {
            checks.push(AssemblyCheck::error("invalid_hooks", error.to_string()));
        }
        if let Err(error) = config.validate_commands() {
            checks.push(AssemblyCheck::error("invalid_commands", error.to_string()));
        }
        for id in config.available_hooks() {
            if known_catalog_entry(&catalog_entries, "hook", id).is_none() {
                checks.push(AssemblyCheck::error(
                    "hook_not_registered",
                    format!("active hook is not registered: hook/{id}"),
                ));
            }
        }
        check_duplicate_requested_tools(&config, &mut checks);
        let config_files = config_files(config_path);
        if config_files.len() > 1 {
            checks.push(AssemblyCheck::warning(
                "multiple_config_files",
                format!(
                    "config path expands to multiple files: {}",
                    config_files
                        .iter()
                        .map(|path| path.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            ));
        }

        let components = build_components(&config, &active_modules, catalog, &mut slots)?;
        let tools = AssemblyToolsPlan {
            requested: config.available_tools().cloned().collect(),
            mcp_servers: config
                .tools
                .mcp_servers
                .iter()
                .map(|server| server.name.clone())
                .collect(),
            agent_control_surface: config.agent_control.surface.as_str().to_owned(),
        };

        Ok(Self {
            schema_version: ASSEMBLY_PLAN_SCHEMA_VERSION,
            profile: config.profile.name.clone(),
            config_path: config_path.map(Path::to_path_buf),
            config_files,
            cwd,
            permission_mode: config.permissions.mode,
            model,
            slots,
            hooks: config.available_hooks().cloned().collect(),
            components,
            tools,
            checks,
            config,
            authored: None,
            catalog_entries,
            active_modules,
        })
    }

    fn blocking_messages(&self) -> impl Iterator<Item = &str> {
        self.checks
            .iter()
            .filter(|check| check.severity == AssemblyCheckSeverity::Error)
            .map(|check| check.message.as_str())
    }

    pub fn is_valid(&self) -> bool {
        self.blocking_messages().next().is_none()
    }

    pub fn ensure_valid(&self) -> Result<()> {
        let mut errors = self.blocking_messages();
        let Some(first) = errors.next() else {
            return Ok(());
        };
        let mut message = format!("assembly plan is invalid: {first}");
        for error in errors {
            message.push_str("; ");
            message.push_str(error);
        }
        bail!(message)
    }

    pub fn config(&self) -> &AppConfig {
        &self.config
    }

    pub(crate) fn authored_config(&self) -> &Arc<AppConfig> {
        self.authored.as_ref().unwrap_or(&self.config)
    }

    pub(in crate::core) fn bind_authored_config(&mut self, source: &Arc<AppConfig>) {
        self.authored = (!Arc::ptr_eq(source, &self.config)).then(|| Arc::clone(source));
    }

    pub(crate) fn shared_config(&self) -> Arc<AppConfig> {
        self.config.clone()
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub fn catalog_entries(&self) -> &[ModuleCatalogEntrySummary] {
        &self.catalog_entries
    }

    pub(crate) fn has_catalog_module(&self, slot: &str, id: &str) -> bool {
        known_catalog_entry(&self.catalog_entries, slot, id).is_some()
    }

    pub fn active_modules(&self) -> &BTreeMap<String, String> {
        &self.active_modules
    }

    pub fn module_id(&self, kind: ModuleKind) -> Option<&str> {
        self.active_modules.get(kind.as_str()).map(String::as_str)
    }

    pub fn model_config(&self) -> Result<crate::core::ModelConfig> {
        self.config.active_model_config()
    }
}

/// План и созданные из него runtime-объекты. Bundle не позволяет атомарной
/// reload-операции случайно принять registry от другого config-а.
pub struct PreparedAssembly {
    plan: AssemblyPlan,
    registry: RuntimeRegistry,
}

impl PreparedAssembly {
    pub fn from_config(
        config: AppConfig,
        cwd: PathBuf,
        config_path: Option<&Path>,
    ) -> Result<Self> {
        Self::from_catalog_with_storage(config.into(), cwd, config_path, None, None)
    }

    pub fn from_catalog(
        config: AppConfig,
        cwd: PathBuf,
        config_path: Option<&Path>,
        catalog: ModuleCatalog,
    ) -> Result<Self> {
        Self::from_catalog_with_storage(config.into(), cwd, config_path, Some(catalog), None)
    }

    pub(crate) fn from_catalog_with_storage(
        config: Arc<AppConfig>,
        cwd: PathBuf,
        config_path: Option<&Path>,
        catalog: Option<ModuleCatalog>,
        storage: Option<super::StorageService>,
    ) -> Result<Self> {
        let catalog = match catalog {
            Some(catalog) => catalog,
            None => ModuleCatalog::from_config(&config)?,
        };
        let plan = AssemblyPlan::resolve_shared(config, config_path, cwd, &catalog)?;
        let registry = RuntimeRegistry::from_plan(&plan, catalog, storage)?;
        Ok(Self { plan, registry })
    }

    /// Keep the editor source with this exact generation, never with a
    /// subsequent read of the app server's mutable settings.
    pub(crate) fn with_authored_config(mut self, source: &Arc<AppConfig>) -> Self {
        self.plan.bind_authored_config(source);
        self
    }

    pub fn plan(&self) -> &AssemblyPlan {
        &self.plan
    }

    // Pair the effective plan with its own registry. Mode can be a session override.
    pub(crate) fn session_config_snapshot(
        &self,
        mode: crate::domain::PermissionMode,
        approval_available: bool,
    ) -> super::SessionConfigSnapshot {
        super::SessionConfigSnapshot::from_runtime_config(
            self.plan.config(),
            &self.registry,
            mode,
            approval_available,
        )
    }

    pub fn registry(&self) -> &RuntimeRegistry {
        &self.registry
    }

    #[cfg(test)]
    pub(crate) fn registry_mut(&mut self) -> &mut RuntimeRegistry {
        &mut self.registry
    }

    pub fn into_parts(self) -> (AssemblyPlan, RuntimeRegistry) {
        (self.plan, self.registry)
    }
}

fn known_catalog_entry<'a>(
    entries: &'a [ModuleCatalogEntrySummary],
    slot: &str,
    module_id: &str,
) -> Option<&'a ModuleCatalogEntrySummary> {
    // ModuleCatalog::entry_summaries sorts by (slot, id).
    let key = (slot, module_id);
    let index = entries
        .partition_point(|entry| (entry.slot.as_str(), entry.id.as_str()) <= key)
        .checked_sub(1)?;
    let entry = entries.get(index)?;
    ((entry.slot.as_str(), entry.id.as_str()) == key).then_some(entry)
}

impl AssemblyExportUse {
    /// Profile selections outside the ordinary module and provider slots.
    /// An explicit chain overrides OrderedMany even when this ID is absent.
    pub(crate) fn explicit(config: &AppConfig, slot: &str, id: &str) -> Option<Self> {
        let included = match slot {
            "hook" => config.modules.hooks.iter().any(|name| name == id),
            DOMAIN_OBSERVER_SLOT => config.uses_operation_export(slot, id),
            AGENT_COORDINATION_SLOT if config.agent_control.coordinator.as_deref() == Some(id) => {
                return Some(Self::Selected);
            }
            _ if config.uses_operation_export(slot, id) => return Some(Self::Selected),
            _ => return None,
        };
        Some(if included {
            Self::Included
        } else {
            Self::Available
        })
    }
}

fn build_components(
    config: &AppConfig,
    active_modules: &BTreeMap<String, String>,
    catalog: &ModuleCatalog,
    slots: &mut [AssemblySlotPlan],
) -> Result<Vec<AssemblyComponentPlan>> {
    config
        .components
        .iter()
        .filter(|(id, _)| config.component_enabled(id))
        .map(|(component_id, component)| {
            // Catalog launchers retain BTreeMap component order. A caller
            // may supply a different catalog for a declaration-only plan.
            let binding = catalog
                .components
                .binary_search_by(|launcher| launcher.component_id().cmp(component_id))
                .ok()
                .and_then(|index| catalog.components[index].binding_for(component))
                .or_else(|| catalog.unary.binding_for(component_id, component));
            let mut project = |slot: &str, module_id: &str, authority: ProcessContractAuthority| {
                let use_state = if active_modules
                    .get(slot)
                    .is_some_and(|selected| selected == module_id)
                {
                    // Match the slot owner view: the last configured export wins.
                    if let Some(plan) = slots.iter_mut().find(|plan| plan.id == authority.slot) {
                        plan.component_id
                            .get_or_insert_default()
                            .clone_from(component_id);
                    }
                    AssemblyExportUse::Selected
                } else if let Some(state) = AssemblyExportUse::explicit(config, slot, module_id) {
                    state
                } else if authority.composition
                    == crate::contracts::ProcessModuleComposition::OrderedMany
                {
                    AssemblyExportUse::Included
                } else {
                    AssemblyExportUse::Available
                };
                AssemblyExportPlan {
                    slot: slot.to_owned(),
                    module_id: module_id.to_owned(),
                    contract_version: authority.contract_version.to_owned(),
                    composition: authority.composition,
                    use_state,
                    module_methods: authority
                        .module_methods
                        .iter()
                        .map(|method| (*method).to_owned())
                        .collect(),
                    host_methods: authority
                        .host_methods
                        .iter()
                        .map(|method| (*method).to_owned())
                        .collect(),
                }
            };
            let exports = if let Some(binding) = binding {
                let mut exports: Vec<_> = binding
                    .admitted_exports()
                    .map(|(export, authority)| project(&export.slot, &export.module_id, authority))
                    .collect();
                // Caller-supplied bindings need not preserve the source
                // config's (slot, module ID) order.
                if !exports.is_sorted_by(|left, right| {
                    (&left.slot, &left.module_id) <= (&right.slot, &right.module_id)
                }) {
                    exports.sort_unstable_by(|left, right| {
                        (&left.slot, &left.module_id).cmp(&(&right.slot, &right.module_id))
                    });
                }
                exports
            } else {
                component
                    .exports()
                    .map(|(slot, module_id, _)| {
                        let authority = standard_export_authority(component_id, slot, module_id)?;
                        Ok(project(slot, module_id, authority))
                    })
                    .collect::<Result<Vec<_>>>()?
            };
            Ok(AssemblyComponentPlan {
                id: component_id.clone(),
                command: component.command().to_owned(),
                exports,
            })
        })
        .collect()
}

fn check_duplicate_requested_tools(config: &AppConfig, checks: &mut Vec<AssemblyCheck>) {
    let mut seen = BTreeSet::new();
    for name in &config.tools.enabled {
        if !seen.insert(name) {
            checks.push(AssemblyCheck::error(
                "duplicate_tool",
                format!("tools.enabled contains duplicate tool '{name}'"),
            ));
        }
    }
}

pub(crate) fn catalog_module_source(entry: &ModuleCatalogEntrySummary) -> AssemblyModuleSource {
    if entry
        .manifest
        .capabilities
        .iter()
        .any(|capability| capability == "process")
    {
        AssemblyModuleSource::Process
    } else if entry
        .manifest
        .capabilities
        .iter()
        .any(|capability| capability == "config_defined")
    {
        AssemblyModuleSource::Config
    } else {
        AssemblyModuleSource::Builtin
    }
}

#[cfg(test)]
mod tests;
