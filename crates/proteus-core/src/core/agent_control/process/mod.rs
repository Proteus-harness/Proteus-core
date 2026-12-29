//! Root-owned process agent control: ребёнок — отдельный
//! процесс `proteus server stdio` со своим named config («роль = профиль»).
//!
//! Родитель общается с ребёнком по stdio JSONL-протоколу app-server-а
//! (`StdioRequest`/`StdioOutput`): отправляет turn через `Send`, форвардит
//! approval/user-input запросы ребёнка в родительские transports (реальное
//! решение принимает пользователь родительской session), пере-эмитит
//! tool-события ребёнка под выделенным `child_thread_id` и возвращает
//! финальный `AgentOutput` как summary. Изоляция структурная: policy,
//! tools, model и permission mode ребёнка задаются его конфигом; сбой или
//! kill ребёнка не задевает родительский runtime (cancel = `Cancel` +
//! grace, затем kill).
//!
//! Исполнение — через `spawn`/`wait`/`cancel` (см. `PendingChildren`):
//! каждый запуск живёт detached tokio-таской на child-токене отмены.
//! Процессы роли переиспользуются через пул: до `max_processes`
//! одновременных детей на роль (semaphore), свободные процессы ждут в
//! глобально bounded `idle` (LRU `max_idle_processes`) и получают
//! `NewSession` перед свежей задачей. Resume atomically резервирует idle
//! child и проверяет session/role/cwd. `run` = `spawn` + `wait`.

mod child;
mod config;
mod detached;
mod messaging;
mod model_selection;
mod outcome;
mod output;
mod pool;
mod reservation;
mod run_turn;
#[cfg(test)]
mod tests;
mod turn;
pub(crate) use turn::process_peer_observes;

pub(crate) const PROCESS_PEER_EVENTS_ENV: &str = "PROTEUS_PROCESS_PEER_EVENTS";

use std::{
    path::PathBuf,
    sync::{Arc, Mutex as StdMutex, MutexGuard},
    time::Duration,
};

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use serde_json::{Value, json};

use crate::{
    contracts::{
        AgentControl, AgentControlHandle, AgentControlMessage, AgentControlRequest,
        AgentControlResult, AgentLifecycleStatus, AgentProfile, AgentWorkflowContext,
    },
    core::{AgentControlConfig, AgentControlSurface, AgentProfileExecution, ModelConfig},
    domain::{Event, ThreadId, new_call_id, new_thread_id},
};

use super::{
    coordination::TaskCoordinator,
    history::{HistoryNotifier, HistoryRetention},
    mailbox::ChildMailbox,
    pending::PendingChildren,
    requested_agent_target,
};
use config::{RoleRegistry, RoleState};
use model_selection::ModelChoices;
use outcome::finished_event;
use pool::{PooledChild, ProcessPool, ReleaseOutcome, ResumeReservation};
#[cfg(test)]
use turn::should_forward_child_event;
use turn::{ChildEventForwarder, PeerTurnContext, SourceCallBinding, TurnEnd, TurnTracker};

pub(super) struct ProcessAgentControl {
    inner: Arc<RunnerInner>,
    coordinator: Option<TaskCoordinator>,
    history_notifier: HistoryNotifier,
}

struct RunnerInner {
    roles: RoleRegistry,
    binary: PathBuf,
    remaining_depth: u64,
    max_parallel: usize,
    cancel_grace: Duration,
    pool: StdMutex<ProcessPool>,
    pending: StdMutex<PendingChildren>,
    models: ModelChoices,
}

/// Результат подготовки запуска (до `SubagentStarted`): спека роли, thread
/// ребёнка и resume-цель, если задан валидный `task_id`.
struct PreparedProcess {
    source_binding: Option<SourceCallBinding>,
    role_name: String,
    child_thread_id: ThreadId,
    resume: Option<ResumeReservation>,
    history: HistoryRetention,
    model: Option<ModelConfig>,
}

