//! Session-owned admission, cancellation and settlement shared by HTTP/stdio.
use super::{AppServerEvent, AppServerHandle, completed_transcript};
use crate::{
    contracts::CancellationToken,
    core::{
        PreparedUserMessage, SteeringQueueReceipt, TurnSettlementStatus, UserMessageReservation,
        UserMessageReservationAttempt,
    },
    domain::AgentOutput,
};
use anyhow::{Result, anyhow};
use proteus_contracts::app_protocol::{AppExecutionState, AppRun, AppRunStatus};
use tokio::{
    sync::{oneshot, watch},
    time::Instant,
};

mod operations;

#[cfg(test)]
mod tests;

#[derive(Default)]
pub(super) struct RunRegistry {
    active: Option<RunningRun>,
    // Shutdown/deletion must drain every outstanding display read. A new
    // message only needs the runtime reservation, never a display barrier.
    cleanup: Vec<watch::Receiver<bool>>,
    // Drop obsolete spools queued behind a slow read; a blocking read that
    // has already started stays owned by cleanup through its last write.
    pending_display: Option<CancellationToken>,
    // Quota and catalogue reads can restart a worker, but cannot extend
    // the model's live continuation past the last turn or command.
    last: Option<(AppRun, Instant)>,
    closed: bool,
    operations: std::collections::HashMap<String, StandaloneOperation>,
    worker_idle_since: Option<watch::Sender<Option<Instant>>>,
    #[cfg(test)]
    pause_display_cleanup: Option<oneshot::Receiver<()>>,
}

pub(super) struct RunningRun {
    pub info: AppRun,
    pub cancellation: CancellationToken,
    settled: watch::Receiver<bool>,
    is_command: bool,
}

pub(super) enum SendDispatch {
    Started(oneshot::Receiver<Result<AgentOutput>>),
    Queued(SteeringQueueReceipt),
}

enum UserMessageSource {
    Fresh(crate::domain::UserMessageInput),
    Retained(crate::domain::MessageId),
}

struct StandaloneOperation {
    cancellation: CancellationToken,
    settled: watch::Receiver<bool>,
}

impl RunRegistry {
    fn executing(&self) -> Option<&RunningRun> {
        self.active
            .as_ref()
            .filter(|run| run.info.status != AppRunStatus::Canceled)
    }

    fn is_idle(&self) -> bool {
        !self.closed
            && self.active.is_none()
            && self.cleanup.is_empty()
            && self.operations.is_empty()
    }

    fn publish_worker_idle(&self) {
        if let Some(idle_since) = &self.worker_idle_since {
            let idle = self.is_idle();
            idle_since.send_if_modified(|since| {
                if idle == since.is_some() {
                    return false;
                }
                *since = idle.then(Instant::now);
                true
            });
        }
    }

    pub(super) fn ensure_idle_for_model_configuration(&self) -> Result<()> {
        anyhow::ensure!(
            self.is_idle(),
            "model configuration requires an idle session"
        );
        Ok(())
    }

    fn check_admission(&self, run_id: &str, allow_queue: bool) -> Result<()> {
        anyhow::ensure!(!self.closed, "session is shutting down");
        if let Some(run) = self.executing() {
            anyhow::ensure!(!run.is_command, "session has an active command");
            anyhow::ensure!(
                run.info.status != AppRunStatus::CancelRequested,
                "session is still stopping the previous request"
            );
            anyhow::ensure!(allow_queue, "session already has an active run");
            anyhow::ensure!(
                run.info.run_id != run_id,
                "run id is already active: {run_id}"
            );
        }
        anyhow::ensure!(
            !self.operations.contains_key(run_id),
            "run id is already active: {run_id}"
        );
        Ok(())
    }

