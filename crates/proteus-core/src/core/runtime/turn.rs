use std::{
    error::Error as StdError,
    fmt,
    sync::{Arc, atomic::Ordering},
};

use anyhow::Result;
use tokio::time::{Duration, timeout};

use crate::{
    contracts::{
        CancellationToken, ExecutionAttribution, ExecutionScope, WorkflowHistoryInterruption,
    },
    core::{CommittedDisplay, FinishedDisplayCapture, SessionConfigSnapshot},
    domain::{AgentOutput, AgentTask, Event, EventContext},
    model_standard::CanonicalMessage,
};

use super::{
    AgentRuntime, ReservedRunCompletion,
    execution::ExecutionAdmission,
    history::prepare_owned_history_update,
    steering::{
        ReservedUserMessage, RootTurnSettlement, SteeringModel, UserMessageReservation,
        weave_deliveries_into_output,
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TurnAbort {
    Canceled,
    WorkflowTimeout { timeout_ms: u64 },
    SettlementNotPersisted,
}

impl fmt::Display for TurnAbort {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Canceled => formatter.write_str("turn canceled by client"),
            Self::WorkflowTimeout { timeout_ms } => {
                write!(formatter, "workflow timed out after {timeout_ms}ms")
            }
            Self::SettlementNotPersisted => {
                formatter.write_str("failed to persist turn settlement")
            }
        }
    }
}

impl StdError for TurnAbort {}

impl AgentRuntime {
    pub async fn run(&self, text: String) -> Result<AgentOutput> {
        self.run_with_cancellation(text, CancellationToken::new())
            .await
    }

    pub async fn run_with_cancellation(
        &self,
        text: String,
        cancellation: CancellationToken,
    ) -> Result<AgentOutput> {
        self.run_input_completion(text.into(), cancellation)
            .await?
            .into_result()
    }

    pub(super) async fn run_input_completion(
        &self,
        input: crate::domain::UserMessageInput,
        cancellation: CancellationToken,
    ) -> Result<ReservedRunCompletion> {
        let _run_guard = self.session.run_lock.lock().await;
        let reserved = match self
            .reserve_user_message_with_options(input, crate::domain::RunOptions::default())
            .await?
        {
            UserMessageReservation::Start(reserved) => reserved,
            UserMessageReservation::Queued(_) => {
                anyhow::bail!("session acquired the run lock with an active root reservation")
            }
        };
        Ok(self
            .run_reserved_chain(reserved, cancellation, false, |_| async {})
            .await)
    }

    #[cfg(test)]
    pub(crate) async fn run_reserved_with_cancellation(
        &self,
        reserved: ReservedUserMessage,
        cancellation: CancellationToken,
    ) -> Result<AgentOutput> {
        self.run_reserved_completion(reserved, cancellation, false)
            .await?
            .into_result()
    }

    #[cfg(test)]
    pub(crate) async fn run_reserved_completion(
        &self,
        reserved: ReservedUserMessage,
        cancellation: CancellationToken,
        capture_display: bool,
    ) -> Result<ReservedRunCompletion> {
        let completion = self
            .run_reserved_completion_notifying(reserved, cancellation, capture_display, |_| async {
            })
            .await?;
        if capture_display && !completion.canceled_during_preparation {
            self.finish_run_display(false, false).await;
        }
        Ok(completion)
    }

    pub(crate) async fn run_reserved_completion_notifying<F>(
        &self,
        reserved: ReservedUserMessage,
        cancellation: CancellationToken,
        capture_display: bool,
        on_canceled: impl FnOnce(&anyhow::Error) -> F,
    ) -> Result<ReservedRunCompletion>
    where
        F: std::future::Future<Output = ()>,
    {
        let _run_guard = self.session.run_lock.lock().await;
        self.session
            .steering
            .validate_reservation(reserved.turn_id)
            .await?;
        Ok(self
            .run_reserved_chain(reserved, cancellation, capture_display, on_canceled)
            .await)
    }

