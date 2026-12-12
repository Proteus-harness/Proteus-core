use anyhow::{Result, bail};
use std::collections::BTreeSet;

use proteus_kernel_contracts::process_module::ProcessComponentExportRef;
#[cfg(feature = "host")]
use proteus_kernel_contracts::process_module::{
    ProcessComponentExportInitialize, ProcessComponentInitialize,
};
use serde_json::Value;

use crate::ProcessContractAuthority;
use proteus_kernel_contracts::process_module::{
    PROCESS_COMPONENT_INITIALIZE_METHOD, PROCESS_MODULE_ACTIVITY_METHOD,
    PROCESS_MODULE_CANCEL_METHOD, PROCESS_MODULE_PROGRESS_METHOD,
};

/// Explicit binding одного module export внутри process component.
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessExportBinding {
    pub slot: String,
    pub module_id: String,
    pub contract_version: String,
    pub module_config: Value,
}

impl ProcessExportBinding {
    pub fn new(
        slot: impl Into<String>,
        module_id: impl Into<String>,
        contract_version: impl Into<String>,
        module_config: Value,
    ) -> Result<Self> {
        let binding = Self {
            slot: slot.into(),
            module_id: module_id.into(),
            contract_version: contract_version.into(),
            module_config,
        };
        binding.validate()?;
        Ok(binding)
    }

    #[cfg(feature = "host")]
    pub(crate) fn initialize(
        &self,
        authority: ProcessContractAuthority,
    ) -> ProcessComponentExportInitialize {
        ProcessComponentExportInitialize::new(
            self.slot.clone(),
            self.module_id.clone(),
            self.contract_version.clone(),
            authority.composition,
            self.module_config.clone(),
            authority.host_features.iter().copied(),
        )
    }

    pub fn export_ref(&self) -> ProcessComponentExportRef {
        ProcessComponentExportRef::new(self.slot.clone(), self.module_id.clone())
    }

    fn validate(&self) -> Result<()> {
        if self.slot.trim().is_empty() {
            bail!("process module slot must not be empty");
        }
        if self.module_id.trim().is_empty() {
            bail!("process module id must not be empty");
        }
        if self.contract_version.trim().is_empty() {
            bail!("process module contract version must not be empty");
        }
        if !self.module_config.is_object() {
            bail!("process module config must be an object");
        }
        Ok(())
    }
}

/// An admitted exact set of exports for one process. Only trusted host
/// assembly supplies the table; no requested payload or manifest can change it.
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessComponentBinding {
    component_id: String,
    exports: Vec<ProcessExportBinding>,
    authorities: Vec<ProcessContractAuthority>,
}

impl ProcessComponentBinding {
    pub fn new(
        component_id: impl Into<String>,
        exports: impl IntoIterator<Item = ProcessExportBinding>,
        authorities: &[ProcessContractAuthority],
    ) -> Result<Self> {
        let component_id = component_id.into();
        if component_id.trim().is_empty() {
            bail!("process component id must not be empty");
        }
        let exports: Vec<_> = exports.into_iter().collect();
        if exports.is_empty() {
            bail!("process component {:?} must declare exports", component_id);
        }
        let mut seen = BTreeSet::new();
        let mut admitted = Vec::with_capacity(exports.len());
        for export in &exports {
            export.validate()?;
            let mut matching = authorities.iter().filter(|authority| {
                authority.slot == export.slot
                    && authority.contract_version == export.contract_version
            });
            let Some(authority) = matching.next().copied() else {
                bail!(
                    "process contract is not admitted: slot {:?}, contract {:?}",
                    export.slot,
                    export.contract_version
                );
            };
            if matching.next().is_some() {
                bail!(
                    "process contract authority is ambiguous: slot {:?}, contract {:?}",
                    export.slot,
                    export.contract_version
                );
            }
            validate_authority(authority)?;
            if !seen.insert((export.slot.as_str(), export.module_id.as_str())) {
                bail!(
                    "process component {:?} repeats export {}/{}",
                    component_id,
                    export.slot,
                    export.module_id
                );
            }
            admitted.push(authority);
        }
        Ok(Self {
            component_id,
            exports,
            authorities: admitted,
        })
    }

    pub fn component_id(&self) -> &str {
        &self.component_id
    }

    pub fn exports(&self) -> &[ProcessExportBinding] {
        &self.exports
    }

    /// The host-admitted metadata for each export, in binding order and
    /// independent of worker startup or handshake acknowledgements.
    pub fn admitted_exports(
        &self,
    ) -> impl Iterator<Item = (&ProcessExportBinding, ProcessContractAuthority)> {
        self.exports.iter().zip(self.authorities.iter().copied())
    }

    fn resolved_export(
        &self,
        target: &ProcessComponentExportRef,
    ) -> Result<(&ProcessExportBinding, ProcessContractAuthority)> {
        self.admitted_exports()
            .find(|(binding, _)| {
                binding.slot == target.slot && binding.module_id == target.module_id
            })
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "component {:?} has no export {}/{}",
                    self.component_id,
                    target.slot,
                    target.module_id
                )
            })
    }

    pub fn export(&self, target: &ProcessComponentExportRef) -> Result<&ProcessExportBinding> {
        self.resolved_export(target).map(|(export, _)| export)
    }

    pub fn authority(
        &self,
        target: &ProcessComponentExportRef,
    ) -> Result<ProcessContractAuthority> {
        self.resolved_export(target).map(|(_, authority)| authority)
    }

    #[cfg(feature = "host")]
    pub(crate) fn initialize(&self) -> ProcessComponentInitialize {
        ProcessComponentInitialize::new(
            self.component_id.clone(),
            self.admitted_exports()
                .map(|(binding, authority)| binding.initialize(authority)),
        )
    }
}