fn child_executable(configured: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(binary) = configured {
        return Ok(binary);
    }
    // A portable upgrade can replace the public pathname between pool creation
    // and the next spawn. Let exec resolve the running image, not the new file
    // at the old path. This does not override a profile's explicit launcher.
    #[cfg(target_os = "linux")]
    {
        let image = PathBuf::from("/proc/self/exe");
        std::fs::metadata(&image)
            .context("failed to resolve current executable for subagent children")?;
        Ok(image)
    }
    #[cfg(not(target_os = "linux"))]
    std::env::current_exe().context("failed to resolve current executable for subagent children")
}

impl ProcessAgentControl {
    pub(super) fn from_config(
        parsed: AgentControlConfig,
        history_notifier: HistoryNotifier,
        coordinator: Option<TaskCoordinator>,
    ) -> Result<Self> {
        let remaining_depth = config::effective_depth_budget(parsed.max_depth)?;
        anyhow::ensure!(
            parsed.surface == AgentControlSurface::Task
                || parsed
                    .roles
                    .iter()
                    .all(|role| role.execution == AgentProfileExecution::Session),
            "detached workflow roles require the task surface"
        );
        let roles = RoleRegistry::build(parsed.roles)?;
        let binary = child_executable(parsed.binary)?;
        Ok(Self {
            coordinator,
            history_notifier,
            inner: Arc::new(RunnerInner {
                roles,
                binary,
                remaining_depth,
                max_parallel: parsed.max_parallel,
                cancel_grace: Duration::from_millis(parsed.cancel_grace_ms),
                pool: StdMutex::new(ProcessPool::new(parsed.max_idle_processes)),
                pending: StdMutex::new(PendingChildren::default()),
                models: ModelChoices {
                    presets: parsed.model_presets,
                    defaults: parsed.model_defaults,
                },
            }),
        })
    }
}

