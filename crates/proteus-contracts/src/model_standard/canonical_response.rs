use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::{
    domain::{ToolCall, ToolCallSurface, ToolSpec},
    model_standard::{CanonicalMessage, CanonicalModelRequest, ContentPart, MessageRole},
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct CanonicalModelResponse {
    /// Ordered provider output messages. Item boundaries and assistant phases
    /// are canonical facts: workflows must not flatten commentary and final
    /// answer items into one synthetic message.
    pub messages: Vec<CanonicalMessage>,
    pub tool_calls: Vec<ToolCall>,
    pub finish_reason: FinishReason,
    pub usage: Option<TokenUsage>,
    /// Provider explicitly controls whether this response completes the
    /// current agent turn. `None` keeps the ordinary finish-reason behavior.
    pub end_turn: Option<bool>,
    pub provider_metadata: serde_json::Value,
}

impl CanonicalModelResponse {
    pub fn new(
        message: CanonicalMessage,
        tool_calls: Vec<ToolCall>,
        finish_reason: FinishReason,
    ) -> Self {
        Self::from_messages(vec![message], tool_calls, finish_reason)
    }

    pub fn from_messages(
        messages: Vec<CanonicalMessage>,
        tool_calls: Vec<ToolCall>,
        finish_reason: FinishReason,
    ) -> Self {
        Self {
            messages,
            tool_calls,
            finish_reason,
            usage: None,
            end_turn: None,
            provider_metadata: serde_json::Value::Null,
        }
    }

    pub fn with_usage(mut self, usage: TokenUsage) -> Self {
        self.usage = Some(usage);
        self
    }

    pub fn with_end_turn(mut self, end_turn: bool) -> Self {
        self.end_turn = Some(end_turn);
        self
    }

    pub fn with_provider_metadata(mut self, metadata: serde_json::Value) -> Self {
        self.provider_metadata = metadata;
        self
    }
}

/// Проверяет provider-agnostic структурные инварианты model response до того,
/// как consumer изменит историю или исполнит tools. Request-specific
/// visibility/allowlist сюда намеренно не входит.
pub fn validate_model_response_structure(response: &CanonicalModelResponse) -> Result<(), String> {
    if response.messages.is_empty() {
        return Err("model response must contain at least one message".to_owned());
    }
    if response
        .messages
        .iter()
        .any(|message| message.role != MessageRole::Assistant)
    {
        return Err("model response messages must use assistant role".to_owned());
    }

    // Count during the mandatory result check so length errors still precede
    // duplicate IDs and mismatches, without collecting a second list of calls.
    let mut call_count = 0;
    for part in response.messages.iter().flat_map(|message| &message.parts) {
        match &part.payload {
            ContentPart::ToolResult { .. } => {
                return Err("model response messages cannot contain a tool result".to_owned());
            }
            ContentPart::ToolCall { .. } => call_count += 1,
            _ => {}
        }
    }

    match response.finish_reason {
        FinishReason::ToolCalls if response.tool_calls.is_empty() => {
            return Err(
                "model response used finish_reason=ToolCalls without tool calls".to_owned(),
            );
        }
        FinishReason::ToolCalls => {}
        FinishReason::Stop if response.tool_calls.is_empty() => {}
        FinishReason::Stop => {
            return Err("model response included tool calls with finish_reason=Stop".to_owned());
        }
        FinishReason::Length => {
            return Err("model response hit the length limit before finishing the turn".to_owned());
        }
        FinishReason::ContentFilter | FinishReason::Error | FinishReason::Unknown => {
            return Err(format!(
                "model response returned non-success finish_reason={:?}",
                response.finish_reason
            ));
        }
    }

    if call_count != response.tool_calls.len() {
        return Err(format!(
            "model response tool_calls length {} does not match assistant messages tool_call parts {}",
            response.tool_calls.len(),
            call_count
        ));
    }

    let message_tool_calls = response
        .messages
        .iter()
        .flat_map(|message| &message.parts)
        .filter_map(|part| match &part.payload {
            ContentPart::ToolCall { call } => Some(call),
            _ => None,
        });
    let mut seen_call_ids = HashSet::new();
    for (index, (response_call, message_call)) in response
        .tool_calls
        .iter()
        .zip(message_tool_calls)
        .enumerate()
    {
        if call_count > 1 && !seen_call_ids.insert(&response_call.id) {
            return Err(format!(
                "model response duplicated tool call id '{}'",
                response_call.id
            ));
        }
        if message_call != response_call {
            return Err(format!(
                "model response tool call at index {index} does not match assistant message part"
            ));
        }
    }

    Ok(())
}

/// Проверяет структурный контракт response и provider-neutral round-trip
/// surface для tools, которые были объявлены в конкретном request. Неизвестный
/// tool здесь не запрещается: visibility/failure path остаётся ответственностью
/// workflow, а совпавшее имя обязано сохранить function/freeform форму.
pub fn validate_model_response_against_request(
    request: &CanonicalModelRequest,
    response: &CanonicalModelResponse,
) -> Result<(), String> {
    ModelResponseValidationContext::from_request(request).validate_response(response)
}

/// Request-specific данные для проверки ответа без удержания истории запроса.
///
/// Создаётся из окончательного request после shaping и hooks. Заимствованный
/// context не копирует tools; `into_owned` делает независимый snapshot для
/// stream lifetime. Это не request DTO и не кэш между вызовами.
/// Новые request-specific правила добавляются сюда вместе с snapshot-полями,
/// чтобы borrowed и owned пути использовали одну реализацию проверки.
#[derive(Clone)]
pub struct ModelResponseValidationContext<'a> {
    tools: ValidationTools<'a>,
}