fn validate_authority(authority: ProcessContractAuthority) -> Result<()> {
    const CONTROL_METHODS: &[&str] = &[
        PROCESS_COMPONENT_INITIALIZE_METHOD,
        PROCESS_MODULE_CANCEL_METHOD,
        PROCESS_MODULE_PROGRESS_METHOD,
        PROCESS_MODULE_ACTIVITY_METHOD,
    ];
    fn strict_set(values: &[&str]) -> bool {
        let mut seen = BTreeSet::new();
        values
            .iter()
            .all(|value| !value.trim().is_empty() && seen.insert(*value))
    }
    let methods = [authority.host_methods, authority.module_methods];
    let mut mapped_methods = BTreeSet::new();
    if !methods.iter().all(|methods| strict_set(methods))
        || methods
            .iter()
            .flat_map(|methods| *methods)
            .any(|method| CONTROL_METHODS.contains(method))
        || !strict_set(authority.host_features)
        || !strict_set(authority.required_features)
        || authority
            .required_features
            .iter()
            .any(|feature| !authority.host_features.contains(feature))
        || authority
            .module_method_features
            .iter()
            .any(|(method, feature)| {
                !authority.module_methods.contains(method)
                    || !authority.host_features.contains(feature)
                    || !mapped_methods.insert(*method)
            })
    {
        bail!(
            "invalid process contract authority for {}/{}",
            authority.slot,
            authority.contract_version
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use proteus_contracts::{
        contracts::PROCESS_CONTEXT_PROVIDER_CONTRACT_VERSION,
        standard_process_authority::PROCESS_CONTRACT_AUTHORITIES,
    };
    use serde_json::json;

    use super::*;

    #[test]
    fn binding_rejects_empty_identity() {
        ProcessExportBinding::new(
            "context_provider",
            "",
            PROCESS_CONTEXT_PROVIDER_CONTRACT_VERSION,
            json!({}),
        )
        .expect_err("empty module id must fail");
    }

    #[test]
    fn binding_requires_an_admitted_contract() {
        let binding = ProcessExportBinding::new("context_provider", "fixture", "v999", json!({}))
            .expect("binding shape");

        ProcessComponentBinding::new("fixture", [binding], PROCESS_CONTRACT_AUTHORITIES)
            .expect_err("unknown contract must fail");
    }

    #[test]
    fn binding_requires_an_object_config() {
        ProcessExportBinding::new(
            "context_provider",
            "fixture",
            PROCESS_CONTEXT_PROVIDER_CONTRACT_VERSION,
            json!(["not", "an", "object"]),
        )
        .expect_err("module config must be an object");
    }

    #[test]
    fn component_binding_rejects_duplicate_exports() {
        let first = ProcessExportBinding::new(
            "context_provider",
            "fixture",
            PROCESS_CONTEXT_PROVIDER_CONTRACT_VERSION,
            json!({}),
        )
        .expect("first");
        let error = ProcessComponentBinding::new(
            "fixture",
            [first.clone(), first],
            PROCESS_CONTRACT_AUTHORITIES,
        )
        .expect_err("duplicate export must fail");

        assert!(error.to_string().contains("repeats export"));
    }

    #[test]
    fn admitted_authority_is_exact_immutable_and_never_first_wins() {
        let export = ProcessExportBinding::new("calculations", "inert", "v1", json!({})).unwrap();
        let correct = ProcessContractAuthority {
            slot: "calculations",
            contract_version: "v1",
            composition:
                proteus_kernel_contracts::process_module::ProcessModuleComposition::SelectOne,
            module_methods: &["calculation.aggregate"],
            module_method_features: &[("calculation.aggregate", "typed_sums")],
            host_methods: &[],
            host_features: &["typed_sums"],
            required_features: &["typed_sums"],
        };
        let wrong = ProcessContractAuthority {
            contract_version: "v2",
            ..correct
        };
        let unoffered = ProcessContractAuthority {
            host_features: &[],
            ..correct
        };
        let transport = ProcessContractAuthority {
            host_methods: &[PROCESS_COMPONENT_INITIALIZE_METHOD],
            ..correct
        };
        for (table, error) in [
            (&[][..], "not admitted"),
            (&[wrong][..], "not admitted"),
            (&[correct, correct][..], "ambiguous"),
            (&[unoffered][..], "invalid"),
            (&[transport][..], "invalid"),
        ] {
            assert!(
                ProcessComponentBinding::new("inert", [export.clone()], table)
                    .unwrap_err()
                    .to_string()
                    .contains(error),
                "{error}",
            );
        }
        let same_slot =
            ProcessExportBinding::new("calculations", "sibling", "v2", json!({})).unwrap();
        let mut table = [
            correct,
            ProcessContractAuthority {
                module_methods: &["calculation.count"],
                module_method_features: &[],
                ..wrong
            },
        ];
        let binding =
            ProcessComponentBinding::new("fixture", [export.clone(), same_slot.clone()], &table)
                .unwrap();
        table[0] = transport;
        assert_eq!(binding.authority(&export.export_ref()).unwrap(), correct);
        assert_eq!(
            binding.authority(&same_slot.export_ref()).unwrap(),
            table[1]
        );
        assert!(
            !binding
                .authority(&export.export_ref())
                .unwrap()
                .allows_module_method("calculation.count")
        );
        assert!(
            binding
                .authority(&ProcessComponentExportRef::new("calculations", "unknown"))
                .is_err()
        );
    }
}
