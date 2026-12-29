//! Authority for the built-in standard families.

use crate::contracts::{
    CONTEXT_HOST_PROVIDER_METHOD, MODEL_HOST_EMIT_METHOD, OPERATION_HOST_COMPLETE_MODEL_METHOD,
    OPERATION_HOST_EXECUTE_TOOL_METHOD, PROCESS_CONTEXT_BUILD_METHOD,
    PROCESS_CONTEXT_CONTRACT_VERSION, PROCESS_CONTEXT_PROVIDER_CATALOG_METHOD,
    PROCESS_CONTEXT_PROVIDER_CONTRACT_VERSION, PROCESS_CONTEXT_PROVIDER_METHOD,
    PROCESS_HOOK_CONTRACT_VERSION, PROCESS_HOOK_INVOKE_METHOD, PROCESS_MODEL_CATALOG_METHOD,
    PROCESS_MODEL_CONTRACT_VERSION, PROCESS_MODEL_DESCRIBE_METHOD, PROCESS_MODEL_QUOTA_METHOD,
    PROCESS_MODEL_STREAM_METHOD, PROCESS_POLICY_CONTRACT_VERSION, PROCESS_POLICY_EVALUATE_METHOD,
    PROCESS_POLICY_VISIBILITY_METHOD, PROCESS_TOOL_CONTRACT_VERSION, PROCESS_TOOL_INVOKE_METHOD,
    PROCESS_TOOL_LIST_METHOD, PROCESS_WORKFLOW_CONTRACT_VERSION, PROCESS_WORKFLOW_METHOD,
    ProcessModuleComposition, TOOL_HOST_READ_CONVERSATION_METHOD,
    WORKFLOW_HOST_BUILD_CONTEXT_METHOD, WORKFLOW_HOST_COMPLETE_MODEL_METHOD,
    WORKFLOW_HOST_EMIT_EVENT_METHOD, WORKFLOW_HOST_EXECUTE_TOOL_METHOD,
    WORKFLOW_HOST_EXECUTE_TOOLS_METHOD, WORKFLOW_HOST_NEXT_MODEL_STREAM_METHOD,
    WORKFLOW_HOST_PREPARE_CONTEXT_METHOD, WORKFLOW_HOST_RUNTIME_STATUS_METHOD,
    WORKFLOW_HOST_SELECT_TOOLS_METHOD, WORKFLOW_HOST_START_MODEL_STREAM_METHOD,
    WORKFLOW_HOST_VISIBLE_TOOLS_METHOD,
};
pub use proteus_kernel_contracts::process_authority::ProcessContractAuthority;

/// Permit a commit reply to identify an unchanged entry by its serialized digest.
pub const SESSION_STORAGE_COMPACT_COMMIT_ACK_FEATURE: &str = "compact_commit_ack";