impl RunnerInner {
    fn lock_pending(&self) -> Result<MutexGuard<'_, PendingChildren>> {
        self.pending
            .lock()
            .map_err(|_| anyhow!("agent-control pending registry lock poisoned"))
    }

    fn lock_pool(&self) -> Result<MutexGuard<'_, ProcessPool>> {
        self.pool
            .lock()
            .map_err(|_| anyhow!("agent-control process pool lock poisoned"))
    }

    fn admit_role(&self, request: &AgentControlRequest) -> Result<&RoleState> {
        if let Some(source) = request.metadata.get("source_call_id") {
            anyhow::ensure!(
                source.as_str().is_some_and(|source| !source.is_empty()),
                "subagent source_call_id must be a nonempty string"
            );
        }
        let role = self
            .roles
            .get(&request.role)
            .ok_or_else(|| anyhow!("unknown agent profile: {}", request.role))?;

        anyhow::ensure!(
            self.remaining_depth > 0,
            "agent-control depth limit reached (remaining budget 0)"
        );
        Ok(role)
    }

    /// Reserve a resumable peer before publishing the start event. Reserved
    /// peers cannot be reused or evicted while this task waits its role permit.
    fn prepare(
        &self,
        role: &RoleState,
        request: &AgentControlRequest,
        ctx: &AgentWorkflowContext,
    ) -> Result<PreparedProcess> {
        let model = self.models.resolve(&role.config, request, ctx)?;

        let (child_thread_id, resume) =
            match request.metadata.get("task_id").and_then(Value::as_str) {
                Some(task_id) => {
                    let child_thread_id = task_id.parse::<ThreadId>().with_context(|| {
                        format!("invalid task_id for resumable subagent: {task_id}")
                    })?;
                    let reservation = self.lock_pool()?.reserve_resume(
                        task_id,
                        ctx.session_id,
                        &request.role,
                        &request.task.cwd,
                    )?;
                    (child_thread_id, Some(reservation))
                }
                None => (new_thread_id(), None),
            };

        let history = resume
            .as_ref()
            .map(|reservation| reservation.history.clone())
            .unwrap_or_else(HistoryRetention::new);
        Ok(PreparedProcess {
            source_binding: SourceCallBinding::for_request(request, &ctx.tool_recorder),
            role_name: role.config.name.clone(),
            child_thread_id,
            resume,
            history,
            model,
        })
    }

    /// Берёт процесс роли в аренду. Resume использует заранее atomically
    /// reserved child; fresh — любой свободный same-role/same-cwd процесс либо
    /// новый (permit уже ограничил количество одновременных аренд).
    fn lease_process(
        &self,
        role_name: &str,
        role: &RoleState,
        resume: Option<&ResumeReservation>,
        cwd: &std::path::Path,
        parent_session_id: crate::domain::SessionId,
    ) -> Result<PooledChild> {
        let mut pool = self.lock_pool()?;
        match resume {
            Some(reservation) => pool.lease_reserved(reservation),
            None => pool.lease_fresh(
                &self.binary,
                role_name,
                &role.config,
                cwd,
                parent_session_id,
                self.remaining_depth - 1,
            ),
        }
    }

    async fn rollback_resume(&self, reservation: &ResumeReservation) -> Result<bool> {
        let outcome = self.lock_pool()?.cancel_reservation(reservation)?;
        terminate_evicted(outcome.evicted).await;
        Ok(outcome.retained)
    }

    async fn release_process(
        &self,
        leased: PooledChild,
        alive: bool,
        session_id: crate::domain::SessionId,
        task_id: String,
        history: HistoryRetention,
    ) -> Result<bool> {
        let ReleaseOutcome { retained, evicted } = self
            .lock_pool()?
            .release(leased, alive, session_id, task_id, history);
        terminate_evicted(evicted).await;
        Ok(retained)
    }

    fn discard_process(&self, leased: PooledChild) -> Result<()> {
        self.lock_pool()?.discard(leased);
        Ok(())
    }

    /// Терминальный исход без запуска turn-а (отмена до аренды процесса).
    async fn finish_interrupted(
        &self,
        role_name: &str,
        ctx: &PeerTurnContext,
        child_thread_id: ThreadId,
        status: AgentLifecycleStatus,
        resumable: bool,
    ) -> Result<AgentControlResult> {
        ctx.emit(
            ctx.parent.thread_id,
            finished_event(role_name.to_owned(), status, 0, child_thread_id),
        )
        .await?;
        Ok(AgentControlResult::new(String::new(), status)
            .with_child_thread_id(child_thread_id)
            .with_metadata(json!({ "resumable": resumable })))
    }

    /// Тело запуска: аренда процесса (в пределах permit-а роли), turn,
    /// возврат процесса в пул, resumable-учёт и `SubagentFinished`. Живёт
    /// detached tokio-таской; отменяется через выделенный child-токен.
    async fn execute(
        self: Arc<Self>,
        prepared: PreparedProcess,
        cwd: PathBuf,
        prompt: String,
        ctx: PeerTurnContext,
        mailbox: Arc<ChildMailbox>,
    ) -> Result<AgentControlResult> {
        let PreparedProcess {
            role_name,
            child_thread_id,
            resume,
            history,
            model,
            source_binding,
        } = prepared;
        let role = self
            .roles
            .get(&role_name)
            .ok_or_else(|| anyhow!("unknown agent profile: {role_name}"))?;
        let is_resume = resume.is_some();

        let permit = tokio::select! {
            // Cancellation already visible at admission must not consume a
            // ready permit and discard a resumable peer on its first write.
            biased;
            _ = ctx.scope.cancellation.cancelled() => {
                let _ = mailbox.close_and_discard();
                let resumable = match resume.as_ref() {
                    Some(reservation) => self.rollback_resume(reservation).await?,
                    None => false,
                };
                if !resumable {
                    history.expire();
                }
                return self
                    .finish_interrupted(
                        &role_name,
                        &ctx,
                        child_thread_id,
                        AgentLifecycleStatus::Cancelled,
                        resumable,
                    )
                    .await;
            }
            permit = role.permits.clone().acquire_owned() => {
                permit.map_err(|_| anyhow!("agent profile process pool is closed"))?
            }
        };

        let mut tracker = TurnTracker::new(role.config.max_summary_bytes);
        tracker.source_binding = source_binding;
        let forwarder = ChildEventForwarder {
            ctx: &ctx,
            child_thread_id,
            role: role_name.clone(),
            source_attribution: crate::contracts::ExecutionAttribution::for_turn(
                ctx.scope.execution_id,
                ctx.parent.session_id,
                ctx.parent.thread_id,
                ctx.parent.turn_id,
            ),
        };

        let finished = |status, iterations| {
            finished_event(role_name.clone(), status, iterations, child_thread_id)
        };

        let mut leased = match self.lease_process(
            &role_name,
            role,
            resume.as_ref(),
            &cwd,
            ctx.parent.session_id,
        ) {
            Ok(leased) => leased,
            Err(error) => {
                history.expire();
                let _ = mailbox.close_and_discard();
                drop(permit);
                let _ = ctx
                    .emit(
                        ctx.parent.thread_id,
                        finished(AgentLifecycleStatus::Errored, 0),
                    )
                    .await;
                return Err(error);
            }
        };

        let body_result = self
            .run_leased_turn(
                role.config.timeout_ms,
                prompt,
                &forwarder,
                &mut tracker,
                &mut leased,
                &mailbox,
                is_resume,
                model.as_ref(),
            )
            .await;

        if !matches!(&body_result, Ok(TurnEnd::Completed(_))) {
            let _ = mailbox.close_and_discard();
        }

        match body_result {
            Ok(end) => {
                leased.used = true;
                let child_alive = leased.child.is_alive();
                let session = tracker
                    .session_bound
                    .then(|| leased.child.session().cloned())
                    .flatten();

                let (status, summary, iterations, delivered_messages) = tracker.into_finished(end);

                // Процесс возвращается в пул до освобождения permit-а,
                // чтобы следующий ожидающий нашёл его в idle, а не спавнил
                // лишний процесс сверх max_processes.
                let resumable = self
                    .release_process(
                        leased,
                        child_alive,
                        ctx.parent.session_id,
                        child_thread_id.to_string(),
                        history,
                    )
                    .await?;
                drop(permit);

                ctx.emit(ctx.parent.thread_id, finished(status, iterations))
                    .await?;

                let mut metadata = json!({
                    "resumable": resumable,
                    "agent_messages_delivered": delivered_messages,
                });
                if let Some(session) = session {
                    metadata["subagent_session"] = serde_json::to_value(session)?;
                }
                let result = AgentControlResult::new(summary, status)
                    .with_child_thread_id(child_thread_id)
                    .with_metadata(metadata);
                Ok(result)
            }
            Err(error) => {
                history.expire();
                let iterations = tracker.iterations;
                drop(tracker);
                // Fatal-путь (EOF, ошибка child turn-а): процесс считается
                // невалидным — убиваем и хороним вместе с его task_id-ами.
                leased.child.kill().await;
                self.discard_process(leased)?;
                drop(permit);
                let _ = ctx
                    .emit(
                        ctx.parent.thread_id,
                        finished(AgentLifecycleStatus::Errored, iterations),
                    )
                    .await;
                Err(error)
            }
        }
    }
}

