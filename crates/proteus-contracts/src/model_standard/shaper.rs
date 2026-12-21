use anyhow::{Result, bail};

use crate::{
    domain::{CacheHints, ReasoningConfig, ResponseFormat, ToolChoice, ToolSafety, ToolSurface},
    model_standard::{CanonicalModelRequest, ModelCapabilities, ModelOperation},
};

#[derive(Debug, Default, Clone)]
pub struct RequestShaper;

impl RequestShaper {
    pub fn shape(
        &self,
        mut request: CanonicalModelRequest,
        capabilities: &ModelCapabilities,
    ) -> Result<CanonicalModelRequest> {
        if request.operation == ModelOperation::Compact && !capabilities.supports_compaction {
            bail!(
                "model '{}' does not support native compaction",
                request.model.model
            );
        }
        if !capabilities.supports_image_input
            && request.messages.iter().any(|m| {
                m.parts.stored_plain_body_bytes().is_none()
                    && m.parts.with_parts(|p| {
                        p.iter()
                            .any(|part| matches!(part.payload, super::ContentPart::Image { .. }))
                    })
            })
        {
            bail!(
                "model '{}' does not support image input",
                request.model.model
            );
        }
        if !capabilities.supports_tools {
            // The shaped request never uses the discarded catalog's storage.
            request.tools = Vec::new();
            request.tool_choice = ToolChoice::None;
        } else {
            if !capabilities.supports_freeform_tools {
                let unsupported = request
                    .tools
                    .iter()
                    .filter(|tool| matches!(tool.surface, ToolSurface::Freeform { .. }))
                    .map(|tool| format!("'{}'", tool.name))
                    .collect::<Vec<_>>();
                if !unsupported.is_empty() {
                    bail!(
                        "model '{}' does not support freeform tools: {}",
                        request.model.model,
                        unsupported.join(", ")
                    );
                }
            }

            for tool in &request.tools {
                let Some(kind) = tool.surface.hosted_kind() else {
                    continue;
                };
                if tool.name != kind.as_str() {
                    bail!(
                        "provider-hosted tool '{}' must use canonical name '{}'",
                        tool.name,
                        kind.as_str()
                    );
                }
                if !matches!(tool.safety, ToolSafety::Network) {
                    bail!(
                        "provider-hosted tool '{}' must use ToolSafety::Network",
                        tool.name
                    );
                }
                if !capabilities.provider_hosted_tools.contains(&kind) {
                    bail!(
                        "model '{}' does not support provider-hosted tool '{}'",
                        request.model.model,
                        kind.as_str()
                    );
                }
            }
        }

        if !capabilities.supports_cache_hints {
            request.cache = CacheHints::default();
        }

        if !capabilities.supports_reasoning_config {
            request.reasoning = ReasoningConfig::default();
        }

        if matches!(request.response_format, ResponseFormat::JsonSchema { .. })
            && !capabilities.supports_json_schema
        {
            bail!(
                "model '{}' does not support JSON schema responses",
                request.model.model
            );
        }

        if let Some(max_input_tokens) = capabilities.max_input_tokens {
            request.limits.max_input_tokens = Some(
                request
                    .limits
                    .max_input_tokens
                    .map_or(max_input_tokens, |limit| limit.min(max_input_tokens)),
            );
        }
        if let Some(max_output_tokens) = capabilities.max_output_tokens {
            request.limits.max_output_tokens = Some(
                request
                    .limits
                    .max_output_tokens
                    .map_or(max_output_tokens, |limit| limit.min(max_output_tokens)),
            );
        }

        Ok(request)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{
        domain::{
            HostedToolConfig, HostedToolKind, ModelRef, ToolSafety, ToolSpec, ToolSurface,
            WebSearchHostedToolConfig,
        },
        model_standard::{CanonicalMessage, MessageRole},
    };

    #[test]
    fn model_without_tools_releases_the_whole_discarded_catalog() {
        let tools = (0..512)
            .map(|index| {
                ToolSpec::new(
                    format!("lookup_{index}"),
                    "Look up public workspace notes",
                    json!({"type": "object", "properties": {"name": {"type": "string"}}}),
                    ToolSafety::ReadOnly,
                )
            })
            .collect::<Vec<_>>();
        let capacity = tools.capacity();
        assert!(capacity >= 512);
        let address = tools.as_ptr();
        let mut request = CanonicalModelRequest::new(
            ModelRef::new("local", "text"),
            vec![CanonicalMessage::text(
                MessageRole::User,
                "explain these notes",
            )],
        )
        .with_tools(tools);
        request.tool_choice = ToolChoice::Required;
        let expected_with_tools = serde_json::to_vec(&request).unwrap();
        let mut expected_without = request.clone();
        expected_without.tools.clear();
        expected_without.tool_choice = ToolChoice::None;
        let expected_without = serde_json::to_vec(&expected_without).unwrap();

        let supported = RequestShaper
            .shape(request, &ModelCapabilities::empty().with_tools(true))
            .unwrap();
        assert_eq!(supported.tools.as_ptr(), address);
        assert_eq!(serde_json::to_vec(&supported).unwrap(), expected_with_tools);
        let shaped = RequestShaper
            .shape(supported, &ModelCapabilities::empty())
            .unwrap();
        assert_eq!(serde_json::to_vec(&shaped).unwrap(), expected_without);
        let slot = std::mem::size_of::<ToolSpec>();
        eprintln!(
            "discarded tool catalog: slots {capacity}→{}, backing bytes {}→{}",
            shaped.tools.capacity(),
            capacity * slot,
            shaped.tools.capacity() * slot,
        );
        assert_eq!(
            shaped.tools.capacity(),
            0,
            "unused tool catalog was retained"
        );
    }

    #[test]
    fn native_compaction_requires_an_explicit_model_capability() {
        let request = CanonicalModelRequest::new(ModelRef::new("provider", "native"), vec![])
            .with_operation(ModelOperation::Compact);
        let error = RequestShaper
            .shape(request.clone(), &ModelCapabilities::empty())
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("does not support native compaction")
        );
        let shaped = RequestShaper
            .shape(request, &ModelCapabilities::empty().with_compaction(true))
            .unwrap();
        assert_eq!(shaped.operation, ModelOperation::Compact);
    }

