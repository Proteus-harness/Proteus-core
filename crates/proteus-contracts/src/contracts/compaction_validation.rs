//! Canonical identity validation for context preparation, independent of strategy.
use std::collections::{HashMap, HashSet};

use anyhow::{Result, ensure};

use super::{ContextPreparationInput, ContextPreparationOutput};
use crate::model_standard::{CanonicalMessage, MessageRole, PartProvenance, PartScope};

pub fn is_compacted_user_message(message: &CanonicalMessage) -> bool {
    message.role == MessageRole::User
        && !message.parts.is_empty()
        && message.parts.iter().all(|part| {
            part.provenance == PartProvenance::Compactor && part.scope == PartScope::Conversation
        })
}

pub fn validate_context_preparation_output(
    input: &ContextPreparationInput,
    output: &ContextPreparationOutput,
) -> Result<()> {
    validate_material(input.messages.iter(), output)
}

/// Composition validates a borrowed union of preceding and original messages.
/// Index identities once instead of copying payloads or scanning history for
/// every output message/replacement.
pub(super) fn validate_material<'a>(
    original: impl Iterator<Item = &'a CanonicalMessage> + Clone,
    output: &ContextPreparationOutput,
) -> Result<()> {
    ensure!(
        original.clone().next().is_none() || !output.messages.is_empty(),
        "context preparation returned empty history"
    );
    ensure!(
        output.changed
            || (original.clone().eq(output.messages.iter())
                && output.user_message_replacements.is_empty()),
        "unchanged compaction must preserve messages and cannot declare replacements"
    );
    let original_count = original.size_hint().0;
    // Equality already proved unchanged material matches in order. The
    // common case needs only global uniqueness, not per-identity payload
    // locations. A collision falls through to the same detailed validator.
    if !output.changed && has_unique_material(original.clone(), original_count) {
        return Ok(());
    }
    // A short summary may refer to only a handful of source identities.
    // Reuse the duplicate-check sets as interest filters, including both
    // ends of every mapping (even if a target is absent from the output).
    let sparse = output.changed
        && output.messages.len() <= original_count / 4
        && output.user_message_replacements.len() <= original_count / 4
        && output.messages.iter().map(|m| m.parts.len()).sum::<usize>() <= original_count / 4;
    let mut output_part_ids = HashSet::new();
    let mut output_ids = HashSet::new();
    if sparse {
        output_ids.reserve(output.messages.len());
        output_part_ids.reserve(output.messages.len());
        for message in &output.messages {
            output_ids.insert(message.id);
            output_part_ids.extend(message.parts.iter().map(|part| part.part_id));
        }
        for mapping in &output.user_message_replacements {
            output_ids.insert(mapping.source_message_id);
            output_ids.insert(mapping.replacement_message_id);
        }
    }
    let mut original_messages = HashMap::with_capacity(if sparse {
        output_ids.len()
    } else {
        original_count
    });
    let mut original_parts = HashMap::with_capacity(if sparse {
        output_part_ids.len()
    } else {
        original_count
    });
    let mut original_users = HashSet::new();
    let user_derivations = !output.user_message_replacements.is_empty();
    for message in original {
        // Match the previous first-message/last-part lookup behavior even for
        // malformed source material; output identities are still unique.
        // A retained part may have moved to a different message.
        let mut index = 0;
        message.parts.for_each_binding(|part_id, _, _| {
            if !sparse || output_part_ids.contains(&part_id) {
                original_parts.insert(part_id, (&message.parts, index));
            }
            index += 1;
        });
        if sparse && !output_ids.contains(&message.id) {
            continue;
        }
        original_messages.entry(&message.id).or_insert(message);
        if user_derivations
            && message.role == MessageRole::User
            && !message.parts.is_empty()
            && message.parts.with_parts(|parts| {
                parts
                    .iter()
                    .all(|part| part.scope == PartScope::Conversation)
            })
        {
            original_users.insert(message.id);
        }
    }
    output_ids.clear();
    output_part_ids.clear();
    output_ids.reserve(output.messages.len());
    output_part_ids.reserve(output.messages.len());
    let mut compacted_users = HashSet::new();
    for message in &output.messages {
        ensure!(
            output_ids.insert(message.id),
            "compaction duplicated a message identity"
        );
        for part in &message.parts {
            ensure!(
                output_part_ids.insert(part.part_id),
                "context preparation duplicated a canonical part identity"
            );
            if let Some((source, index)) = original_parts.get(&part.part_id) {
                ensure!(
                    source.with_parts(|parts| &parts[*index] == part),
                    "context preparation changed content under an existing part identity"
                );
            }
        }
        if let Some(source) = original_messages.get(&message.id) {
            ensure!(
                *source == message,
                "compaction changed content under an existing message identity"
            );
        }
        if user_derivations && is_compacted_user_message(message) {
            compacted_users.insert(message.id);
        }
    }
    let mut sources = HashSet::new();
    let mut targets = HashSet::new();
    for replacement in &output.user_message_replacements {
        ensure!(
            sources.insert(replacement.source_message_id)
                && targets.insert(replacement.replacement_message_id),
            "compaction user replacements must be one-to-one"
        );
        ensure!(
            original_users.contains(&replacement.source_message_id),
            "compaction replacement source must be an existing conversation user message"
        );
        ensure!(
            !original_messages.contains_key(&replacement.replacement_message_id),
            "compaction replacement must have a fresh message identity"
        );
        ensure!(
            !output_ids.contains(&replacement.source_message_id),
            "compaction cannot retain both source and replacement"
        );
        ensure!(
            compacted_users.contains(&replacement.replacement_message_id),
            "compaction replacement must identify a compactor-owned conversation user message"
        );
    }
    Ok(())
}

