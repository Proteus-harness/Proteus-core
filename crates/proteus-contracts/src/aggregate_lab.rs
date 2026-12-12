//! Opt-in local measurement Program's compiled process contract.
use proteus_kernel_contracts::{
    process_authority::ProcessContractAuthority, process_module::ProcessModuleComposition,
};
use serde::{Deserialize, Serialize};

pub const SLOT: &str = "calculations";
pub const MODULE_ID: &str = "fixture";
pub const CONTRACT_VERSION: &str = "v1";
pub const PROGRAM: &str = "aggregate/v1";
pub const METHOD: &str = "calculation.aggregate";
pub const FEATURE: &str = "typed_sums";

pub const AUTHORITY: ProcessContractAuthority = ProcessContractAuthority {
    slot: SLOT,
    contract_version: CONTRACT_VERSION,
    composition: ProcessModuleComposition::SelectOne,
    module_methods: &[METHOD],
    module_method_features: &[(METHOD, FEATURE)],
    host_methods: &[],
    host_features: &[FEATURE],
    required_features: &[FEATURE],
};

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AggregateBatch {
    pub values: Vec<i32>,
}

impl AggregateBatch {
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            (1..=64).contains(&self.values.len())
                && self
                    .values
                    .iter()
                    .all(|value| (-1_000_000..=1_000_000).contains(value)),
            "expected 1–64 integers between -1000000 and 1000000"
        );
        Ok(())
    }
}

/// Completion evidence available after the typed result is durable.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AggregateCompleted {
    pub execution_id: crate::domain::ExecutionId,
    pub result: crate::record_store::AggregateResult,
}

impl crate::contracts::domain_observer::ObservationPayload for AggregateCompleted {
    const OWNER: &'static str = "aggregate";
    const NAME: &'static str = "completed";
    const VERSION: u16 = 1;
}

/// An admitted operation is durable but has no accepted result yet.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AggregateAdmitted {
    pub execution_id: crate::domain::ExecutionId,
    pub count: u32,
}

impl crate::contracts::domain_observer::ObservationPayload for AggregateAdmitted {
    const OWNER: &'static str = "aggregate";
    const NAME: &'static str = "admitted";
    const VERSION: u16 = 1;
}

/// The domain, rather than the app-server's subscription validator, owns its
/// typed publication points.
pub fn observation_declarations() -> [crate::contracts::domain_observer::ObservationDeclaration; 2]
{
    use crate::contracts::domain_observer::ObservationDeclaration;
    [
        ObservationDeclaration::of::<AggregateAdmitted>(),
        ObservationDeclaration::of::<AggregateCompleted>(),
    ]
}

pub fn observation_points() -> [crate::contracts::domain_observer::ObservationPoint; 2] {
    observation_declarations().map(|declaration| declaration.point().clone())
}
