pub use proteus_content_types::{ToolContent, ToolResult};
use serde::{Deserialize, Serialize};

use crate::domain::{HostedToolConfig, HostedToolKind, ids::CallId};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ToolCall {
    pub id: CallId,
    pub name: String,
    pub args: serde_json::Value,
    pub surface: ToolCallSurface,
    /// Original provider argument payload when exact replay matters (notably
    /// malformed Responses function-call JSON). Ordinary callers leave it out.
    pub raw_arguments: Option<String>,
}

impl ToolCall {
    pub fn new(id: impl Into<CallId>, name: impl Into<String>, args: serde_json::Value) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            args,
            surface: ToolCallSurface::default(),
            raw_arguments: None,
        }
    }

    pub fn with_surface(mut self, surface: ToolCallSurface) -> Self {
        self.surface = surface;
        self
    }

    pub fn with_raw_arguments(mut self, raw_arguments: impl Into<String>) -> Self {
        self.raw_arguments = Some(raw_arguments.into());
        self
    }
}

/// Canonical pre-invocation resolution for a local tool call. A durable
/// recorder writes this before the target tool can perform a side effect.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "decision", rename_all = "snake_case", deny_unknown_fields)]
#[non_exhaustive]
pub enum ToolCallResolution {
    Allowed,
    Approved,
    ApprovalDenied { reason: String },
    PolicyDenied { reason: String },
    HookBlocked { reason: String },
    ValidationFailed { reason: String },
    Unsupported { reason: String },
}

impl ToolCallResolution {
    pub fn permits_side_effect(&self) -> bool {
        matches!(self, Self::Allowed | Self::Approved)
    }