pub const SESSION_STORAGE_COMMIT_PREFIX_FEATURE: &str = "commit_prefix_v1";
/// Compare a read against the caller's durable history without transferring it.
pub const SESSION_STORAGE_HISTORY_MATCH_FEATURE: &str = "history_match_v1";
pub const SESSION_STORAGE_PREFIX_RESUME_FEATURE: &str = "session_storage.prefix_resume.v1";
pub const SESSION_STORAGE_PAGED_RESUME_FEATURE: &str = "session_storage.paged_resume.v1";
pub const WORKFLOW_CHECKPOINT_APPEND: &str = "workflow.checkpoint_append.v1";
pub const WORKFLOW_CHECKPOINT_TAIL: &str = "checkpoint_tail_v1";
/// Invocation-local compression of consecutive, already bound v1 references.
pub const HISTORY_RUNS: &str = "proteus.history_runs.v1";
/// Hook opening only: encode v1 references as positional rows without the
/// empty parts array and per-row object keys.
pub const HOOK_COMPACT_REFS: &str = "hook.compact_refs.v1";
/// Paged v1 references, negotiated per export. Both use the same record layout.
pub const HOOK_REF_PAGES: &str = "hook.ref_pages.v1";
pub const WORKFLOW_REF_PAGES: &str = "workflow.ref_pages.v1";
pub const WORKFLOW_HISTORY_REFS: &str = "workflow.history_refs.v1";
const NO_HOST_METHODS: &[&str] = &[];
const NO_PROTOCOL_FEATURES: &[&str] = &[];
const HOOK_HOST_METHODS: &[&str] = &[
    OPERATION_HOST_COMPLETE_MODEL_METHOD,
    OPERATION_HOST_EXECUTE_TOOL_METHOD,
    crate::contracts::HOOK_HOST_ESTIMATE_MODEL_INPUT_METHOD,
];
const POLICY_METHODS: &[&str] = &[
    PROCESS_POLICY_EVALUATE_METHOD,
    PROCESS_POLICY_VISIBILITY_METHOD,
    crate::contracts::PROCESS_POLICY_VISIBILITY_BATCH_METHOD,
];
const CONTEXT_METHODS: &[&str] = &[PROCESS_CONTEXT_BUILD_METHOD];
const CONTEXT_HOST_METHODS: &[&str] = &[CONTEXT_HOST_PROVIDER_METHOD];
const CONTEXT_PROVIDER_METHODS: &[&str] = &[
    PROCESS_CONTEXT_PROVIDER_METHOD,
    PROCESS_CONTEXT_PROVIDER_CATALOG_METHOD,
];
const TOOL_METHODS: &[&str] = &[
    PROCESS_TOOL_LIST_METHOD,
    PROCESS_TOOL_INVOKE_METHOD,
    crate::contracts::PROCESS_TOOL_TERMINAL_METHOD,
];
const WORKFLOW_METHODS: &[&str] = &[PROCESS_WORKFLOW_METHOD];
const WORKFLOW_HOST_METHODS: &[&str] = &[
    crate::contracts::WORKFLOW_HOST_CHECKPOINT_HISTORY_METHOD,
    WORKFLOW_HOST_START_MODEL_STREAM_METHOD,
    WORKFLOW_HOST_NEXT_MODEL_STREAM_METHOD,
    WORKFLOW_HOST_RUNTIME_STATUS_METHOD,
    WORKFLOW_HOST_BUILD_CONTEXT_METHOD,
    WORKFLOW_HOST_COMPLETE_MODEL_METHOD,
    WORKFLOW_HOST_PREPARE_CONTEXT_METHOD,
    WORKFLOW_HOST_VISIBLE_TOOLS_METHOD,
    WORKFLOW_HOST_SELECT_TOOLS_METHOD,
    WORKFLOW_HOST_EXECUTE_TOOL_METHOD,
    WORKFLOW_HOST_EXECUTE_TOOLS_METHOD,
    WORKFLOW_HOST_EMIT_EVENT_METHOD,
];

