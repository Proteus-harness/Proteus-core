//! Execution-owned tool events and terminal publication for each actual call.
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;

use crate::{
    contracts::{
        EventEmitter, ToolTerminalController, ToolTerminalDescriptor, ToolTerminalHost,
        ToolTerminalRef,
    },
    domain::{CallId, Event, EventContext, ToolCall, ToolResult},
};

/// The turn owns the event stream even if it has no interactive terminal.
pub(super) struct ToolTurnPresentation {
    pub(super) events: Arc<EventEmitter>,
    pub(super) context: EventContext,
    pub(super) terminal_registry: Option<Arc<dyn ToolTerminalHost>>,
}

impl ToolTurnPresentation {
    // Keep the event envelope out of every suspended tool invocation.
    fn emit(&self, event: Event) -> impl Future<Output = Result<()>> {
        Box::pin(self.events.emit(self.context.clone(), event))
    }

    pub(super) fn tool_call_requested(
        &self,
        call: &ToolCall,
        parent_call_id: Option<CallId>,
    ) -> impl Future<Output = Result<()>> {
        self.emit(Event::ToolCallRequested {
            call: call.clone(),
            parent_call_id,
        })
    }

    pub(super) fn tool_call_resolved(&self, call: &ToolCall) -> impl Future<Output = Result<()>> {
        self.emit(Event::ToolCallResolved { call: call.clone() })
    }

    pub(super) fn approval_requested(
        &self,
        call: &ToolCall,
        reason: &str,
    ) -> impl Future<Output = Result<()>> {
        self.emit(Event::ApprovalRequested {
            call_id: call.id.clone(),
            reason: reason.to_owned(),
        })
    }

    pub(super) fn approval_resolved(
        &self,
        call: &ToolCall,
        approved: bool,
    ) -> impl Future<Output = Result<()>> {
        self.emit(Event::ApprovalResolved {
            call_id: call.id.clone(),
            approved,
        })
    }

    pub(super) fn tool_finished(&self, result: &ToolResult) -> impl Future<Output = Result<()>> {
        self.emit(Event::ToolFinished {
            result: result.clone(),
        })
    }

    pub(super) fn terminal_host(&self, call_id: &CallId) -> Option<Arc<dyn ToolTerminalHost>> {
        Some(Arc::new(EventTerminalHost {
            registry: self.terminal_registry.clone()?,
            events: self.events.clone(),
            context: self.context.clone(),
            call_id: call_id.clone(),
        }))
    }
}

struct EventTerminalHost {
    registry: Arc<dyn ToolTerminalHost>,
    events: Arc<EventEmitter>,
    context: EventContext,
    call_id: CallId,
}

#[async_trait]
impl ToolTerminalHost for EventTerminalHost {
    async fn publish(
        &self,
        descriptor: ToolTerminalDescriptor,
        controller: Arc<dyn ToolTerminalController>,
    ) -> Result<ToolTerminalRef> {
        let terminal = self.registry.publish(descriptor, controller).await?;
        self.events
            .emit(
                self.context.clone(),
                Event::ToolTerminalBound {
                    call_id: self.call_id.clone(),
                    terminal: terminal.clone(),
                },
            )
            .await?;
        Ok(terminal)
    }
}