    #[test]
    fn output_limit_uses_explicit_request_and_model_capability() {
        for (requested, available, expected) in [
            (None, None, None),
            (None, Some(384_000), Some(384_000)),
            (Some(1_024), Some(384_000), Some(1_024)),
            (Some(1_024), None, Some(1_024)),
            (Some(384_000), Some(64_000), Some(64_000)),
        ] {
            let mut request = CanonicalModelRequest::new(
                ModelRef::new("local", "model"),
                vec![CanonicalMessage::text(MessageRole::User, "answer")],
            );
            assert_eq!(request.limits.max_output_tokens, None);
            request.limits.max_output_tokens = requested;
            let shaped = RequestShaper
                .shape(
                    request,
                    &ModelCapabilities::empty().with_max_output_tokens(available),
                )
                .unwrap();
            assert_eq!(shaped.limits.max_output_tokens, expected);
        }
    }

    #[test]
    fn recorded_explicit_output_limit_survives_deserialization_and_shaping() {
        let mut request = CanonicalModelRequest::new(
            ModelRef::new("local", "model"),
            vec![CanonicalMessage::text(MessageRole::User, "answer")],
        );
        request.limits.max_output_tokens = Some(16_384);
        let stored = serde_json::to_value(request).unwrap();
        let restored: CanonicalModelRequest = serde_json::from_value(stored).unwrap();
        let shaped = RequestShaper
            .shape(
                restored,
                &ModelCapabilities::empty().with_max_output_tokens(Some(384_000)),
            )
            .unwrap();
        assert_eq!(shaped.limits.max_output_tokens, Some(16_384));
    }