    fn snapshot(&self) -> AppExecutionState {
        if let Some(run) = &self.active
            && run.info.status == AppRunStatus::Canceled
        {
            return AppExecutionState {
                active: None,
                last: Some(run.info.clone()),
            };
        }
        AppExecutionState {
            active: self.active.as_ref().map(|run| run.info.clone()),
            last: self.last.as_ref().map(|(info, _)| info.clone()),
        }
    }
    fn record_last(&mut self, info: AppRun) {
        self.last = Some((info, Instant::now()));
    }

    fn publish(&self, server: &AppServerHandle) {
        self.publish_worker_idle();
        // Process peers never consume this display-only event.
        if server.events.projects_transcript() {
            let _ = server.events.send(AppServerEvent::ExecutionUpdated {
                execution: self.snapshot(),
            });
        }
    }
}

impl AppServerHandle {
    /// Atomically reserve an idle session for stdio rotation. No new admission
    /// can slip between the idle check and shutdown.
    pub(super) async fn close_idle_runs(&self) -> Result<()> {
        // A process peer publishes its terminal response before reclaiming
        // idle components. Queue rotation behind maintenance, just like Send;
        // the registry check still refuses active runs and commands.
        let _admission = self.message_admission.lock().await;
        let mut runs = self.runs.lock().await;
        anyhow::ensure!(runs.is_idle(), "new session requires an idle session");
        runs.closed = true;
        runs.publish_worker_idle();
        Ok(())
    }

    pub(super) async fn release_idle_component_workers(&self) -> Result<usize> {
        Ok(self.release_idle_component_workers_since(None).await?.0)
    }

    pub(super) async fn watch_worker_idle(&self) -> watch::Receiver<Option<Instant>> {
        let mut runs = self.runs.lock().await;
        let since = runs.is_idle().then(Instant::now);
        runs.worker_idle_since
            .get_or_insert_with(|| watch::channel(since).0)
            .subscribe()
    }

    /// Discovery can start a worker without admitting a turn. Give it a fresh
    /// retirement deadline, including when the previous one already elapsed.
    pub(super) async fn rearm_idle_worker_retirement(&self) {
        let runs = self.runs.lock().await;
        if let Some(idle) = runs.worker_idle_since.as_ref().filter(|_| runs.is_idle()) {
            idle.send_replace(Some(Instant::now()));
        }
    }

    pub(super) async fn release_idle_component_workers_since(
        &self,
        expected_idle_since: Option<Instant>,
    ) -> Result<(usize, Option<Instant>)> {
        self.retire_workers(expected_idle_since, None).await
    }

    /// Hold admission until broker retirement completes. Verify the HTTP
    /// watcher's deadline belongs to the current idle period under that lock.
    pub(super) async fn retire_workers(
        &self,
        expected_idle_since: Option<Instant>,
        budget: Option<&mut crate::core::model_residency::WarmWatch>,
    ) -> Result<(usize, Option<Instant>)> {
        let _admission = self.message_admission.lock().await;
        let runs = self.runs.lock().await;
        if !runs.is_idle()
            || expected_idle_since.is_some_and(|expected| {
                runs.worker_idle_since
                    .as_ref()
                    .and_then(|idle| *idle.borrow())
                    != Some(expected)
            })
        {
            return Ok((0, None));
        }
        let last_run = runs.last.as_ref().map(|(_, time)| *time);
        // A draft or a transcript opened only for reading has no live
        // continuation. It can retire at the ordinary first deadline.
        let http_idle = expected_idle_since
            .map(|_| crate::core::model_residency::HttpIdle { last_run, budget });
        let (released, next) = self.runtime.release_idle_workers_after(http_idle).await?;
        Ok((
            released,
            last_run.zip(next).map(|(time, delay)| time + delay),
        ))
    }