#[async_trait]
impl AgentControl for ProcessAgentControl {
    fn profiles(&self) -> Vec<AgentProfile> {
        self.inner.roles.profiles()
    }

    async fn permits_task_parallelism(&self, count: usize) -> bool {
        match &self.coordinator {
            Some(coordinator) => coordinator.permits_parallelism(count).await,
            None => true,
        }
    }

    /// `run` = `spawn` + `wait`: turn ребёнка живёт detached-таской, поэтому
    /// обрыв родительского future (отмена turn'а на границе block_on) не
    /// бросает процесс ребёнка без cancel-протокола — таска доводит
    /// `Cancel` + grace + kill и возвращает процесс в пул.
    async fn run(
        &self,
        request: AgentControlRequest,
        ctx: AgentWorkflowContext,
    ) -> Result<AgentControlResult> {
        let handle = self.spawn(request, ctx).await?;
        self.wait(&handle).await
    }

    async fn spawn(
        &self,
        request: AgentControlRequest,
        ctx: AgentWorkflowContext,
    ) -> Result<AgentControlHandle> {
        let role = self.inner.admit_role(&request)?;
        if role.config.execution == AgentProfileExecution::Workflow {
            return self.spawn_detached_workflow(role, request, ctx).await;
        }
        let prepared = self.inner.prepare(role, &request, &ctx)?;
        let mut reservation =
            reservation::SpawnReservation::new(self.inner.clone(), prepared.resume.clone());
        let ctx = PeerTurnContext::from_parent(ctx, role.config.inherit_permission_mode);
        let spawn_id = new_call_id();
        let mailbox = Arc::new(ChildMailbox::default());
        let agent_target = requested_agent_target(&request)?;
        let (reserve_result, retired) = self.inner.lock_pending()?.reserve(
            &spawn_id,
            ctx.scope.cancellation.clone(),
            mailbox.clone(),
            agent_target.clone(),
            self.inner.max_parallel,
            !request
                .metadata
                .get("control_plane_owned")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        );
        drop(retired);
        reserve_result?;

        reservation.reserve_pending(spawn_id.clone());
        if let Err(error) = ctx
            .emit(
                ctx.parent.thread_id,
                Event::SubagentStarted {
                    role: prepared.role_name.clone(),
                    description: request.description.clone(),
                    child_thread_id: prepared.child_thread_id,
                },
            )
            .await
        {
            return Err(error);
        }

        let handle = AgentControlHandle::new(
            spawn_id.clone(),
            prepared.role_name.clone(),
            prepared.child_thread_id,
        );
        if let Some(target) = agent_target.as_ref() {
            (self.history_notifier)(ctx.parent.session_id, target, prepared.history.clone());
        }
        // Admission has consumed the parent task and metadata. Only its cwd and
        // the child's own prompt cross into the detached turn.
        let join = tokio::spawn(self.inner.clone().execute(
            prepared,
            request.task.cwd,
            request.prompt,
            ctx,
            mailbox,
        ));
        self.inner.lock_pending()?.attach(&spawn_id, join);
        reservation.transfer();
        Ok(handle)
    }