    #[test]
    fn freeform_tools_require_explicit_model_capability() {
        let request = CanonicalModelRequest::new(
            ModelRef::new("openai", "custom-proxy-model"),
            vec![CanonicalMessage::text(MessageRole::User, "edit")],
        )
        .with_tools(vec![
            ToolSpec::new(
                "apply_patch",
                "Apply a patch",
                json!({}),
                ToolSafety::WritesFiles,
            )
            .with_surface(ToolSurface::freeform_lark("start: \"*** Begin Patch\"")),
        ]);

        let error = RequestShaper
            .shape(
                request.clone(),
                &ModelCapabilities::empty().with_tools(true),
            )
            .expect_err("freeform must be opt-in");
        assert!(
            error
                .to_string()
                .contains("does not support freeform tools")
        );
        assert!(error.to_string().contains("apply_patch"));

        let shaped = RequestShaper
            .shape(
                request,
                &ModelCapabilities::empty()
                    .with_tools(true)
                    .with_freeform_tools(true),
            )
            .expect("explicit freeform capability");
        assert!(matches!(
            shaped.tools[0].surface,
            ToolSurface::Freeform { .. }
        ));
    }

    #[test]
    fn strict_json_schema_requires_model_capability() {
        let request = CanonicalModelRequest::new(
            ModelRef::new("openai", "unknown-model"),
            vec![CanonicalMessage::text(MessageRole::User, "answer")],
        )
        .with_response_format(ResponseFormat::JsonSchema {
            name: "answer".to_owned(),
            schema: json!({ "type": "object" }),
            strict: true,
        });

        let error = RequestShaper
            .shape(request.clone(), &ModelCapabilities::empty())
            .unwrap_err();
        assert!(error.to_string().contains("does not support JSON schema"));

        let shaped = RequestShaper
            .shape(request, &ModelCapabilities::empty().with_json_schema(true))
            .unwrap();
        assert!(matches!(
            shaped.response_format,
            ResponseFormat::JsonSchema { strict: true, .. }
        ));
    }

    #[test]
    fn unsupported_cache_hints_drop_routing_key_with_the_hints() {
        let request = CanonicalModelRequest::new(
            ModelRef::new("local", "model"),
            vec![CanonicalMessage::text(MessageRole::User, "answer")],
        )
        .with_cache(CacheHints::new(true, true).with_routing_key("session-1"));

        let shaped = RequestShaper
            .shape(request, &ModelCapabilities::empty())
            .unwrap();

        assert_eq!(shaped.cache, CacheHints::default());
    }

    #[test]
    fn provider_hosted_tools_require_explicit_model_capability() {
        let request = CanonicalModelRequest::new(
            ModelRef::new("openai", "custom-proxy-model"),
            vec![CanonicalMessage::text(MessageRole::User, "search")],
        )
        .with_tools(vec![
            ToolSpec::new(
                "web_search",
                "Search the web",
                json!({ "type": "object" }),
                ToolSafety::Network,
            )
            .with_surface(ToolSurface::provider_hosted(HostedToolConfig::WebSearch {
                config: WebSearchHostedToolConfig::default(),
            })),
        ]);

        let error = RequestShaper
            .shape(
                request.clone(),
                &ModelCapabilities::empty().with_tools(true),
            )
            .expect_err("provider-hosted tools must be capability-gated");
        assert!(
            error
                .to_string()
                .contains("does not support provider-hosted tool 'web_search'")
        );

        let shaped = RequestShaper
            .shape(
                request,
                &ModelCapabilities::empty()
                    .with_tools(true)
                    .with_provider_hosted_tools(vec![HostedToolKind::WebSearch]),
            )
            .expect("explicit hosted-tool capability");
        assert!(matches!(
            shaped.tools[0].surface,
            ToolSurface::ProviderHosted { .. }
        ));
    }
}
