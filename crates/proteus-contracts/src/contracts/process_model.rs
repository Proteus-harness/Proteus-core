//! Component model/v14: per-model description, catalog/quota discovery and canonical stream.
//! Events use acknowledged host callbacks, so slow consumers exert bounded
//! backpressure without dropping text, tool arguments or usage.

use serde::{Deserialize, Serialize};

use crate::{
    domain::ToolSpec,
    model_standard::{
        CanonicalModelRequest, CanonicalModelResponse, ModelCapabilities, ModelFailure,
        ModelStreamEvent,
    },
};

pub const PROCESS_MODEL_CONTRACT_VERSION: &str = "v14";

/// Optional module methods, acknowledged per export during initialization.
pub const MODEL_CATALOG_FEATURE: &str = "model.catalog.v1";
pub const MODEL_INPUT_ESTIMATE_FEATURE: &str = "model.input_estimate.v1";
pub const PROCESS_MODEL_ESTIMATE_METHOD: &str = "estimate_input";
pub use crate::model_standard::{
    ModelInputEstimate, ModelInputEstimateRequest, ModelPartTokenEstimate,
};

pub const MODEL_SESSION_OPTIONS_FEATURE: &str = "model.session_options.v1";
pub const MODEL_SESSION_OPTIONS_KEY: &str = "proteus/model_session_options";
pub const MODEL_QUOTA_FEATURE: &str = "model.quota.v1";
pub const PROCESS_MODEL_DESCRIBE_METHOD: &str = "describe";
pub const PROCESS_MODEL_CATALOG_METHOD: &str = "catalog";
pub const PROCESS_MODEL_QUOTA_METHOD: &str = "quota";
pub const PROCESS_MODEL_STREAM_METHOD: &str = "stream";
pub const MODEL_HOST_EMIT_METHOD: &str = "host.model.emit";

/// Selection metadata only: catalog entries do not grant capabilities or tools.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ModelCatalog {
    pub models: Vec<ModelCatalogEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ModelCatalogEntry {
    pub id: String,
    pub display_name: String,
    pub description: Option<String>,
    pub hidden: bool,
    pub reasoning_efforts: Vec<String>,
    pub default_reasoning_effort: Option<String>,
}

impl ModelCatalog {
    pub fn validate(&self) -> Result<(), String> {
        let mut ids = std::collections::HashSet::new();
        for model in &self.models {
            if model.id.trim().is_empty() || !ids.insert(&model.id) {
                return Err("model catalog contains an empty or duplicate model id".into());
            }
            // Avoid a separate index per model for short effort lists. Keep
            // expected linear validation for unbounded provider-defined lists.
            let efforts = &model.reasoning_efforts;
            let short = efforts.len() <= 8;
            let mut seen = std::collections::HashSet::new();
            let valid = efforts.iter().enumerate().all(|(index, effort)| {
                !effort.trim().is_empty()
                    && if short {
                        !efforts[..index].contains(effort)
                    } else {
                        seen.insert(effort)
                    }
            });
            if !valid {
                return Err("model catalog contains an empty or duplicate effort".into());
            }
            if model.default_reasoning_effort.as_ref().is_some_and(|v| {
                if short {
                    !efforts.contains(v)
                } else {
                    !seen.contains(v)
                }
            }) {
                return Err("model catalog default effort is not supported".into());
            }
        }
        Ok(())
    }
}

/// Immutable capabilities and hosted tools for one ModelRef within an export.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProcessModelDescriptor {
    pub adapter_id: String,
    pub capabilities: ModelCapabilities,
    pub hosted_tools: Vec<ToolSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub session_options: Vec<ModelSessionOption>,
}

/// A provider-owned, bounded select control for the current chat.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ModelSessionOption {
    pub id: String,
    pub name: String,
    pub default: String,
    pub choices: Vec<crate::app_protocol::settings::SessionSettingChoice>,
}

impl ModelSessionOption {
    pub fn allows(&self, value: &str) -> bool {
        self.choices.iter().any(|choice| choice.value == value)
    }
}

