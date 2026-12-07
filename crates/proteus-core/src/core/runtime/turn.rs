use std::{error::Error as StdError, fmt, sync::Arc};

use anyhow::Result;
use tokio::time::{Duration, timeout};

use crate::{
    contracts::{
        CancellationToken, ExecutionAttribution, ExecutionScope, WorkflowHistoryInterruption,
    },
    core::SessionConfigSnapshot,
    domain::{AgentOutput, AgentTask, Event, EventContext},
    model_standard::CanonicalMessage,
};

use super::{
    AgentRuntime, ExecutionAdmissionSnapshot, ReservedRunCompletion,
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
        self.run_completion(text, cancellation).await?.into_result()
    }

    pub(crate) async fn run_completion(
        &self,
        text: String,
        cancellation: CancellationToken,
    ) -> Result<ReservedRunCompletion> {
        self.run_input_completion(text.into(), cancellation).await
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
            .run_reserved_completion_notifying(reserved, cancellation, capture_display, |_| async {})
            .await?;
        if capture_display {
            self.finish_run_display().await;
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
        let mut reservation_guard = self.session.steering.run_guard();
        let store = self
            .session
            .session_store
            .as_ref()
            .filter(|_| capture_display);
        let settled = async {
            // Admission already published the accepted input. Keep ownership
            // through validation errors and terminal publication, just as for
            // workflow failures; no canonical write precedes strict recovery.
            self.validate_cached_resume().await?;
            if let Some(store) = store {
                store.begin_display_capture().await;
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
                    RootTurnSettlement::Complete(finalization) => {
                        return Ok((output, finalization));
                    }
                }
            }
        }
        .await;

        let (result, finalization) = match settled {
            Ok((output, finalization)) => (Ok(output), finalization),
            Err(error) => {
                let finalization = self.session.steering.finalization_guard().await;
                (Err(error), finalization)
            }
        };
        reservation_guard.disarm();
        if let Err(error) = &result
            && turn_settlement_status(error, cancellation.is_cancelled())
                == crate::core::TurnSettlementStatus::Canceled
        {
            finalization.retain_undelivered();
            // Durable settlement is complete. Display capture and cache
            // cleanup can still take time on a long journal.
            on_canceled(error).await;
        }
        if !capture_display {
            self.session.release_history().await;
        }
        ReservedRunCompletion {
            result,
            _finalization: finalization,
        }
    }

    pub(crate) async fn finish_run_display(&self) -> Option<crate::core::CommittedDisplay> {
        let _run_guard = self.session.run_lock.lock().await;
        let display = match &self.session.session_store {
            Some(store) => store.finish_display_capture().await,
            None => None,
        };
        self.session.release_history().await;
        display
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
        let execution_scope = ExecutionScope::fresh(cancellation.clone());
        self.ensure_session_started_with_model(|| snapshot.model_ref.clone())
            .await?;
        let turn_id = reserved.turn_id;
        let execution_attribution = ExecutionAttribution::for_turn(
            execution_scope.execution_id,
            self.session.session_id,
            self.session.thread_id,
            turn_id,
        );
        let task = AgentTask::new(
            std::mem::take(&mut reserved.text).into_boxed_str(),
            self.services.cwd.clone(),
        );
        if cancellation.is_cancelled() {
            return Err(TurnAbort::Canceled.into());
        }
        let config_snapshot = snapshot.config_snapshot.as_deref();
        let interrupted_turns = if let Some(session_store) = &self.session.session_store {
            let (base_history_revision, interrupted_turns) =
                session_store.execution_state().await?;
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
            interrupted_turns
        } else {
            self.session.interrupted_turns.lock().await.clone()
        };
        let result = self
            .run_opened_turn(
                reserved,
                execution_scope.clone(),
                &snapshot,
                task,
                interrupted_turns,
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
                let status = turn_settlement_status(error, cancellation.is_cancelled());
                (status, None, Some(message))
            }
        };
        self.notify_turn_settled(
            &snapshot,
            execution_scope,
            execution_attribution,
            status,
            output,
            error_text.as_deref(),
        )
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
        if result.is_err()
            && let Some(store) = &self.session.session_store
        {
            // Settlement folds known effects whose after-hook was interrupted.
            // The next live turn must see the same progress as a cold resume.
            let (committed, _) = store
                .committed_history(self.session.thread_id, turn_id)
                .await?;
            super::history::refresh_committed_history(
                &mut *self.session.history.lock().await,
                committed,
            )?;
        }
        result
    }

    async fn run_opened_turn(
        &self,
        reserved: ReservedUserMessage,
        execution_scope: ExecutionScope,
        snapshot: &ExecutionAdmissionSnapshot,
        task: AgentTask,
        interrupted_turns: Vec<WorkflowHistoryInterruption>,
    ) -> Result<AgentOutput> {
        let turn_id = reserved.turn_id;
        let cancellation = execution_scope.cancellation.clone();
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
        let mut workflow_context = self
            .bind_agent_workflow_context(execution_scope, snapshot, turn_id)
            .await?;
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
            capture: Default::default(),
            admitted_calls: self.session.session_store.is_none().then(Default::default),
            recorded_compactions: Default::default(),
            recorded_changed_compactions: Default::default(),
            pending_effects: Default::default(),
        });
        workflow_context.history_recorder = checkpoint_recorder.clone();
        workflow_context.tool_recorder = checkpoint_recorder.clone();
        let workflow_timeout_ms = snapshot.runtime.registry.runtime_config.workflow_timeout_ms;
        let workflow = crate::core::reviewed_workflow::run(
            snapshot.runtime.registry.workflow.as_ref(),
            task,
            &checkpoint_recorder.initial_history,
            workflow_context,
            Some(checkpoint_recorder.as_ref()),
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
        let delivery_records = match &steering_model {
            Some(model) => model.delivery_records().await,
            None => Default::default(),
        };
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
        let history = match Arc::try_unwrap(checkpoint_recorder) {
            Ok(recorder) => recorder.initial_history,
            Err(shared) => shared.initial_history.clone(),
        };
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
        self.commit_history_update(turn_id, history_update, &workflow_output.compactions, false)
            .await?;
        Ok(workflow_output.output)
    }

    async fn persist_current_user_message(
        &self,
        turn_id: crate::domain::TurnId,
        user_message: &CanonicalMessage,
        config_snapshot: Option<&SessionConfigSnapshot>,
    ) -> Result<Vec<CanonicalMessage>> {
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
        history.push(user_message.clone());
        self.session
            .history_revision
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        *self.session.history_turn.lock().await = Some(turn_id);
        Ok(history.clone())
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