    pub fn requested_approval(&self) -> bool {
        matches!(self, Self::Approved | Self::ApprovalDenied { .. })
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ToolCallSurface {
    #[default]
    Function,
    Freeform,
}

impl ToolCallSurface {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Function => "function",
            Self::Freeform => "freeform",
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn comparison_ignores_only_top_level_duration_and_never_other_fields() {
        let mut accepted = ToolResult::ok("same".into(), "canonical output");
        accepted.metadata = json!({"duration_ms": 2, "nested": {"duration_ms": 4}});
        let mut joined = accepted.clone();
        joined.metadata = json!({"nested": {"duration_ms": 4}, "duration_ms": 9});
        assert!(accepted.same_outcome_ignoring_duration(&joined));
        joined
            .metadata
            .as_object_mut()
            .unwrap()
            .remove("duration_ms");
        assert!(accepted.same_outcome_ignoring_duration(&joined));
        for swap in [
            |r: &mut ToolResult| r.metadata["nested"]["duration_ms"] = json!(5),
            |r: &mut ToolResult| r.metadata["added"] = serde_json::Value::Null,
            |r: &mut ToolResult| r.metadata = json!([{"duration_ms": 4}]),
            |r: &mut ToolResult| r.call_id = "other".into(),
            |r: &mut ToolResult| r.ok = false,
            |r: &mut ToolResult| r.output.push('!'),
            |r: &mut ToolResult| r.content.push(ToolContent::Text { text: "new".into() }),
            |r: &mut ToolResult| r.error = Some("failed".into()),
        ] {
            let mut changed = joined.clone();
            swap(&mut changed);
            assert!(!accepted.same_outcome_ignoring_duration(&changed));
        }
        accepted.metadata = serde_json::Value::Null;
        joined.metadata = json!({"duration_ms": 2});
        assert!(!accepted.same_outcome_ignoring_duration(&joined));
    }

    #[test]
    fn tool_spec_requires_explicit_parallel_permission_on_the_wire() {
        let spec = ToolSpec::new("probe", "probe", json!({}), ToolSafety::ReadOnly);
        let mut value = serde_json::to_value(&spec).unwrap();
        assert_eq!(value["supports_parallel_tool_calls"], false);
        value
            .as_object_mut()
            .unwrap()
            .remove("supports_parallel_tool_calls");
        assert!(
            serde_json::from_value::<ToolSpec>(value.clone())
                .unwrap_err()
                .to_string()
                .contains("supports_parallel_tool_calls")
        );
        value["supports_parallel_tool_calls"] = json!("true");
        assert!(serde_json::from_value::<ToolSpec>(value).is_err());
        let command = spec.with_parallel_tool_calls(true);
        assert_eq!(
            serde_json::from_value::<ToolSpec>(serde_json::to_value(&command).unwrap()).unwrap(),
            command
        );
    }

    #[test]
    fn successful_empty_tool_result_has_status_text() {
        let result = ToolResult::ok("call-1".to_owned(), "");

        assert_eq!(result.text_or_status(), "(no output)");
    }

    #[test]
    fn empty_output_uses_structured_text_content() {
        let result = ToolResult::ok("call-1".to_owned(), "").with_content(vec![
            ToolContent::Text {
                text: "structured text".to_owned(),
            },
            ToolContent::Json {
                value: json!({"ok": true}),
            },
        ]);

        assert_eq!(result.text_or_status(), "structured text\n{\"ok\":true}");
    }

    #[test]
    fn structured_result_text_matches_streamed_display_for_each_short_shape() {
        let choices = [
            ToolContent::Text { text: "".into() },
            ToolContent::Text { text: " \n".into() },
            ToolContent::Text {
                text: "café 界\n🦀".into(),
            },
            ToolContent::Json {
                value: json!({"v": ["é\t", 1, null]}),
            },
            ToolContent::Image {
                mime_type: "image/png".into(),
                data: "ignored-image".into(),
            },
            ToolContent::Binary {
                mime_type: "application/octet-stream".into(),
                data: "ignored-binary".into(),
            },
        ];
        for len in 0..=4 {
            for mut n in 0..choices.len().pow(len) {
                let content: Vec<_> = (0..len)
                    .map(|_| {
                        let index = n % choices.len();
                        n /= choices.len();
                        choices[index].clone()
                    })
                    .collect();
                let mut result = ToolResult::ok("display-fixture".into(), "").with_content(content);
                for (ok, error, output) in [
                    (true, None, ""),
                    (false, None, ""),
                    (true, Some(""), ""),
                    (false, Some(""), "output"),
                    (false, Some("error"), "output"),
                    (true, None, " "),
                ] {
                    result.ok = ok;
                    result.error = error.map(str::to_owned);
                    result.output = output.to_owned();
                    let mut streamed = Vec::new();
                    result.write_text_or_status(&mut streamed).unwrap();
                    let text = result.text_or_status();
                    assert_eq!(text.as_bytes(), streamed);
                }
            }
        }
    }

    #[test]
    fn tool_call_requires_the_complete_canonical_shape() {
        let incomplete = serde_json::from_value::<ToolCall>(json!({
            "id": "call-1",
            "name": "read_file",
            "args": { "path": "README.md" }
        }));
        assert!(incomplete.is_err());

        let canonical = ToolCall::new(
            "call-1",
            "read_file",
            json!({
                "path": "README.md"
            }),
        );
        assert_eq!(
            serde_json::to_value(&canonical)
                .expect("serialize canonical ToolCall")
                .get("raw_arguments"),
            Some(&serde_json::Value::Null)
        );

        let malformed =
            ToolCall::new("call-2", "read_file", json!("{bad")).with_raw_arguments("{bad");
        let roundtrip: ToolCall = serde_json::from_value(
            serde_json::to_value(&malformed).expect("serialize raw ToolCall"),
        )
        .expect("deserialize raw ToolCall");
        assert_eq!(roundtrip.raw_arguments.as_deref(), Some("{bad"));
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    pub surface: ToolSurface,
    pub safety: ToolSafety,
    /// Execution scheduling permission, independent of policy/safety. False
    /// requires exclusive execution within a workflow tool-call sequence.
    pub supports_parallel_tool_calls: bool,
    pub timeout_ms: Option<u64>,
    pub metadata: serde_json::Value,
}

impl ToolSpec {
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        input_schema: serde_json::Value,
        safety: ToolSafety,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            input_schema,
            surface: ToolSurface::default(),
            safety,
            supports_parallel_tool_calls: false,
            timeout_ms: None,
            metadata: serde_json::Value::Null,
        }
    }

    pub fn with_timeout(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }

    pub fn with_parallel_tool_calls(mut self, supports: bool) -> Self {
        self.supports_parallel_tool_calls = supports;
        self
    }

    pub fn with_metadata(mut self, metadata: serde_json::Value) -> Self {
        self.metadata = metadata;
        self
    }

    pub fn with_surface(mut self, surface: ToolSurface) -> Self {
        self.surface = surface;
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[non_exhaustive]
pub enum ToolSurface {
    Function {
        strict: bool,
        output_schema: Option<serde_json::Value>,
    },
    /// Function handled by the workflow. This declaration grants no host
    /// execution authority; delegated operations still use registered tools.
    WorkflowFunction {
        strict: bool,
        output_schema: Option<serde_json::Value>,
    },
    Freeform {
        format: FreeformToolFormat,
    },
    /// Tool executed by the selected model provider inside the model request.
    /// It remains a normal `ToolSpec` for registry/policy/exposure purposes,
    /// but never becomes a client-executed `ToolCall`.
    ProviderHosted {
        config: HostedToolConfig,
    },
}

impl ToolSurface {
    pub fn function() -> Self {
        Self::default()
    }

    pub fn strict_function() -> Self {
        Self::Function {
            strict: true,
            output_schema: None,
        }
    }

    pub const fn workflow_function() -> Self {
        Self::WorkflowFunction {
            strict: false,
            output_schema: None,
        }
    }

    pub fn freeform_lark(definition: impl Into<String>) -> Self {
        Self::Freeform {
            format: FreeformToolFormat::lark(definition),
        }
    }

    pub const fn provider_hosted(config: HostedToolConfig) -> Self {
        Self::ProviderHosted { config }
    }

    pub const fn hosted_kind(&self) -> Option<HostedToolKind> {
        match self {
            Self::ProviderHosted { config } => Some(config.kind()),
            _ => None,
        }
    }

    /// Local call surface expected back from the model. Provider-hosted tools
    /// return activity items instead, so they deliberately have no value here.
    pub const fn call_surface(&self) -> Option<ToolCallSurface> {
        match self {
            Self::Function { .. } | Self::WorkflowFunction { .. } => {
                Some(ToolCallSurface::Function)
            }
            Self::Freeform { .. } => Some(ToolCallSurface::Freeform),
            Self::ProviderHosted { .. } => None,
        }
    }
}

impl Default for ToolSurface {
    fn default() -> Self {
        Self::Function {
            strict: false,
            output_schema: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct FreeformToolFormat {
    #[serde(rename = "type")]
    pub kind: String,
    pub syntax: String,
    pub definition: String,
}

impl FreeformToolFormat {
    pub fn lark(definition: impl Into<String>) -> Self {
        Self {
            kind: "grammar".to_owned(),
            syntax: "lark".to_owned(),
            definition: definition.into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum ToolSafety {
    ReadOnly,
    WritesFiles,
    RunsCommands,
    Network,
    Dangerous,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    Plan,
    #[default]
    Normal,
    /// Automatically approve calls unless the selected policy denies them.
    /// This does not grant OS or sandbox permissions.
    FullAccess,
    /// Legacy mode: read/write tools only; commands and network stay denied.
    Auto,
}

impl PermissionMode {
    /// Modes offered for a new selection. Auto remains readable and executable
    /// for persisted configurations and clients using the legacy value.
    pub const SELECTABLE: [Self; 3] = [Self::Plan, Self::Normal, Self::FullAccess];

    /// Canonical value shared by config, API and child-process CLI arguments.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Normal => "normal",
            Self::FullAccess => "full_access",
            Self::Auto => "auto",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[non_exhaustive]
pub enum PolicyDecision {
    Allow,
    Ask { reason: String },
    Deny { reason: String },
}