/// Single source of truth for slot contracts admitted to Component Runtime v2.
/// More slots are added only together with their contract and
/// conformance evidence.
pub const PROCESS_CONTRACT_AUTHORITIES: &[ProcessContractAuthority] = &[
    ProcessContractAuthority {
        slot: crate::contracts::domain_observer::DOMAIN_OBSERVER_SLOT,
        contract_version: crate::contracts::domain_observer::DOMAIN_OBSERVER_CONTRACT_VERSION,
        composition: ProcessModuleComposition::OrderedMany,
        module_methods: &[crate::contracts::domain_observer::DOMAIN_OBSERVER_METHOD],
        module_method_features: &[],
        host_methods: NO_HOST_METHODS,
        host_features: NO_PROTOCOL_FEATURES,
        required_features: NO_PROTOCOL_FEATURES,
    },
    ProcessContractAuthority {
        slot: crate::contracts::agent_coordination::SLOT,
        contract_version: crate::contracts::agent_coordination::CONTRACT_VERSION,
        composition: ProcessModuleComposition::SelectOne,
        module_methods: &[crate::contracts::agent_coordination::SCHEDULE_TASKS_METHOD],
        module_method_features: &[],
        host_methods: NO_HOST_METHODS,
        host_features: NO_PROTOCOL_FEATURES,
        required_features: NO_PROTOCOL_FEATURES,
    },
    ProcessContractAuthority {
        slot: "session_storage",
        contract_version: crate::contracts::PROCESS_SESSION_STORAGE_CONTRACT_VERSION,
        composition: ProcessModuleComposition::SelectOne,
        module_methods: &[crate::contracts::PROCESS_SESSION_STORAGE_EXECUTE_METHOD],
        module_method_features: &[],
        host_methods: NO_HOST_METHODS,
        host_features: &[
            crate::contracts::SESSION_STORAGE_DISPLAY_PROJECTION_FEATURE,
            crate::contracts::SESSION_STORAGE_DISPLAY_TAIL_FEATURE,
            crate::contracts::SESSION_STORAGE_DELETE_CLOSED_FEATURE,
            crate::contracts::SESSION_STORAGE_ATTACHMENT_RETENTION_FEATURE,
            SESSION_STORAGE_COMPACT_COMMIT_ACK_FEATURE,
            SESSION_STORAGE_COMMIT_PREFIX_FEATURE,
            SESSION_STORAGE_HISTORY_MATCH_FEATURE,
            SESSION_STORAGE_PAGED_RESUME_FEATURE,
            SESSION_STORAGE_PREFIX_RESUME_FEATURE,
            crate::contracts::SESSION_STORAGE_CHECKPOINT_SUFFIX_FEATURE,
            crate::contracts::SESSION_STORAGE_CHECKPOINT_REBASE_FEATURE,
            crate::contracts::SESSION_STORAGE_MODEL_REQUEST_SUMMARY_FEATURE,
            crate::contracts::SESSION_STORAGE_MODEL_STEPS_FEATURE,
            crate::contracts::SESSION_STORAGE_USAGE_SUMMARY_FEATURE,
            crate::contracts::SESSION_STORAGE_WORKSPACE_HEALTH_FEATURE,
        ],
        required_features: NO_PROTOCOL_FEATURES,
    },
    ProcessContractAuthority {
        slot: "model",
        contract_version: PROCESS_MODEL_CONTRACT_VERSION,
        composition: ProcessModuleComposition::SelectOne,
        module_methods: &[
            PROCESS_MODEL_DESCRIBE_METHOD,
            PROCESS_MODEL_CATALOG_METHOD,
            PROCESS_MODEL_QUOTA_METHOD,
            PROCESS_MODEL_STREAM_METHOD,
            crate::contracts::PROCESS_MODEL_ESTIMATE_METHOD,
        ],
        module_method_features: &[
            (
                crate::contracts::PROCESS_MODEL_ESTIMATE_METHOD,
                crate::contracts::MODEL_INPUT_ESTIMATE_FEATURE,
            ),
            (
                PROCESS_MODEL_CATALOG_METHOD,
                crate::contracts::MODEL_CATALOG_FEATURE,
            ),
            (
                PROCESS_MODEL_QUOTA_METHOD,
                crate::contracts::MODEL_QUOTA_FEATURE,
            ),
        ],
        host_methods: &[MODEL_HOST_EMIT_METHOD],
        host_features: &[
            crate::contracts::MODEL_CATALOG_FEATURE,
            crate::contracts::MODEL_QUOTA_FEATURE,
            crate::contracts::MODEL_INPUT_ESTIMATE_FEATURE,
            crate::contracts::MODEL_SESSION_OPTIONS_FEATURE,
        ],
        required_features: NO_PROTOCOL_FEATURES,
    },
    ProcessContractAuthority {
        slot: "hook",
        contract_version: PROCESS_HOOK_CONTRACT_VERSION,
        composition: ProcessModuleComposition::OrderedMany,
        module_methods: &[PROCESS_HOOK_INVOKE_METHOD],
        module_method_features: &[],
        host_methods: HOOK_HOST_METHODS,
        host_features: &[
            crate::contracts::HOOK_CONTEXT_PREPARATION_DIAGNOSTICS_FEATURE,
            crate::contracts::HOOK_SHARED_CONTEXT_MESSAGES_FEATURE,
            crate::contracts::HOOK_MODEL_INSTRUCTIONS_FEATURE,
            crate::contracts::HOOK_NO_CONVERSATION_FEATURE,
            crate::contracts::HOOK_REQUEST_PROJECTION_FEATURE,
            crate::contracts::HOOK_INDEXED_HISTORY_FEATURE,
            HISTORY_RUNS,
            HOOK_COMPACT_REFS,
            HOOK_REF_PAGES,
        ],
        required_features: NO_PROTOCOL_FEATURES,
    },
    ProcessContractAuthority {
        slot: "policy",
        contract_version: PROCESS_POLICY_CONTRACT_VERSION,
        composition: ProcessModuleComposition::SelectOne,
        module_methods: POLICY_METHODS,
        module_method_features: &[(
            crate::contracts::PROCESS_POLICY_VISIBILITY_BATCH_METHOD,
            crate::contracts::POLICY_VISIBILITY_BATCH_FEATURE,
        )],
        host_methods: NO_HOST_METHODS,
        host_features: &[crate::contracts::POLICY_VISIBILITY_BATCH_FEATURE],
        required_features: NO_PROTOCOL_FEATURES,
    },
    ProcessContractAuthority {
        slot: "context",
        contract_version: PROCESS_CONTEXT_CONTRACT_VERSION,
        composition: ProcessModuleComposition::SelectOne,
        module_methods: CONTEXT_METHODS,
        module_method_features: &[],
        host_methods: CONTEXT_HOST_METHODS,
        host_features: NO_PROTOCOL_FEATURES,
        required_features: NO_PROTOCOL_FEATURES,
    },
    ProcessContractAuthority {
        slot: "context_provider",
        contract_version: PROCESS_CONTEXT_PROVIDER_CONTRACT_VERSION,
        composition: ProcessModuleComposition::OrderedMany,
        module_methods: CONTEXT_PROVIDER_METHODS,
        module_method_features: &[],
        host_methods: NO_HOST_METHODS,
        host_features: NO_PROTOCOL_FEATURES,
        required_features: NO_PROTOCOL_FEATURES,
    },
    ProcessContractAuthority {
        slot: "tool",
        contract_version: PROCESS_TOOL_CONTRACT_VERSION,
        composition: ProcessModuleComposition::OrderedMany,
        module_methods: TOOL_METHODS,
        module_method_features: &[(
            crate::contracts::PROCESS_TOOL_TERMINAL_METHOD,
            crate::contracts::TOOL_TERMINAL_FEATURE,
        )],
        host_methods: &[
            crate::contracts::TOOL_HOST_PUBLISH_TERMINAL_METHOD,
            OPERATION_HOST_COMPLETE_MODEL_METHOD,
            OPERATION_HOST_EXECUTE_TOOL_METHOD,
            TOOL_HOST_READ_CONVERSATION_METHOD,
            crate::contracts::TOOL_HOST_CONVERSATION_SNAPSHOT_METHOD,
        ],
        host_features: &[crate::contracts::TOOL_TERMINAL_FEATURE],
        required_features: NO_PROTOCOL_FEATURES,
    },
    ProcessContractAuthority {
        slot: "workflow",
        contract_version: PROCESS_WORKFLOW_CONTRACT_VERSION,
        composition: ProcessModuleComposition::SelectOne,
        module_methods: WORKFLOW_METHODS,
        module_method_features: &[],
        host_methods: WORKFLOW_HOST_METHODS,
        host_features: &[
            WORKFLOW_CHECKPOINT_TAIL,
            WORKFLOW_HISTORY_REFS,
            WORKFLOW_REF_PAGES,
            HISTORY_RUNS,
            WORKFLOW_CHECKPOINT_APPEND,
        ],
        required_features: NO_PROTOCOL_FEATURES,
    },
];

