//! Source-independent profile rules shared by loading and edited configs.
use anyhow::{Result, bail, ensure};
use proteus_contracts::contracts::domain_observer::ObservationDeclaration;
use proteus_module_protocol::{ProcessContractAuthority, UnaryProcessContract};
use std::collections::BTreeMap;

use crate::core::core_slots::{CoreSlotSelection, core_slot_descriptor_by_id};

use super::AppConfig;

impl AppConfig {
    /// Validate typed profile semantics without rereading sources or resolving
    /// instructions. Loaded file instructions already carry both file and text;
    /// their source-shape checks belong to the loader, not this shared pass.
    pub(crate) fn validate_semantics(&self) -> Result<()> {
        self.validate_with_unary_families(&[])
    }

    pub(crate) fn validate_with_unary_families(
        &self,
        families: &[&'static UnaryProcessContract],
    ) -> Result<()> {
        self.validate_domains(families, &[])
    }

    pub(super) fn validate_domains(
        &self,
        families: &[&'static UnaryProcessContract],
        points: &[ObservationDeclaration],
    ) -> Result<()> {
        self.selected_model_config()?;
        let authorities = crate::core::unary::authorities(self, families)?;
        self.validate_module_config_slots(&authorities)?;
        if let Some(settings) = &self.app_server.standalone_operations {
            ensure!(
                !settings.root.as_os_str().is_empty(),
                "standalone operation root is empty"
            );
            if let Some(id) = settings.aggregate.component() {
                self.require_unary_export(crate::standalone_operations::AGGREGATE_SLOT, id)?;
            }
        }
        self.modules.validate_hooks()?;
        self.validate_observers(points)?;
        if let Some(id) = &self.agent_control.coordinator
            && !self.components.values().any(|component| {
                component.exports().any(|(slot, export, _)| {
                    slot == proteus_contracts::contracts::agent_coordination::SLOT && export == id
                })
            })
        {
            bail!("unknown agent coordination export {id:?}");
        }
        self.validate_commands()?;
        self.validate_behavior_modes()?;
        Ok(())
    }

    pub(crate) fn validate_observers(
        &self,
        additional: &[ObservationDeclaration],
    ) -> Result<BTreeMap<String, ObservationDeclaration>> {
        use std::collections::BTreeSet;

        use anyhow::ensure;
        use proteus_contracts::contracts::domain_observer::DOMAIN_OBSERVER_SLOT;

        let mut declarations = BTreeMap::new();
        let selection = self.app_server.standalone_operations.as_ref();
        if additional.is_empty() && selection.is_none_or(|o| o.observers.is_empty()) {
            return Ok(declarations);
        }
        let valid_name = |s: &str| {
            (1..=64).contains(&s.len())
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        };
        for declaration in
            crate::standalone_operations::observations().chain(additional.iter().cloned())
        {
            let point = declaration.point();
            ensure!(
                valid_name(&point.owner) && valid_name(&point.name) && point.version != 0,
                "invalid observer point declaration: {point:?}"
            );
            let key = point.selection_key();
            ensure!(
                declarations.insert(key.clone(), declaration).is_none(),
                "duplicate observer point declaration: {key:?}"
            );
        }
        let Some(operations) = selection else {
            return Ok(declarations);
        };
        ensure!(
            operations.observers.len() <= 16,
            "at most 16 observer points may be configured"
        );
        let supported = self
            .components
            .values()
            .flat_map(|component| component.exports())
            .filter_map(|(slot, id, _)| (slot == DOMAIN_OBSERVER_SLOT).then_some(id))
            .collect::<BTreeSet<_>>();
        for (point, listeners) in &operations.observers {
            ensure!(
                declarations.contains_key(point),
                "unknown observer point: {point:?}"
            );
            ensure!(
                (1..=8).contains(&listeners.len()),
                "observer point {point:?} requires 1–8 listeners"
            );
            let mut seen = BTreeSet::new();
            for id in listeners {
                ensure!(
                    supported.contains(id.as_str()),
                    "observer point {point:?} has unknown export {id:?}"
                );
                ensure!(
                    seen.insert(id),
                    "observer point {point:?} repeats export {id:?}"
                );
            }
        }
        Ok(declarations)
    }

    fn require_unary_export(&self, slot: &str, id: &str) -> Result<()> {
        ensure!(
            !id.trim().is_empty()
                && self
                    .components
                    .values()
                    .any(|component| component.export(slot, id).is_some()),
            "unknown unary export {slot}/{id}"
        );
        Ok(())
    }

    fn validate_module_config_slots(&self, authorities: &[ProcessContractAuthority]) -> Result<()> {
        for slot in self.module_config.keys() {
            if matches!(
                slot.as_str(),
                "tool"
                    | "context_provider"
                    | "model"
                    | "hook"
                    | proteus_contracts::contracts::agent_coordination::SLOT
                    | proteus_contracts::contracts::domain_observer::DOMAIN_OBSERVER_SLOT
            ) {
                continue;
            }
            if proteus_contracts::standard_process_authority::current_process_contract_authority(
                slot,
            )
            .is_none()
                && authorities.iter().any(|entry| entry.slot == slot)
            {
                for id in self.module_config[slot].keys() {
                    self.require_unary_export(slot, id)?;
                }
                continue;
            }
            match core_slot_descriptor_by_id(slot) {
                Some(descriptor) if descriptor.selection == CoreSlotSelection::ModulesConfig => {}
                Some(_) => bail!("module_config is not supported for slot {slot:?}"),
                None => bail!("unknown module_config slot {slot:?}"),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn observers_must_select_a_known_domain_point_and_exports() {
        let mut config = serde_json::to_value(AppConfig::default()).unwrap();
        config["components"]["audit"] = json!({
            "command": "observer-test-worker",
            "exports": {"domain_observer": {"audit": {}}},
        });
        config["app_server"]["standalone_operations"] = json!({
            "root": "operations",
            "observers": {"aggregate/completed/v2": ["audit"]},
        });
        let check = |value: &serde_json::Value| {
            serde_json::from_value::<AppConfig>(value.clone())
                .unwrap()
                .validate_observers(&[])
        };
        assert!(
            check(&config)
                .unwrap_err()
                .to_string()
                .contains("unknown observer point")
        );

        let operations = &mut config["app_server"]["standalone_operations"];
        operations["observers"] = json!({"aggregate/completed/v1": ["absent"]});
        assert!(
            check(&config)
                .unwrap_err()
                .to_string()
                .contains("unknown export")
        );

        config["app_server"]["standalone_operations"]["observers"] =
            json!({"aggregate/completed/v1": ["audit", "audit"]});
        assert!(
            check(&config)
                .unwrap_err()
                .to_string()
                .contains("repeats export")
        );

        config["app_server"]["standalone_operations"]["observers"] =
            json!({"aggregate/completed/v1": ["audit"]});
        check(&config).unwrap();
    }
}
