use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{
    domain::{
        CacheHints, ModelLimits, ModelRef, ReasoningConfig, ResponseFormat, SamplingConfig,
        ToolChoice, ToolSpec, ToolSurface,
    },
    model_standard::CanonicalMessage,
};

/// Provider-neutral work performed by the selected model implementation.
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[non_exhaustive]
pub enum ModelOperation {
    #[default]
    Complete,
    /// Produce a native checkpoint for continuing the supplied conversation.
    Compact,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct CanonicalModelRequest {
    #[serde(default)]
    pub operation: ModelOperation,
    pub model: ModelRef,
    pub instructions: Vec<InstructionBlock>,
    pub messages: Vec<CanonicalMessage>,
    pub tools: Vec<ToolSpec>,
    pub tool_choice: ToolChoice,
    pub response_format: ResponseFormat,
    pub sampling: SamplingConfig,
    pub reasoning: ReasoningConfig,
    pub limits: ModelLimits,
    pub cache: CacheHints,
    #[serde(default)]
    pub client_metadata: BTreeMap<String, String>,
    pub metadata: serde_json::Value,
}

/// Borrowed declaration for model renderers. This is not a wire DTO and does
/// not convey execution metadata or grant authority. Other consumers may
/// still need the original tool spec for workflow or provider metadata.
#[non_exhaustive]
pub struct ToolDefinitionRef<'a> {
    pub name: &'a str,
    pub description: &'a str,
    pub input_schema: &'a serde_json::Value,
    pub surface: &'a ToolSurface,
}

impl CanonicalModelRequest {
    /// Минимальный конструктор с defaults. Остальные поля через `with_*`.
    pub fn new(model: ModelRef, messages: Vec<CanonicalMessage>) -> Self {
        Self {
            operation: ModelOperation::Complete,
            model,
            instructions: Vec::new(),
            messages,
            tools: Vec::new(),
            tool_choice: ToolChoice::default(),
            response_format: ResponseFormat::default(),
            sampling: SamplingConfig::default(),
            reasoning: ReasoningConfig::default(),
            limits: ModelLimits::default(),
            cache: CacheHints::default(),
            client_metadata: BTreeMap::new(),
            metadata: serde_json::Value::Null,
        }
    }

    /// Copy the controls without staging a second copy of the omitted history.
    pub fn with_message_slice(&self, rows: &[CanonicalMessage]) -> Self {
        let Self {
            operation,
            model,
            instructions,
            messages: _,
            tools,
            tool_choice,
            response_format,
            sampling,
            reasoning,
            limits,
            cache,
            client_metadata,
            metadata,
        } = self;
        Self {
            operation: *operation,
            model: model.clone(),
            instructions: instructions.clone(),
            messages: rows.to_vec(),
            tools: tools.clone(),
            tool_choice: tool_choice.clone(),
            response_format: response_format.clone(),
            sampling: sampling.clone(),
            reasoning: reasoning.clone(),
            limits: limits.clone(),
            cache: cache.clone(),
            client_metadata: client_metadata.clone(),
            metadata: metadata.clone(),
        }
    }

    pub fn with_operation(mut self, operation: ModelOperation) -> Self {
        self.operation = operation;
        self
    }

