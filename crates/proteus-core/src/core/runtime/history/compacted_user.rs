use std::collections::{HashMap, HashSet};

use anyhow::{Result, ensure};

use crate::{
    contracts::is_compacted_user_message, domain::HistoryCompactionReport,
    model_standard::CanonicalMessage,
};

/// The accepted input stays immutable in its admission record. A compactor
/// may explicitly replace its model-visible representation under a fresh id.
/// All reports belong to this invocation; repeated compactions form a chain.
pub(super) fn validate_current_user(
    initial: &[CanonicalMessage],
    user: &CanonicalMessage,
    replacement: &[CanonicalMessage],
    reports: &[HistoryCompactionReport],
) -> Result<()> {
    let mut current_id = user.id;
    let mut identities = None;
    for report in reports {
        if report.user_message_replacements.is_empty() {
            continue;
        }
        ensure!(
            report.changed,
            "unchanged compaction cannot replace user messages"
        );
        // Only proposed identities can collide. A compaction that replaces one
        // user message should not allocate a set the size of the whole chat.
        let identities = identities.get_or_insert_with(|| {
            let mut proposed: HashMap<_, _> = reports
                .iter()
                .flat_map(|report| &report.user_message_replacements)
                .map(|item| (item.replacement_message_id, false))
                .collect();
            for message in initial {
                if let Some(used) = proposed.get_mut(&message.id) {
                    *used = true;
                }
            }
            proposed
        });
        let mut sources = HashSet::new();
        let mut next_id = current_id;
        for item in &report.user_message_replacements {
            ensure!(
                sources.insert(item.source_message_id),
                "compaction duplicated a replacement source"
            );
            let used = identities
                .get_mut(&item.replacement_message_id)
                .expect("all proposed replacement identities are indexed");
            ensure!(
                !std::mem::replace(used, true),
                "compaction replacement must have a fresh message identity"
            );
            if item.source_message_id == current_id {
                next_id = item.replacement_message_id;
            }
        }
        // One report maps sources simultaneously; chaining happens between reports.
        current_id = next_id;
    }
    if current_id == user.id {
        ensure!(
            replacement.iter().any(|message| message == user),
            "workflow history replacement does not preserve the exact current user message"
        );
    } else {
        ensure!(
            !replacement.iter().any(|message| message.id == user.id),
            "workflow history retained an explicitly replaced current user message"
        );
        ensure!(
            replacement
                .iter()
                .any(|message| message.id == current_id && is_compacted_user_message(message)),
            "workflow history does not preserve the declared current user representation"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        domain::CompactionUserMessageReplacement,
        model_standard::{CanonicalPart, ContentPart, MessageRole, PartProvenance, PartScope},
    };

    fn derived(text: &str) -> CanonicalMessage {
        CanonicalMessage::from_parts(
            MessageRole::User,
            vec![CanonicalPart::new(
                PartProvenance::Compactor,
                PartScope::Conversation,
                ContentPart::Text { text: text.into() },
            )],
        )
    }

    fn report(source: &CanonicalMessage, target: &CanonicalMessage) -> HistoryCompactionReport {
        let mut report = HistoryCompactionReport::unchanged(1, None);
        report.changed = true;
        report
            .user_message_replacements
            .push(CompactionUserMessageReplacement {
                source_message_id: source.id,
                replacement_message_id: target.id,
            });
        report
    }

    #[test]
    fn replacements_in_one_report_use_its_original_source_ids() {
        let original = CanonicalMessage::text(MessageRole::User, "accepted input");
        let first = derived("first");
        let second = derived("second");
        let mut together = report(&original, &first);
        together
            .user_message_replacements
            .extend(report(&first, &second).user_message_replacements);
        validate_current_user(
            std::slice::from_ref(&original),
            &original,
            std::slice::from_ref(&first),
            &[together],
        )
        .unwrap();
    }

    #[test]
    fn replacement_cannot_reuse_an_unrelated_initial_id_or_a_prior_target() {
        let original = CanonicalMessage::text(MessageRole::User, "accepted input");
        let other = CanonicalMessage::text(MessageRole::User, "an unrelated input");
        let mut reused = derived("replacement");
        reused.id = other.id;
        let history = [other, original.clone()];
        let error = validate_current_user(
            &history,
            &original,
            std::slice::from_ref(&reused),
            &[report(&original, &reused)],
        )
        .unwrap_err();
        assert!(error.to_string().contains("fresh message identity"));

        let first = derived("first representation");
        let second = derived("second representation");
        let error = validate_current_user(
            &history,
            &original,
            std::slice::from_ref(&second),
            &[report(&original, &first), report(&first, &first)],
        )
        .unwrap_err();
        assert!(error.to_string().contains("fresh message identity"));
    }

    #[test]
    fn repeated_compactions_must_preserve_the_end_of_the_current_input_chain() {
        let original = CanonicalMessage::text(MessageRole::User, "accepted input");
        let initial = std::slice::from_ref(&original);
        let first = derived("first representation");
        let second = derived("second representation");
        let reports = [report(&original, &first), report(&first, &second)];
        validate_current_user(initial, &original, std::slice::from_ref(&second), &reports).unwrap();
        assert!(
            validate_current_user(initial, &original, std::slice::from_ref(&first), &reports)
                .is_err()
        );
        assert!(
            validate_current_user(
                initial,
                &original,
                std::slice::from_ref(&second),
                &reports[..1]
            )
            .is_err()
        );
        let mut reused = second.clone();
        reused.id = original.id;
        assert!(
            validate_current_user(
                initial,
                &original,
                std::slice::from_ref(&reused),
                &[report(&original, &first), report(&first, &reused)]
            )
            .is_err()
        );
    }
}
