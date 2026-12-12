//! A fixed shape for opt-in unary process families, not a registry or router.

use proteus_kernel_contracts::process_module::ProcessModuleComposition;
use serde::{Serialize, de::DeserializeOwned};

use crate::ProcessContractAuthority;

/// One request method, one selected implementation, and no host callbacks.
///
/// The trusted host still decides whether to admit this authority. This type
/// does not change the standard process contracts or grant process permissions.
pub struct UnaryProcessContract {
    authority: ProcessContractAuthority,
}

impl UnaryProcessContract {
    /// Describe a unary contract using a static array with exactly one method.
    pub const fn new(
        slot: &'static str,
        contract_version: &'static str,
        methods: &'static [&'static str; 1],
    ) -> Self {
        Self {
            authority: ProcessContractAuthority {
                slot,
                contract_version,
                composition: ProcessModuleComposition::SelectOne,
                module_methods: methods,
                module_method_features: &[],
                host_methods: &[],
                host_features: &[],
                required_features: &[],
            },
        }
    }

    /// The fixed authority row for a trusted host to admit explicitly.
    pub const fn authority(&self) -> &ProcessContractAuthority {
        &self.authority
    }

    /// The only method accepted by this contract.
    pub const fn method(&self) -> &'static str {
        self.authority.module_methods[0]
    }
}

/// The request and response DTOs for one opt-in unary process family.
pub trait UnaryProcessFamily {
    type Request: Serialize + DeserializeOwned;
    type Response: Serialize + DeserializeOwned;

    const CONTRACT: &'static UnaryProcessContract;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ProcessComponentBinding, ProcessExportBinding};

    struct Example;

    impl UnaryProcessFamily for Example {
        type Request = [i32; 2];
        type Response = i64;

        const CONTRACT: &'static UnaryProcessContract =
            &UnaryProcessContract::new("shape_fixture", "v1", &["shape_fixture.compute"]);
    }

    #[test]
    fn unary_family_has_one_method_no_callbacks_or_features_and_requires_admission() {
        const METHOD: &str = Example::CONTRACT.method();
        const AUTHORITY: &ProcessContractAuthority = Example::CONTRACT.authority();
        assert_eq!(AUTHORITY.slot, "shape_fixture");
        assert_eq!(AUTHORITY.contract_version, "v1");
        assert_eq!(METHOD, "shape_fixture.compute");
        assert_eq!(AUTHORITY.composition, ProcessModuleComposition::SelectOne);
        assert_eq!(AUTHORITY.module_methods, &[METHOD]);
        assert_eq!(AUTHORITY.feature_for_module_method(METHOD), None);
        assert!(AUTHORITY.module_method_features.is_empty());
        assert!(AUTHORITY.host_methods.is_empty());
        assert!(AUTHORITY.host_features.is_empty());
        assert!(AUTHORITY.required_features.is_empty());

        let request: <Example as UnaryProcessFamily>::Request = [-1, 3];
        let request = serde_json::to_value(request).unwrap();
        let [low, high] =
            serde_json::from_value::<<Example as UnaryProcessFamily>::Request>(request).unwrap();
        let response: <Example as UnaryProcessFamily>::Response = i64::from(high) - i64::from(low);
        assert_eq!(
            serde_json::from_value::<<Example as UnaryProcessFamily>::Response>(
                serde_json::to_value(response).unwrap(),
            )
            .unwrap(),
            4,
        );

        let export = ProcessExportBinding::new(
            AUTHORITY.slot,
            "fixture",
            AUTHORITY.contract_version,
            serde_json::json!({}),
        )
        .unwrap();
        assert!(ProcessComponentBinding::new("test", [export.clone()], &[]).is_err());
        let binding = ProcessComponentBinding::new("test", [export], &[*AUTHORITY]).unwrap();
        assert_eq!(binding.admitted_exports().next().unwrap().1, *AUTHORITY);
    }
}
