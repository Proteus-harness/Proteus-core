mod behaviors;
mod component_packages;
mod inline_source;
mod model_connections;
mod models;
mod persistence;
mod plugins;
mod switches;
pub(super) use switches::ComponentSwitch;
#[cfg(test)]
mod tests;
mod toml_fields;
mod transaction;
pub(super) use persistence::config_builder_target_path;
#[cfg(test)]
use persistence::persist_config_builder;
use persistence::{persist_config_builder_with_components, validate_module_config_toml};
pub(super) use transaction::path_lock;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, anyhow};
use serde_json::Value;

use crate::{
    core::{
        AppConfig, AssemblyPlan, ModuleCatalogEntrySummary, ModuleSourceTopology, ModulesConfig,
        core_slots::{CoreSlotSelection, core_slot_descriptor_by_id},
        json_child, missing_enabled_tool_messages,
    },
    domain::{ModuleConfigSchema, PermissionMode},
};

use super::{AppServerHandle, prepare_assembly};

pub use proteus_contracts::app_protocol::config_builder::{
    ConfigBuilderModelPreset, ConfigBuilderModelRole, ConfigBuilderModule,
    ConfigBuilderModuleSelection, ConfigBuilderSlot, ConfigBuilderSnapshot, ConfigBuilderTool,
    ConfigBuilderWarning,
};

fn warning(message: String) -> ConfigBuilderWarning {
    ConfigBuilderWarning {
        severity: "warning".into(),
        message,
    }
}

impl AppServerHandle {
    pub async fn config_builder_snapshot(&self) -> ConfigBuilderSnapshot {
        let runtime = self.runtime.snapshot().await;
        let tools = &runtime.registry.tool_inventory;
        let baseline = self.config.read().await.clone();
        // None reuses the initial discovery; a successful empty refresh does not.
        let (refreshed, errors) = if baseline.tools.owners.is_empty() {
            (None, Vec::new())
        } else {
            let config = baseline.clone();
            let cwd = runtime.registry.cwd.clone();
            match tokio::task::spawn_blocking(move || {
                crate::core::ModuleCatalog::from_config(&config)?.discover_tool_specs(&cwd)
            })
            .await
            .map_err(anyhow::Error::from)
            .and_then(|result| result)
            {
                Ok((specs, errors)) => (Some(specs), errors),
                Err(error) => (None, vec![error]),
            }
        };
        let mut snapshot = config_builder_snapshot_from_plan(
            &runtime.assembly_plan,
            &baseline,
            tools,
            &runtime.registry.process_tool_specs,
            refreshed.as_deref(),
        );
        drop(refreshed);
        snapshot.warnings.extend(
            errors
                .into_iter()
                .map(|error| warning(format!("{error:#}"))),
        );
        if let Some(message) = self.profile_error.lock().await.clone() {
            snapshot.warnings.push(ConfigBuilderWarning {
                severity: "error".into(),
                message,
            });
        }
        let descriptions = runtime.registry.config_schemas().await;
        attach_config_schemas(&mut snapshot, descriptions.schemas);
        snapshot
            .warnings
            .extend(descriptions.errors.into_iter().map(warning));
        snapshot
    }

    pub async fn set_config_builder(
        &self,
        modules: BTreeMap<String, String>,
        hooks: Option<Vec<String>>,
        module_config: BTreeMap<String, BTreeMap<String, Value>>,
        tools_enabled: Option<Vec<String>>,
        active_provider: Option<String>,
        permission_mode: Option<PermissionMode>,
    ) -> Result<ConfigBuilderSnapshot> {
        self.set_profile_config(
            proteus_contracts::app_protocol::http::SetConfigBuilderRequest {
                modules,
                hooks,
                module_config,
                tools_enabled,
                model: active_provider.map(Some),
                models: None,
                expected_models: None,
                role_models: None,
                modes: None,
                expected_modes: None,
                permission_mode,
                addon_settings: None,
                component_packages: Vec::new(),
                remove_model_connections: Vec::new(),
            },
        )
        .await
    }

    pub async fn set_profile_config(
        &self,
        request: proteus_contracts::app_protocol::http::SetConfigBuilderRequest,
    ) -> Result<ConfigBuilderSnapshot> {
        let server = self.clone();
        self.save_profile_then(
            request,
            async move { server.config_builder_snapshot().await },
        )
        .await
    }

