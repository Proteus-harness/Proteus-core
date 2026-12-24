//! Review workflow completion against the live turn recorder.
use crate::{
    contracts::{
        AgentWorkflowContext, EventSink, ExecutionAttribution, HookEvent, HookEventKind, HookInput,
        Workflow, WorkflowContinuation, WorkflowHistoryUpdate, WorkflowOutput,
    },
    domain::{AgentTask, Event, EventEnvelope, HistoryCompactionReport, MessageId},
    model_standard::{CanonicalMessage, InstructionBlock, InstructionKind},
};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use std::sync::Arc;

use super::checkpoint::TurnHistoryRecorder;

const MAX_CONTINUATIONS: u32 = 8;

// Workflows can emit candidate finals. Only an accepted final reaches the UI.
struct ReviewedEvents(Arc<crate::contracts::EventEmitter>);
#[async_trait]
impl EventSink for ReviewedEvents {
    async fn append(&self, envelope: EventEnvelope) -> Result<()> {
        if !matches!(envelope.event, Event::TurnFinished { .. }) {
            self.0
                .emit(
                    crate::domain::EventContext::new(
                        envelope.session_id,
                        envelope.thread_id,
                        envelope.turn_id,
                    ),
                    envelope.event,
                )
                .await?;
        }
        Ok(())
    }
}

pub(super) async fn run(
    workflow: &dyn Workflow,
    task: AgentTask,
    mut history: Vec<CanonicalMessage>,
    context: AgentWorkflowContext,
    recorder: &TurnHistoryRecorder,
) -> Result<WorkflowOutput> {
    if !context
        .execution
        .hooks
        .is_active_for(HookEventKind::BeforeStop)
    {
        return workflow.run(task, history, context.into()).await;
    }
    let initial_history = &recorder.initial_history;
    let original_user_message_id = history
        .last()
        .context("completion review has no persisted user anchor")?
        .id;
    let mut continuation = None;
    let events = Arc::new(crate::contracts::EventEmitter::new(Arc::new(
        ReviewedEvents(context.events.clone()),
    )));
    for attempt in 0..=MAX_CONTINUATIONS {
        if context.execution.is_cancelled() {
            bail!("workflow execution canceled");
        }
        let mut invocation = context.clone();
        invocation.events = events.clone();
        invocation.continuation = continuation;
        if let Some(review) = &invocation.continuation {
            invocation.instructions.push(InstructionBlock::new(
                InstructionKind::Developer,
                review.reason.clone(),
                128,
            ));
        }
        let mut output = workflow
            .run(task.clone(), history, invocation.into())
            .await?;
        recorder.normalize_candidate(&mut output).await?;
        // Validate and commit the candidate before waiting on its review. A
        // timeout, failed reviewer or cancellation retains this known progress.
        recorder
            .commit_review(WorkflowHistoryUpdate {
                new_messages: output.new_messages.clone(),
                history_replacement: output.history_replacement.clone(),
                compactions: output.compactions.clone(),
            })
            .await?;
        let reviewed = match context
            .execution
            .hooks
            .apply(HookInput {
                event: HookEvent::BeforeStop {
                    task: task.clone(),
                    history: candidate_history(&output, initial_history),
                    output: output.output.clone(),
                    attempt,
                    continuation: None,
                },
                attribution: ExecutionAttribution::for_turn(
                    context.execution.scope.execution_id,
                    context.session_id,
                    context.thread_id,
                    context.turn_id,
                ),
                cwd: task.cwd.clone(),
                conversation: None,
            })
            .await?
        {
            HookEvent::BeforeStop {
                continuation,
                history,
                ..
            } => continuation.map(|reason| (reason, history)),
            _ => bail!("hook changed completion review event kind"),
        };
        if context.execution.is_cancelled() {
            bail!("workflow execution canceled");
        }
        let Some((reason, next_history)) = reviewed else {
            context
                .events
                .emit(
                    crate::domain::EventContext::new(
                        context.session_id,
                        context.thread_id,
                        Some(context.turn_id),
                    ),
                    Event::TurnFinished {
                        output: output.output.clone(),
                    },
                )
                .await?;
            return Ok(output);
        };
        if attempt == MAX_CONTINUATIONS {
            bail!("before_stop continuation limit exceeded ({MAX_CONTINUATIONS})");
        }
        let current_user_message_id =
            reviewed_user_anchor(original_user_message_id, &output.compactions);
        // A validated ContinueTurn changes only the reason, not its input history.
        history = next_history;
        continuation = Some(WorkflowContinuation {
            attempt: attempt + 1,
            reason,
            current_user_message_id,
            history: WorkflowHistoryUpdate {
                new_messages: output.new_messages,
                history_replacement: output.history_replacement,
                compactions: output.compactions,
            },
        });
    }
    unreachable!("bounded completion review loop always settles")
}

fn reviewed_user_anchor(mut current: MessageId, reports: &[HistoryCompactionReport]) -> MessageId {
    for report in reports {
        // The checkpoint treats each report as a simultaneous mapping.
        // A newly assigned ID can be a source only in a later report.
        if let Some(replacement) = report
            .user_message_replacements
            .iter()
            .find(|replacement| replacement.source_message_id == current)
        {
            current = replacement.replacement_message_id;
        }
    }
    current
}

fn candidate_history(
    output: &WorkflowOutput,
    initial_history: &[CanonicalMessage],
) -> Vec<CanonicalMessage> {
    let base = output
        .history_replacement
        .as_deref()
        .unwrap_or(initial_history);
    base.iter().chain(&output.new_messages).cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::CompactionUserMessageReplacement;

    #[test]
    fn review_anchor_advances_only_once_per_committed_report() {
        let original = MessageId::from_u128(1);
        let first = MessageId::from_u128(2);
        let unrelated = MessageId::from_u128(3);
        let final_anchor = MessageId::from_u128(4);
        let replacement = |source, destination| CompactionUserMessageReplacement {
            source_message_id: source,
            replacement_message_id: destination,
        };
        let report = |items| {
            let mut report = HistoryCompactionReport::unchanged(1, None);
            report.changed = true;
            report.user_message_replacements = items;
            report
        };
        let mut simultaneous = report(vec![
            replacement(original, first),
            replacement(first, unrelated),
        ]);
        assert_eq!(
            reviewed_user_anchor(original, std::slice::from_ref(&simultaneous)),
            first,
        );
        simultaneous.user_message_replacements.reverse();
        assert_eq!(
            reviewed_user_anchor(original, std::slice::from_ref(&simultaneous)),
            first,
        );
        let final_report = report(vec![replacement(first, final_anchor)]);
        assert_eq!(
            reviewed_user_anchor(original, &[simultaneous, final_report]),
            final_anchor,
        );
    }
}
