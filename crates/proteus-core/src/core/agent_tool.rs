//! Bind turn presentation and control only for an actual agent tool call.
use std::sync::Arc;

use anyhow::Result;

use crate::{
    contracts::{AgentWorkflowContext, ExecutionAttribution, RequestOrigin, ToolContext},
    core::{AttributedUserInputTransport, BoundTools, ToolExecutionBinding},
    domain::{AgentTask, ToolCall, ToolResult},
};

pub(crate) async fn execute_agent_tool(
    ctx: &AgentWorkflowContext,
    task: &AgentTask,
    call: ToolCall,
) -> Result<ToolResult> {
    if ctx.is_cancelled() {
        anyhow::bail!("turn canceled by client");
    }
    let scope = &ctx.execution.scope;
    let mut origin = RequestOrigin::for_turn(scope.execution_id, ctx.thread_id, ctx.turn_id);
    if let Some(label) = &ctx.thread_label {
        origin = origin.with_label(label.clone());
    }
    let binding = ToolExecutionBinding::attributed(
        scope.clone(),
        ExecutionAttribution::for_turn(
            scope.execution_id,
            ctx.session_id,
            ctx.thread_id,
            ctx.turn_id,
        ),
        origin.clone(),
        ctx.tool_recorder.clone(),
    )
    .with_presentation(Some(super::tool_terminal_binding::ToolTurnPresentation {
        events: ctx.events.clone(),
        context: ctx.event_context(),
        terminal_registry: ctx.terminal_registry.clone(),
    }));
    let bound = BoundTools::from_execution(&ctx.execution, binding);
    bound
        .execute_enriched(task.cwd.clone(), call, |tool_ctx| {
            enrich_agent_tool_context(ctx, task, origin, tool_ctx);
        })
        .await
}

fn enrich_agent_tool_context(
    ctx: &AgentWorkflowContext,
    task: &AgentTask,
    origin: RequestOrigin,
    tool_ctx: &mut ToolContext,
) {
    tool_ctx.user_input = Some(Arc::new(AttributedUserInputTransport::new(
        ctx.user_input.clone(),
        origin,
    )));
    tool_ctx.task = Some(task.clone());
    tool_ctx.conversation = ctx.conversation.clone();
    tool_ctx.conversation_session_id = Some(ctx.session_id);
    tool_ctx.agent_control =
        crate::core::agent_control::bind_tool_host(ctx, tool_ctx.cancellation.clone());
}