#[derive(Clone)]
enum ValidationTools<'a> {
    Borrowed(&'a [ToolSpec]),
    // Exact names in lookup order, with the first declared surface for each name.
    Owned(Vec<(String, Option<ToolCallSurface>)>),
}

impl<'a> ModelResponseValidationContext<'a> {
    pub fn from_request(request: &'a CanonicalModelRequest) -> Self {
        Self {
            tools: ValidationTools::Borrowed(&request.tools),
        }
    }

    pub fn into_owned(self) -> ModelResponseValidationContext<'static> {
        ModelResponseValidationContext {
            tools: ValidationTools::Owned(match self.tools {
                ValidationTools::Borrowed(tools) => {
                    let mut indexed: Vec<_> = tools
                        .iter()
                        .map(|tool| (tool.name.clone(), tool.surface.call_surface()))
                        .collect();
                    // Stable sort plus dedup keeps the first declaration,
                    // even when it has no client-call surface.
                    indexed.sort_by(|a, b| a.0.cmp(&b.0));
                    indexed.dedup_by(|a, b| a.0 == b.0);
                    indexed
                }
                ValidationTools::Owned(tools) => tools,
            }),
        }
    }

    pub fn validate_response(&self, response: &CanonicalModelResponse) -> Result<(), String> {
        validate_model_response_structure(response)?;
        for call in &response.tool_calls {
            self.validate_tool_call(call)?;
        }
        Ok(())
    }

    /// Та же tool surface для MessageCompleted и terminal response.
    /// Не заменяет workflow visibility/policy или проверку аргументов.
    pub fn validate_tool_call(&self, call: &ToolCall) -> Result<(), String> {
        match &self.tools {
            ValidationTools::Borrowed(tools) => validate_model_tool_call_surface(tools, call),
            ValidationTools::Owned(tools) => {
                let Ok(index) = tools.binary_search_by(|(name, _)| name.as_str().cmp(&call.name))
                else {
                    return Ok(());
                };
                validate_declared_surface(tools[index].1, call)
            }
        }
    }
}

/// A completed stream item and a terminal response use the same tool surface.
/// Unknown names remain the workflow's responsibility, including error outputs.
pub fn validate_model_tool_call_surface(tools: &[ToolSpec], call: &ToolCall) -> Result<(), String> {
    let Some(tool) = tools.iter().find(|tool| tool.name == call.name) else {
        return Ok(());
    };
    validate_declared_surface(tool.surface.call_surface(), call)
}