    async fn run_reserved_chain<F>(
        &self,
        mut reserved: ReservedUserMessage,
        cancellation: CancellationToken,
        capture_display: bool,
        on_canceled: impl FnOnce(&anyhow::Error) -> F,
    ) -> ReservedRunCompletion
    where
        F: std::future::Future<Output = ()>,
    {
        let reservation_guard = self.session.steering.run_guard();
        let store = self
            .session
            .session_store
            .as_ref()
            .filter(|_| capture_display);
        let mut canceled_during_preparation = false;
        let settled = async {
            // Admission already published the accepted input. Keep ownership
            // through validation errors and terminal publication, just as for
            // workflow failures; no canonical write precedes strict recovery.
            // Only interrupt preparation. Once a turn can append to the
            // journal, it must settle through the normal persistence path.
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => {
                    canceled_during_preparation = true;
                    return Err(TurnAbort::Canceled.into());
                }
                prepared = async {
                    self.validate_cached_resume().await?;
                    if let Some(store) = store {
                        let source = store.begin_display_capture().await;
                        self.session.initial_display.get_or_init(|| source?.revision());
                    }
                    Ok::<_, anyhow::Error>(())
                } => prepared?,
            }
            loop {
                let turn_id = reserved.turn_id;
                let snapshot = reserved.snapshot.clone();
                let intent = reserved.intent.clone();
                let output = self.run_one_turn(reserved, cancellation.clone()).await?;
                if cancellation.is_cancelled() {
                    anyhow::bail!("turn canceled by client");
                }
                match self
                    .session
                    .steering
                    .settle_and_take_followup(turn_id)
                    .await?
                {
                    RootTurnSettlement::FollowUp(mut followup) => {
                        followup.snapshot = snapshot;
                        followup.intent = intent;
                        reserved = followup;
                    }
                    RootTurnSettlement::Complete(gate) => {
                        return Ok((output, gate));
                    }
                }
            }
        }
        .await;