    pub async fn clear_history(&self) -> Result<()> {
        let server = self.clone();
        let (mut reply, result) = oneshot::channel();
        // The admitted clear must finish its live projection even if the
        // caller disappears after the durable mutation has started.
        tokio::spawn(async move {
            let admission = async {
                let admission = server.message_admission.lock().await;
                let runs = server.runs.lock().await;
                (admission, runs)
            };
            let (_admission, runs) = tokio::select! {
                biased;
                _ = reply.closed() => return,
                admission = admission => admission,
            };
            let outcome = server.clear_idle_history(&runs).await;
            let _ = reply.send(outcome);
        });
        result
            .await
            .map_err(|_| anyhow!("clear history task dropped before settlement"))?
    }

    async fn clear_idle_history(&self, runs: &RunRegistry) -> Result<()> {
        if runs.closed {
            return Err(anyhow!("session is shutting down"));
        }
        if !runs.is_idle() {
            return Err(anyhow!("cannot clear history while a run is active"));
        }
        self.runtime.clear_history().await?;
        if !self.events.projects_transcript() {
            return Ok(());
        }
        // The replacement is already durable. Cache failure must not report a
        // failed clear, but a successful projection prevents old data resurfacing.
        if let Err(error) = completed_transcript(self.runtime.clone()).await {
            eprintln!("warning: cleared history read cache could not be refreshed: {error:#}");
        }
        // A successful Replace([]) clears the canonical journal transcript.
        self.events.finish_progress(Ok(Vec::new().into()));
        self.events.publish_snapshot()
    }

    pub(super) async fn dispatch_user_message(
        &self,
        run_id: Option<String>,
        input: impl Into<crate::domain::UserMessageInput>,
        options: crate::domain::RunOptions,
        cancellation: CancellationToken,
    ) -> Result<SendDispatch> {
        self.admit_user_message(run_id, input, options, cancellation, true)
            .await
    }

    pub(super) async fn admit_user_message(
        &self,
        run_id: Option<String>,
        input: impl Into<crate::domain::UserMessageInput>,
        options: crate::domain::RunOptions,
        cancellation: CancellationToken,
        allow_queue: bool,
    ) -> Result<SendDispatch> {
        self.admit_user_message_source(
            run_id,
            UserMessageSource::Fresh(input.into()),
            options,
            cancellation,
            allow_queue,
        )
        .await
    }

    pub(super) async fn admit_retained_user_message(
        &self,
        run_id: String,
        message_id: crate::domain::MessageId,
    ) -> Result<SendDispatch> {
        self.admit_user_message_source(
            Some(run_id),
            UserMessageSource::Retained(message_id),
            Default::default(),
            CancellationToken::new(),
            false,
        )
        .await
    }

