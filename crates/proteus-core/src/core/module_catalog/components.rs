use std::collections::BTreeSet;

use anyhow::{Result, bail};
use proteus_contracts::contracts::{
    agent_coordination::SLOT as AGENT_COORDINATION_SLOT, domain_observer::DOMAIN_OBSERVER_SLOT,
};
use proteus_contracts::standard_process_authority::current_process_contract_authority;
use proteus_module_protocol::{ProcessComponentBinding, ProcessExportBinding};

use crate::{
    core::{AppConfig, core_slots::core_slot_descriptor_by_id},
    domain::{ModuleKind, ModuleManifest},
    process_adapters::{ProcessComponentLauncher, ProcessExportConfig},
};

use super::{ModuleCatalog, ModuleSource};

impl ModuleCatalog {
    pub(super) fn from_components(
        config: &AppConfig,
        families: &[&'static proteus_module_protocol::UnaryProcessContract],
    ) -> Result<Self> {
        // Validate every exact export identity before constructing a fresh catalog.
        validate_component_shapes(config)?;
        config.validate_disabled_components()?;
        let authorities = crate::core::unary::authorities(config, families)?;
        let mut catalog = Self {
            model_timeout_ms: config.runtime.model_timeout_ms,
            ..Self::new()
        };

        for (component_id, component) in &config.components {
            if !config.component_enabled(component_id) {
                catalog.disabled_context_providers.extend(
                    component
                        .exports()
                        .filter(|(slot, _, _)| *slot == "context_provider")
                        .map(|(_, id, _)| id.to_owned()),
                );
            }
        }
        for (component_id, component) in config.enabled_components() {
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
                let launcher = ProcessComponentLauncher::new(component.into_owned(), binding)?;
                catalog
                    .unary
                    .insert(unary_slot, launcher.export(unary_slot, &module_id)?);
                continue;
            }
            // The binding is nonempty and preflight required each standalone
            // role to own its process, so its first slot identifies that role.
            let timeout_cap = match binding.exports()[0].slot.as_str() {
                DOMAIN_OBSERVER_SLOT => Some(crate::domain_observers::OBSERVER_CALL_MS),
                AGENT_COORDINATION_SLOT => {
                    Some(crate::core::agent_control::coordination::COORDINATOR_TIMEOUT_MS)
                }
                _ => None,
            };
            let mut launch = component.into_owned();
            if let Some(limit) = timeout_cap {
                launch = launch.with_handshake_timeout_cap(limit);
            }
            let launcher = ProcessComponentLauncher::new(launch, binding)?;
            for (export, description) in launcher.bound_exports() {
                catalog.register_process_export(export, description)?;
            }
            // Standalone listeners have their own lifetime and must not be
            // started by chat component and settings discovery.
            if timeout_cap.is_none() {
                catalog.components.push(launcher);
            }
        }
        Ok(catalog)
    }

    fn register_process_export(
        &mut self,
        export: ProcessExportConfig,
        description: Option<&str>,
    ) -> Result<()> {
        match export.slot() {
            "tool" => self.process_tools.push(export),
            "context_provider" => self.process_context_providers.push(export),
            DOMAIN_OBSERVER_SLOT => {
                self.domain_observers
                    .insert(export.module_id().to_owned(), export);
            }
            AGENT_COORDINATION_SLOT => {
                self.agent_coordinators
                    .insert(export.module_id().to_owned(), export);
            }
            slot => {
                let Some(descriptor) = core_slot_descriptor_by_id(slot) else {
                    bail!(
                        "component export {slot}/{} targets an unsupported component slot",
                        export.module_id()
                    );
                };
                self.insert_entry(
                    process_manifest(&export, descriptor.kind, description),
                    ModuleSource::Process(export),
                );
            }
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

fn process_manifest(
    export: &ProcessExportConfig,
    kind: ModuleKind,
    description: Option<&str>,
) -> ModuleManifest {
    let mut manifest = ModuleManifest::process(
        export.module_id(),
        kind,
        &export.binding().contract_version,
        &["process", "component", "stdio", "newline_json"],
    );
    manifest.description = Some(description.map(str::to_owned).unwrap_or_else(|| {
        format!(
            "Process component {} export {}/{}.",
            export.component_id(),
            export.slot(),
            export.module_id(),
        )
    }));
    manifest
}