        let (result, gate) = match settled {
            Ok((output, gate)) => (Ok(output), gate),
            Err(error) => {
                let gate = self.session.steering.lock_finalization().await;
                (Err(error), gate)
            }
        };
        // Locals drop in reverse order if this future is aborted during cleanup.
        let mut reservation = Some(reservation_guard);
        if let Err(error) = &result
            && turn_settlement_status(error, cancellation.is_cancelled())
                == crate::core::TurnSettlementStatus::Canceled
        {
            // Return drafts before publishing cancellation, but keep the gate.
            drop(reservation.take());
            on_canceled(error).await;
        }
        if !capture_display && !canceled_during_preparation {
            self.session.release_history().await;
        }
        ReservedRunCompletion {
            result,
            canceled_during_preparation,
            _reservation: reservation,
            _gate: gate,
        }
    }

    pub(crate) async fn finish_run_display(
        &self,
        keep_warm: bool,
        startup_pending: bool,
    ) -> Option<FinishedDisplayCapture> {
        let _run_guard = self.session.run_lock.lock().await;
        let display = match &self.session.session_store {
            Some(store) if keep_warm && startup_pending => store
                .defer_display_capture()
                .await
                .map(FinishedDisplayCapture::Deferred),
            Some(store) => store
                .finish_display_capture()
                .await
                .map(FinishedDisplayCapture::Ready),
            None => None,
        };
        if !keep_warm {
            self.session.release_history().await;
        }
        display
    }

    pub(crate) async fn hydrate_run_display(
        &self,
        capture: FinishedDisplayCapture,
    ) -> Option<CommittedDisplay> {
        match capture {
            FinishedDisplayCapture::Ready(ready) => Some(ready),
            FinishedDisplayCapture::Deferred(sealed) => {
                // A hibernated writer can retain the same lease token. Only
                // this still-resident idle runtime may hydrate its old capture.
                let _run_guard = self.session.run_lock.try_lock().ok()?;
                if !self.session.history_resident.load(Ordering::SeqCst) {
                    return None;
                }
                self.session
                    .session_store
                    .as_ref()?
                    .hydrate_display_capture(sealed)
                    .await
            }
        }
    }

    async fn run_one_turn(
        &self,
        mut reserved: ReservedUserMessage,
        cancellation: CancellationToken,
    ) -> Result<AgentOutput> {
        let snapshot = match reserved.snapshot.take() {
            Some(snapshot) => snapshot,
            None => self
                .capture_execution_snapshot(None)
                .await
                .with_config_snapshot(self.services.approval.as_ref()),
        };
        let admission = ExecutionAdmission::new(ExecutionScope::fresh(cancellation), snapshot);
        let snapshot = admission.binding();
        self.ensure_session_started_with_model(|| snapshot.model_ref.clone())
            .await?;
        let turn_id = reserved.turn_id;
        let execution_attribution = ExecutionAttribution::for_turn(
            admission.scope().execution_id,
            self.session.session_id,
            self.session.thread_id,
            turn_id,
        );
        let task = AgentTask::new(
            std::mem::take(&mut reserved.text).into_boxed_str(),
            self.services.cwd.clone(),
        );
        if admission.scope().cancellation.is_cancelled() {
            return Err(TurnAbort::Canceled.into());
        }
        let config_snapshot = snapshot.config_snapshot.as_deref();
        let (interrupted_turns, explicit_history_prefix_len) =
            if let Some(session_store) = &self.session.session_store {
                let (base_history_revision, interrupted_turns, explicit_history_prefix_len) =
                    session_store.execution_state().await?;
                if admission.scope().cancellation.is_cancelled() {
                    return Err(TurnAbort::Canceled.into());
                }
                session_store
                    .append_execution_journal_entry(
                        execution_attribution,
                        crate::core::JournalEntry::TurnOpened(crate::core::TurnOpened {
                            intent: reserved.intent.clone(),
                            task: task.clone(),
                            base_history_revision,
                            module_epoch: snapshot.runtime.epoch.as_u64(),
                            config_snapshot: serde_json::to_value(config_snapshot)?,
                        }),
                    )
                    .await?;
                // A cold resume and every admitted turn keep a revision alongside
                // the live history. Never skip rows from an older live projection.
                let prefix = explicit_history_prefix_len.filter(|_| {
                    self.session
                        .history_revision
                        .load(std::sync::atomic::Ordering::SeqCst)
                        == base_history_revision
                });
                (interrupted_turns, prefix)
            } else {
                (self.session.interrupted_turns.lock().await.clone(), None)
            };
        let result = self
            .run_opened_turn(
                reserved,
                &admission,
                task,
                interrupted_turns,
                explicit_history_prefix_len,
            )
            .await;
        let (status, output, error_text) = match &result {
            Ok(output) => (
                crate::core::TurnSettlementStatus::Success,
                Some(output),
                None,
            ),
            Err(error) => {
                let message = format!("{error:#}");
                let status =
                    turn_settlement_status(error, admission.scope().cancellation.is_cancelled());
                (status, None, Some(message))
            }
        };
        self.notify_turn_settled(&admission, turn_id, status, output, error_text.as_deref())
            .await;
        if self.session.session_store.is_none()
            && status == crate::core::TurnSettlementStatus::Canceled
        {
            let history_belongs_to_turn = *self.session.history_turn.lock().await == Some(turn_id);
            let anchor = self
                .session
                .history
                .lock()
                .await
                .last()
                .map(|message| message.id);
            if history_belongs_to_turn && let Some(after_message_id) = anchor {
                self.session.interrupted_turns.lock().await.push(
                    crate::contracts::WorkflowHistoryInterruption {
                        turn_id,
                        after_message_id,
                    },
                );
            }
        }
        if let Some(session_store) = &self.session.session_store
            && let Err(settlement_error) = session_store
                .append_journal_entry(
                    self.session.thread_id,
                    Some(turn_id),
                    crate::core::JournalEntry::TurnSettled(crate::core::TurnSettled {
                        status,
                        output: output.cloned(),
                        error: error_text,
                    }),
                )
                .await
        {
            let error = match result {
                Ok(_) => settlement_error,
                Err(turn_error) => settlement_error
                    .context(format!("turn outcome before settlement: {turn_error:#}")),
            };
            return Err(error.context(TurnAbort::SettlementNotPersisted));
        }
        if result.is_err() {
            // Settlement folds known effects whose after-hook was interrupted.
            // The next live turn must see the same progress as a cold resume.
            self.session.refresh_failed_turn(turn_id).await?;
        }
        result
    }

    async fn run_opened_turn(
        &self,
        reserved: ReservedUserMessage,
        admission: &ExecutionAdmission,
        task: AgentTask,
        interrupted_turns: Vec<WorkflowHistoryInterruption>,
        explicit_history_prefix_len: Option<usize>,
    ) -> Result<AgentOutput> {
        let turn_id = reserved.turn_id;
        let snapshot = admission.binding();
        let cancellation = admission.scope().cancellation.clone();
        let user_message = reserved.message;
        let event_context = EventContext::new(
            self.session.session_id,
            self.session.thread_id,
            Some(turn_id),
        );
        self.services
            .events
            .emit(
                event_context,
                Event::TurnStarted {
                    session_id: self.session.session_id,
                    thread_id: self.session.thread_id,
                    turn_id,
                },
            )
            .await?;
        let history = self
            .persist_current_user_message(
                turn_id,
                &user_message,
                snapshot.config_snapshot.as_deref(),
            )
            .await?;
        self.session.steering.confirm_admitted(user_message.id);
        if let Some(kind) = reserved.delivery {
            self.services
                .events
                .emit(
                    EventContext::new(
                        self.session.session_id,
                        self.session.thread_id,
                        Some(turn_id),
                    ),
                    Event::SteeringDelivered {
                        message_id: user_message.id,
                        text: task.text.clone(),
                        images: user_message.image_refs().cloned().collect(),
                        kind,
                        queued_count: self
                            .session
                            .steering
                            .queued_count_handle()
                            .load(std::sync::atomic::Ordering::Acquire),
                    },
                )
                .await?;
        }
        let mut workflow_context = self.bind_agent_workflow_context(admission, turn_id).await?;
        self.notify_turn_started(&workflow_context, &task, &history)
            .await;
        workflow_context.queued_user_messages = self.session.steering.queued_count_handle();
        workflow_context.intent = reserved.intent;
        workflow_context.permission_mode = snapshot.permission_mode;
        // Opening a turn and appending its user message keep the existing
        // interruptions. TurnStarted hooks cannot run models or tools.
        workflow_context.interrupted_turns = interrupted_turns;
        let steering_model = workflow_context.execution.model.as_ref().map(|model| {
            SteeringModel::new(
                model.clone(),
                self.session.steering.clone(),
                self.services.events.clone(),
                self.session.session_id,
                self.session.thread_id,
                turn_id,
            )
        });
        if let Some(model) = &steering_model {
            workflow_context.execution.model = Some(Arc::new(model.clone()));
        }
        let explicit_history_prefix_len = explicit_history_prefix_len.and_then(|prefix| {
            let before_user = history.len() - 1;
            if prefix == before_user {
                // The just-persisted user message directly extends the explicit prefix.
                Some(history.len())
            } else {
                (prefix < before_user).then_some(prefix)
            }
        });
        let checkpoint_recorder = Arc::new(super::checkpoint::TurnHistoryRecorder {
            attribution: ExecutionAttribution::for_turn(
                workflow_context.execution.scope.execution_id,
                self.session.session_id,
                self.session.thread_id,
                turn_id,
            ),
            store: self.session.session_store.clone(),
            history: self.session.history.clone(),
            revision: self.session.history_revision.clone(),
            model_context: self.session.model_context.clone(),
            interrupted_turns: self.session.interrupted_turns.clone(),
            initial_history: history,
            current_user: user_message.clone(),
            steering: steering_model.clone(),
            tools: workflow_context.tool_recorder.clone(),
            recorded: tokio::sync::Mutex::new(super::checkpoint::CheckpointState::at_turn_open(
                explicit_history_prefix_len,
            )),
            admitted_calls: self.session.session_store.is_none().then(Default::default),
            recorded_changed_compactions: Default::default(),
            pending_effects: Default::default(),
        });
        workflow_context.history_recorder = checkpoint_recorder.clone();
        workflow_context.tool_recorder = checkpoint_recorder.clone();
        let workflow_timeout_ms = snapshot.runtime.registry.runtime_config.workflow_timeout_ms;
        // Give the workflow its own history before starting the timeout.
        let workflow = super::reviewed_workflow::run(
            snapshot.runtime.registry.workflow.as_ref(),
            task,
            checkpoint_recorder.initial_history.to_vec(),
            workflow_context,
            &checkpoint_recorder,
        );
        let workflow_result = if workflow_timeout_ms == 0 {
            workflow.await
        } else {
            match timeout(Duration::from_millis(workflow_timeout_ms), workflow).await {
                Ok(result) => result,
                Err(_) => {
                    cancellation.cancel();
                    Err(TurnAbort::WorkflowTimeout {
                        timeout_ms: workflow_timeout_ms,
                    }
                    .into())
                }
            }
        };
        checkpoint_recorder.settle_in_memory_effects().await?;
        let delivery_records = SteeringModel::delivery_records(steering_model.as_ref()).await;
        let mut workflow_output = match workflow_result {
            Ok(output) => output,
            Err(error) => {
                if error
                    .downcast_ref::<crate::contracts::WorkflowFailure>()
                    .and_then(|failure| failure.history.as_ref())
                    .is_some_and(|progress| {
                        checkpoint_recorder
                            .validate_accepted_preparations(&progress.compactions)
                            .is_err()
                    })
                {
                    return self
                        .fail_turn_preserving_steering(turn_id, error, &delivery_records)
                        .await;
                }
                return self
                    .fail_turn_with_progress(
                        turn_id,
                        error,
                        &checkpoint_recorder.initial_history,
                        &user_message,
                        &delivery_records,
                    )
                    .await;
            }
        };
        if let Err(error) =
            checkpoint_recorder.validate_accepted_preparations(&workflow_output.compactions)
        {
            return self
                .fail_turn_preserving_steering(turn_id, error, &delivery_records)
                .await;
        }
        if cancellation.is_cancelled() {
            return self
                .fail_turn_preserving_steering(
                    turn_id,
                    TurnAbort::Canceled.into(),
                    &delivery_records,
                )
                .await;
        }
        let runtime_user_messages =
            match weave_deliveries_into_output(&mut workflow_output, &delivery_records) {
                Ok(messages) => messages,
                Err(error) => {
                    return self
                        .fail_turn_preserving_steering(turn_id, error, &delivery_records)
                        .await;
                }
            };
        // An external workflow may still retain its recorder after returning.
        let history = Arc::clone(&checkpoint_recorder.initial_history);
        drop(checkpoint_recorder);
        // Terminal rows have no checkpoint acknowledgement left to retain
        // them. Move the validated payload into the commit's history.
        let history_update = match prepare_owned_history_update(
            history,
            &user_message,
            workflow_output.new_messages,
            workflow_output.history_replacement,
            &workflow_output.compactions,
            &runtime_user_messages,
        ) {
            Ok(update) => update,
            Err(error) => {
                return self
                    .fail_turn_preserving_steering(turn_id, error, &delivery_records)
                    .await;
            }
        };
        self.commit_history_update(turn_id, history_update, false)
            .await?;
        Ok(workflow_output.output)
    }

    async fn persist_current_user_message(
        &self,
        turn_id: crate::domain::TurnId,
        user_message: &CanonicalMessage,
        config_snapshot: Option<&SessionConfigSnapshot>,
    ) -> Result<Arc<Vec<CanonicalMessage>>> {
        let mut history = self.session.history.lock().await;
        if let Some(session_store) = &self.session.session_store {
            session_store
                .append_history(
                    self.session.thread_id,
                    Some(turn_id),
                    std::slice::from_ref(user_message),
                )
                .await?;
            self.persist_config_snapshot_for_session(config_snapshot)
                .await;
        }
        let rows = Arc::make_mut(&mut *history);
        // A freshly restored conversation is usually exactly full. Avoid
        // doubling its entire buffer to admit one prompt before a checkpoint.
        if self.session.session_store.is_some() && rows.len() >= 1024 {
            rows.reserve_exact(1);
        }
        rows.push(user_message.clone());
        self.session
            .history_revision
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        *self.session.history_turn.lock().await = Some(turn_id);
        Ok(Arc::clone(&history))
    }
}