    // Only the caller knows which response it will return. Poll its projection
    // after the save, under the same path lock as before.
    pub(super) async fn save_profile_then<T: Send + 'static>(
        &self,
        request: proteus_contracts::app_protocol::http::SetConfigBuilderRequest,
        projected: impl Future<Output = T> + Send + 'static,
    ) -> Result<T> {
        let this = self.clone();
        tokio::spawn(async move {
            this.set_config_builder_owned(request, None, projected)
                .await
        })
        .await
        .context("config save task failed")?
    }

    async fn set_config_builder_owned<T>(
        &self,
        request: proteus_contracts::app_protocol::http::SetConfigBuilderRequest,
        switch: Option<ComponentSwitch>,
        projected: impl Future<Output = T>,
    ) -> Result<T> {
        let model_delta = persistence::model_settings_delta(&request);
        let proteus_contracts::app_protocol::http::SetConfigBuilderRequest {
            modules,
            hooks,
            module_config,
            tools_enabled,
            model,
            models,
            expected_models,
            role_models,
            modes,
            expected_modes,
            permission_mode,
            addon_settings,
            component_packages,
            remove_model_connections,
        } = request;
        let config_path = self
            .config_path
            .as_deref()
            .ok_or_else(|| anyhow!("config path is not available; cannot persist config"))?;
        let path_lock = transaction::path_lock(config_path)?;
        let _path_guard = path_lock.lock_owned().await;
        validate_config_builder_modules(&modules, &self.runtime.snapshot().await.assembly_plan)?;

        let mut next_config =
            if tokio::fs::try_exists(crate::core::physical_config_path(config_path)).await? {
                AppConfig::load(Some(config_path)).await?
            } else {
                self.config.read().await.as_ref().clone()
            };
        if let Some(expected) = expected_models {
            anyhow::ensure!(
                models.is_some(),
                "expected_models requires a model catalogue replacement"
            );
            anyhow::ensure!(
                models::presets_match(&next_config, &expected),
                "model catalogue changed; refresh settings before saving"
            );
        }
        let model_edits = models::proposal(&next_config, model, models, role_models)?;
        let mode_edits =
            behaviors::proposal(&next_config, modes.as_ref(), expected_modes.as_ref())?;
        if model_edits.is_some() || mode_edits.is_some() {
            if model_edits
                .as_ref()
                .is_some_and(|edits| matches!(edits.selected, Some(None)))
            {
                anyhow::ensure!(
                    AppConfig::inherited_model_choice_key(config_path)?.is_none(),
                    "cannot remove an inherited model selection from an additive include wrapper"
                );
            }
            next_config =
                AppConfig::load_with_settings_edits(config_path, model_edits.as_ref(), mode_edits)
                    .await?;
        }
        let mut component_ids =
            component_packages::apply(&mut next_config, component_packages, &self.cwd)?;
        if let Some(update) = addon_settings {
            if update
                .addons
                .disabled_skills
                .iter()
                .any(|id| id.trim().is_empty())
            {
                anyhow::bail!("disabled skill id must not be empty");
            }
            let resolved = crate::core::agent_plugins::resolve(&update.addons, &self.cwd);
            if let Some(plugin) = resolved
                .plugins
                .iter()
                .find(|plugin| plugin.error.is_some())
            {
                anyhow::bail!(
                    "invalid Agent Plugin {}: {}",
                    plugin.path.display(),
                    plugin.error.as_ref().unwrap()
                );
            }
            next_config.addons = update.addons;
            next_config.tools.mcp_servers = update.mcp_servers;
        }
        if let Some(hooks) = hooks {
            next_config.modules.hooks =
                switches::replace_visible(hooks, &next_config.modules.hooks, |id| {
                    next_config.hook_available(id)
                });
        }
        for (slot, module_id) in modules {
            set_module_slot(&mut next_config.modules, &slot, module_id)?;
        }
        for (slot, values) in module_config {
            next_config.module_config.insert(slot, values);
        }
        if let Some(tools_enabled) = tools_enabled {
            next_config.tools.enabled =
                switches::replace_visible(tools_enabled, &next_config.tools.enabled, |name| {
                    next_config.tool_available(name)
                });
        }
        if let Some(change) = switch {
            self.apply_switch(&mut next_config, change).await?;
        }
        if let Some(mode) = permission_mode {
            next_config.permissions.mode = mode;
        }
        component_ids.extend(model_connections::remove(
            &mut next_config,
            config_path,
            &remove_model_connections,
        )?);
        next_config.validate_semantics()?;
        let target = config_builder_target_path(Some(config_path))
            .context("config target is not available")?;
        if !crate::core::physical_config_path(&target)
            .extension()
            .is_some_and(|extension| extension == "json")
        {
            validate_module_config_toml(&next_config.module_config)?;
        }

        let next_config = Arc::new(next_config);
        let assembly =
            prepare_assembly(next_config.clone(), &self.cwd, self.config_path.as_deref()).await?;
        self.publish_profile(assembly, permission_mode, || async {
            persist_config_builder_with_components(
                &target,
                &next_config,
                &component_ids,
                model_edits
                    .as_ref()
                    .and_then(|edits| edits.presets.as_ref()),
                model_delta.as_deref(),
            )
            .await
        })
        .await?;

        Ok(projected.await)
    }
}