    async fn admit_user_message_source(
        &self,
        run_id: Option<String>,
        source: UserMessageSource,
        options: crate::domain::RunOptions,
        cancellation: CancellationToken,
        allow_queue: bool,
    ) -> Result<SendDispatch> {
        let run_id = run_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        // Serialize user sends while attachment preparation waits for storage,
        // leaving the run registry available to cancellation and settlement.
        let _admission = self.message_admission.lock().await;
        self.runs
            .lock()
            .await
            .check_admission(&run_id, allow_queue)?;
        let publish_fresh = matches!(source, UserMessageSource::Fresh(_));
        let mut message = match source {
            UserMessageSource::Fresh(input) => self
                .runtime
                .prepare_user_message(input, &options)
                .await?
                .into(),
            UserMessageSource::Retained(id) => PreparedUserMessage::Retained(id),
        };
        let mut runs = self.runs.lock().await;
        let reservation = loop {
            runs.check_admission(&run_id, allow_queue)?;
            match self
                .runtime
                .try_reserve_prepared_user_message(message, options.clone())
                .await?
            {
                UserMessageReservationAttempt::Ready(reservation) => break reservation,
                UserMessageReservationAttempt::Finalizing(pending) => {
                    // Completion holds its gate until terminal events are
                    // published under `runs`. Never wait for that gate while
                    // holding the mutex completion, Cancel and shutdown need.
                    message = pending;
                    drop(runs);
                    tokio::select! {
                        biased;
                        _ = cancellation.cancelled() => anyhow::bail!("run canceled before admission"),
                        _ = self.runtime.wait_user_message_finalization() => {},
                    }
                    runs = self.runs.lock().await;
                }
            }
        };
        if publish_fresh {
            self.publish_user_message_reservation(&reservation);
        }
        let reserved = match reservation {
            UserMessageReservation::Queued(receipt) => return Ok(SendDispatch::Queued(receipt)),
            UserMessageReservation::Start(reserved) => reserved,
        };
        let options = reserved.options();
        let (settled_tx, settled) = watch::channel(false);
        runs.active = Some(RunningRun {
            info: AppRun {
                run_id: run_id.clone(),
                options: options.clone(),
                status: AppRunStatus::Running,
                error: None,
            },
            cancellation: cancellation.clone(),
            settled: settled.clone(),
            is_command: false,
        });
        runs.publish(self);
        let (tx, rx) = oneshot::channel();
        let server = self.clone();
        tokio::spawn(async move {
            let capture_display = server.events.projects_transcript();
            // Keep the runtime reservation until its terminal state has been
            // published. The next user message can then be echoed immediately.
            let unsettled = &server;
            let completion = server
                .runtime
                .run_reserved_completion_notifying(
                    reserved,
                    cancellation.clone(),
                    capture_display,
                    |error| {
                        let error = format!("{error:#}");
                        async move { unsettled.publish_canceled_run(error).await }
                    },
                )
                .await;
            // Nothing was captured or committed when recovery was canceled.
            // Rebuilding the transcript would wait on the very same reader.
            let capture_display = capture_display
                && !completion
                    .as_ref()
                    .is_ok_and(|run| run.canceled_during_preparation);
            // The finalization gate still owns this writer. Detach its small
            // record spool before publishing completion and admitting another
            // run, without holding the registry across storage operations.
            let persisted = capture_display && server.runtime.session_store().is_some();
            let display = if persisted {
                let success = completion.as_ref().is_ok_and(|run| run.error().is_none());
                let managed_idle = server
                    .runs
                    .lock()
                    .await
                    .worker_idle_since
                    .as_ref()
                    .is_some_and(|sender| sender.receiver_count() != 0);
                server
                    .runtime
                    .finish_run_display(managed_idle, success)
                    .await
            } else {
                None
            };
            let memory_history = if capture_display && !persisted {
                Some(completed_transcript(server.runtime.clone()).await)
            } else {
                None
            };
            let mut runs = server.runs.lock().await;
            let canceled_was_published = runs
                .active
                .as_ref()
                .is_some_and(|run| run.info.status == AppRunStatus::Canceled);
            // The asynchronous HTTP send normally has no remaining reply
            // receiver. Its terminal event can own the output directly.
            let result = server.publish_turn_completion(completion, !tx.is_closed());
            let (status, error) = match &result {
                Ok(_) => (AppRunStatus::Success, None),
                Err(error) => {
                    let status = match crate::core::turn_settlement_status(
                        error,
                        cancellation.is_cancelled(),
                    ) {
                        TurnSettlementStatus::Canceled => AppRunStatus::Canceled,
                        TurnSettlementStatus::Timeout => AppRunStatus::Timeout,
                        _ => AppRunStatus::Error,
                    };
                    (status, Some(format!("{error:#}")))
                }
            };
            // Retire live rows before the next TurnStarted. The ticket also
            // fences a late projection when another run has already finished.
            if let Some(history) = memory_history {
                server.events.finish_run_progress(history);
            }
            let refresh = persisted
                .then(|| server.events.settle_preview())
                .flatten()
                .map(|preview| {
                    let superseded = CancellationToken::new();
                    if let Some(older) = runs.pending_display.replace(superseded.clone()) {
                        older.cancel();
                    }
                    runs.cleanup.push(settled.clone());
                    (preview, superseded)
                });
            runs.active = None;
            runs.record_last(AppRun {
                run_id,
                options,
                status,
                error,
            });
            if canceled_was_published {
                runs.publish_worker_idle();
            } else {
                runs.publish(&server);
            }
            #[cfg(test)]
            let pause = runs.pause_display_cleanup.take();
            drop(runs);
            // The preview was installed atomically; release any large omitted
            // rows and archive after unlocking the run and its event view.
            let refresh = refresh.map(|(preview, superseded)| (preview.into_ticket(), superseded));

            let snapshot = if capture_display {
                if canceled_was_published {
                    server.events.drain_child_bindings();
                }
                server.events.publish_snapshot()
            } else {
                Ok(())
            };
            let result = if canceled_was_published {
                if let Err(error) = snapshot {
                    eprintln!("warning: stopped turn snapshot could not be published: {error:#}");
                }
                result
            } else {
                snapshot.and(result)
            };
            let mut reply = result.transpose().map(|value| (tx, value));
            if let Some((ticket, superseded)) = refresh {
                // A canceled run has already returned drafts, persisted the
                // outcome and published the terminal state. A synchronous
                // sender need not wait for the disposable display projection.
                // Keep the cleanup barrier for shutdown, deletion and commands.
                // A cold startup likewise already has a local window.
                if (canceled_was_published
                    || server
                        .display_refresh
                        .as_ref()
                        .is_some_and(|r| r.borrow().is_none()))
                    && let Some((tx, value)) = reply.take()
                {
                    let _ = tx.send(value);
                }
                #[cfg(test)]
                if let Some(pause) = pause {
                    let _ = pause.await;
                }
                super::read_model::refresh_after_turn(&server, ticket, display, superseded).await;
                let mut runs = server.runs.lock().await;
                runs.cleanup.retain(|task| !task.same_channel(&settled));
                if runs.cleanup.is_empty() {
                    runs.pending_display = None;
                }
                runs.publish_worker_idle();
            }
            settled_tx.send_replace(true);
            if let Some((tx, value)) = reply {
                let _ = tx.send(value);
            }
        });
        Ok(SendDispatch::Started(rx))
    }