fn has_unique_material<'a>(
    mut original: impl Iterator<Item = &'a CanonicalMessage>,
    capacity: usize,
) -> bool {
    let mut messages = HashSet::with_capacity(capacity);
    let mut parts = HashSet::with_capacity(capacity);
    original.all(|message| {
        if !messages.insert(message.id) {
            return false;
        }
        let mut unique = true;
        message.parts.for_each_binding(|part_id, _, _| {
            unique = unique && parts.insert(part_id);
        });
        unique
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        domain::{CompactionUserMessageReplacement, new_message_id},
        model_standard::{CanonicalPart, ContentPart},
    };

    #[test]
    fn unchanged_chat_checks_identity_without_source_payload_maps() {
        const ROWS: usize = 24_000;
        let mut messages: Vec<_> = (0..ROWS)
            .map(|index| {
                CanonicalMessage::text(
                    if index % 2 == 0 {
                        MessageRole::User
                    } else {
                        MessageRole::Assistant
                    },
                    format!("chat row {index}"),
                )
            })
            .collect();
        // Message and part uniqueness are independent, even with mixed row widths.
        messages[1].parts.push(CanonicalPart::new(
            PartProvenance::Model,
            PartScope::Conversation,
            ContentPart::Text {
                text: "additional part".into(),
            },
        ));
        let input = ContextPreparationInput::new(messages, None);
        let output = ContextPreparationOutput::unchanged(input.messages.clone());
        let (result, allocation) =
            crate::test_alloc::measure(|| validate_context_preparation_output(&input, &output));
        result.unwrap();
        eprintln!(
            "identity sets: {} requested bytes in {} calls",
            allocation.bytes, allocation.calls
        );
        assert!(allocation.bytes < ROWS * 60);
    }

    #[test]
    fn unchanged_material_still_rejects_duplicate_message_and_part_identities() {
        let user = CanonicalMessage::text(MessageRole::User, "unchanged source");
        let input = ContextPreparationInput::new(vec![user.clone(), user.clone()], None);
        let output = ContextPreparationOutput::unchanged(input.messages.clone());
        assert!(
            validate_context_preparation_output(&input, &output)
                .unwrap_err()
                .to_string()
                .contains("duplicated a message identity")
        );

        let mut different_message = user.clone();
        different_message.id = new_message_id();
        let input = ContextPreparationInput::new(vec![user, different_message], None);
        let output = ContextPreparationOutput::unchanged(input.messages.clone());
        assert!(
            validate_context_preparation_output(&input, &output)
                .unwrap_err()
                .to_string()
                .contains("duplicated a canonical part identity")
        );
    }

    #[test]
    fn unchanged_shadowed_part_keeps_the_original_identity_error() {
        let first = CanonicalMessage::text(MessageRole::User, "first");
        let mut second = CanonicalMessage::text(MessageRole::User, "second");
        second.parts[0].part_id = first.parts[0].part_id;
        let input = ContextPreparationInput::new(vec![first, second], None);
        let output = ContextPreparationOutput::unchanged(input.messages.clone());
        assert_eq!(
            validate_context_preparation_output(&input, &output)
                .unwrap_err()
                .to_string(),
            "context preparation changed content under an existing part identity"
        );
    }

    #[test]
    fn short_output_checks_parts_and_mapping_targets_in_discarded_messages() {
        let row = || CanonicalMessage::text(MessageRole::User, "source");
        let mut history: Vec<_> = (0..16).map(|_| row()).collect();
        let mut moved = row();
        moved.parts = history[0].parts.clone();
        history[15].parts[0].part_id = moved.parts[0].part_id;
        history[15].parts[0].scope = PartScope::Request;
        let input = ContextPreparationInput::new(history, None);
        let mut output = ContextPreparationOutput::changed(vec![moved], None);
        assert_eq!(
            validate_context_preparation_output(&input, &output)
                .unwrap_err()
                .to_string(),
            "context preparation changed content under an existing part identity"
        );

        output.messages[0] = row();
        output
            .user_message_replacements
            .push(CompactionUserMessageReplacement {
                source_message_id: input.messages[0].id,
                replacement_message_id: input.messages[1].id,
            });
        assert_eq!(
            validate_context_preparation_output(&input, &output)
                .unwrap_err()
                .to_string(),
            "compaction replacement must have a fresh message identity"
        );
    }

    #[test]
    fn user_derivation_rejects_ambiguous_or_forged_identity() {
        let user = CanonicalMessage::text(MessageRole::User, "original input");
        let input = ContextPreparationInput::new(vec![user.clone()], None);
        let derived = CanonicalMessage::from_parts(
            MessageRole::User,
            vec![CanonicalPart::new(
                PartProvenance::Compactor,
                PartScope::Conversation,
                ContentPart::Text {
                    text: "short input".to_owned(),
                },
            )],
        );
        let mut output = ContextPreparationOutput::changed(vec![derived.clone()], None);
        output
            .user_message_replacements
            .push(CompactionUserMessageReplacement {
                source_message_id: user.id,
                replacement_message_id: derived.id,
            });
        validate_context_preparation_output(&input, &output).unwrap();
        let mut forged_part = output.clone();
        let mut fresh_message = CanonicalMessage::text(MessageRole::Assistant, "unrelated");
        fresh_message.parts = user.parts.clone();
        fresh_message.parts[0].payload = ContentPart::Text {
            text: "rewritten under fresh message".into(),
        };
        forged_part.messages.push(fresh_message);
        assert!(
            validate_context_preparation_output(&input, &forged_part)
                .unwrap_err()
                .to_string()
                .contains("part identity")
        );
        let mut duplicate_part = output.clone();
        let mut duplicate_message = derived.clone();
        duplicate_message.id = new_message_id();
        duplicate_part.messages.push(duplicate_message);
        assert!(
            validate_context_preparation_output(&input, &duplicate_part)
                .unwrap_err()
                .to_string()
                .contains("duplicated a canonical part")
        );
        let mut changed_in_place = output.clone();
        changed_in_place.messages[0].id = user.id;
        assert!(validate_context_preparation_output(&input, &changed_in_place).is_err());
        let mut unknown_source = output.clone();
        unknown_source.user_message_replacements[0].source_message_id = new_message_id();
        assert!(validate_context_preparation_output(&input, &unknown_source).is_err());
        let mut missing_target = output.clone();
        missing_target.user_message_replacements[0].replacement_message_id = new_message_id();
        assert!(validate_context_preparation_output(&input, &missing_target).is_err());
        let mut duplicated = output.clone();
        duplicated
            .user_message_replacements
            .push(output.user_message_replacements[0].clone());
        assert!(validate_context_preparation_output(&input, &duplicated).is_err());
        let mut prompt_only = output.clone();
        prompt_only.messages[0].parts[0].scope = PartScope::Request;
        assert!(validate_context_preparation_output(&input, &prompt_only).is_err());
        output.messages.push(user);
        assert!(validate_context_preparation_output(&input, &output).is_err());
    }
}