fn attach_config_schemas(
    snapshot: &mut ConfigBuilderSnapshot,
    schemas: BTreeMap<(String, String), ModuleConfigSchema>,
) {
    let module_schemas = snapshot
        .slots
        .iter_mut()
        .flat_map(|slot| &mut slot.modules)
        .chain(&mut snapshot.hook_modules)
        .chain(&mut snapshot.model_modules)
        .map(|module| (&*module.slot, &*module.id, &mut module.config_schema));
    let plugin_schemas = snapshot
        .plugins
        .iter_mut()
        .flat_map(|plugin| &mut plugin.exports)
        .map(|export| (&*export.slot, &*export.id, &mut export.config_schema));
    // Preserve the discovery map's key ordering. Response rows can repeat a
    // key, so only its last reader takes ownership of the schema.
    let mut sources = schemas
        .into_iter()
        .map(|(key, schema)| (key, schema, None))
        .collect::<Vec<_>>();
    for (slot, id, target) in module_schemas.chain(plugin_schemas) {
        let Ok(index) = sources.binary_search_by(|((source_slot, source_id), _, _)| {
            (source_slot.as_str(), source_id.as_str()).cmp(&(slot, id))
        }) else {
            *target = None;
            continue;
        };
        let (_, schema, last) = &mut sources[index];
        if let Some(previous) = last.replace(target) {
            *previous = Some(schema.clone());
        }
    }
    for (_, schema, target) in sources {
        if let Some(target) = target {
            *target = Some(schema);
        }
    }
}

fn config_builder_snapshot_from_plan(
    plan: &AssemblyPlan,
    config: &AppConfig,
    inventory: &[(crate::contracts::ToolSource, crate::core::ToolListing)],
    initial_specs: &[(crate::contracts::ToolSource, crate::core::ToolListing)],
    refreshed_specs: Option<&[(crate::contracts::ToolSource, crate::core::ToolListing)]>,
) -> ConfigBuilderSnapshot {
    let target_path = config_builder_target_path(plan.config_path.as_deref());
    let config_path = plan
        .config_path
        .as_deref()
        .map(|path| path.display().to_string());
    let mut slots = plan
        .slots
        .iter()
        .filter(|slot| is_config_builder_module_slot(&slot.id))
        .map(|slot| ConfigBuilderSlot {
            id: slot.id.clone(),
            title: slot.title.clone(),
            responsibility: slot.responsibility.clone(),
            active_module: slot.module_id.clone(),
            required: slot.required,
            category: slot.category.clone(),
            order: slot.order,
            modules: config_builder_modules(plan, &slot.id, |id| {
                slot.module_id.as_deref() == Some(id)
            }),
        })
        .collect::<Vec<_>>();
    slots.sort_by(|left, right| {
        left.order
            .cmp(&right.order)
            .then_with(|| left.id.cmp(&right.id))
    });
    let tools_enabled = config.available_tools().cloned().collect::<Vec<_>>();
    let (tools, tool_warnings) =
        plugins::builder_tools(inventory, initial_specs, refreshed_specs, &tools_enabled);
    let active_model_provider = config
        .active_provider
        .as_ref()
        .and_then(|alias| config.providers.get(alias))
        .map(|preset| preset.provider.as_str());
    let plugins = plugins::builder_plugins(config, &tools, active_model_provider);
    ConfigBuilderSnapshot {
        addon_settings: super::addons::settings(config),
        config_path,
        writable: target_path.is_some(),
        target_path: target_path.map(|path| path.display().to_string()),
        model: models::source_choice(config).map(str::to_owned),
        model_writable: models::choice_writable(config),
        models: models::presets(config),
        models_writable: config.model_source.catalogue_writable,
        modes: config.modes.clone(),
        modes_writable: config.behavior_source.writable,
        model_roles: models::roles(config),
        model_modules: config_builder_modules(plan, "model", |id| {
            active_model_provider == Some(id)
        }),
        permission_mode: permission_mode_str(config.permissions.mode),
        permission_modes: PermissionMode::SELECTABLE
            .iter()
            .map(|mode| mode.as_str().to_owned())
            .collect(),
        active_modules: config
            .modules
            .iter()
            .map(|(kind, id)| ConfigBuilderModuleSelection {
                slot: kind.as_str().to_owned(),
                id: id.to_owned(),
            })
            .collect(),
        hooks: config.available_hooks().cloned().collect(),
        hook_modules: config_builder_modules(plan, "hook", |id| {
            config.modules.hooks.iter().any(|hook| hook == id)
        }),
        module_config: config.module_config.clone(),
        tools_enabled,
        tools,
        plugins,
        warnings: plan
            .checks
            .iter()
            .map(|check| ConfigBuilderWarning {
                severity: check.severity.as_str().to_owned(),
                message: check.message.clone(),
            })
            .chain(
                missing_enabled_tool_messages(
                    plan.config(),
                    inventory
                        .iter()
                        .chain(initial_specs)
                        .map(|(_, tool)| tool.name.as_str()),
                )
                .map(warning),
            )
            .chain(tool_warnings)
            .collect(),
        slots,
    }
}