    pub fn with_instructions(mut self, instructions: Vec<InstructionBlock>) -> Self {
        self.instructions = instructions;
        self
    }
    pub fn with_tools(mut self, tools: Vec<ToolSpec>) -> Self {
        self.tools = tools;
        self
    }
    /// Model-rendering declarations in request order, without cloning tool
    /// specifications or changing the request sent across process boundaries.
    pub fn tool_definitions(&self) -> impl ExactSizeIterator<Item = ToolDefinitionRef<'_>> + Clone {
        self.tools.iter().map(|spec| ToolDefinitionRef {
            name: &spec.name,
            description: &spec.description,
            input_schema: &spec.input_schema,
            surface: &spec.surface,
        })
    }

    pub fn with_tool_choice(mut self, tool_choice: ToolChoice) -> Self {
        self.tool_choice = tool_choice;
        self
    }
    pub fn with_response_format(mut self, response_format: ResponseFormat) -> Self {
        self.response_format = response_format;
        self
    }
    pub fn with_sampling(mut self, sampling: SamplingConfig) -> Self {
        self.sampling = sampling;
        self
    }
    pub fn with_reasoning(mut self, reasoning: ReasoningConfig) -> Self {
        self.reasoning = reasoning;
        self
    }
    pub fn with_limits(mut self, limits: ModelLimits) -> Self {
        self.limits = limits;
        self
    }
    pub fn with_cache(mut self, cache: CacheHints) -> Self {
        self.cache = cache;
        self
    }
    pub fn with_client_metadata(mut self, client_metadata: BTreeMap<String, String>) -> Self {
        self.client_metadata = client_metadata;
        self
    }
    pub fn with_metadata(mut self, metadata: serde_json::Value) -> Self {
        self.metadata = metadata;
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct InstructionBlock {
    pub kind: InstructionKind,
    pub text: String,
    pub priority: u8,
}

impl InstructionBlock {
    pub fn new(kind: InstructionKind, text: impl Into<String>, priority: u8) -> Self {
        Self {
            kind,
            text: text.into(),
            priority,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[non_exhaustive]
pub enum InstructionKind {
    System,
    Developer,
    Project,
    UserPreference,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::WorkflowCompleteModelRequest;
    use crate::{domain::ToolSafety, model_standard::MessageRole};

    #[test]
    fn model_rendering_definitions_borrow_in_order_and_leave_v14_tool_specs_intact() {
        let request =
            CanonicalModelRequest::new(ModelRef::new("fake", "test"), vec![]).with_tools(vec![
                ToolSpec::new(
                    "ordinary",
                    "First",
                    serde_json::json!({"type": "object"}),
                    ToolSafety::ReadOnly,
                )
                .with_timeout(87)
                .with_parallel_tool_calls(true)
                .with_metadata(serde_json::json!({"pi/prompt_snippet": "retained"})),
                ToolSpec::new(
                    "grammar",
                    "Second",
                    serde_json::Value::Null,
                    ToolSafety::ReadOnly,
                )
                .with_surface(ToolSurface::freeform_lark("start: \"text\"")),
            ]);

        let definitions = request.tool_definitions();
        assert_eq!(definitions.len(), request.tools.len());
        assert_eq!(
            definitions
                .clone()
                .map(|tool| tool.name)
                .collect::<Vec<_>>(),
            ["ordinary", "grammar"],
        );
        for (definition, spec) in definitions.zip(&request.tools) {
            assert!(std::ptr::eq(definition.name, spec.name.as_str()));
            assert!(std::ptr::eq(
                definition.description,
                spec.description.as_str()
            ));
            assert!(std::ptr::eq(definition.input_schema, &spec.input_schema));
            assert!(std::ptr::eq(definition.surface, &spec.surface));
        }

        let encoded = serde_json::to_value(&request).unwrap();
        assert_eq!(encoded["tools"][0]["safety"], "ReadOnly");
        assert_eq!(encoded["tools"][0]["timeout_ms"], 87);
        assert_eq!(encoded["tools"][0]["supports_parallel_tool_calls"], true);
        assert_eq!(
            encoded["tools"][0]["metadata"]["pi/prompt_snippet"],
            "retained"
        );
        assert_eq!(
            serde_json::from_value::<CanonicalModelRequest>(encoded).unwrap(),
            request
        );
    }

    #[test]
    fn ordinary_operation_is_the_canonical_default_and_unknown_operations_fail() {
        let request = CanonicalModelRequest::new(ModelRef::new("provider", "model"), vec![]);
        assert_eq!(request.operation, ModelOperation::Complete);
        let mut value = serde_json::to_value(&request).unwrap();
        value.as_object_mut().unwrap().remove("operation");
        assert_eq!(
            serde_json::from_value::<CanonicalModelRequest>(value.clone()).unwrap(),
            request
        );
        value["operation"] = serde_json::json!("Guess");
        assert!(serde_json::from_value::<CanonicalModelRequest>(value).is_err());
        let compact = request.with_operation(ModelOperation::Compact);
        assert_eq!(
            serde_json::from_value::<CanonicalModelRequest>(
                serde_json::to_value(&compact).unwrap()
            )
            .unwrap(),
            compact
        );
    }

    #[test]
    fn strict_workflow_model_request_rejects_unknown_fields_at_each_known_layer() {
        let request = CanonicalModelRequest::new(
            ModelRef::new("fake", "test"),
            vec![CanonicalMessage::text(MessageRole::User, "test")],
        )
        .with_instructions(vec![InstructionBlock::new(
            InstructionKind::System,
            "test",
            1,
        )])
        .with_metadata(serde_json::json!({"custom":{"extra":true}}));
        let valid = serde_json::to_value(WorkflowCompleteModelRequest { request }).unwrap();
        assert!(serde_json::from_value::<WorkflowCompleteModelRequest>(valid.clone()).is_ok());
        for layer in 0..5 {
            let mut invalid = valid.clone();
            match layer {
                0 => invalid["request"]["reasoning"] = serde_json::json!({"budget_token":1024}),
                1 => invalid["request"]["extra"] = serde_json::json!(true),
                2 => invalid["request"]["instructions"][0]["extra"] = serde_json::json!(true),
                3 => invalid["request"]["messages"][0]["extra"] = serde_json::json!(true),
                4 => {
                    invalid["request"]["messages"][0]["parts"][0]["payload"]["Text"]["extra"] =
                        serde_json::json!(true)
                }
                _ => unreachable!(),
            }
            assert!(
                serde_json::from_value::<WorkflowCompleteModelRequest>(invalid).is_err(),
                "layer {layer}"
            );
        }
    }
}
