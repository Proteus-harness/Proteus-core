//! Bound the diagnostic copy of pre-compaction history, not the live hook input.
use super::{JournalEntry, MAX_HOOK_TRACE_BYTES};
use crate::{
    contracts::{HookEvent, HookResponse, HookStepOutcome, HookTrace},
    model_standard::CanonicalMessage,
};
use anyhow::Result;
use std::collections::HashSet;

pub(super) fn journal_entry(trace: &HookTrace) -> Result<JournalEntry> {
    let mut recorded = trace.clone();
    if matches!(trace.input.event, HookEvent::BeforeContext { .. }) {
        let full = std::env::var_os("PROTEUS_HOOK_TRACE").is_some_and(|mode| mode == "full");
        bound_context_trace(&mut recorded, MAX_HOOK_TRACE_BYTES, full)?;
    }
    Ok(JournalEntry::HookInvoked(recorded))
}

fn bound_context_trace(recorded: &mut HookTrace, limit: usize, full: bool) -> Result<()> {
    if stored_bodies_exceed_limit(recorded, limit)
        || crate::json_size::encoded_len(recorded, limit).is_none()
    {
        anyhow::ensure!(
            !full,
            "full context hook trace exceeds the journal limit; unset PROTEUS_HOOK_TRACE=full"
        );
        archive_context_input(recorded);
        crate::json_size::bounded_encoded_len(
            recorded,
            limit,
            "context hook decisions exceed the journal payload limit",
        )?;
    }
    Ok(())
}

fn stored_bodies_exceed_limit(trace: &HookTrace, limit: usize) -> bool {
    let HookEvent::BeforeContext { input, output, .. } = &trace.input.event else {
        return false;
    };
    let final_rows = trace.output.iter().filter_map(|event| match event {
        HookEvent::BeforeContext { input, .. } => Some(&input.messages),
        _ => None,
    });
    // Every listed array is serialized independently in HookTrace. UTF-8
    // text never encodes to fewer bytes in JSON. Unindexed/non-plain parts
    // contribute nothing to this lower bound; the exact check remains below.
    input
        .messages
        .iter()
        .chain(&output.messages)
        .chain(final_rows.flatten())
        .filter_map(|row| row.parts.stored_plain_body_bytes())
        .try_fold(limit, usize::checked_sub)
        .is_none()
}

fn disproportionately_large(len: usize, capacity: usize) -> bool {
    capacity >= 4_096 && len <= capacity / 4
}

fn copy_archived_rows(target: &mut Vec<CanonicalMessage>, kept: &Vec<CanonicalMessage>) {
    if disproportionately_large(kept.len(), target.capacity()) {
        // Copy into a small owner instead of retaining the old full history
        // slab across the journal handoff.
        *target = Vec::new();
    }
    target.clone_from(kept);
}

