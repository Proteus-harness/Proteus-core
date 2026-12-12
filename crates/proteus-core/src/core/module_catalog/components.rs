use std::{collections::BTreeSet, sync::Arc};

use anyhow::{Result, bail};
use proteus_contracts::contracts::{
    agent_coordination::SLOT as AGENT_COORDINATION_SLOT, domain_observer::DOMAIN_OBSERVER_SLOT,
};
use proteus_contracts::standard_process_authority::current_process_contract_authority;
use proteus_module_protocol::{ProcessComponentBinding, ProcessExportBinding};

use crate::{
    core::AppConfig,
    domain::{ModuleKind, ModuleManifest, SlotId, slot},
    process_adapters::{
        ProcessApprovalPolicy, ProcessComponentLauncher, ProcessContextBuilder,
        ProcessExportConfig, ProcessModel, ProcessWorkflowAdapter,
    },
};

use super::{ModuleCatalog, ModuleFactory};

impl ModuleCatalog {
    pub(super) fn register_process_components(
        &mut self,
        config: &AppConfig,
        families: &[&'static proteus_module_protocol::UnaryProcessContract],
    ) -> Result<()> {
        validate_component_shapes(config)?;
        let authorities = crate::core::unary::authorities(config, families)?;

        for (component_id, component) in &config.components {
            let mut bindings = Vec::new();
            for (slot_name, module_id, _) in component.exports() {
                let authority = authorities.iter().find(|entry| entry.slot == slot_name).ok_or_else(|| {
                    anyhow::anyhow!(
                        "component {component_id:?} export {slot_name}/{module_id} targets an unsupported component slot"
                    )
                })?;
                bindings.push(ProcessExportBinding::new(
                    slot_name,
                    module_id,
                    authority.contract_version,
                    config.process_export_config(slot_name, module_id)?,
                )?);
            }

            let binding = ProcessComponentBinding::new(component_id, bindings, &authorities)?;
            let unary_slot = binding.admitted_exports().find_map(|(_, authority)| {
                current_process_contract_authority(authority.slot)
                    .is_none()
                    .then_some(authority.slot)
            });
            if let Some(unary_slot) = unary_slot {
                let [export] = binding.exports() else {
                    bail!("unary family {unary_slot} requires a dedicated single export");
                };
                let module_id = export.module_id.clone();
                let launcher = ProcessComponentLauncher::new(component.clone(), binding)?;
                self.unary
                    .insert(unary_slot, launcher.export(unary_slot, &module_id)?);
                continue;
            }
            let observer = component
                .exports()
                .all(|(slot, _, _)| slot == DOMAIN_OBSERVER_SLOT);
            let coordinator = component
                .exports()
                .all(|(slot, _, _)| slot == AGENT_COORDINATION_SLOT);
            let launch = if observer {
                component
                    .clone()
                    .with_handshake_timeout_cap(crate::domain_observers::OBSERVER_CALL_MS)
            } else if coordinator {
                component.clone().with_handshake_timeout_cap(
                    crate::core::agent_control::coordination::COORDINATOR_TIMEOUT_MS,
                )
            } else {
                component.clone()
            };
            let launcher = ProcessComponentLauncher::new(launch, binding)?;
            for (slot_name, module_id, launch) in component.exports() {
                let export = launcher.export(slot_name, module_id)?;
                let description = component
                    .export_description(launch)
                    .map(str::to_owned)
                    .or_else(|| {
                        Some(format!(
                            "Process component {component_id} export {slot_name}/{module_id}."
                        ))
                    });
                self.register_process_export(export, description, config.runtime.model_timeout_ms)?;
            }
            // Standalone listeners have their own lifetime and must not be
            // started by chat component and settings discovery.
            if !observer && !coordinator {
                self.components.push(launcher);
            }
        }
        Ok(())
    }

    fn register_process_export(
        &mut self,
        export: ProcessExportConfig,
        description: Option<String>,
        model_timeout_ms: u64,
    ) -> Result<()> {
        let slot_name = export.slot().to_owned();
        let module_id = export.module_id().to_owned();
        match slot_name.as_str() {
            "model" => {
                ensure_process_id_is_free(self, slot::MODEL, &module_id)?;
                self.model_exports.insert(module_id.clone(), export.clone());
                self.insert_entry(
                    &module_id,
                    process_manifest(&export, ModuleKind::Model, description),
                    ModuleFactory::Model(Box::new(move |ctx| {
                        Ok(Arc::new(ProcessModel::new(
                            export.clone(),
                            ctx.cwd,
                            ctx.config.stream,
                            model_timeout_ms,
                            ctx.config.model_ref(),
                        )?))
                    })),
                );
            }
            "hook" => {
                ensure_process_id_is_free(self, slot::HOOK, &module_id)?;
                self.insert_entry(
                    &module_id,
                    process_manifest(&export, ModuleKind::Hook, description),
                    ModuleFactory::Hook(Box::new(move |ctx| {
                        Ok(Arc::new(crate::process_adapters::ProcessHookAdapter::new(
                            export.clone(),
                            ctx.cwd,
                            ctx.config.runtime.workflow_timeout_ms,
                        )?))
                    })),
                );
            }
            "tool" => self.process_tools.push(export),
            "context_provider" => self.process_context_providers.push(export),
            DOMAIN_OBSERVER_SLOT => {
                self.domain_observers.insert(module_id, export);
            }
            AGENT_COORDINATION_SLOT => {
                self.agent_coordinators.insert(module_id, export);
            }
            "context" => {
                ensure_process_id_is_free(self, slot::CONTEXT, &module_id)?;
                self.insert_entry(
                    &module_id,
                    process_manifest(&export, ModuleKind::Context, description),
                    ModuleFactory::Context(Box::new(move |ctx| {
                        Ok(Arc::new(ProcessContextBuilder::new(
                            export.clone(),
                            ctx.cwd,
                            ctx.context_providers.to_vec(),
                        )?))
                    })),
                );
            }
            "policy" => {
                ensure_process_id_is_free(self, slot::POLICY, &module_id)?;
                self.insert_entry(
                    &module_id,
                    process_manifest(&export, ModuleKind::Policy, description),
                    ModuleFactory::Policy(Box::new(move |ctx| {
                        Ok(Arc::new(ProcessApprovalPolicy::new(
                            export.clone(),
                            ctx.cwd,
                        )?))
                    })),
                );
            }
            "session_storage" => {
                ensure_process_id_is_free(self, slot::SESSION_STORAGE, &module_id)?;
                self.insert_entry(
                    &module_id,
                    process_manifest(&export, ModuleKind::SessionStorage, description),
                    ModuleFactory::SessionStorage(Box::new(move |ctx| {
                        Ok(Arc::new(
                            crate::process_adapters::ProcessSessionStorage::new(
                                export.clone(),
                                ctx.cwd,
                            )?,
                        ))
                    })),
                );
            }
            "workflow" => {
                ensure_process_id_is_free(self, slot::WORKFLOW, &module_id)?;
                self.insert_entry(
                    &module_id,
                    process_manifest(&export, ModuleKind::Workflow, description),
                    ModuleFactory::Workflow(Box::new(move |ctx| {
                        Ok(Arc::new(ProcessWorkflowAdapter::new(
                            export.clone(),
                            ctx.cwd,
                            ctx.config.runtime.workflow_timeout_ms,
                        )?))
                    })),
                );
            }
            unsupported => bail!(
                "component export {unsupported}/{module_id} targets an unsupported component slot"
            ),
        }
        Ok(())
    }
}

fn validate_component_shapes(config: &AppConfig) -> Result<()> {
    let mut exports = BTreeSet::new();
    for (component_id, component) in &config.components {
        component.validate_for(component_id, &format!("components.{component_id}"))?;
        for dedicated in [DOMAIN_OBSERVER_SLOT, AGENT_COORDINATION_SLOT] {
            if component.exports().any(|(slot, _, _)| slot == dedicated)
                && component.exports().any(|(slot, _, _)| slot != dedicated)
            {
                bail!("{dedicated} component {component_id:?} requires its own process");
            }
        }
        for (slot, module_id, _) in component.exports() {
            if !exports.insert((slot, module_id)) {
                bail!("duplicate process component export: {slot}/{module_id}");
            }
        }
    }
    Ok(())
}

fn ensure_process_id_is_free(catalog: &ModuleCatalog, slot: SlotId, id: &str) -> Result<()> {
    if catalog.entries.contains_key(&(slot.clone(), id.to_owned())) {
        bail!("process export {slot}/{id} conflicts with an existing catalog entry");
    }
    Ok(())
}

fn process_manifest(
    export: &ProcessExportConfig,
    kind: ModuleKind,
    description: Option<String>,
) -> ModuleManifest {
    let mut manifest = ModuleManifest::process(
        export.module_id(),
        kind,
        &export.binding().contract_version,
        &["process", "component", "stdio", "newline_json"],
    );
    manifest.description = description;
    manifest
}
