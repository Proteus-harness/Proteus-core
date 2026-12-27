//! A selected analysis exposes both the streamed completion and the terminal
//! outcome. Keep both records, but share identical large text-only part lists.
use crate::model_standard::{CanonicalMessage, ContentPart};

pub(super) fn share(completed: &[CanonicalMessage], terminal: &mut [CanonicalMessage]) {
    const LARGE_TEXT_BYTES: usize = 32 * 1024;
    // Recorded terminal outcomes normally start with the completed prefix.
    // Legacy/non-matching positions need no new index or fallback search.
    for (source, target) in completed.iter().zip(terminal) {
        if source.id != target.id
            || source.parts.len() != target.parts.len()
            || source.parts.is_cold()
            || target.parts.is_cold()
        {
            continue;
        }
        let equal = source.parts.with_parts(|source| {
            let mut bytes = 0usize;
            for part in source {
                let text = match &part.payload {
                    ContentPart::Text { text } | ContentPart::ReasoningSummary { text } => text,
                    ContentPart::Reasoning { text, signature } => {
                        bytes = bytes.saturating_add(signature.as_ref().map_or(0, String::len));
                        text
                    }
                    // Do not transfer other part kinds based on typed equality:
                    // e.g. their values could compare equal but encode differently.
                    _ => return false,
                };
                bytes = bytes.saturating_add(text.len());
            }
            // These variants contain only strings (including the optional
            // signature). Part order, IDs, scope and provenance are also equal.
            bytes >= LARGE_TEXT_BYTES && target.parts.with_parts(|parts| source == parts)
        });
        if equal {
            target.parts = source.parts.clone();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        domain::{ContextChunk, new_message_id, new_part_id},
        model_standard::{HistoryPages, MessageRole, PartScope},
    };

    fn text_body(bytes: usize) -> CanonicalMessage {
        CanonicalMessage::new(
            MessageRole::Assistant,
            vec![
                ContentPart::Reasoning {
                    text: "т".repeat(bytes / 2),
                    signature: Some("sig\n🦀".into()),
                },
                ContentPart::ReasoningSummary {
                    text: "summary".into(),
                },
                ContentPart::Text {
                    text: "answer\t\n".into(),
                },
            ],
        )
    }

    fn independently_decoded(original: &CanonicalMessage) -> CanonicalMessage {
        serde_json::from_slice(&serde_json::to_vec(original).unwrap()).unwrap()
    }

    #[test]
    fn equal_large_parts_share_without_touching_either_message_envelope() {
        let source = text_body(96 * 1024);
        let mut target = independently_decoded(&source).with_name("other envelope");
        target.metadata = serde_json::json!({"z": -0.0,"a":true}).into();
        let pointer = source.parts.with_parts(|parts| parts.as_ptr());
        assert_ne!(target.parts.with_parts(|parts| parts.as_ptr()), pointer);
        let before = serde_json::to_vec(&target).unwrap();
        share(
            std::slice::from_ref(&source),
            std::slice::from_mut(&mut target),
        );
        assert_eq!(target.parts.with_parts(|parts| parts.as_ptr()), pointer);
        assert!(serde_json::to_vec(&target).unwrap() == before);
    }

    #[test]
    fn same_id_never_hides_different_parts_or_payload_variants() {
        let source = text_body(96 * 1024);
        let source_ptr = source.parts.with_parts(|parts| parts.as_ptr());
        for i in 0..5 {
            let mut target = independently_decoded(&source);
            match i {
                0 => target.id = new_message_id(),
                1 => target.parts[0].part_id = new_part_id(),
                2 => target.parts[0].scope = PartScope::Trace,
                3 => target.parts.swap(0, 1),
                _ => {
                    if let ContentPart::Reasoning { signature, .. } = &mut target.parts[0].payload {
                        *signature = Some("changed".into());
                    }
                }
            }
            let before = serde_json::to_vec(&target).unwrap();
            share(
                std::slice::from_ref(&source),
                std::slice::from_mut(&mut target),
            );
            assert_ne!(target.parts.with_parts(|parts| parts.as_ptr()), source_ptr);
            assert!(serde_json::to_vec(&target).unwrap() == before);
        }

        let mut source = text_body(64 * 1024);
        source.parts.push(crate::model_standard::CanonicalPart::new(
            crate::model_standard::PartProvenance::ContextBuilder,
            PartScope::Conversation,
            ContentPart::Context {
                chunk: ContextChunk::new("fixture", "note").with_score(0.0),
            },
        ));
        let mut target = independently_decoded(&source);
        if let ContentPart::Context { chunk } = &mut target.parts.last_mut().unwrap().payload {
            chunk.score = Some(-0.0);
        }
        let before = serde_json::to_vec(&target).unwrap();
        share(
            std::slice::from_ref(&source),
            std::slice::from_mut(&mut target),
        );
        assert_ne!(
            target.parts.with_parts(|parts| parts.as_ptr()),
            source.parts.with_parts(|parts| parts.as_ptr())
        );
        assert!(serde_json::to_vec(&target).unwrap() == before);
    }

    #[test]
    fn analysis_neither_loads_cold_pages_nor_rewrites_small_parts() {
        let source = text_body(24);
        let mut target = independently_decoded(&source);
        share(
            std::slice::from_ref(&source),
            std::slice::from_mut(&mut target),
        );
        assert_ne!(
            target.parts.with_parts(|parts| parts.as_ptr()),
            source.parts.with_parts(|parts| parts.as_ptr())
        );

        let heavy = CanonicalMessage::text(MessageRole::Assistant, "x".repeat(2 * 1024 * 1024 + 1));
        let mut target = independently_decoded(&heavy);
        let mut original = [heavy];
        let pages = HistoryPages::default();
        pages.evict(&mut original).unwrap();
        assert!(original[0].parts.is_cold());
        let ptr = target.parts.with_parts(|parts| parts.as_ptr());
        share(&original, std::slice::from_mut(&mut target));
        assert!(original[0].parts.is_cold());
        assert_eq!(target.parts.with_parts(|parts| parts.as_ptr()), ptr);
    }
}
