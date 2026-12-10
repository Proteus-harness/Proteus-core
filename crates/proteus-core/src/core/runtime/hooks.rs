use super::{AgentRuntime, execution::ExecutionAdmission};
use crate::{
    contracts::{
        ExecutionAttribution, ExecutionHooks, ExecutionRecorder, HookEvent, HookEventKind,
        HookInput, HookTurnStatus, NoopExecutionRecorder,
    },
    core::{SessionExecutionRecorder, TurnSettlementStatus},
    domain::{AgentOutput, TurnId},
};
use std::sync::Arc;

impl AgentRuntime {
    pub(super) async fn notify_turn_started(
        &self,
        context: &crate::contracts::AgentWorkflowContext,
        task: &crate::domain::AgentTask,
        history: &[crate::model_standard::CanonicalMessage],
    ) {
        if !context
            .execution
            .hooks
            .is_active_for(HookEventKind::TurnStarted)
        {
            return;
        }
        if let Err(error) = context
            .execution
            .hooks
            .apply(HookInput {
                event: HookEvent::TurnStarted {
                    task: task.clone(),
                    history: history.to_vec(),
                },
                attribution: ExecutionAttribution::for_turn(
                    context.execution.scope.execution_id,
                    self.session.session_id,
                    self.session.thread_id,
                    context.turn_id,
                ),
                cwd: task.cwd.clone(),
                conversation: None,
            })
            .await
        {
            eprintln!("warning: turn_started hook recording failed: {error:#}");
        }
    }

    pub(super) async fn notify_turn_settled(
        &self,
        admission: &ExecutionAdmission,
        turn_id: TurnId,
        status: TurnSettlementStatus,
        output: Option<&AgentOutput>,
        error: Option<&str>,
    ) {
        let registry = &admission.binding().runtime.registry;
        if !registry.has_hook_subscriber(HookEventKind::TurnSettled) {
            return;
        }
        let execution_id = admission.scope().execution_id;
        let attribution = ExecutionAttribution::for_turn(
            execution_id,
            self.session.session_id,
            self.session.thread_id,
            turn_id,
        );
        let recorder: Arc<dyn ExecutionRecorder> = match &self.session.session_store {
            Some(store) => Arc::new(SessionExecutionRecorder::for_turn(
                store.clone(),
                execution_id,
                self.session.thread_id,
                turn_id,
            )),
            None => Arc::new(NoopExecutionRecorder),
        };
        let status = match status {
            TurnSettlementStatus::Success => HookTurnStatus::Success,
            TurnSettlementStatus::Error => HookTurnStatus::Error,
            TurnSettlementStatus::Canceled => HookTurnStatus::Canceled,
            TurnSettlementStatus::Timeout => HookTurnStatus::Timeout,
        };
        let hooks = registry.bind_hooks(admission.scope().clone(), recorder);
        if let Err(error) = hooks
            .apply(HookInput {
                event: HookEvent::TurnSettled {
                    status,
                    output: output.cloned(),
                    error: error.map(str::to_owned),
                },
                attribution,
                cwd: self.services.cwd.clone(),
                conversation: None,
            })
            .await
        {
            eprintln!("warning: turn_settled hook recording failed: {error:#}");
        }
    }
}
