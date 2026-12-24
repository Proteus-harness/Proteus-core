//! Execute an explicitly selected child role without allocating a conversation.

use std::{path::Path, sync::Arc, time::Duration};

use anyhow::{Context, Result, ensure};
use serde_json::json;
use tokio::{sync::OwnedSemaphorePermit, time::Instant};

use super::{ProcessAgentControl, RoleState, finished_event, reservation::SpawnReservation};
use crate::{
    contracts::{
        AgentControlHandle, AgentControlRequest, AgentControlResult, AgentLifecycleStatus,
        AgentWorkflowContext, ApprovalTransport, EventEmitter, ExecutionScope,
    },
    core::{AppConfig, PreparedAssembly, agent_control::mailbox::ChildMailbox},
    domain::{AgentTask, Event, EventContext, ExecutionId, PermissionMode, ThreadId, new_call_id},
};

struct DetachedWorkflow {
    task: AgentTask,
    scope: ExecutionScope,
    parent_execution_id: ExecutionId,
    parent_event_context: EventContext,
    events: Arc<EventEmitter>,
    approval: Arc<dyn ApprovalTransport>,
    parent_mode: PermissionMode,
    cancel_grace: Duration,
}

struct PreparedWorkflow {
    assembly: PreparedAssembly,
    _permit: OwnedSemaphorePermit,
    permission_mode: PermissionMode,
    timeout_ms: u64,
}

impl ProcessAgentControl {
    pub(super) async fn spawn_detached_workflow(
        &self,
        role: &RoleState,
        request: AgentControlRequest,
        parent: AgentWorkflowContext,
    ) -> Result<AgentControlHandle> {
        for unsupported in [
            "task_id",
            "agent_control_target",
            "control_plane_owned",
            "model",
            "effort",
        ] {
            ensure!(
                request.metadata.get(unsupported).is_none(),
                "detached workflow roles do not accept {unsupported}"
            );
        }
        let child_scope = ExecutionScope::fresh(parent.execution.scope.cancellation.child_token());
        ensure!(
            !child_scope.cancellation.is_cancelled(),
            "parent task was canceled"
        );
        let parent_event_context =
            EventContext::new(parent.session_id, parent.thread_id, Some(parent.turn_id));
        // The existing UI lifecycle has one logical thread label per child. It
        // is carried by parent events only and never opens a session or history.
        let child_thread_id: ThreadId = child_scope.execution_id.into_uuid();
        let handle =
            AgentControlHandle::new(new_call_id(), role.config.name.clone(), child_thread_id);
        let mailbox = Arc::new(ChildMailbox::default());
        mailbox.close_and_discard()?;
        let mut reservation = SpawnReservation::new(self.inner.clone(), None);
        let (reserve_result, retired) = self.inner.lock_pending()?.reserve(
            &handle.spawn_id,
            child_scope.cancellation.clone(),
            mailbox,
            None,
            self.inner.max_parallel,
            true,
        );
        drop(retired);
        reserve_result?;
        reservation.reserve_pending(handle.spawn_id.clone());
        parent
            .events
            .emit(
                parent_event_context.clone(),
                Event::SubagentStarted {
                    role: handle.role.clone(),
                    description: request.description,
                    child_thread_id,
                },
            )
            .await?;
        let call = DetachedWorkflow {
            task: AgentTask::new(request.prompt, request.task.cwd),
            scope: child_scope,
            parent_execution_id: parent.execution.scope.execution_id,
            parent_event_context,
            events: parent.events,
            approval: parent.execution.approval,
            parent_mode: parent.permission_mode,
            cancel_grace: self.inner.cancel_grace,
        };
        let owner = self.inner.clone();
        let role_name = handle.role.clone();
        let join = tokio::spawn(async move {
            let role = owner
                .roles
                .get(&role_name)
                .with_context(|| format!("unknown agent profile: {role_name}"))?;
            call.execute(role, role_name, child_thread_id).await
        });
        self.inner.lock_pending()?.attach(&handle.spawn_id, join);
        reservation.transfer();
        Ok(handle)
    }
}

