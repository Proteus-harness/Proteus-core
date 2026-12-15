use std::sync::Arc;

use crate::{
    contracts::{
        AgentWorkflowContext, ExecutionRecorder, NoopExecutionRecorder, NoopToolExecutionRecorder,
        ToolExecutionRecorder,
    },
    core::{
        ModelExecutionBinding, SessionExecutionRecorder, SessionToolExecutionRecorder,
        context_preparation::RuntimeContextPreparation,
    },
    domain::TurnId,
};

use super::{AgentRuntime, execution::ExecutionAdmission};

impl AgentRuntime {
    /// Binds one admitted Turn to the generic execution mechanisms selected by
    /// its immutable runtime snapshot, then adds the agent/chat wrapper.
    ///
    /// This is intentionally an agent-layer adapter. Generic execution types do
    /// not depend on `TurnId`, while the normal interactive path preserves its
    /// journal and presentation attribution.
    pub(super) async fn bind_agent_workflow_context(
        &self,
        admission: &ExecutionAdmission,
        turn_id: TurnId,
    ) -> anyhow::Result<AgentWorkflowContext> {
        if let Some(store) = &self.session.session_store {
            *self.session.model_context.lock().await =
                crate::core::model_context::ModelContextState::from_snapshot(
                    store.model_context_before_turn(turn_id).await?,
                );
        }
        let model_context = self.session.model_context.lock().await.snapshot();
        let snapshot = admission.binding();
        let registry = &snapshot.runtime.registry;
        let execution_id = admission.scope().execution_id;
        let execution_recorder: Arc<dyn ExecutionRecorder> = match &self.session.session_store {
            Some(store) => Arc::new(SessionExecutionRecorder::for_turn(
                store.clone(),
                execution_id,
                self.session.thread_id,
                turn_id,
            )),
            None => Arc::new(NoopExecutionRecorder),
        };
        let tool_recorder: Arc<dyn ToolExecutionRecorder> = match &self.session.session_store {
            Some(store) => Arc::new(SessionToolExecutionRecorder::new(store.clone())),
            None => Arc::new(NoopToolExecutionRecorder),
        };
        let execution_recorder = Arc::new(
            crate::core::model_context::recorder::ContextExecutionRecorder {
                inner: execution_recorder,
                context: self.session.model_context.clone(),
            },
        );
        let conversation: Arc<dyn crate::contracts::ConversationReader> =
            Arc::new(self.session.conversation_reader());
        let options = match (
            snapshot.model_ref.as_ref(),
            self.session.session_store.as_ref(),
        ) {
            (Some(model), Some(store)) => {
                let schema = registry.model_session_options(model)?;
                crate::core::model_session_options::effective(store, model, schema)
                    .await?
                    .map(|options| {
                        let values = options.map(|(option, value)| (option.id, value)).collect();
                        (model.clone(), values)
                    })
            }
            _ => None,
        };
        let model_binding = ModelExecutionBinding::for_turn(
            admission.scope().clone(),
            self.services.events.clone(),
            self.session.session_id,
            self.session.thread_id,
            turn_id,
            execution_recorder,
        )
        .with_model_options(options)
        .with_conversation(conversation.clone())
        .with_tool_recorder(tool_recorder.clone())
        .with_tool_terminal_registry(self.services.terminals.clone());
        let attribution = model_binding.attribution();
        let bound_context = registry.bind_context(&model_binding);
        let execution = registry.execution_context_for_model(
            model_binding,
            self.services.approval.clone(),
            snapshot.permission_mode,
            snapshot.model_ref.as_ref(),
        )?;

        // The chat and its preparation hooks use the same admitted turn as the model.
        let preparation = Arc::new(RuntimeContextPreparation::new(
            execution.clone(),
            attribution,
            registry.cwd.clone(),
            Some(conversation.clone()),
        ));
        let mut context = AgentWorkflowContext::new(
            execution,
            self.session.session_id,
            self.session.thread_id,
            turn_id,
            snapshot.model_ref.clone(),
            snapshot.reasoning.clone(),
            registry.runtime_config.context_timeout_ms,
            self.services.events.clone(),
            bound_context,
            self.services.user_input.clone(),
            preparation,
            registry.agent_control.clone(),
        )
        .with_instructions(registry.instructions.clone())
        .with_tool_recorder(tool_recorder);
        context.conversation = Some(conversation);
        context.model_context = model_context;
        context.terminal_registry = Some(self.services.terminals.clone());
        Ok(context)
    }
}