// Storage validates the expanded trace before its on-disk deduplication. The
// original history occurs in the input, the unchanged seed and the final input.
// Keep the ordered source IDs and every original needed to replay a decision.
fn archive_context_input(trace: &mut HookTrace) {
    let HookEvent::BeforeContext {
        input,
        output: seed,
        ..
    } = &mut trace.input.event
    else {
        return;
    };
    if seed.changed || seed.messages != input.messages || !seed.metadata.is_null() {
        return;
    }
    let final_input = match &mut trace.output {
        Some(HookEvent::BeforeContext {
            input: original,
            output,
            ..
        }) if output.changed && original == input => Some(original),
        None => None, // A failed chain has no final event; preserve its error and all steps.
        _ => return,
    };
    let mut messages = HashSet::new();
    let mut parts = HashSet::new();
    for step in &trace.steps {
        if let HookStepOutcome::Accepted {
            response: HookResponse::ContextPreparation { output },
        } = &step.outcome
        {
            for message in &output.messages {
                messages.insert(message.id);
                message.parts.for_each_binding(|id, _, _| {
                    parts.insert(id);
                });
            }
            for replacement in &output.user_message_replacements {
                messages.insert(replacement.source_message_id);
                messages.insert(replacement.replacement_message_id);
            }
        }
    }
    let ids: Vec<_> = input.messages.iter().map(|message| message.id).collect();
    input.messages.retain(|message| {
        if messages.contains(&message.id) {
            return true;
        }
        let mut keep = false;
        message
            .parts
            .for_each_binding(|id, _, _| keep |= parts.contains(&id));
        keep
    });
    if disproportionately_large(input.messages.len(), input.messages.capacity()) {
        input.messages.shrink_to_fit();
    }
    copy_archived_rows(&mut seed.messages, &input.messages);
    if let Some(original) = final_input {
        copy_archived_rows(&mut original.messages, &input.messages);
    }
    // The first changed response supersedes the seed, including its metadata.
    // Never annotate a handler response or the actual checkpoint.
    seed.metadata = serde_json::json!({"proteus_archived_trace": {
        "input_messages": ids.len(), "source_message_ids": ids,
    }});
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        contracts::{
            ContextPreparationInput, ContextPreparationOutput, ExecutionAttribution, HookInput,
            HookStep, OperationOwner, apply_hook_response,
        },
        domain::{CompactionUserMessageReplacement, new_execution_id},
        model_standard::{CanonicalMessage, MessageRole, PartProvenance},
    };

    #[test]
    fn archive_reads_ids_without_materializing_cold_output_parts() {
        use crate::model_standard::HistoryPages;

        let original = CanonicalMessage::text(MessageRole::Assistant, "x".repeat(3 * 1024 * 1024));
        let dropped = CanonicalMessage::text(MessageRole::Assistant, "not retained");
        let mut moved = [original.clone()];
        moved[0].id = crate::domain::new_message_id();
        HistoryPages::default().evict(&mut moved).unwrap();
        assert!(moved[0].parts.is_cold());
        let accepted = moved[0].clone();
        let mut trace = HookTrace {
            owner: OperationOwner::Workflow,
            output: None,
            input: HookInput {
                attribution: ExecutionAttribution::detached(new_execution_id()),
                cwd: "/tmp".into(),
                event: HookEvent::BeforeContext {
                    input: ContextPreparationInput::new(
                        vec![original.clone(), dropped.clone()],
                        None,
                    ),
                    output: ContextPreparationOutput::unchanged(vec![original.clone(), dropped]),
                    target: None,
                    model_capabilities: None,
                },
                conversation: None,
            },
            steps: vec![HookStep {
                invocation_id: uuid::Uuid::new_v4(),
                module_id: "compact".into(),
                outcome: HookStepOutcome::Accepted {
                    response: HookResponse::ContextPreparation {
                        output: ContextPreparationOutput::changed(Vec::from(moved), None),
                    },
                },
            }],
        };
        archive_context_input(&mut trace);
        assert!(
            accepted.parts.is_cold(),
            "reading part IDs must not pin the decoded body"
        );
        let HookEvent::BeforeContext { input, .. } = &trace.input.event else {
            panic!()
        };
        assert_eq!(
            input.messages,
            [original],
            "a moved part still keeps its source row"
        );
    }

    #[test]
    fn archived_context_replays_mappings_and_moved_parts_but_never_truncates_decisions() {
        let old = CanonicalMessage::text(MessageRole::Assistant, "x".repeat(16_384));
        let user = CanonicalMessage::text(MessageRole::User, "source");
        let answer = CanonicalMessage::text(MessageRole::Assistant, "retained part");
        let mut moved = answer.clone();
        moved.id = crate::domain::new_message_id();
        let mut short = CanonicalMessage::text(MessageRole::User, "short");
        short.parts[0].provenance = PartProvenance::Compactor;
        let replacement = CompactionUserMessageReplacement {
            source_message_id: user.id,
            replacement_message_id: short.id,
        };
        let mut prepared = ContextPreparationOutput::changed(vec![short, moved], None);
        prepared.user_message_replacements.push(replacement);
        let history = vec![old.clone(), user.clone(), answer.clone()];
        let event = HookEvent::BeforeContext {
            input: ContextPreparationInput::new(history.clone(), None),
            output: ContextPreparationOutput::unchanged(history),
            target: None,
            model_capabilities: None,
        };
        let response = HookResponse::ContextPreparation { output: prepared };
        let mut trace = HookTrace {
            owner: OperationOwner::Workflow,
            output: Some(apply_hook_response(&event, &response).unwrap()),
            input: HookInput {
                attribution: ExecutionAttribution::detached(new_execution_id()),
                cwd: "/tmp".into(),
                event,
                conversation: None,
            },
            steps: vec![HookStep {
                invocation_id: uuid::Uuid::new_v4(),
                module_id: "compact".into(),
                outcome: HookStepOutcome::Accepted {
                    response: response.clone(),
                },
            }],
        };
        let full = trace.clone();
        let size = crate::json_size::exact_encoded_len(&trace).unwrap();
        bound_context_trace(&mut trace, size, false).unwrap();
        assert!(bound_context_trace(&mut trace, size - 1, true).is_err());
        assert_eq!(trace, full);
        bound_context_trace(&mut trace, 16_384, false).unwrap();
        assert_eq!(trace.steps, full.steps);
        let HookEvent::BeforeContext { input, output, .. } = &trace.input.event else {
            panic!()
        };
        assert_eq!(
            output.metadata["proteus_archived_trace"]["source_message_ids"],
            serde_json::json!([old.id, user.id, answer.id])
        );
        assert_eq!(input.messages, [user, answer]);
        assert_eq!(
            trace.output,
            Some(apply_hook_response(&trace.input.event, &response).unwrap())
        );
        assert!(bound_context_trace(&mut trace, 128, false).is_err());
    }
    fn changed_trace(history: Vec<CanonicalMessage>, kept: Vec<CanonicalMessage>) -> HookTrace {
        let event = HookEvent::BeforeContext {
            output: ContextPreparationOutput::unchanged(history.clone()),
            input: ContextPreparationInput::new(history, None),
            target: None,
            model_capabilities: None,
        };
        let response = HookResponse::ContextPreparation {
            output: ContextPreparationOutput::changed(kept, Some("summary".into())),
        };
        HookTrace {
            owner: OperationOwner::Workflow,
            output: Some(apply_hook_response(&event, &response).unwrap()),
            input: HookInput {
                event,
                attribution: ExecutionAttribution::detached(new_execution_id()),
                cwd: "/fixture".into(),
                conversation: None,
            },
            steps: vec![HookStep {
                invocation_id: uuid::Uuid::new_v4(),
                module_id: "compact".into(),
                outcome: HookStepOutcome::Accepted { response },
            }],
        }
    }

    #[test]
    fn cold_body_lower_bound_is_strict_and_does_not_replace_final_validation() {
        let text = "é🦀\n".repeat(512 * 1024);
        let length = text.len();
        let mut old = [CanonicalMessage::text(MessageRole::Assistant, text)];
        crate::model_standard::HistoryPages::default()
            .evict(&mut old)
            .unwrap();
        assert!(old[0].parts.is_cold());
        let user = CanonicalMessage::text(MessageRole::User, "next");
        let secondary = CanonicalMessage::text(MessageRole::Assistant, "small older answer");
        let rows = vec![old[0].clone(), secondary, user.clone()];
        let mut compact = changed_trace(rows.clone(), vec![user.clone()]);
        // The old body is serialized in input, seed and final input. Exact
        // equality is deliberately inconclusive (JSON adds framing).
        assert!(!stored_bodies_exceed_limit(&compact, 3 * length));
        assert!(stored_bodies_exceed_limit(&compact, 3 * length - 1));
        assert_eq!(
            bound_context_trace(&mut compact, 16_384, true)
                .unwrap_err()
                .to_string(),
            "full context hook trace exceeds the journal limit; unset PROTEUS_HOOK_TRACE=full"
        );
        bound_context_trace(&mut compact, 16_384, false).unwrap();

        // The conservative gate only avoids a discarded read. A retained
        // cold body is still serialized/validated and can refuse the trace.
        assert!(old[0].parts.is_cold());
        let mut retained = changed_trace(rows, vec![old[0].clone(), user]);
        // Composing a result can load its retained body. Re-cool the
        // equivalent owners so the final serialization must also read it.
        let pages = crate::model_standard::HistoryPages::default();
        for event in [&mut retained.input.event, retained.output.as_mut().unwrap()] {
            let HookEvent::BeforeContext { input, output, .. } = event else {
                unreachable!()
            };
            pages.evict(&mut input.messages).unwrap();
            pages.evict(&mut output.messages).unwrap();
        }
        let HookStepOutcome::Accepted {
            response: HookResponse::ContextPreparation { output },
        } = &mut retained.steps[0].outcome
        else {
            unreachable!()
        };
        pages.evict(&mut output.messages).unwrap();
        assert!(output.messages[0].parts.is_cold());
        let error = bound_context_trace(&mut retained, 16_384, false).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("context hook decisions exceed the journal payload limit")
        );
        let HookEvent::BeforeContext { input, .. } = &retained.input.event else {
            unreachable!()
        };
        assert!(input.messages[0].parts.is_cold());
    }

    #[test]
    fn archived_trace_releases_the_three_discarded_history_slabs() {
        let mut rows: Vec<_> = (0..4_096)
            .map(|_| CanonicalMessage::text(MessageRole::Assistant, "discarded"))
            .collect();
        let user = CanonicalMessage::text(MessageRole::User, "keep");
        rows.push(user.clone());
        let mut trace = changed_trace(rows, vec![user.clone()]);
        archive_context_input(&mut trace);
        let HookEvent::BeforeContext { input, output, .. } = &trace.input.event else {
            unreachable!()
        };
        let Some(HookEvent::BeforeContext {
            input: final_input, ..
        }) = &trace.output
        else {
            unreachable!()
        };
        for rows in [&input.messages, &output.messages, &final_input.messages] {
            assert_eq!(rows.as_slice(), std::slice::from_ref(&user));
            assert!(rows.capacity() < 4_096, "large discarded slab still held");
        }
        assert_eq!(
            output.metadata["proteus_archived_trace"]["input_messages"],
            4_097
        );
    }
}
