//! The existing #665 plain wire row shared by two independent owners.
//! Staged display and validated canonical history must never substitute data
//! for one another. Canonical serializers keep all original fields/key order.
use crate::{
    domain::{MessageId, PartId},
    model_standard::{
        CanonicalMessage, ContentPart, MessagePhase, MessageRole, PartProvenance, PartScope,
    },
};
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{Error, Visitor},
};
use std::{fmt, sync::Arc};

// Match only JSON null even if a future caller uses a deserializer whose
// deserialize_unit accepts other shapes (Serde Content can accept an empty map).
pub(super) struct OnlyNull;

impl<'de> Deserialize<'de> for OnlyNull {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Null;
        impl<'de> Visitor<'de> for Null {
            type Value = OnlyNull;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("null")
            }

            fn visit_unit<E: Error>(self) -> Result<OnlyNull, E> {
                Ok(OnlyNull)
            }
        }
        deserializer.deserialize_any(Null)
    }
}

impl Serialize for OnlyNull {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_unit()
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PlainHistoryMessage {
    id: MessageId,
    role: MessageRole,
    phase: Option<MessagePhase>,
    parts: [Part; 1],
    #[serde(rename = "name")]
    _name: Option<OnlyNull>,
    #[serde(rename = "tool_call_id")]
    _tool_call_id: Option<OnlyNull>,
    #[serde(rename = "metadata")]
    _metadata: OnlyNull,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Part {
    part_id: PartId,
    #[serde(rename = "provenance")]
    _provenance: PartProvenance,
    scope: PartScope,
    payload: Payload,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
enum Payload {
    Text { text: TextBody },
}

// Canonical history and its display are checked independently. Only retain a
// second reference when the exact text matches. Other reads stay allocation-free
// beyond their original String, including the single-append decoder.
#[derive(Clone, Deserialize)]
#[serde(from = "String")]
pub(crate) enum TextBody {
    Owned(String),
    Shared(Arc<String>),
}

impl From<String> for TextBody {
    fn from(text: String) -> Self {
        Self::Owned(text)
    }
}

impl Serialize for TextBody {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl TextBody {
    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::Owned(s) => s,
            Self::Shared(s) => s,
        }
    }

    pub(super) fn into_string(self) -> String {
        match self {
            Self::Owned(s) => s,
            Self::Shared(s) => Arc::unwrap_or_clone(s),
        }
    }
}

impl PlainHistoryMessage {
    pub(super) fn accepts(message: &CanonicalMessage) -> bool {
        message.name.is_none()
            && message.tool_call_id.is_none()
            && message.metadata.is_null()
            && matches!(message.parts.as_slice(),
                [part] if matches!(part.payload, ContentPart::Text { .. })
            )
    }

    // Only called after the complete immutable shape preflight. The caller
    // drops the original shell, except for one reused typed digest scratch.
    pub(super) fn take_from(message: &mut CanonicalMessage) -> Self {
        debug_assert!(Self::accepts(message));
        let part = &mut message.parts[0];
        let ContentPart::Text { text } = &mut part.payload else {
            unreachable!("plain canonical preflight");
        };
        Self {
            id: message.id,
            role: message.role.clone(),
            phase: message.phase,
            parts: [Part {
                part_id: part.part_id,
                _provenance: part.provenance,
                scope: part.scope,
                payload: Payload::Text {
                    text: std::mem::take(text).into(),
                },
            }],
            _name: None,
            _tool_call_id: None,
            _metadata: OnlyNull,
        }
    }

    /// Startup publication owns this canonical row. Give the value its wide
    /// text buffer when no display row still shares it. Keep the ordinary
    /// Serde path for small strings, slack or a genuinely shared body.
    pub(super) fn into_cache_value(mut self) -> Option<serde_json::Value> {
        const MIN_MOVED_BYTES: usize = 128 * 1024;
        let Payload::Text { text } = &mut self.parts[0].payload;
        let eligible =
            |text: &String| text.len() >= MIN_MOVED_BYTES && text.len() == text.capacity();
        let donor = match text {
            TextBody::Owned(text) if eligible(text) => Some(text),
            TextBody::Shared(text) if eligible(text) => Arc::get_mut(text),
            _ => None,
        };
        let Some(donor) = donor else {
            return serde_json::to_value(self).ok();
        };

        let text = std::mem::take(donor);
        let mut value = serde_json::to_value(self).ok()?;
        let part = value.get_mut("parts")?.as_array_mut()?.first_mut()?;
        *part.get_mut("payload")?.get_mut("Text")?.get_mut("text")? =
            serde_json::Value::String(text);
        Some(value)
    }

    pub(super) fn identities(&self) -> (MessageId, PartId) {
        (self.id, self.parts[0].part_id)
    }

    pub(super) fn role_and_text(&self) -> (&MessageRole, &str) {
        let Payload::Text { text } = &self.parts[0].payload;
        (&self.role, text.as_str())
    }

    pub(super) fn share_matching_text(&mut self, row: &mut super::view::CompactTextRow) {
        let Payload::Text { text } = &mut self.parts[0].payload;
        if self.id == row.message_id
            && self.role == row.role
            && self.phase == row.phase
            && let TextBody::Owned(canonical) = text
            && canonical.len() >= 128
            && canonical.as_str() == row.text.as_str()
        {
            // Retain the original buffer so each new decoded page can reuse
            // the display reader's scratch allocations. Bound spare capacity
            // even if a pending page outlives cache publication.
            canonical.shrink_to_fit();
            let body = Arc::new(std::mem::take(canonical));
            *text = TextBody::Shared(body.clone());
            row.text = TextBody::Shared(body);
        }
    }

    pub(super) fn into_display_fields(
        self,
    ) -> (
        MessageId,
        MessageRole,
        Option<MessagePhase>,
        PartId,
        PartScope,
        String,
    ) {
        let [part] = self.parts;
        let Payload::Text { text } = part.payload;
        (
            self.id,
            self.role,
            self.phase,
            part.part_id,
            part.scope,
            text.into_string(),
        )
    }

    pub(super) fn with_typed_digest_row<T>(
        &mut self,
        scratch: &mut CanonicalMessage,
        hash: impl FnOnce(&CanonicalMessage) -> T,
    ) -> T {
        // Scratch is one of the original shells: no RNG and no per-row Vec.
        scratch.id = self.id;
        scratch.role = self.role.clone();
        scratch.phase = self.phase;
        let part = &self.parts[0];
        scratch.parts[0].part_id = part.part_id;
        scratch.parts[0].scope = part.scope;
        scratch.parts[0].provenance = part._provenance;
        self.swap_text(scratch);
        let result = hash(scratch);
        self.swap_text(scratch);
        result
    }

    fn swap_text(&mut self, scratch: &mut CanonicalMessage) {
        let ContentPart::Text { text: scratch } = &mut scratch.parts[0].payload else {
            unreachable!("plain canonical digest scratch");
        };
        let Payload::Text { text } = &mut self.parts[0].payload;
        let text = match text {
            TextBody::Owned(s) => s,
            TextBody::Shared(s) => Arc::make_mut(s),
        };
        std::mem::swap(text, scratch);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_equal_large_text_with_the_same_identity_shares_display_storage() {
        use crate::core::CompactTextRow;
        let original = CanonicalMessage::text(MessageRole::User, "🦀άб\n".repeat(192));
        let mut donor = original.clone();
        let mut history = PlainHistoryMessage::take_from(&mut donor);
        let wire = serde_json::to_vec(&original).unwrap();
        let digest = crate::core::history_message_sha256(&original).unwrap();
        assert_eq!(
            history
                .with_typed_digest_row(&mut donor, crate::core::history_message_sha256)
                .unwrap(),
            digest
        );
        let matching = CompactTextRow {
            message_id: original.id,
            role: original.role.clone(),
            timestamp_ms: -3,
            phase: original.phase,
            text: history.role_and_text().1.to_owned().into(),
        };
        for mut changed in [
            CompactTextRow {
                message_id: MessageId::nil(),
                ..matching.clone()
            },
            CompactTextRow {
                role: MessageRole::Assistant,
                ..matching.clone()
            },
            CompactTextRow {
                phase: Some(MessagePhase::Commentary),
                ..matching.clone()
            },
            CompactTextRow {
                text: format!("{} ", matching.text.as_str()).into(),
                ..matching.clone()
            },
        ] {
            let before = serde_json::to_vec(&changed).unwrap();
            history.share_matching_text(&mut changed);
            assert!(matches!(changed.text, TextBody::Owned(_)));
            assert_eq!(serde_json::to_vec(&changed).unwrap(), before);
            assert_eq!(serde_json::to_vec(&history).unwrap(), wire);
        }
        let mut display = matching;
        let ptr = history.role_and_text().1.as_ptr();
        let expected = serde_json::to_vec(&display).unwrap();
        history.share_matching_text(&mut display);
        assert_eq!(history.role_and_text().1.as_ptr(), ptr);
        assert_eq!(display.text.as_str().as_ptr(), ptr);
        assert_eq!(serde_json::to_vec(&history).unwrap(), wire);
        assert_eq!(serde_json::to_vec(&display).unwrap(), expected);
        let foreground = display.clone().into_full();
        assert_eq!(serde_json::to_vec(&foreground).unwrap(), expected);
        drop(history);
        assert_eq!(display.into_full().text.as_ptr(), ptr);
    }

    #[test]
    fn owned_cache_row_transfers_only_a_tight_wide_unshared_text() {
        use crate::core::CompactTextRow;
        for (length, slack, share, should_move) in [
            (131_072, 0, 0, true),
            (131_073, 0, 1, true),
            (131_073, 0, 2, false),
            (131_073, 260_000, 0, false),
            (131_071, 0, 0, false),
        ] {
            let prefix = "é🦀\t\\\"\n\r\0";
            let mut content = String::with_capacity(length + slack);
            for _ in 0..length / prefix.len() {
                content.push_str(prefix);
            }
            content.extend(std::iter::repeat_n('a', length % prefix.len()));
            let mut donor = CanonicalMessage::text(MessageRole::Assistant, content)
                .with_phase(MessagePhase::FinalAnswer);
            let mut row = PlainHistoryMessage::take_from(&mut donor);
            let display = if share == 0 {
                None
            } else {
                let mut display = CompactTextRow {
                    message_id: donor.id,
                    role: donor.role,
                    timestamp_ms: 912,
                    phase: donor.phase,
                    text: row.role_and_text().1.to_owned().into(),
                };
                row.share_matching_text(&mut display);
                (share == 2).then_some(display)
            };
            let expected = serde_json::to_value(&row).unwrap();
            let ptr = row.role_and_text().1.as_ptr();
            let result = row.into_cache_value().unwrap();
            assert_eq!(
                serde_json::to_vec(&result).unwrap(),
                serde_json::to_vec(&expected).unwrap()
            );
            let saved = result["parts"][0]["payload"]["Text"]["text"]
                .as_str()
                .unwrap();
            assert_eq!(saved.as_ptr() == ptr, should_move);
            if let Some(display) = display {
                assert_eq!(display.text.as_str(), saved);
                assert_eq!(display.text.as_str().as_ptr(), ptr);
            }
        }
    }

    #[test]
    fn exact_wire_fingerprint_and_pointer_sharing_with_only_typed_scratch() {
        for (index, role) in [
            MessageRole::System,
            MessageRole::Developer,
            MessageRole::User,
            MessageRole::Assistant,
            MessageRole::Tool,
        ]
        .into_iter()
        .enumerate()
        {
            for size in [1, 85, 86, 4097] {
                let value = if size == 4097 {
                    "x🦀\\\"\u{0}".repeat(size)
                } else {
                    "x".repeat(size)
                };
                let mut original = CanonicalMessage::text(role.clone(), value);
                original.id = MessageId::from_u128(100 + index as u128);
                original.phase = Some(MessagePhase::FinalAnswer);
                original.parts[0].part_id = PartId::from_u128(200 + index as u128);
                original.parts[0].provenance = PartProvenance::Model;
                original.parts[0].scope = PartScope::Trace;
                let ContentPart::Text { text } = &original.parts[0].payload else {
                    unreachable!();
                };
                let pointer = text.as_ptr();
                let bytes = serde_json::to_vec(&original).unwrap();
                let value = serde_json::to_value(&original).unwrap();
                let exact = crate::core::history_message_sha256(&original).unwrap();
                let mut row = PlainHistoryMessage::take_from(&mut original);
                assert_eq!(serde_json::to_vec(&row).unwrap(), bytes);
                assert_eq!(serde_json::to_value(&row).unwrap(), value);
                assert_eq!(row.role_and_text().1.as_ptr(), pointer);
                // Deliberately start with a different typed shell. The digest
                // adapter must change more than the text.
                let mut scratch = CanonicalMessage::text(MessageRole::Developer, String::new());
                scratch.id = MessageId::from_u128(9000);
                scratch.parts[0].part_id = PartId::from_u128(9001);
                let got = row
                    .with_typed_digest_row(&mut scratch, crate::core::history_message_sha256)
                    .unwrap();
                assert_eq!(got, exact);
                let error: Result<(), _> = row.with_typed_digest_row(&mut scratch, |_| Err("test"));
                assert_eq!(error, Err("test"));
                assert_eq!(row.role_and_text().1.as_ptr(), pointer);
                assert_eq!(serde_json::to_vec(&row).unwrap(), bytes);
            }
        }
    }
}