fn config_builder_modules(
    plan: &AssemblyPlan,
    slot: &str,
    active: impl Fn(&str) -> bool,
) -> Vec<ConfigBuilderModule> {
    // The assembly plan retains the catalog in (slot, id) order.
    let entries = plan.catalog_entries();
    let start = entries.partition_point(|entry| entry.slot.as_str() < slot);
    let slot_entries = &entries[start..];
    let end = slot_entries.partition_point(|entry| entry.slot == slot);
    let mut modules = slot_entries[..end]
        .iter()
        .map(|entry| config_builder_module(entry, active(&entry.id)))
        .collect::<Vec<_>>();
    if let Some(id) = plan.active_modules().get(slot)
        && let Err(index) = modules.binary_search_by(|module| module.id.cmp(id))
    {
        modules.insert(
            index,
            ConfigBuilderModule {
                id: id.clone(),
                slot: slot.into(),
                active: active(id),
                source: ModuleSourceTopology::Unknown.kind().to_owned(),
                version: String::new(),
                api_version: String::new(),
                capabilities: Vec::new(),
                description: None,
                config_schema: None,
            },
        );
    }
    modules
}

fn config_builder_module(entry: &ModuleCatalogEntrySummary, active: bool) -> ConfigBuilderModule {
    ConfigBuilderModule {
        config_schema: None,
        id: entry.id.clone(),
        slot: entry.slot.clone(),
        active,
        source: entry.topology_source().kind().to_owned(),
        version: entry.manifest.version.clone(),
        api_version: entry.manifest.api_version.clone(),
        capabilities: entry.manifest.capabilities.clone(),
        description: entry.manifest.description.clone(),
    }
}

fn is_config_builder_module_slot(slot: &str) -> bool {
    core_slot_descriptor_by_id(slot)
        .is_some_and(|descriptor| descriptor.selection == CoreSlotSelection::ModulesConfig)
}

/// Каноническое имя для `POST /mode` и `[permissions] mode`.
fn permission_mode_str(mode: PermissionMode) -> String {
    mode.as_str().to_owned()
}

fn validate_config_builder_modules(
    modules: &BTreeMap<String, String>,
    plan: &AssemblyPlan,
) -> Result<()> {
    for (slot, module_id) in modules {
        if !is_config_builder_module_slot(slot) {
            anyhow::bail!("unsupported config builder slot: {slot}");
        }
        if !plan.has_catalog_module(slot, module_id) {
            anyhow::bail!("module is not registered for slot {slot}: {module_id}");
        }
    }
    Ok(())
}

pub(super) fn set_module_slot(
    modules: &mut ModulesConfig,
    slot: &str,
    module_id: String,
) -> Result<()> {
    if !modules.set_by_slot_id(slot, module_id) {
        anyhow::bail!("unsupported config builder slot: {slot}");
    }
    Ok(())
}

#[cfg(test)]
mod hook_tests {
    use super::*;

    #[tokio::test]
    async fn builder_save_preserves_hook_order_when_editing_other_selections() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut config = crate::test_model::config();
        config.modules.hooks = vec!["second".into(), "first".into()];
        config.modules.context = Some("simple".into());
        persist_config_builder(&path, &config).await.unwrap();
        config.modules.context = Some("repo_aware".into());
        persist_config_builder(&path, &config).await.unwrap();
        let saved: toml::Value =
            toml::from_str(&tokio::fs::read_to_string(&path).await.unwrap()).unwrap();
        assert_eq!(
            saved["modules"]["hooks"]
                .as_array()
                .unwrap()
                .iter()
                .map(|id| id.as_str().unwrap())
                .collect::<Vec<_>>(),
            ["second", "first"]
        );
        assert_eq!(saved["modules"]["context"].as_str(), Some("repo_aware"));
        config.modules.hooks.clear();
        persist_config_builder(&path, &config).await.unwrap();
        let saved: toml::Value =
            toml::from_str(&tokio::fs::read_to_string(&path).await.unwrap()).unwrap();
        assert!(saved["modules"]["hooks"].as_array().unwrap().is_empty());
    }
}