fn validate_declared_surface(
    surface: Option<ToolCallSurface>,
    call: &ToolCall,
) -> Result<(), String> {
    match surface {
        Some(expected) if call.surface != expected => Err(format!(
            "model response tool '{}' used {} surface, but request declared {} surface",
            call.name,
            call.surface.as_str(),
            expected.as_str()
        )),
        Some(_) => Ok(()),
        None => Err(format!(
            "model response returned provider-hosted tool '{}' as a client-executed {} call",
            call.name,
            call.surface.as_str()
        )),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[non_exhaustive]
pub enum FinishReason {
    Stop,
    ToolCalls,
    Length,
    ContentFilter,
    Error,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct TokenUsage {
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub cached_input_tokens: Option<u32>,
    pub cache_creation_input_tokens: Option<u32>,
    pub reasoning_output_tokens: Option<u32>,
}

impl TokenUsage {
    pub fn new(input_tokens: u32, output_tokens: u32) -> Self {
        Self {
            input_tokens,
            output_tokens,
            cached_input_tokens: None,
            cache_creation_input_tokens: None,
            reasoning_output_tokens: None,
        }
    }

    pub fn with_cached_input_tokens(mut self, tokens: Option<u32>) -> Self {
        self.cached_input_tokens = tokens;
        self
    }

    pub fn with_cache_creation_input_tokens(mut self, tokens: Option<u32>) -> Self {
        self.cache_creation_input_tokens = tokens;
        self
    }

    pub fn with_reasoning_output_tokens(mut self, tokens: Option<u32>) -> Self {
        self.reasoning_output_tokens = tokens;
        self
    }

    /// Прибавляет usage другого model-запроса к аккумулятору. Единый сумматор
    /// для всех потребителей: опциональные
    /// категории суммируются, если хотя бы одна сторона их знает.
    pub fn accumulate(&mut self, other: &TokenUsage) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cached_input_tokens =
            sum_optional_tokens(self.cached_input_tokens, other.cached_input_tokens);
        self.cache_creation_input_tokens = sum_optional_tokens(
            self.cache_creation_input_tokens,
            other.cache_creation_input_tokens,
        );
        self.reasoning_output_tokens =
            sum_optional_tokens(self.reasoning_output_tokens, other.reasoning_output_tokens);
    }

    /// Суммарный spend запроса: input + output. Основа token-бюджетов.
    pub fn total_tokens(&self) -> u64 {
        u64::from(self.input_tokens) + u64::from(self.output_tokens)
    }
}

fn sum_optional_tokens(left: Option<u32>, right: Option<u32>) -> Option<u32> {
    match (left, right) {
        (None, None) => None,
        (some, None) => some,
        (None, some) => some,
        (Some(left), Some(right)) => Some(left.saturating_add(right)),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{
        domain::{
            HostedToolConfig, ModelRef, ToolCallSurface, ToolSafety, ToolSpec, ToolSurface,
            WebSearchHostedToolConfig, new_call_id,
        },
        model_standard::{ContentPart, MessagePhase},
    };

    fn response_with_call(call: ToolCall) -> CanonicalModelResponse {
        CanonicalModelResponse::new(
            CanonicalMessage::new(
                MessageRole::Assistant,
                vec![ContentPart::ToolCall { call: call.clone() }],
            ),
            vec![call],
            FinishReason::ToolCalls,
        )
    }

    fn freeform_request() -> CanonicalModelRequest {
        CanonicalModelRequest::new(
            ModelRef::new("openai", "model"),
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
        ])
    }

    #[test]
    fn owned_lookup_matches_borrowed_with_duplicate_and_case_distinct_names() {
        let spec = |name| ToolSpec::new(name, "fixture", json!({}), ToolSafety::ReadOnly);
        let freeform = spec("Note").with_surface(ToolSurface::freeform_lark("start: \"note\""));
        let hosted = spec("search_summary").with_surface(ToolSurface::provider_hosted(
            HostedToolConfig::WebSearch {
                config: WebSearchHostedToolConfig::default(),
            },
        ));
        let request = CanonicalModelRequest::new(
            ModelRef::new("fixture", "model"),
            vec![CanonicalMessage::text(MessageRole::User, "notes")],
        )
        .with_tools(vec![
            spec("zeta"),
            freeform,
            spec("Note"),
            spec("note"),
            hosted,
            spec("search_summary"),
            spec("alpha"),
        ]);
        let borrowed = ModelResponseValidationContext::from_request(&request);
        let owned = borrowed.clone().into_owned();
        for (name, surface, passes) in [
            ("Note", ToolCallSurface::Freeform, true),
            ("Note", ToolCallSurface::Function, false),
            ("note", ToolCallSurface::Function, true),
            ("search_summary", ToolCallSurface::Function, false),
            ("not", ToolCallSurface::Function, true),
            ("alpha", ToolCallSurface::Function, true),
            ("zeta", ToolCallSurface::Function, true),
            ("other", ToolCallSurface::Function, true),
        ] {
            let call = ToolCall::new(new_call_id(), name, json!({})).with_surface(surface);
            let expected = borrowed.validate_tool_call(&call);
            assert_eq!(expected.is_ok(), passes);
            assert_eq!(owned.validate_tool_call(&call), expected);
            assert_eq!(
                owned.clone().into_owned().validate_tool_call(&call),
                expected
            );
        }
    }

    #[test]
    fn response_surface_must_match_the_requested_tool_surface() {
        let request = freeform_request();
        let call = ToolCall::new(new_call_id(), "apply_patch", json!(""))
            .with_surface(ToolCallSurface::Function)
            .with_raw_arguments("");

        let error = validate_model_response_against_request(&request, &response_with_call(call))
            .expect_err("function/freeform mismatch must fail");
        assert!(error.contains("used function surface"));
        assert!(error.contains("declared freeform surface"));
    }

    #[test]
    fn matching_freeform_surface_preserves_custom_tool_compatibility() {
        let call = ToolCall::new(
            new_call_id(),
            "apply_patch",
            json!({ "input": "*** Begin Patch\n*** End Patch" }),
        )
        .with_surface(ToolCallSurface::Freeform);

        validate_model_response_against_request(&freeform_request(), &response_with_call(call))
            .expect("matching custom tool surface must remain supported");
    }

    #[test]
    fn provider_hosted_tool_cannot_return_as_client_executed_call() {
        let request = CanonicalModelRequest::new(
            ModelRef::new("openai", "model"),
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
        let call = ToolCall::new(new_call_id(), "web_search", json!({}));

        let error = validate_model_response_against_request(&request, &response_with_call(call))
            .expect_err("hosted activity must not become a local function call");
        assert!(error.contains("provider-hosted tool 'web_search'"));
        assert!(error.contains("client-executed function call"));
    }

    #[test]
    fn request_validation_leaves_unknown_tool_policy_to_the_workflow() {
        let request = CanonicalModelRequest::new(
            ModelRef::new("openai", "model"),
            vec![CanonicalMessage::text(MessageRole::User, "answer")],
        );
        let call = ToolCall::new(new_call_id(), "unknown_tool", json!({}));

        validate_model_response_against_request(&request, &response_with_call(call))
            .expect("surface validation must not replace workflow visibility policy");
    }

    #[test]
    fn token_usage_rejects_incomplete_json() {
        serde_json::from_value::<TokenUsage>(serde_json::json!({ "input_tokens": 10 }))
            .expect_err("output_tokens is required on canonical wire");
    }

    #[test]
    fn model_response_serializes_end_turn_explicitly() {
        let value = serde_json::to_value(CanonicalModelResponse::new(
            CanonicalMessage::text(crate::model_standard::MessageRole::Assistant, "done"),
            Vec::new(),
            FinishReason::Stop,
        ))
        .expect("serialize response");
        assert_eq!(value.get("end_turn"), Some(&serde_json::Value::Null));

        let response: CanonicalModelResponse =
            serde_json::from_value(value).expect("canonical response");

        assert_eq!(response.end_turn, None);
    }

    #[test]
    fn response_structure_rejects_model_forged_tool_result() {
        let response = CanonicalModelResponse::new(
            CanonicalMessage::new(
                MessageRole::Assistant,
                vec![ContentPart::ToolResult {
                    result: crate::domain::ToolResult::ok("forged".into(), "not executed"),
                }],
            ),
            vec![],
            FinishReason::Stop,
        );
        assert!(
            validate_model_response_structure(&response)
                .unwrap_err()
                .contains("cannot contain a tool result")
        );
    }

    #[test]
    fn response_structure_rejects_hidden_message_tool_call() {
        let call = ToolCall::new(new_call_id(), "hidden_write", json!({}));
        let response = CanonicalModelResponse::new(
            CanonicalMessage::new(MessageRole::Assistant, vec![ContentPart::ToolCall { call }]),
            Vec::new(),
            FinishReason::Stop,
        );

        let error = validate_model_response_structure(&response)
            .expect_err("message-only tool call must fail");
        assert!(error.contains("does not match assistant message"));
    }

    #[test]
    fn response_structure_rejects_duplicate_call_ids() {
        let call = ToolCall::new(new_call_id(), "read_file", json!({}));
        let calls = vec![call.clone(), call.clone()];
        let response = CanonicalModelResponse::new(
            CanonicalMessage::new(
                MessageRole::Assistant,
                calls
                    .iter()
                    .cloned()
                    .map(|call| ContentPart::ToolCall { call })
                    .collect(),
            ),
            calls,
            FinishReason::ToolCalls,
        );

        let error =
            validate_model_response_structure(&response).expect_err("duplicate ids must fail");
        assert!(error.contains("duplicated tool call id"));
    }

    #[test]
    fn response_structure_rejects_stop_with_tool_calls() {
        let call = ToolCall::new(new_call_id(), "read_file", json!({}));
        let response = CanonicalModelResponse::new(
            CanonicalMessage::new(
                MessageRole::Assistant,
                vec![ContentPart::ToolCall { call: call.clone() }],
            ),
            vec![call],
            FinishReason::Stop,
        );

        let error =
            validate_model_response_structure(&response).expect_err("Stop with calls must fail");
        assert!(error.contains("finish_reason=Stop"));
    }

    #[test]
    fn response_structure_preserves_ordered_assistant_phases() {
        let response = CanonicalModelResponse::from_messages(
            vec![
                CanonicalMessage::text(MessageRole::Assistant, "working")
                    .with_phase(MessagePhase::Commentary),
                CanonicalMessage::text(MessageRole::Assistant, "done")
                    .with_phase(MessagePhase::FinalAnswer),
            ],
            Vec::new(),
            FinishReason::Stop,
        );

        validate_model_response_structure(&response).expect("ordered assistant messages");
        let value = serde_json::to_value(&response).expect("response JSON");
        assert_eq!(value["messages"][0]["phase"], "commentary");
        assert_eq!(value["messages"][1]["phase"], "final_answer");
        assert!(value.get("message").is_none());
    }

    #[test]
    fn response_wire_rejects_the_removed_singular_message_shape() {
        let response = CanonicalModelResponse::new(
            CanonicalMessage::text(MessageRole::Assistant, "done"),
            Vec::new(),
            FinishReason::Stop,
        );
        let mut value = serde_json::to_value(response).expect("response JSON");
        let object = value.as_object_mut().expect("response object");
        let message = object
            .remove("messages")
            .and_then(|messages| messages.as_array().and_then(|items| items.first().cloned()))
            .expect("first response message");
        object.insert("message".to_owned(), message);

        serde_json::from_value::<CanonicalModelResponse>(value)
            .expect_err("singular model response shape must not have a compatibility reader");
    }

    #[test]
    fn response_structure_rejects_an_empty_message_vector() {
        let response =
            CanonicalModelResponse::from_messages(Vec::new(), Vec::new(), FinishReason::Stop);

        let error = validate_model_response_structure(&response)
            .expect_err("model response must retain at least one output message");
        assert!(error.contains("at least one message"));
    }

    #[test]
    fn response_calls_keep_cross_message_order_and_length_error_priority() {
        let a = ToolCall::new(new_call_id(), "a", json!({}));
        let b = ToolCall::new(new_call_id(), "b", json!({}));
        let mut response = CanonicalModelResponse::from_messages(
            vec![
                CanonicalMessage::new(
                    MessageRole::Assistant,
                    vec![ContentPart::ToolCall { call: a.clone() }],
                ),
                CanonicalMessage::text(MessageRole::Assistant, "next"),
                CanonicalMessage::new(
                    MessageRole::Assistant,
                    vec![ContentPart::ToolCall { call: b.clone() }],
                ),
            ],
            vec![a, b],
            FinishReason::ToolCalls,
        );
        validate_model_response_structure(&response).unwrap();
        response.tool_calls.swap(0, 1);
        assert!(
            validate_model_response_structure(&response)
                .unwrap_err()
                .contains("at index 0")
        );
        response.tool_calls.pop();
        assert!(
            validate_model_response_structure(&response)
                .unwrap_err()
                .contains("length 1 does not match assistant messages tool_call parts 2")
        );
    }
}
