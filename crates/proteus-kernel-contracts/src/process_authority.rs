//! Host-supplied description of one versioned process contract.
use crate::process_module::ProcessModuleComposition;

/// One host-defined process contract and its complete callback authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessContractAuthority {
    pub slot: &'static str,
    pub contract_version: &'static str,
    pub composition: ProcessModuleComposition,
    pub module_methods: &'static [&'static str],
    /// Optional method -> per-export acknowledgement required at admission.
    pub module_method_features: &'static [(&'static str, &'static str)],
    pub host_methods: &'static [&'static str],
    pub host_features: &'static [&'static str],
    pub required_features: &'static [&'static str],
}

impl ProcessContractAuthority {
    pub fn allows_host_method(self, method: &str) -> bool {
        self.host_methods.contains(&method)
    }

    pub fn allows_module_method(self, method: &str) -> bool {
        self.module_methods.contains(&method)
    }

    pub fn feature_for_module_method(self, method: &str) -> Option<&'static str> {
        self.module_method_features
            .iter()
            .find_map(|(candidate, feature)| (*candidate == method).then_some(*feature))
    }
}