pub fn process_contract_authority(
    slot: &str,
    contract_version: &str,
) -> Option<&'static ProcessContractAuthority> {
    PROCESS_CONTRACT_AUTHORITIES
        .iter()
        .find(|authority| authority.slot == slot && authority.contract_version == contract_version)
}

/// Current admitted contract for a configured export slot. Component config
/// names the slot and module id; the host, not the module, supplies the exact
/// contract version and authority during handshake.
pub fn current_process_contract_authority(slot: &str) -> Option<&'static ProcessContractAuthority> {
    PROCESS_CONTRACT_AUTHORITIES
        .iter()
        .find(|authority| authority.slot == slot)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn admitted_contract_keys_are_unique() {
        let keys = PROCESS_CONTRACT_AUTHORITIES
            .iter()
            .map(|authority| (authority.slot, authority.contract_version))
            .collect::<BTreeSet<_>>();

        assert_eq!(keys.len(), PROCESS_CONTRACT_AUTHORITIES.len());
        let slots = PROCESS_CONTRACT_AUTHORITIES
            .iter()
            .map(|authority| authority.slot)
            .collect::<BTreeSet<_>>();
        assert_eq!(
            slots.len(),
            PROCESS_CONTRACT_AUTHORITIES.len(),
            "component config requires exactly one current contract per slot"
        );
        for authority in PROCESS_CONTRACT_AUTHORITIES {
            let mut feature_methods = BTreeSet::new();
            for (method, feature) in authority.module_method_features {
                assert!(authority.module_methods.contains(method));
                assert!(authority.host_features.contains(feature));
                assert!(
                    feature_methods.insert(method),
                    "ambiguous method acknowledgement"
                );
            }
            assert!(
                authority
                    .required_features
                    .iter()
                    .all(|feature| authority.host_features.contains(feature)),
                "required feature must also be offered by {}/{}",
                authority.slot,
                authority.contract_version
            );
        }
    }

    #[test]
    fn session_storage_is_selected_and_cannot_call_execution_services() {
        let authority = current_process_contract_authority("session_storage").unwrap();
        assert_eq!(authority.contract_version, "v1");
        assert_eq!(authority.composition, ProcessModuleComposition::SelectOne);
        assert_eq!(authority.module_methods, ["execute"]);
        assert!(authority.host_methods.is_empty());
        assert_eq!(
            authority.host_features,
            [
                crate::contracts::SESSION_STORAGE_DISPLAY_PROJECTION_FEATURE,
                crate::contracts::SESSION_STORAGE_DISPLAY_TAIL_FEATURE,
                crate::contracts::SESSION_STORAGE_DELETE_CLOSED_FEATURE,
                crate::contracts::SESSION_STORAGE_ATTACHMENT_RETENTION_FEATURE,
                SESSION_STORAGE_COMPACT_COMMIT_ACK_FEATURE,
                SESSION_STORAGE_COMMIT_PREFIX_FEATURE,
                SESSION_STORAGE_HISTORY_MATCH_FEATURE,
                SESSION_STORAGE_PAGED_RESUME_FEATURE,
                SESSION_STORAGE_PREFIX_RESUME_FEATURE,
                crate::contracts::SESSION_STORAGE_CHECKPOINT_SUFFIX_FEATURE,
                crate::contracts::SESSION_STORAGE_CHECKPOINT_REBASE_FEATURE,
                crate::contracts::SESSION_STORAGE_MODEL_REQUEST_SUMMARY_FEATURE,
                crate::contracts::SESSION_STORAGE_MODEL_STEPS_FEATURE,
                crate::contracts::SESSION_STORAGE_USAGE_SUMMARY_FEATURE,
                crate::contracts::SESSION_STORAGE_WORKSPACE_HEALTH_FEATURE,
            ]
        );
        assert!(authority.required_features.is_empty());
        for method in [
            OPERATION_HOST_COMPLETE_MODEL_METHOD,
            OPERATION_HOST_EXECUTE_TOOL_METHOD,
            TOOL_HOST_READ_CONVERSATION_METHOD,
            WORKFLOW_HOST_EMIT_EVENT_METHOD,
        ] {
            assert!(!authority.allows_host_method(method));
        }
    }

    #[test]
    fn context_provider_authority_is_module_id_independent() {
        let authority = process_contract_authority(
            "context_provider",
            PROCESS_CONTEXT_PROVIDER_CONTRACT_VERSION,
        )
        .expect("provider authority");

        assert_eq!(authority.composition, ProcessModuleComposition::OrderedMany);
        assert_eq!(
            authority.module_methods,
            [
                PROCESS_CONTEXT_PROVIDER_METHOD,
                PROCESS_CONTEXT_PROVIDER_CATALOG_METHOD
            ]
        );
        assert!(authority.host_methods.is_empty());
    }

    #[test]
    fn hooks_are_ordered_and_have_bound_operation_callbacks() {
        let authority = process_contract_authority("hook", PROCESS_HOOK_CONTRACT_VERSION).unwrap();
        assert_eq!(authority.composition, ProcessModuleComposition::OrderedMany);
        assert_eq!(authority.module_methods, [PROCESS_HOOK_INVOKE_METHOD]);
        assert_eq!(authority.host_methods, HOOK_HOST_METHODS);
        assert_eq!(
            authority.host_features,
            [
                crate::contracts::HOOK_CONTEXT_PREPARATION_DIAGNOSTICS_FEATURE,
                crate::contracts::HOOK_SHARED_CONTEXT_MESSAGES_FEATURE,
                crate::contracts::HOOK_MODEL_INSTRUCTIONS_FEATURE,
                crate::contracts::HOOK_NO_CONVERSATION_FEATURE,
                crate::contracts::HOOK_REQUEST_PROJECTION_FEATURE,
                crate::contracts::HOOK_INDEXED_HISTORY_FEATURE,
                HISTORY_RUNS,
                HOOK_COMPACT_REFS,
                HOOK_REF_PAGES,
            ]
        );
        assert!(authority.required_features.is_empty());
        assert!(process_contract_authority("hook", "v5").is_none());
    }

    #[test]
    fn local_input_estimation_is_optional_for_models_and_hook_only_for_callbacks() {
        let method = crate::contracts::HOOK_HOST_ESTIMATE_MODEL_INPUT_METHOD;
        for authority in PROCESS_CONTRACT_AUTHORITIES {
            assert_eq!(
                authority.allows_host_method(method),
                authority.slot == "hook"
            );
        }
        let model = current_process_contract_authority("model").unwrap();
        assert_eq!(
            model.feature_for_module_method(crate::contracts::PROCESS_MODEL_ESTIMATE_METHOD),
            Some(crate::contracts::MODEL_INPUT_ESTIMATE_FEATURE)
        );
        assert!(model.required_features.is_empty());
        assert_eq!(model.contract_version, "v1");
    }

    #[test]
    fn tool_exposure_is_not_a_process_contract() {
        assert!(current_process_contract_authority("tool_exposure").is_none());
        for version in ["v3", "v4", "v6"] {
            assert!(process_contract_authority("tool_exposure", version).is_none());
        }
    }

    #[test]
    fn workflow_authority_is_complete_and_module_id_independent() {
        let authority = process_contract_authority("workflow", PROCESS_WORKFLOW_CONTRACT_VERSION)
            .expect("workflow authority");

        assert_eq!(authority.composition, ProcessModuleComposition::SelectOne);
        assert_eq!(authority.module_methods, [PROCESS_WORKFLOW_METHOD]);
        assert_eq!(authority.host_methods, WORKFLOW_HOST_METHODS);
        for other in PROCESS_CONTRACT_AUTHORITIES
            .iter()
            .filter(|item| item.slot != "workflow")
        {
            assert!(!other.allows_host_method(WORKFLOW_HOST_START_MODEL_STREAM_METHOD));
            assert!(!other.allows_host_method(WORKFLOW_HOST_NEXT_MODEL_STREAM_METHOD));
        }
    }

    #[test]
    fn typed_boundaries_require_current_contract_versions() {
        for (slot, previous, current) in [
            ("context", "v3", "v1"),
            ("context_provider", "v4", "v1"),
            ("model", "v14", "v1"),
            ("workflow", "v23", "v1"),
            ("hook", "v8", "v1"),
            ("tool", "v7", "v1"),
            ("policy", "v2", "v1"),
            ("session_storage", "v2", "v1"),
        ] {
            assert!(process_contract_authority(slot, previous).is_none());
            assert!(process_contract_authority(slot, current).is_some());
        }
    }
}