pub fn validate_model_session_options(options: &[ModelSessionOption]) -> anyhow::Result<()> {
    use anyhow::ensure;
    ensure!(options.len() <= 32, "too many model session options");
    let mut ids = std::collections::HashSet::new();
    for option in options {
        ensure!(
            !option.id.is_empty()
                && option.id.len() <= 64
                && option
                    .id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
                && ids.insert(&option.id),
            "invalid or duplicate model session option id"
        );
        ensure!(
            !option.name.trim().is_empty()
                && option.name.len() <= 256
                && option.choices.len() <= 32
                && option.allows(&option.default),
            "invalid model session options for {:?}",
            option.id
        );
        let mut choices = std::collections::HashSet::new();
        for choice in &option.choices {
            ensure!(
                !choice.value.is_empty()
                    && choice.value.len() <= 256
                    && !choice.name.trim().is_empty()
                    && choice.name.len() <= 256
                    && choice
                        .description
                        .as_ref()
                        .is_none_or(|description| description.len() <= 1024)
                    && choices.insert(&choice.value),
                "invalid or duplicate model session choice"
            );
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProcessModelDescribeRequest {
    pub model: crate::domain::ModelRef,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProcessModelInput {
    pub request: CanonicalModelRequest,
    pub stream: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProcessModelEvent {
    pub sequence: u64,
    pub event: ModelStreamEvent,
}

/// Request/transport failure is distinct from a canonical provider Error event.
/// A terminal response is never transported through the progress channel.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProcessModelTerminal {
    Response { response: CanonicalModelResponse },
    StreamError { failure: ModelFailure },
    RequestError { failure: ModelFailure },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProcessModelOutput {
    pub event_count: u64,
    pub terminal: ProcessModelTerminal,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_wire_rejects_unknown_nested_capabilities_and_events() {
        let mut caps = serde_json::to_value(ModelCapabilities::empty()).unwrap();
        caps["unknown"] = serde_json::json!(true);
        let descriptor =
            serde_json::json!({"adapter_id": "external", "capabilities": caps, "hosted_tools": []});
        assert!(serde_json::from_value::<ProcessModelDescriptor>(descriptor).is_err());
        let mut event = serde_json::json!({"sequence": 0, "event": {"TextDelta": {
            "message_id": crate::domain::new_message_id(), "phase": "commentary", "text": "hello"
        }}});
        assert!(serde_json::from_value::<ProcessModelEvent>(event.clone()).is_ok());
        event["event"]["TextDelta"]["unknown"] = serde_json::json!(true);
        assert!(serde_json::from_value::<ProcessModelEvent>(event).is_err());
    }

    #[test]
    fn model_wire_rejects_unknown_fields_and_preserves_error_kind() {
        for terminal in [
            ProcessModelTerminal::StreamError {
                failure: ModelFailure::other("stream"),
            },
            ProcessModelTerminal::RequestError {
                failure: ModelFailure::new(
                    crate::model_standard::ModelFailureKind::ContextWindowExceeded,
                    "request",
                ),
            },
        ] {
            let output = ProcessModelOutput {
                event_count: 3,
                terminal,
            };
            let mut value = serde_json::to_value(&output).unwrap();
            assert_eq!(
                serde_json::from_value::<ProcessModelOutput>(value.clone()).unwrap(),
                output
            );
            value["extra"] = serde_json::json!(true);
            assert!(serde_json::from_value::<ProcessModelOutput>(value).is_err());
        }
    }

    #[test]
    fn catalog_efforts_are_unique_per_model_and_match_the_default_exactly() {
        for count in [0, 1, 8, 9, 64] {
            let mut model = ModelCatalogEntry {
                id: "model".into(),
                display_name: "Model".into(),
                description: None,
                hidden: false,
                reasoning_efforts: (0..count).map(|n| n.to_string()).collect(),
                default_reasoning_effort: None,
            };
            model.default_reasoning_effort = model.reasoning_efforts.last().cloned();
            let mut catalog = ModelCatalog {
                models: vec![model.clone(), model],
            };
            catalog.models[1].id.push('2');
            catalog.validate().unwrap();
            catalog.models[1].default_reasoning_effort = Some(" 0 ".into());
            assert_eq!(
                catalog.validate().unwrap_err(),
                "model catalog default effort is not supported"
            );
            catalog.models[1]
                .reasoning_efforts
                .extend(["x".into(), "x".into()]);
            assert_eq!(
                catalog.validate().unwrap_err(),
                "model catalog contains an empty or duplicate effort"
            );
        }
    }
}
