use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::{
    domain::{CompactionUserMessageReplacement, HistoryCompactionReport},
    model_standard::{CanonicalMessage, CanonicalModelRequest},
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ContextPreparationInput {
    pub messages: Vec<CanonicalMessage>,
    /// Optional model controls for strategies which need auxiliary generation.
    #[serde(deserialize_with = "Option::deserialize")]
    pub request: Option<CanonicalModelRequest>,
    pub token_estimate: Option<u32>,
    /// Сырой потолок контекстного окна модели. Способ использования определяет
    /// выбранная стратегия подготовки. `None` — если окно неизвестно.
    pub window_tokens: Option<u32>,
    pub reason: Option<String>,
}

impl ContextPreparationInput {
    pub fn new(messages: Vec<CanonicalMessage>, request: Option<CanonicalModelRequest>) -> Self {
        Self {
            messages,
            request,
            token_estimate: None,
            window_tokens: None,
            reason: None,
        }
    }

    /// Split the source request once. Strategies receive the complete model
    /// controls and one authoritative copy of the material to prepare.
    pub fn from_request(mut request: CanonicalModelRequest) -> Self {
        let messages = std::mem::take(&mut request.messages);
        Self::new(messages, Some(request))
    }

    pub fn with_reason(mut self, reason: impl Into<String>) -> Self {
        self.reason = Some(reason.into());
        self
    }

    pub fn with_token_estimate(mut self, token_estimate: Option<u32>) -> Self {
        self.token_estimate = token_estimate;
        self
    }

    pub fn with_window_tokens(mut self, window_tokens: Option<u32>) -> Self {
        self.window_tokens = window_tokens;
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ContextPreparationOutput {
    pub messages: Vec<CanonicalMessage>,
    /// Explicit replacements of accepted user inputs. Contents must never be
    /// rewritten under an existing message identity.
    pub user_message_replacements: Vec<CompactionUserMessageReplacement>,
    pub changed: bool,
    pub summary: Option<String>,
    pub token_estimate: Option<u32>,
    /// Module's estimate for the original input, if it computed one itself.
    /// Otherwise the report retains the estimate supplied in ContextPreparationInput.
    pub original_token_estimate: Option<u32>,
    /// Token-based trigger, if applicable to this preparation strategy.
    pub trigger_tokens: Option<u32>,
    /// Descriptive module-defined labels; consumers must not dispatch on them.
    pub summary_source: Option<String>,
    pub skipped_reason: Option<String>,
    /// Opaque diagnostics. Never overrides the typed result or message counts.
    pub metadata: serde_json::Value,
}

/// Diagnostics for an unchanged preparation candidate, without copying its messages.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ContextPreparationDiagnostics {
    pub token_estimate: Option<u32>,
    pub original_token_estimate: Option<u32>,
    pub trigger_tokens: Option<u32>,
    pub summary_source: Option<String>,
    pub skipped_reason: Option<String>,
    pub metadata: serde_json::Value,
}

impl ContextPreparationOutput {
    pub fn diagnostics(&self) -> ContextPreparationDiagnostics {
        ContextPreparationDiagnostics {
            token_estimate: self.token_estimate,
            original_token_estimate: self.original_token_estimate,
            trigger_tokens: self.trigger_tokens,
            summary_source: self.summary_source.clone(),
            skipped_reason: self.skipped_reason.clone(),
            metadata: self.metadata.clone(),
        }
    }

    pub(crate) fn set_diagnostics(&mut self, diagnostics: &ContextPreparationDiagnostics) {
        self.token_estimate = diagnostics.token_estimate;
        self.original_token_estimate = diagnostics.original_token_estimate;
        self.trigger_tokens = diagnostics.trigger_tokens;
        self.summary_source = diagnostics.summary_source.clone();
        self.skipped_reason = diagnostics.skipped_reason.clone();
        self.metadata = diagnostics.metadata.clone();
    }

    pub fn changed(messages: Vec<CanonicalMessage>, summary: impl Into<Option<String>>) -> Self {
        Self {
            messages,
            changed: true,
            user_message_replacements: Vec::new(),
            summary: summary.into(),
            token_estimate: None,
            original_token_estimate: None,
            trigger_tokens: None,
            summary_source: None,
            skipped_reason: None,
            metadata: serde_json::Value::Null,
        }
    }

    pub fn unchanged(messages: Vec<CanonicalMessage>) -> Self {
        Self {
            messages,
            changed: false,
            user_message_replacements: Vec::new(),
            summary: None,
            token_estimate: None,
            original_token_estimate: None,
            trigger_tokens: None,
            summary_source: None,
            skipped_reason: None,
            metadata: serde_json::Value::Null,
        }
    }
}

impl HistoryCompactionReport {
    pub fn from_context_preparation_output(
        input: &ContextPreparationInput,
        output: &ContextPreparationOutput,
    ) -> Self {
        Self::from_context_preparation_summary(
            input.reason.clone(),
            input.messages.len(),
            input.token_estimate,
            output,
        )
    }

    /// Builds the same report without retaining the full preparation input.
    pub fn from_context_preparation_summary(
        reason: Option<String>,
        input_messages: usize,
        token_estimate: Option<u32>,
        output: &ContextPreparationOutput,
    ) -> Self {
        Self {
            changed: output.changed,
            user_message_replacements: output.user_message_replacements.clone(),
            reason,
            input_messages,
            output_messages: output.messages.len(),
            original_token_estimate: output.original_token_estimate.or(token_estimate),
            output_token_estimate: output.token_estimate,
            trigger_tokens: output.trigger_tokens,
            summary_source: output.summary_source.clone(),
            skipped_reason: output.skipped_reason.clone(),
            summary: output.summary.clone(),
            metadata: output.metadata.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ContextPreparationTarget {
    pub execution_id: crate::domain::ExecutionId,
    pub revision: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ContextPreparationResult {
    pub output: ContextPreparationOutput,
    #[serde(deserialize_with = "Option::deserialize")]
    pub target: Option<ContextPreparationTarget>,
}

/// Host-owned orchestration of the ordered preparation hook chain.
#[async_trait]
pub trait ContextPreparation: Send + Sync {
    async fn prepare(&self, input: ContextPreparationInput) -> Result<ContextPreparationResult>;
}

/// Compose into a disposable, owned event output. The caller discards it on error.
pub(crate) fn compose_outputs_in_place(
    input: &ContextPreparationInput,
    previous: &mut ContextPreparationOutput,
    candidate: &ContextPreparationOutput,
) -> Result<()> {
    let mut previous_messages = std::collections::HashMap::with_capacity(previous.messages.len());
    for message in &previous.messages {
        previous_messages.entry(message.id).or_insert(message);
    }
    for message in &candidate.messages {
        if let Some(old) = previous_messages.get(&message.id) {
            anyhow::ensure!(
                *old == message,
                "context preparation changes a preceding hook message identity"
            );
        }
    }
    let mut material: Vec<_> = previous.messages.iter().collect();
    if candidate.changed {
        let mut known = previous_messages
            .keys()
            .copied()
            .collect::<std::collections::HashSet<_>>();
        for message in &input.messages {
            if known.insert(message.id) {
                material.push(message);
            }
        }
    }
    super::compaction_validation::validate_material(material.iter().copied(), candidate)?;
    let roots = previous
        .user_message_replacements
        .iter()
        .map(|mapping| (mapping.replacement_message_id, mapping.source_message_id))
        .collect::<std::collections::HashMap<_, _>>();
    let candidate_ids = candidate
        .messages
        .iter()
        .map(|message| message.id)
        .collect::<std::collections::HashSet<_>>();
    let mut replacements: Vec<_> = previous
        .user_message_replacements
        .iter()
        .filter(|mapping| candidate_ids.contains(&mapping.replacement_message_id))
        .cloned()
        .collect();
    let original_ids = input
        .messages
        .iter()
        .map(|message| message.id)
        .collect::<std::collections::HashSet<_>>();
    for replacement in &candidate.user_message_replacements {
        let root = roots
            .get(&replacement.source_message_id)
            .copied()
            .or_else(|| {
                original_ids
                    .contains(&replacement.source_message_id)
                    .then_some(replacement.source_message_id)
            });
        if let Some(source_message_id) = root {
            replacements.push(crate::domain::CompactionUserMessageReplacement {
                source_message_id,
                replacement_message_id: replacement.replacement_message_id,
            });
        }
    }
    let was_changed = previous.changed;
    let original_estimate = previous.original_token_estimate;
    if candidate.changed || !was_changed {
        *previous = candidate.clone();
    }
    previous.user_message_replacements = replacements;
    if was_changed {
        previous.original_token_estimate = original_estimate.or(input.token_estimate);
    }
    super::validate_context_preparation_output(input, previous)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        contracts::{HookEvent, HookResponse, apply_hook_response},
        domain::{ModelRef, new_execution_id},
        model_standard::MessageRole,
    };
    use serde_json::json;

    fn input() -> ContextPreparationInput {
        ContextPreparationInput::new(
            vec![CanonicalMessage::text(MessageRole::User, "source")],
            None,
        )
    }

    #[test]
    fn model_free_preparation_is_explicit_and_rejects_old_slot_payload() {
        let input = input();
        let value = serde_json::to_value(&input).unwrap();
        assert!(value["request"].is_null());
        assert_eq!(
            serde_json::from_value::<ContextPreparationInput>(value.clone()).unwrap(),
            input
        );
        let mut missing = value.clone();
        missing.as_object_mut().unwrap().remove("request");
        assert!(serde_json::from_value::<ContextPreparationInput>(missing).is_err());
        for field in ["task", "config"] {
            let mut invalid = value.clone();
            invalid[field] = json!({});
            assert!(serde_json::from_value::<ContextPreparationInput>(invalid).is_err());
        }
    }

    #[test]
    fn absent_host_model_descriptor_means_unknown_capability() {
        let input = input();
        let event = HookEvent::BeforeContext {
            output: ContextPreparationOutput::unchanged(input.messages.clone()),
            input,
            model_capabilities: None,
            target: None,
        };
        let mut value = serde_json::to_value(&event).unwrap();
        assert!(value["model_capabilities"].is_null());
        value.as_object_mut().unwrap().remove("model_capabilities");
        assert_eq!(serde_json::from_value::<HookEvent>(value).unwrap(), event);
    }

    #[test]
    fn request_template_retains_model_controls_without_owning_material() {
        let mut input = input();
        let mut request = CanonicalModelRequest::new(ModelRef::new("fake", "model"), vec![]);
        request.cache.routing_key = Some("routing".into());
        request.limits.max_output_tokens = Some(321);
        input.request = Some(request);
        let decoded: ContextPreparationInput =
            serde_json::from_value(serde_json::to_value(&input).unwrap()).unwrap();
        assert_eq!(decoded, input);
        assert_eq!(decoded.messages.len(), 1);
        assert!(decoded.request.unwrap().messages.is_empty());
    }

    #[test]
    fn hook_preparation_cannot_replace_its_bound_target_or_source_identity() {
        let input = input();
        let output = ContextPreparationOutput::unchanged(input.messages.clone());
        let target = Some(ContextPreparationTarget {
            execution_id: new_execution_id(),
            revision: 7,
        });
        let event = HookEvent::BeforeContext {
            model_capabilities: None,
            input: input.clone(),
            output: output.clone(),
            target: target.clone(),
        };
        let mut invalid = output.clone();
        invalid.messages[0] = CanonicalMessage::text(MessageRole::User, "rewritten");
        invalid.messages[0].id = input.messages[0].id;
        invalid.changed = true;
        assert!(
            apply_hook_response(
                &event,
                &HookResponse::ContextPreparation { output: invalid }
            )
            .is_err()
        );
        let fresh = CanonicalMessage::text(MessageRole::User, "first hook summary");
        let previous =
            ContextPreparationOutput::changed(vec![fresh.clone(), input.messages[0].clone()], None);
        let mut rewritten = previous.clone();
        rewritten.messages[0].parts[0].payload = crate::model_standard::ContentPart::Text {
            text: "rewritten by second hook".into(),
        };
        let intermediate = HookEvent::BeforeContext {
            model_capabilities: None,
            input: input.clone(),
            output: previous,
            target: target.clone(),
        };
        assert!(
            apply_hook_response(
                &intermediate,
                &HookResponse::ContextPreparation { output: rewritten }
            )
            .is_err()
        );
        let accepted =
            apply_hook_response(&event, &HookResponse::ContextPreparation { output }).unwrap();
        assert_eq!(accepted, event);
        let value = json!({"action":"context_preparation", "output":ContextPreparationOutput::unchanged(input.messages),"target":target});
        assert!(serde_json::from_value::<HookResponse>(value).is_err());
    }

    #[test]
    fn ordered_preparation_composes_user_derivations_back_to_root() {
        use crate::model_standard::{CanonicalPart, ContentPart, PartProvenance, PartScope};
        let input = input().with_token_estimate(Some(100));
        let derived = |text: &str| {
            CanonicalMessage::from_parts(
                MessageRole::User,
                vec![CanonicalPart::new(
                    PartProvenance::Compactor,
                    PartScope::Conversation,
                    ContentPart::Text { text: text.into() },
                )],
            )
        };
        let first = derived("first summary");
        let second = derived("second summary");
        let mut first_output = ContextPreparationOutput::changed(vec![first.clone()], None);
        first_output.original_token_estimate = Some(123);
        first_output
            .user_message_replacements
            .push(CompactionUserMessageReplacement {
                source_message_id: input.messages[0].id,
                replacement_message_id: first.id,
            });
        let original = HookEvent::BeforeContext {
            model_capabilities: None,
            input: input.clone(),
            output: ContextPreparationOutput::unchanged(input.messages.clone()),
            target: None,
        };
        let after_first = apply_hook_response(
            &original,
            &HookResponse::ContextPreparation {
                output: first_output,
            },
        )
        .unwrap();
        let mut second_output = ContextPreparationOutput::changed(vec![second.clone()], None);
        second_output.original_token_estimate = Some(50);
        second_output
            .user_message_replacements
            .push(CompactionUserMessageReplacement {
                source_message_id: first.id,
                replacement_message_id: second.id,
            });
        let after_second = apply_hook_response(
            &after_first,
            &HookResponse::ContextPreparation {
                output: second_output,
            },
        )
        .unwrap();
        let HookEvent::BeforeContext { output, .. } = &after_second else {
            panic!()
        };
        assert_eq!(output.original_token_estimate, Some(123));
        assert_eq!(
            output.user_message_replacements,
            vec![CompactionUserMessageReplacement {
                source_message_id: input.messages[0].id,
                replacement_message_id: second.id
            }]
        );
        let final_event = apply_hook_response(
            &after_second,
            &HookResponse::ContextPreparation {
                output: ContextPreparationOutput::unchanged(vec![second]),
            },
        )
        .unwrap();
        assert_eq!(final_event, after_second);
    }

    #[test]
    fn typed_diagnostics_are_strict_and_metadata_does_not_override_report() {
        let input = input()
            .with_reason("codex_pre_turn")
            .with_token_estimate(Some(64));
        let mut output = ContextPreparationOutput::unchanged(input.messages.clone());
        output.token_estimate = Some(12);
        output.metadata = json!({"input_messages":999,"trigger_tokens":999});
        let report = HistoryCompactionReport::from_context_preparation_output(&input, &output);
        assert_eq!(report.input_messages, 1);
        assert_eq!(report.output_token_estimate, Some(12));
        assert_eq!(report.original_token_estimate, Some(64));
        assert_eq!(report.trigger_tokens, None);
        assert_eq!(report.reason.as_deref(), Some("codex_pre_turn"));

        let summary = |output: &ContextPreparationOutput| {
            HistoryCompactionReport::from_context_preparation_summary(
                input.reason.clone(),
                input.messages.len(),
                input.token_estimate,
                output,
            )
        };
        assert_eq!(summary(&output), report);
        output.original_token_estimate = Some(96);
        assert_eq!(summary(&output).original_token_estimate, Some(96));
        assert_eq!(
            summary(&output),
            HistoryCompactionReport::from_context_preparation_output(&input, &output)
        );

        let valid = serde_json::to_value(HookResponse::ContextPreparation { output }).unwrap();
        for (field, value) in [
            ("original_token_estimate", json!(-1)),
            ("trigger_tokens", json!("80")),
            ("summary_source", json!([])),
            ("skipped_reason", json!(false)),
        ] {
            let mut invalid = valid.clone();
            invalid["output"][field] = value;
            assert!(serde_json::from_value::<HookResponse>(invalid).is_err());
        }
    }
}

#[cfg(test)]
#[path = "context_preparation/allocation_tests.rs"]
mod allocation_tests;

#[cfg(test)]
mod diagnostic_response_tests {
    use super::*;
    use crate::{
        contracts::{HookEvent, HookResponse, apply_hook_response},
        model_standard::MessageRole,
    };

    #[test]
    fn diagnostics_preserve_the_preceding_candidate_and_match_full_response() {
        let message = CanonicalMessage::text(MessageRole::User, "accepted material".repeat(500));
        let input = ContextPreparationInput::new(vec![message.clone()], None)
            .with_token_estimate(Some(500));
        for changed in [false, true] {
            let mut output = if changed {
                ContextPreparationOutput::changed(vec![message.clone()], Some("summary".into()))
            } else {
                ContextPreparationOutput::unchanged(vec![message.clone()])
            };
            output.token_estimate = Some(100);
            let event = HookEvent::BeforeContext {
                input: input.clone(),
                output: output.clone(),
                model_capabilities: None,
                target: None,
            };
            output.token_estimate = Some(80);
            output.skipped_reason = Some("below_trigger_threshold".into());
            output.metadata = serde_json::json!({"estimated": true});
            let response = HookResponse::ContextPreparationDiagnostics {
                diagnostics: output.diagnostics(),
            };
            let encoded = serde_json::to_string(&response).unwrap();
            assert!(!encoded.contains("accepted material"));
            let decoded: HookResponse = serde_json::from_str(&encoded).unwrap();
            let expected =
                apply_hook_response(&event, &HookResponse::ContextPreparation { output }).unwrap();
            assert_eq!(apply_hook_response(&event, &decoded).unwrap(), expected);
        }
    }
}
