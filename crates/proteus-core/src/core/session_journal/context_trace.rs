//! Bound the diagnostic copy of pre-compaction history, not the live hook input.
use super::{JournalEntry, MAX_HOOK_TRACE_BYTES};
use crate::contracts::{HookEvent, HookResponse, HookStepOutcome, HookTrace};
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
    if crate::json_size::encoded_len(recorded, limit).is_none() {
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
    // The first changed response supersedes the seed, including its metadata.
    // Never annotate a handler response or the actual checkpoint.
    seed.metadata = serde_json::json!({"proteus_archived_trace": {
        "input_messages": ids.len(), "source_message_ids": ids,
    }});
    seed.messages.clone_from(&input.messages);
    if let Some(original) = final_input {
        original.messages.clone_from(&input.messages);
    }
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
}