    async fn wait(&self, handle: &AgentControlHandle) -> Result<AgentControlResult> {
        let outcome = self.inner.lock_pending()?.outcome(&handle.spawn_id)?;
        outcome.wait_ready().await;
        self.inner
            .lock_pending()?
            .consume(&handle.spawn_id, &outcome)
    }

    async fn cancel(&self, handle: &AgentControlHandle) -> Result<()> {
        let mailbox = self
            .inner
            .lock_pending()?
            .begin_cancel_and_close_mailbox(&handle.spawn_id)?;
        mailbox.wait_for_delivery_idle().await;
        Ok(())
    }

    async fn send(&self, handle: &AgentControlHandle, message: AgentControlMessage) -> Result<()> {
        self.inner.lock_pending()?.send(&handle.spawn_id, message)?;
        Ok(())
    }
}

async fn terminate_evicted(mut children: Vec<PooledChild>) {
    if children.len() <= 1 {
        if let Some(mut child) = children.pop() {
            child.child.kill().await;
        }
        return;
    }

    // The pool already removed this bounded batch from its ownership index.
    // Each kill includes waiting for that child to be reaped; don't delay
    // signaling unrelated evictions behind the first child's exit.
    futures_util::future::join_all(children.into_iter().map(|mut child| async move {
        child.child.kill().await;
    }))
    .await;
}
