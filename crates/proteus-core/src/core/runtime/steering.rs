//! Session-owned root steering queue and model-boundary delivery.
//!
//! The queue belongs to runtime/session, while workflows continue to receive
//! the ordinary `Model` contract. `SteeringModel` observes canonical model
//! responses: a response with tool calls opens one delivery boundary before
//! the next model call. Messages that never reach such a boundary are promoted
//! to follow-up turns after settlement.

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use anyhow::{Result, ensure};
use async_trait::async_trait;
use futures_util::StreamExt;
use tokio::sync::{Mutex, OwnedMutexGuard, watch};

use crate::{
    contracts::{EventEmitter, Model, ModelEventStream},
    domain::{
        Event, EventContext, MessageId, ModelRef, SteeringDeliveryKind, ThreadId, TurnId,
        new_turn_id,
    },
    model_standard::{
        CanonicalMessage, CanonicalModelRequest, CanonicalModelResponse, ModelCapabilities,
        ModelStreamEvent,
    },
};

mod commands;
#[cfg(test)]
use crate::model_standard::MessageRole;
mod snapshot;
pub(crate) use snapshot::QueuedMessagesSnapshot;
mod weave;

#[cfg(test)]
use crate::contracts::WorkflowOutput;
use weave::weave_deliveries_into_request;
pub(crate) use weave::{weave_deliveries_into_failed_history, weave_deliveries_into_output};

const MAX_QUEUED_MESSAGES: usize = 32;
const MAX_QUEUED_BYTES: usize = 512 * 1024;
const MAX_MESSAGE_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone)]
pub(crate) struct ReservedUserMessage {
    pub(crate) turn_id: TurnId,
    pub(crate) message: CanonicalMessage,
    pub(crate) text: String,
    pub(crate) delivery: Option<SteeringDeliveryKind>,
    pub(crate) intent: Option<String>,
    pub(super) snapshot: Option<super::ExecutionAdmissionSnapshot>,
}