    /// Join a newer send only from a provisional display task. The run never
    /// waits for this task. Its new ticket supersedes the older projection.
    pub(super) async fn active_display_barrier(&self) -> Option<watch::Receiver<bool>> {
        let runs = self.runs.lock().await;
        runs.active.as_ref().map(|run| run.settled.clone())
    }

    pub(super) async fn usage_publication_pending(&self) -> bool {
        if self
            .display_refresh
            .as_ref()
            .is_some_and(|refresh| refresh.borrow().is_none())
        {
            return true;
        }
        let runs = self.runs.lock().await;
        !runs.cleanup.is_empty()
            || runs
                .active
                .as_ref()
                .is_some_and(|run| run.info.status == AppRunStatus::Canceled)
    }

    async fn publish_canceled_run(&self, error: String) {
        let mut runs = self.runs.lock().await;
        let run = runs
            .active
            .as_mut()
            .expect("settling run owns the registry");
        run.info.status = AppRunStatus::Canceled;
        run.info.error = Some(error);
        runs.publish(self);
    }

    pub(super) async fn cancel_run(&self, target_id: &str) -> Result<()> {
        let mut runs = self.runs.lock().await;
        if let Some(run) = runs.active.as_mut().filter(|r| r.info.run_id == target_id) {
            if run.info.status == AppRunStatus::Canceled {
                return Ok(());
            }
            run.info.status = AppRunStatus::CancelRequested;
            run.cancellation.cancel();
        } else if let Some(operation) = runs.operations.get(target_id) {
            operation.cancellation.cancel();
        } else if !runs.cleanup.is_empty()
            && runs.last.as_ref().is_some_and(|(run, _)| {
                run.run_id == target_id && run.status == AppRunStatus::Canceled
            })
        {
            return Ok(());
        } else {
            anyhow::bail!("unknown or completed run id for session: {target_id}");
        }
        runs.publish(self);
        Ok(())
    }

