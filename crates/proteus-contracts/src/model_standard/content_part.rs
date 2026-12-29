use std::path::PathBuf;

mod history;
pub use history::is_sensitive_history_key;
mod message_hash;
pub use message_hash::history_message_sha256;
mod metadata;
pub use metadata::MessageMetadata;
pub(crate) use metadata::hex as history_digest_hex;
mod pages;
pub use pages::{HistoryPages, StoredToolOutput};
mod shared;
pub use shared::MessageParts;

use serde::{Deserialize, Serialize};

use crate::domain::{
    CallId, Citation, ContextChunk, HostedToolActivity, MessageId, PartId, Patch, ToolCall,
    ToolResult,
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[non_exhaustive]
pub enum MessageRole {
    System,
    Developer,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MessagePhase {
    Commentary,
    FinalAnswer,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub struct CanonicalMessage {
    pub id: MessageId,
    pub role: MessageRole,
    /// Provider-defined lifecycle phase for assistant output. `None` means
    /// that the provider did not classify the message; consumers keep the
    /// ordinary final-message fallback for such models.
    pub phase: Option<MessagePhase>,
    pub parts: MessageParts,
    pub name: Option<String>,
    pub tool_call_id: Option<CallId>,
    pub metadata: MessageMetadata,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum PartProvenance {
    User,
    Model,
    Tool,
    ContextBuilder,
    Compactor,
    Runtime,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum PartScope {
    Conversation,
    Request,
    Trace,
}

/// Stable canonical part record. Storage and projections use the explicit
/// provenance/scope fields instead of inferring semantics from message names
/// or unstructured metadata.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct CanonicalPart {
    pub part_id: PartId,
    pub provenance: PartProvenance,
    pub scope: PartScope,
    pub payload: ContentPart,
}

impl CanonicalPart {
    pub fn new(provenance: PartProvenance, scope: PartScope, payload: ContentPart) -> Self {
        Self {
            part_id: crate::domain::new_part_id(),
            provenance,
            scope,
            payload,
        }
    }

    pub fn with_id(mut self, part_id: PartId) -> Self {
        self.part_id = part_id;
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[non_exhaustive]
#[serde(deny_unknown_fields)]
pub enum ContentPart {
    Image {
        image: crate::domain::ImageRef,
    },
    Text {
        text: String,
    },
    Context {
        chunk: ContextChunk,
    },
    FileRef {
        path: PathBuf,
        content: Option<String>,
    },
    ToolCall {
        call: ToolCall,
    },
    ToolResult {
        result: ToolResult,
    },
    Patch {
        patch: Patch,
    },
    ReasoningSummary {
        text: String,
    },
    Reasoning {
        text: String,
        signature: Option<String>,
    },
    /// Ordered opaque model output required by a later provider request.
    /// Core/storage retain the value without interpreting or displaying it.
    /// An encoder accepts only formats it supports and rejects the rest.
    Opaque {
        format: String,
        data: serde_json::Value,
    },
    HostedToolActivity {
        activity: HostedToolActivity,
    },
    Citation {
        citation: Citation,
    },
}

impl CanonicalMessage {
    /// Match a body-free projection without allocating a second envelope.
    /// Destructure exhaustively so a new envelope field cannot go unchecked.
    pub fn matches_history_reference(&self, row: &Self, reference: &MessageMetadata) -> bool {
        let Self {
            id,
            role,
            phase,
            parts,
            name,
            tool_call_id,
            metadata,
        } = row;
        *id == self.id
            && *role == self.role
            && *phase == self.phase
            && parts.is_empty()
            && *name == self.name
            && *tool_call_id == self.tool_call_id
            && metadata == reference
    }

    pub fn image_refs(&self) -> impl Iterator<Item = &crate::domain::ImageRef> {
        self.parts.iter().filter_map(|part| match &part.payload {
            ContentPart::Image { image } => Some(image),
            _ => None,
        })
    }

    /// Presentation text preserves ordered text parts without exposing reasoning.
    pub fn display_text(&self) -> String {
        self.parts.with_parts(|parts| {
            join_visible_parts(parts.iter().filter_map(|part| match &part.payload {
                ContentPart::Text { text } => Some(text.as_str()),
                _ => None,
            }))
        })
    }

    /// Readable reasoning for a separate presentation channel. Opaque provider
    /// records and signatures are deliberately absent from this projection.
    pub fn reasoning_text(&self) -> String {
        self.parts.with_parts(|parts| {
            join_visible_parts(parts.iter().filter_map(|part| match &part.payload {
                ContentPart::Reasoning { text, .. } | ContentPart::ReasoningSummary { text } => {
                    Some(text.as_str())
                }
                _ => None,
            }))
        })
    }

    pub fn text(role: MessageRole, text: impl Into<String>) -> Self {
        let payload = ContentPart::Text { text: text.into() };
        let (provenance, scope) = default_part_semantics(&role, &payload);
        Self::from_parts(role, vec![CanonicalPart::new(provenance, scope, payload)])
    }

    /// Сообщение с произвольными parts. Остальные поля можно выставить
    /// через `with_*` helpers.
    pub fn new(role: MessageRole, parts: Vec<ContentPart>) -> Self {
        let parts = parts
            .into_iter()
            .map(|payload| {
                let (provenance, scope) = default_part_semantics(&role, &payload);
                CanonicalPart::new(provenance, scope, payload)
            })
            .collect();
        Self::from_parts(role, parts)
    }

    /// Конструктор для уже размеченных canonical parts. Используется там,
    /// где provenance/scope задаёт конкретная lifecycle boundary.
    pub fn from_parts(role: MessageRole, parts: Vec<CanonicalPart>) -> Self {
        Self {
            id: crate::domain::new_message_id(),
            role,
            phase: None,
            parts: parts.into(),
            name: None,
            tool_call_id: None,
            metadata: MessageMetadata::default(),
        }
    }

    pub fn with_id(mut self, id: MessageId) -> Self {
        self.id = id;
        self
    }

    pub fn with_phase(mut self, phase: MessagePhase) -> Self {
        self.phase = Some(phase);
        self
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    pub fn with_tool_call_id(mut self, id: CallId) -> Self {
        self.tool_call_id = Some(id);
        self
    }

    pub fn with_metadata(mut self, metadata: impl Into<MessageMetadata>) -> Self {
        self.metadata = metadata.into();
        self
    }
}

// Share the Unicode scan between the visible and reasoning projection loops.
#[inline(never)]
fn has_visible_text(text: &str) -> bool {
    // A visible part keeps its original bytes, including trailing whitespace.
    !text.trim_start().is_empty()
}

fn join_visible_parts<'a>(parts: impl Iterator<Item = &'a str>) -> String {
    let mut parts = parts.filter(|text| has_visible_text(text));
    let Some(first) = parts.next() else {
        return String::new();
    };
    let Some(second) = parts.next() else {
        return first.to_owned();
    };
    let Some(third) = parts.next() else {
        return [first, second].join("\n");
    };
    // Keep the single copy into an exactly sized output for longer messages.
    [first, second, third]
        .into_iter()
        .chain(parts)
        .collect::<Vec<_>>()
        .join("\n")
}

fn default_part_semantics(
    role: &MessageRole,
    payload: &ContentPart,
) -> (PartProvenance, PartScope) {
    match payload {
        ContentPart::Context { .. } => (PartProvenance::ContextBuilder, PartScope::Request),
        ContentPart::ToolResult { .. } | ContentPart::Patch { .. } => {
            (PartProvenance::Tool, PartScope::Conversation)
        }
        ContentPart::ToolCall { .. }
        | ContentPart::ReasoningSummary { .. }
        | ContentPart::Reasoning { .. }
        | ContentPart::Opaque { .. }
        | ContentPart::HostedToolActivity { .. }
        | ContentPart::Citation { .. } => (PartProvenance::Model, PartScope::Conversation),
        ContentPart::Text { .. } | ContentPart::FileRef { .. } | ContentPart::Image { .. } => {
            match role {
                MessageRole::User => (PartProvenance::User, PartScope::Conversation),
                MessageRole::Assistant => (PartProvenance::Model, PartScope::Conversation),
                MessageRole::Tool => (PartProvenance::Tool, PartScope::Conversation),
                MessageRole::System | MessageRole::Developer => {
                    (PartProvenance::Runtime, PartScope::Conversation)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visible_parts_keep_their_original_whitespace_and_order() {
        let cases = [
            "",
            " ",
            "\u{85}\u{2003}",
            "\u{b}",
            "\u{200b}",
            "  a ",
            "x\n",
            "é🦀\t",
        ];
        for count in 0..=30 {
            for seed in 0..cases.len() {
                let input = (0..count)
                    .map(|i| cases[(seed + i) % cases.len()])
                    .collect::<Vec<_>>();
                let expected = input
                    .iter()
                    .copied()
                    .filter(|text| !text.trim().is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
                assert_eq!(join_visible_parts(input.into_iter()), expected);
            }
        }
        let padded = format!(" visible{}", " ".repeat(128 * 1024));
        assert_eq!(
            join_visible_parts(["\u{2003}", padded.as_str(), "\u{85}"].into_iter()),
            padded
        );
    }

    #[test]
    fn opaque_parts_retain_order_identity_and_conversation_scope_without_display_text() {
        let message = CanonicalMessage::new(
            MessageRole::Assistant,
            vec![
                ContentPart::Text {
                    text: "visible".into(),
                },
                ContentPart::Opaque {
                    format: "provider.test.opaque".into(),
                    data: serde_json::json!({"data":"encrypted+/="}),
                },
                ContentPart::ToolCall {
                    call: ToolCall::new("call", "tool", serde_json::json!({})),
                },
            ],
        );
        assert_eq!(message.parts[1].provenance, PartProvenance::Model);
        assert_eq!(message.parts[1].scope, PartScope::Conversation);
        assert_eq!(message.display_text(), "visible");
        let encoded = serde_json::to_vec(&message).unwrap();
        let decoded: CanonicalMessage = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(decoded, message);
    }
    use crate::domain::ContextChunk;

    #[test]
    fn constructors_assign_explicit_part_semantics() {
        let user = CanonicalMessage::text(MessageRole::User, "hello");
        let context = CanonicalMessage::new(
            MessageRole::User,
            vec![ContentPart::Context {
                chunk: ContextChunk::new("repo", "context"),
            }],
        );

        assert_eq!(user.parts[0].provenance, PartProvenance::User);
        assert_eq!(user.parts[0].scope, PartScope::Conversation);
        assert_eq!(context.parts[0].provenance, PartProvenance::ContextBuilder);
        assert_eq!(context.parts[0].scope, PartScope::Request);
    }

    #[test]
    fn part_record_round_trip_preserves_stable_id_and_rejects_unknown_fields() {
        let message = CanonicalMessage::text(MessageRole::Assistant, "answer");
        let value = serde_json::to_value(&message).expect("serialize");
        let round_trip: CanonicalMessage =
            serde_json::from_value(value.clone()).expect("deserialize");

        assert_eq!(round_trip, message);
        assert!(value["parts"][0].get("part_id").is_some());
        assert_eq!(value["parts"][0]["provenance"], "model");
        assert_eq!(value["parts"][0]["scope"], "conversation");

        let mut invalid = value;
        invalid["parts"][0]["unknown"] = serde_json::json!(true);
        assert!(serde_json::from_value::<CanonicalMessage>(invalid).is_err());
    }
}