pub(crate) fn turn_settlement_status(
    error: &anyhow::Error,
    cancellation_is_set: bool,
) -> crate::core::TurnSettlementStatus {
    // An anyhow context is downcastable through anyhow's vtable, but need
    // not be an entry in the standard error source chain below.
    if error.downcast_ref::<TurnAbort>() == Some(&TurnAbort::SettlementNotPersisted) {
        return crate::core::TurnSettlementStatus::Error;
    }
    for cause in error.chain() {
        match cause.downcast_ref::<TurnAbort>() {
            Some(TurnAbort::WorkflowTimeout { .. }) => {
                return crate::core::TurnSettlementStatus::Timeout;
            }
            Some(TurnAbort::Canceled) => {
                return crate::core::TurnSettlementStatus::Canceled;
            }
            Some(TurnAbort::SettlementNotPersisted) => {
                return crate::core::TurnSettlementStatus::Error;
            }
            None => {}
        }
    }
    if cancellation_is_set {
        crate::core::TurnSettlementStatus::Canceled
    } else {
        crate::core::TurnSettlementStatus::Error
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{core::AppConfig, domain::new_turn_id, model_standard::MessageRole};

    #[tokio::test]
    async fn turn_open_shares_rows_until_live_history_changes() {
        let workspace = tempfile::tempdir().unwrap();
        let runtime = AgentRuntime::builder(AppConfig::default(), workspace.path().to_owned())
            .with_module_catalog(crate::test_support::module_catalog())
            .build()
            .unwrap();
        let prompt = CanonicalMessage::text(MessageRole::User, "first");
        let opening = runtime
            .persist_current_user_message(new_turn_id(), &prompt, None)
            .await
            .unwrap();
        assert!(Arc::ptr_eq(
            &opening,
            &*runtime.session.history.lock().await
        ));

        // A retained recorder must continue to see its own original request.
        let next = CanonicalMessage::text(MessageRole::User, "second");
        let live = runtime
            .persist_current_user_message(new_turn_id(), &next, None)
            .await
            .unwrap();
        assert!(!Arc::ptr_eq(&opening, &live));
        assert_eq!(opening.as_slice(), std::slice::from_ref(&prompt));
        assert_eq!(live.as_slice(), [prompt, next]);
    }
}