    pub(super) async fn run_module_command(
        &self,
        id: Option<String>,
        name: String,
        args: String,
    ) -> Result<crate::domain::ToolResult> {
        let id = id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let cancellation = CancellationToken::new();
        let (settled_tx, settled) = watch::channel(false);
        let mut runs = self.runs.lock().await;
        anyhow::ensure!(
            !runs.closed && runs.active.is_none() && runs.cleanup.is_empty(),
            "commands require an idle session"
        );
        anyhow::ensure!(
            !runs.operations.contains_key(&id),
            "run id is already active: {id}"
        );
        runs.active = Some(RunningRun {
            info: AppRun {
                run_id: id.clone(),
                options: Default::default(),
                status: AppRunStatus::Running,
                error: None,
            },
            cancellation: cancellation.clone(),
            settled,
            is_command: true,
        });
        runs.publish(self);
        drop(runs);
        // Independent of the response consumer: disconnect cannot abandon admission.
        let server = self.clone();
        let task = tokio::spawn(async move {
            let result = server
                .runtime
                .execute_user_command_with_args(
                    &name,
                    std::borrow::Cow::Owned(args),
                    cancellation.clone(),
                )
                .await;
            let mut runs = server.runs.lock().await;
            runs.active = None;
            runs.record_last(AppRun {
                run_id: id,
                options: Default::default(),
                status: if cancellation.is_cancelled() {
                    AppRunStatus::Canceled
                } else if result.as_ref().is_ok_and(|r| r.ok) {
                    AppRunStatus::Success
                } else {
                    AppRunStatus::Error
                },
                error: result.as_ref().err().map(|e| format!("{e:#}")),
            });
            runs.publish(&server);
            drop(runs);
            settled_tx.send_replace(true);
            result
        });
        task.await?
    }

    pub(super) async fn close_runs(&self) {
        let settled = {
            let mut runs = self.runs.lock().await;
            runs.closed = true;
            let mut settled: Vec<_> = runs
                .operations
                .values()
                .map(|operation| {
                    operation.cancellation.cancel();
                    operation.settled.clone()
                })
                .collect();
            if let Some(run) = runs.active.as_mut() {
                if run.info.status != AppRunStatus::Canceled {
                    run.info.status = AppRunStatus::CancelRequested;
                    run.cancellation.cancel();
                }
                settled.push(run.settled.clone());
            }
            settled.extend(runs.cleanup.iter().cloned());
            runs.publish(self);
            settled
        };
        for mut settled in settled {
            // Wait for the runtime task, not the HTTP/stdout response consumer.
            // A deleted session must not be recreated by late settlement writes.
            let _ = settled.wait_for(|done| *done).await;
        }
        // Admission is closed. Drain any in-flight attachment preparation
        // before the caller can remove session storage.
        let _admission = self.message_admission.lock().await;
    }

    pub(super) async fn running_run_ids(&self) -> Vec<String> {
        let runs = self.runs.lock().await;
        runs.executing()
            .into_iter()
            .map(|run| run.info.run_id.clone())
            .chain(runs.operations.keys().cloned())
            .collect()
    }
}

#[cfg(test)]
impl AppServerHandle {
    pub(super) async fn register_test_run(&self, id: &str, cancellation: CancellationToken) {
        self.register_test_run_until(id, cancellation, watch::channel(true).1)
            .await;
    }

    pub(super) async fn register_test_run_until(
        &self,
        id: &str,
        cancellation: CancellationToken,
        settled: watch::Receiver<bool>,
    ) {
        let mut runs = self.runs.lock().await;
        runs.active = Some(RunningRun {
            info: AppRun {
                run_id: id.to_owned(),
                options: Default::default(),
                status: AppRunStatus::Running,
                error: None,
            },
            cancellation,
            settled,
            is_command: false,
        });
        runs.publish(self);
    }
}