impl DetachedWorkflow {
    async fn execute(
        self,
        role: &RoleState,
        role_name: String,
        child_thread_id: ThreadId,
    ) -> Result<AgentControlResult> {
        let (status, summary) = self.run(role).await;
        self.events
            .emit(
                self.parent_event_context,
                finished_event(role_name, status, 0, child_thread_id),
            )
            .await?;
        let summary = super::super::retain_summary(
            summary,
            role.config.max_summary_bytes.unwrap_or(64 * 1024),
        );
        Ok(AgentControlResult::new(summary, status)
            .with_child_thread_id(child_thread_id)
            .with_metadata(json!({
                "resumable": false,
                "child_execution_id": self.scope.execution_id,
                "parent_execution_id": self.parent_execution_id,
            })))
    }

    async fn run(&self, role: &RoleState) -> (AgentLifecycleStatus, String) {
        use AgentLifecycleStatus::{Cancelled, Completed, Errored, TimedOut};

        let role_deadline = role.config.timeout_ms.map(deadline_from_ms);
        let prepared = tokio::select! {
            biased;
            _ = self.scope.cancellation.cancelled() => return (Cancelled, String::new()),
            _ = wait_deadline(role_deadline) => {
                self.scope.cancellation.cancel();
                return (TimedOut, String::new());
            }
            result = self.prepare(role) => match result {
                Ok(prepared) => prepared,
                Err(error) => return (Errored, format!("{error:#}")),
            },
        };
        let deadline = role_deadline
            .into_iter()
            .chain((prepared.timeout_ms != 0).then(|| deadline_from_ms(prepared.timeout_ms)))
            .min();
        let invocation = self.invoke(&prepared);
        tokio::pin!(invocation);
        let status = tokio::select! {
            biased;
            _ = self.scope.cancellation.cancelled() => Cancelled,
            _ = wait_deadline(deadline) => TimedOut,
            result = &mut invocation => return match result {
                Ok(summary) => (Completed, summary),
                Err(error) => (Errored, format!("{error:#}")),
            },
        };
        // Keep the invocation and its role permit alive during cooperative
        // cancellation so the component broker can settle the running call.
        self.scope.cancellation.cancel();
        let _ = tokio::time::timeout(self.cancel_grace, invocation).await;
        (status, String::new())
    }

    async fn prepare(&self, role: &RoleState) -> Result<PreparedWorkflow> {
        let permit = role
            .permits
            .clone()
            .acquire_owned()
            .await
            .context("role permits closed")?;
        let config_path = AppConfig::resolve_config_path(Some(Path::new(&role.config.config)))
            .await?
            .context("detached workflow requires a child profile")?;
        let mut config = AppConfig::load(Some(&config_path)).await?;
        ensure!(
            config.modules.workflow.is_some(),
            "detached child profile must select a Workflow"
        );
        let timeout_ms = config.runtime.workflow_timeout_ms;
        let permission_mode = detached_permission_mode(self.parent_mode, config.permissions.mode);
        // A profile may also be used for chat. Leave session storage and
        // peer control out of its standalone assembly.
        config.agent_control = Default::default();
        config.modules.session_storage = None;
        let cwd = self.task.cwd.clone();
        let cancellation = self.scope.cancellation.clone();
        tokio::task::spawn_blocking(move || {
            ensure!(!cancellation.is_cancelled(), "detached child was canceled");
            let assembly = PreparedAssembly::from_config(config, cwd, Some(&config_path))?;
            Ok(PreparedWorkflow {
                assembly,
                _permit: permit,
                permission_mode,
                timeout_ms,
            })
        })
        .await?
    }

    /// A completed workflow returns only its result. History is never passed
    /// to or retained from this child role.
    async fn invoke(&self, prepared: &PreparedWorkflow) -> Result<String> {
        let registry = prepared.assembly.registry();
        let context = registry.workflow_execution_context(
            self.scope.clone(),
            self.approval.clone(),
            prepared.permission_mode,
        )?;
        let output = registry
            .workflow
            .run(self.task.clone(), Vec::new(), context)
            .await?;
        ensure!(
            output.new_messages.is_empty()
                && output.history_replacement.is_none()
                && output.compactions.is_empty(),
            "detached Workflow returned conversation mutations"
        );
        Ok(output.output.text)
    }
}

fn deadline_from_ms(ms: u64) -> Instant {
    Instant::now() + Duration::from_millis(ms)
}

async fn wait_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

fn detached_permission_mode(parent: PermissionMode, role: PermissionMode) -> PermissionMode {
    use PermissionMode::{Auto, Plan};
    if matches!(parent, Plan | Auto) || matches!(role, Plan | Auto) {
        Plan
    } else {
        PermissionMode::Normal
    }
}