impl ReservedUserMessage {
    pub(crate) fn options(&self) -> crate::domain::RunOptions {
        crate::domain::RunOptions {
            intent: self.intent.clone(),
            permission_mode: self.snapshot.as_ref().map(|s| s.permission_mode),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct SteeringQueueReceipt {
    pub(crate) message_id: MessageId,
    pub(crate) text: String,
    pub(crate) active_turn_id: TurnId,
    pub(crate) queued_count: usize,
}

#[derive(Debug)]
pub(crate) enum UserMessageReservation {
    Start(ReservedUserMessage),
    Queued(SteeringQueueReceipt),
}

pub(crate) enum UserMessageReservationAttempt {
    Ready(UserMessageReservation),
    /// Preserve already admitted attachments while the transport publishes the
    /// previous terminal state. Its admission mutex must be released to wait.
    Finalizing(PreparedUserMessage),
}

pub(crate) enum PreparedUserMessage {
    New(CanonicalMessage),
    Retained(MessageId),
}

impl From<CanonicalMessage> for PreparedUserMessage {
    fn from(message: CanonicalMessage) -> Self {
        Self::New(message)
    }
}

#[derive(Debug, Clone)]
struct QueuedUserMessage {
    message: CanonicalMessage,
    // Queue and watch share the text. Keep a String so delivery can reclaim it.
    text: Arc<String>,
    origin: TurnId,
}

#[derive(Default)]
struct SteeringQueueState {
    active_turn_id: Option<TurnId>,
    queued: VecDeque<QueuedUserMessage>,
    retained: VecDeque<QueuedUserMessage>,
    /// A supplement selected as the next root input before durable admission.
    opening: Option<QueuedUserMessage>,
    queued_bytes: usize,
}

/// Bounded queue shared by every root turn in one runtime session.
pub(crate) struct SessionSteering {
    state: StdMutex<SteeringQueueState>,
    queued_count: Arc<AtomicUsize>,
    finalization_gate: Arc<Mutex<()>>,
    snapshots: watch::Sender<QueuedMessagesSnapshot>,
    #[cfg(test)]
    deferred_admission: tokio::sync::Notify,
}

impl Default for SessionSteering {
    fn default() -> Self {
        Self {
            state: StdMutex::new(SteeringQueueState::default()),
            queued_count: Arc::new(AtomicUsize::new(0)),
            finalization_gate: Arc::new(Mutex::new(())),
            snapshots: watch::channel(QueuedMessagesSnapshot::default()).0,
            #[cfg(test)]
            deferred_admission: tokio::sync::Notify::new(),
        }
    }
}

impl SessionSteering {
    #[cfg(test)]
    pub(crate) async fn reserve(&self, text: String) -> Result<UserMessageReservation> {
        self.reserve_with_options(text, crate::domain::RunOptions::default())
            .await
    }

    #[cfg(test)]
    pub(crate) async fn reserve_with_options(
        &self,
        text: String,
        options: crate::domain::RunOptions,
    ) -> Result<UserMessageReservation> {
        validate_message(&text)?;
        let message = CanonicalMessage::text(MessageRole::User, text.clone());
        self.reserve_message_with_options(message, options).await
    }

    pub(crate) async fn reserve_message_with_options(
        &self,
        message: CanonicalMessage,
        options: crate::domain::RunOptions,
    ) -> Result<UserMessageReservation> {
        let _finalization_guard = self.finalization_gate.lock().await;
        self.reserve_message_now(message, options)
    }

    pub(crate) fn try_reserve_message_with_options(
        &self,
        input: PreparedUserMessage,
        options: crate::domain::RunOptions,
    ) -> Result<UserMessageReservationAttempt> {
        let Ok(_finalization_guard) = self.finalization_gate.try_lock() else {
            #[cfg(test)]
            self.deferred_admission.notify_one();
            return Ok(UserMessageReservationAttempt::Finalizing(input));
        };
        let reservation = match input {
            PreparedUserMessage::New(message) => self.reserve_message_now(message, options)?,
            PreparedUserMessage::Retained(id) => self.reserve_retained_now(id, options)?,
        };
        Ok(UserMessageReservationAttempt::Ready(reservation))
    }

    pub(crate) async fn wait_finalization(&self) {
        drop(self.finalization_gate.lock().await);
    }

    #[cfg(test)]
    pub(crate) async fn wait_deferred_admission(&self) {
        self.deferred_admission.notified().await;
    }

    fn reserve_message_now(
        &self,
        message: CanonicalMessage,
        options: crate::domain::RunOptions,
    ) -> Result<UserMessageReservation> {
        let text = message.display_text();
        let mut state = self.state.lock().expect("steering state lock");
        let Some(active_turn_id) = state.active_turn_id else {
            return Ok(UserMessageReservation::Start(reserve_root(
                &mut state, message, text, options,
            )));
        };

        ensure!(
            options == crate::domain::RunOptions::default(),
            "execution options require an idle session; they cannot be queued as steering"
        );
        ensure!(
            state.queued.len() + state.retained.len() + usize::from(state.opening.is_some())
                < MAX_QUEUED_MESSAGES,
            "root steering queue is full (max {MAX_QUEUED_MESSAGES} messages)"
        );
        ensure!(
            state.queued_bytes.saturating_add(text.len()) <= MAX_QUEUED_BYTES,
            "root steering queue byte budget exceeded (max {MAX_QUEUED_BYTES} bytes)"
        );
        let message_id = message.id;
        state.queued_bytes += text.len();
        state.queued.push_back(QueuedUserMessage {
            message,
            text: Arc::new(text.clone()),
            origin: active_turn_id,
        });
        let queued_count = state.queued.len();
        self.queued_count.store(queued_count, Ordering::Release);
        self.publish_queue_snapshot(&state);
        Ok(UserMessageReservation::Queued(SteeringQueueReceipt {
            message_id,
            text,
            active_turn_id,
            queued_count,
        }))
    }

    fn reserve_retained_now(
        &self,
        message_id: MessageId,
        options: crate::domain::RunOptions,
    ) -> Result<UserMessageReservation> {
        let mut state = self.state.lock().expect("steering state lock");
        ensure!(
            state.active_turn_id.is_none(),
            "resending a draft requires an idle session"
        );
        let index = state
            .retained
            .iter()
            .position(|item| item.message.id == message_id)
            .ok_or_else(|| anyhow::anyhow!("retained message is no longer pending"))?;
        let queued = state.retained.remove(index).expect("retained index");
        let mut reserved = reserve_root(
            &mut state,
            queued.message.clone(),
            queued.text.as_str().to_owned(),
            options,
        );
        reserved.delivery = Some(SteeringDeliveryKind::FollowUp);
        state.opening = Some(queued);
        self.publish_queue_snapshot(&state);
        Ok(UserMessageReservation::Start(reserved))
    }

    pub(crate) async fn validate_reservation(&self, turn_id: TurnId) -> Result<()> {
        let state = self.state.lock().expect("steering state lock");
        ensure!(
            state.active_turn_id == Some(turn_id),
            "root turn reservation is no longer active"
        );
        Ok(())
    }

    fn take_for_steering(&self, turn_id: TurnId) -> Result<Option<QueuedUserMessage>> {
        let mut state = self.state.lock().expect("steering state lock");
        ensure!(
            state.active_turn_id == Some(turn_id),
            "steering delivery targeted a stale root turn"
        );
        let queued = pop_front(&mut state, &self.queued_count);
        if queued.is_some() {
            self.publish_queue_snapshot(&state);
        }
        Ok(queued)
    }

    pub(crate) async fn settle_and_take_followup(
        self: &Arc<Self>,
        turn_id: TurnId,
    ) -> Result<RootTurnSettlement> {
        let finalization_guard = self.finalization_gate.clone().lock_owned().await;
        let mut state = self.state.lock().expect("steering state lock");
        ensure!(
            state.active_turn_id == Some(turn_id),
            "root turn settlement targeted a stale reservation"
        );
        let Some(queued) = state.queued.pop_front() else {
            drop(state);
            return Ok(RootTurnSettlement::Complete(SteeringFinalizationGuard {
                queue: self.clone(),
                _gate: finalization_guard,
            }));
        };
        self.queued_count
            .store(state.queued.len(), Ordering::Release);
        let mut followup = reserve_root(
            &mut state,
            queued.message.clone(),
            queued.text.as_str().to_owned(),
            Default::default(),
        );
        followup.delivery = Some(SteeringDeliveryKind::FollowUp);
        state.opening = Some(queued);
        self.publish_queue_snapshot(&state);
        drop(state);
        drop(finalization_guard);
        Ok(RootTurnSettlement::FollowUp(followup))
    }

    pub(super) fn confirm_admitted(&self, message_id: MessageId) {
        let mut state = self.state.lock().expect("steering state lock");
        if state
            .opening
            .as_ref()
            .is_some_and(|queued| queued.message.id == message_id)
        {
            let admitted = state.opening.take().expect("opening message");
            state.queued_bytes -= admitted.text.len();
        }
    }

    pub(crate) async fn abort(&self) {
        let _finalization_guard = self.finalization_gate.lock().await;
        let mut state = self.state.lock().expect("steering state lock");
        *state = SteeringQueueState::default();
        self.queued_count.store(0, Ordering::Release);
        self.publish_queue_snapshot(&state);
    }

    fn retain_undelivered(&self) {
        let mut state = self.state.lock().expect("steering state lock");
        state.active_turn_id = None;
        let SteeringQueueState {
            queued,
            retained,
            opening,
            ..
        } = &mut *state;
        // Closing an unrelated turn with only retained drafts changes the
        // reservation, not the two lists visible to queue subscribers.
        let moved = opening.is_some() || !queued.is_empty();
        if let Some(opening) = opening.take() {
            retained.push_back(opening);
        }
        retained.append(queued);
        self.queued_count.store(0, Ordering::Release);
        if moved {
            self.publish_queue_snapshot(&state);
        }
    }

    #[cfg(test)]
    pub(crate) async fn queued_messages(&self) -> Vec<(MessageId, String)> {
        self.state
            .lock()
            .expect("steering state lock")
            .queued
            .iter()
            .map(|queued| (queued.message.id, queued.text.as_str().to_owned()))
            .collect()
    }

    pub(crate) fn queued_count_handle(&self) -> Arc<AtomicUsize> {
        self.queued_count.clone()
    }

    pub(crate) fn run_guard(self: &Arc<Self>) -> SteeringRunGuard {
        SteeringRunGuard {
            queue: self.clone(),
            armed: true,
        }
    }

    pub(crate) async fn finalization_guard(self: &Arc<Self>) -> SteeringFinalizationGuard {
        SteeringFinalizationGuard {
            queue: self.clone(),
            _gate: self.finalization_gate.clone().lock_owned().await,
        }
    }
}

pub(crate) enum RootTurnSettlement {
    FollowUp(ReservedUserMessage),
    Complete(SteeringFinalizationGuard),
}

/// Keeps the session reserved until the transport has published the terminal
/// app event. New sends wait at the gate, preventing a stale `TurnOutput` or
/// `Error` from racing with the next root turn.
pub(crate) struct SteeringFinalizationGuard {
    queue: Arc<SessionSteering>,
    _gate: OwnedMutexGuard<()>,
}

impl SteeringFinalizationGuard {
    pub(super) fn retain_undelivered(&self) {
        self.queue.retain_undelivered();
    }
}

impl Drop for SteeringFinalizationGuard {
    fn drop(&mut self) {
        self.retain_undelivered();
    }
}

/// Makes reservation cleanup cancellation-safe even when a transport has to
/// abort the task and Rust drops the runtime future before it can return an
/// error normally.
pub(crate) struct SteeringRunGuard {
    queue: Arc<SessionSteering>,
    armed: bool,
}

impl SteeringRunGuard {
    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for SteeringRunGuard {
    fn drop(&mut self) {
        if self.armed {
            self.queue.retain_undelivered();
        }
    }
}

fn reserve_root(
    state: &mut SteeringQueueState,
    message: CanonicalMessage,
    text: String,
    options: crate::domain::RunOptions,
) -> ReservedUserMessage {
    let turn_id = new_turn_id();
    state.active_turn_id = Some(turn_id);
    ReservedUserMessage {
        turn_id,
        message,
        text,
        delivery: None,
        intent: options.intent,
        snapshot: None,
    }
}

fn validate_message(text: &str) -> Result<()> {
    ensure!(!text.trim().is_empty(), "user message must not be empty");
    ensure!(
        text.len() <= MAX_MESSAGE_BYTES,
        "user message exceeds {MAX_MESSAGE_BYTES} byte limit"
    );
    Ok(())
}

fn pop_front(
    state: &mut SteeringQueueState,
    queued_count: &AtomicUsize,
) -> Option<QueuedUserMessage> {
    let queued = state.queued.pop_front()?;
    state.queued_bytes = state.queued_bytes.saturating_sub(queued.text.len());
    queued_count.store(state.queued.len(), Ordering::Release);
    Some(queued)
}

#[derive(Debug, Clone)]
pub(crate) struct SteeringDeliveryRecord {
    pub(crate) message: CanonicalMessage,
    before_message_id: Option<MessageId>,
    awaiting_anchor: bool,
}

/// Point-in-time views keep the accepted rows alive without holding the lock.
#[derive(Clone, Default)]
pub(crate) struct SteeringDeliveries(Option<Arc<Vec<SteeringDeliveryRecord>>>);

impl SteeringDeliveries {
    fn make_mut(&mut self) -> &mut Vec<SteeringDeliveryRecord> {
        Arc::make_mut(self.0.get_or_insert_with(Arc::default))
    }
}

impl std::ops::Deref for SteeringDeliveries {
    type Target = [SteeringDeliveryRecord];

    fn deref(&self) -> &Self::Target {
        self.0.as_deref().map_or(&[], Vec::as_slice)
    }
}

/// Per-turn model decorator. It keeps runtime-injected user messages visible
/// in later requests even though the workflow's private history predates them.
#[derive(Clone)]
pub(crate) struct SteeringModel {
    inner: Arc<dyn Model>,
    queue: Arc<SessionSteering>,
    events: Arc<EventEmitter>,
    session_id: crate::domain::SessionId,
    thread_id: ThreadId,
    turn_id: TurnId,
    ready_after_tool_response: Arc<AtomicBool>,
    deliveries: Arc<Mutex<SteeringDeliveries>>,
}

impl SteeringModel {
    pub(crate) fn new(
        inner: Arc<dyn Model>,
        queue: Arc<SessionSteering>,
        events: Arc<EventEmitter>,
        session_id: crate::domain::SessionId,
        thread_id: ThreadId,
        turn_id: TurnId,
    ) -> Self {
        Self {
            inner,
            queue,
            events,
            session_id,
            thread_id,
            turn_id,
            ready_after_tool_response: Arc::new(AtomicBool::new(false)),
            deliveries: Arc::new(Mutex::new(SteeringDeliveries::default())),
        }
    }

    pub(crate) async fn delivery_records(&self) -> SteeringDeliveries {
        self.deliveries.lock().await.clone()
    }

    async fn prepare_request(
        &self,
        mut request: CanonicalModelRequest,
    ) -> Result<CanonicalModelRequest> {
        let mut deliveries = self.deliveries.lock().await;
        weave_deliveries_into_request(&mut request.messages, &mut deliveries);
        let queued = if self.ready_after_tool_response.swap(false, Ordering::AcqRel) {
            self.queue.take_for_steering(self.turn_id)?
        } else {
            None
        };
        if let Some(QueuedUserMessage { message, text, .. }) = queued {
            let message_id = message.id;
            let images = message.image_refs().cloned().collect();
            request.messages.push(message.clone());
            deliveries.make_mut().push(SteeringDeliveryRecord {
                message,
                before_message_id: None,
                awaiting_anchor: true,
            });
            drop(deliveries);
            self.events
                .emit(
                    EventContext::new(self.session_id, self.thread_id, Some(self.turn_id)),
                    Event::SteeringDelivered {
                        message_id,
                        text: Arc::unwrap_or_clone(text),
                        images,
                        kind: SteeringDeliveryKind::Steering,
                        queued_count: self.queue.queued_count.load(Ordering::Acquire),
                    },
                )
                .await?;
        }
        Ok(request)
    }

    async fn observe_response(&self, response: &CanonicalModelResponse) {
        let mut deliveries = self.deliveries.lock().await;
        if let Some(first_message) = response.messages.first()
            && let Some(first_pending) = deliveries.iter().position(|item| item.awaiting_anchor)
        {
            for delivery in deliveries.make_mut()[first_pending..]
                .iter_mut()
                .filter(|delivery| delivery.awaiting_anchor)
            {
                delivery.before_message_id = Some(first_message.id);
                delivery.awaiting_anchor = false;
            }
        }
        self.ready_after_tool_response
            .store(!response.tool_calls.is_empty(), Ordering::Release);
    }
}

#[async_trait]
impl Model for SteeringModel {
    fn id(&self) -> std::borrow::Cow<'static, str> {
        self.inner.id()
    }

    fn capabilities(&self, model: &ModelRef) -> anyhow::Result<ModelCapabilities> {
        self.inner.capabilities(model)
    }

    fn provider_hosted_tools(
        &self,
        model: &ModelRef,
    ) -> anyhow::Result<Vec<crate::domain::ToolSpec>> {
        self.inner.provider_hosted_tools(model)
    }

    async fn stream(&self, request: CanonicalModelRequest) -> Result<ModelEventStream> {
        if crate::core::model_call_scope::current_model_call_origin()
            == crate::contracts::ModelCallOrigin::Auxiliary
        {
            return self.inner.stream(request).await;
        }
        let request = self.prepare_request(request).await?;
        let stream = self.inner.stream(request).await?;
        let steering = self.clone();
        Ok(Box::pin(stream.then(move |item| {
            let steering = steering.clone();
            async move {
                if let Ok(ModelStreamEvent::Response { response }) = &item {
                    steering.observe_response(response).await;
                }
                item
            }
        })))
    }

    async fn complete(&self, request: CanonicalModelRequest) -> Result<CanonicalModelResponse> {
        if crate::core::model_call_scope::current_model_call_origin()
            == crate::contracts::ModelCallOrigin::Auxiliary
        {
            return self.inner.complete(request).await;
        }
        let request = self.prepare_request(request).await?;
        let response = self.inner.complete(request).await?;
        self.observe_response(&response).await;
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[tokio::test]
    async fn dropped_run_guard_releases_reservation_and_queue() {
        let queue = Arc::new(SessionSteering::default());
        assert!(matches!(
            queue.reserve("initial".to_owned()).await.expect("reserve"),
            UserMessageReservation::Start(_)
        ));
        assert!(matches!(
            queue.reserve("queued".to_owned()).await.expect("queue"),
            UserMessageReservation::Queued(_)
        ));

        let guard = queue.run_guard();
        drop(guard);

        assert!(queue.queued_messages().await.is_empty());
        assert!(matches!(
            queue
                .reserve("after abort".to_owned())
                .await
                .expect("reserve after abort"),
            UserMessageReservation::Start(_)
        ));
    }

    #[tokio::test]
    async fn queue_enforces_message_and_byte_limits() {
        let queue = SessionSteering::default();
        assert!(matches!(
            queue.reserve("initial".to_owned()).await.expect("reserve"),
            UserMessageReservation::Start(_)
        ));
        for index in 0..MAX_QUEUED_MESSAGES {
            assert!(matches!(
                queue
                    .reserve(format!("queued {index}"))
                    .await
                    .expect("queue within count limit"),
                UserMessageReservation::Queued(_)
            ));
        }
        let error = queue
            .reserve("one too many".to_owned())
            .await
            .expect_err("queue count must be bounded");
        assert!(error.to_string().contains("queue is full"));

        queue.abort().await;
        assert!(matches!(
            queue.reserve("initial".to_owned()).await.expect("reserve"),
            UserMessageReservation::Start(_)
        ));
        let max_message = "x".repeat(MAX_MESSAGE_BYTES);
        for _ in 0..2 {
            assert!(matches!(
                queue
                    .reserve(max_message.clone())
                    .await
                    .expect("queue within byte limit"),
                UserMessageReservation::Queued(_)
            ));
        }
        let error = queue
            .reserve("x".to_owned())
            .await
            .expect_err("queue bytes must be bounded");
        assert!(error.to_string().contains("byte budget exceeded"));
        let error = validate_message(&"x".repeat(MAX_MESSAGE_BYTES + 1))
            .expect_err("single message must be bounded");
        assert!(error.to_string().contains("byte limit"));
    }

    #[test]
    fn output_weave_preserves_queue_order_before_response() {
        let response = CanonicalMessage::text(MessageRole::Assistant, "done");
        let first = CanonicalMessage::text(MessageRole::User, "first");
        let second = CanonicalMessage::text(MessageRole::User, "second");
        let deliveries = vec![
            SteeringDeliveryRecord {
                message: first.clone(),
                before_message_id: Some(response.id),
                awaiting_anchor: false,
            },
            SteeringDeliveryRecord {
                message: second.clone(),
                before_message_id: Some(response.id),
                awaiting_anchor: false,
            },
        ];
        let mut output = WorkflowOutput::new(
            crate::domain::AgentOutput::text("done"),
            vec![response.clone()],
        );

        let allowed = weave_deliveries_into_output(&mut output, &deliveries).expect("weave");

        assert_eq!(
            output.new_messages,
            vec![first.clone(), second.clone(), response]
        );
        assert_eq!(allowed, HashSet::from([first.id, second.id]));
    }
}
