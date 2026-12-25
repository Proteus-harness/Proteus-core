//! One stdio turn on a leased process child: event forwarding, interactive
//! request bridging, usage tracking and cancel/timeout protocol.

use std::{sync::Arc, time::Duration};

use anyhow::{Context as _, Result, bail};
use proteus_contracts::app_protocol::{AppServerEvent, StdioOutput, StdioRequest};
use tokio::time::{Instant, timeout_at};

use super::super::{mailbox::ChildMailbox, retain_summary};
use super::{
    child::ChildProcess,
    messaging::{PeerMessageDelivery, PeerMessageResponse},
};
use crate::{
    contracts::{
        AgentControlRequest, AgentLifecycleStatus, AgentTurnAttribution, AgentWorkflowContext,
        ApprovalRequest, ApprovalTransport, EventEmitter, ExecutionAttribution, ExecutionScope,
        RequestOrigin, ToolExecutionRecorder, UserInputResponse, UserInputTransport,
    },
    domain::{AgentOutput, Event, EventContext, EventEnvelope, PermissionMode, ThreadId},
};

/// Терминальный исход turn-а ребёнка (fatal-ошибки идут через `Err`).
pub(super) enum TurnEnd {
    Completed(String),
    Interrupted(AgentLifecycleStatus),
}

/// The recorder can own the parent's full turn history. A peer needs a strong
/// reference only until its source call and readable session have been linked.
pub(super) struct SourceCallBinding {
    call_id: String,
    recorder: Arc<dyn ToolExecutionRecorder>,
}

impl SourceCallBinding {
    pub(super) fn for_request(
        request: &AgentControlRequest,
        recorder: &Arc<dyn ToolExecutionRecorder>,
    ) -> Option<Self> {
        request
            .metadata
            .get("source_call_id")?
            .as_str()
            .map(|id| Self {
                call_id: id.to_owned(),
                recorder: Arc::clone(recorder),
            })
    }
}

#[derive(Default)]
pub(super) struct TurnTracker {
    pub(super) source_binding: Option<SourceCallBinding>,
    pub(super) iterations: u32,
    /// Текст завершённых model-ответов и хвост текущего стрима — единственный
    /// источник partial summary при cancel/timeout.
    last_text: Option<String>,
    stream_buffer: String,
    summary_limit: Option<usize>,
    stream_has_text: bool,
    stream_truncated: bool,
    // Primary response and cancel target. Publish only after the whole Send batch is written.
    pub(super) active_send_id: Option<String>,
    pub(super) permission_mode: Option<PermissionMode>,
    message_delivery: PeerMessageDelivery,
    /// Messages confirmed by the peer app-server during this logical
    /// generation. The initial task prompt is not counted.
    pub(super) delivered_messages: u64,
    /// SessionStarted allocates identity before the first write. Publish the
    /// link only after accepted turn evidence proves its history is readable.
    pub(super) session_bound: bool,
}

impl TurnTracker {
    pub(super) fn new(summary_limit: Option<usize>) -> Self {
        Self {
            summary_limit,
            ..Self::default()
        }
    }

    pub(super) fn observe(&mut self, event: &Event) {
        match event {
            Event::ModelRequestPrepared { .. } => {
                self.iterations = self.iterations.saturating_add(1);
                self.discard_stream_buffer();
                self.reset_stream();
            }
            Event::AssistantTextDelta { text, .. } => {
                self.append_stream(text);
            }
            Event::ModelResponseReceived { .. } => {
                if self.stream_has_text {
                    self.last_text = Some(std::mem::take(&mut self.stream_buffer));
                } else {
                    self.discard_stream_buffer();
                }
                self.reset_stream();
            }
            _ => {}
        }
    }

    fn discard_stream_buffer(&mut self) {
        // An unlimited summary may briefly collect a large discarded stream.
        // Keep ordinary scratch, but do not pin the burst through later calls.
        const MAX_RETAINED_SCRATCH_BYTES: usize = 64 * 1024;
        if self.stream_buffer.capacity() > MAX_RETAINED_SCRATCH_BYTES {
            self.stream_buffer = String::new();
        } else {
            self.stream_buffer.clear();
        }
    }

    fn reset_stream(&mut self) {
        self.stream_has_text = false;
        self.stream_truncated = false;
    }

    fn append_stream(&mut self, text: &str) {
        // Preserve the nonblank decision even after the stored prefix is full.
        if !self.stream_has_text {
            self.stream_has_text = !text.trim().is_empty();
        }
        let Some(max_bytes) = self.summary_limit else {
            self.stream_buffer.push_str(text);
            return;
        };
        if self.stream_truncated {
            return;
        }
        let len = self.stream_buffer.len();
        let end = text.floor_char_boundary(max_bytes - len);
        // A codepoint crossing the limit ends the prefix. Later ASCII bytes
        // cannot fill the unused bytes before that codepoint.
        self.stream_truncated = end < text.len();
        let capacity = self.stream_buffer.capacity();
        if len + end > capacity {
            let target = capacity
                .saturating_mul(2)
                .max(8)
                .max(len + end)
                .min(max_bytes);
            self.stream_buffer.reserve_exact(target - len);
        }
        self.stream_buffer.push_str(&text[..end]);
    }

    pub(super) fn take_partial_text(&mut self) -> String {
        if self.stream_has_text {
            std::mem::take(&mut self.stream_buffer)
        } else {
            self.last_text.take().unwrap_or_default()
        }
    }

    /// Only the winning terminal text and counters are needed while the
    /// caller releases the child and publishes the terminal event.
    pub(super) fn into_finished(
        mut self,
        end: TurnEnd,
    ) -> (AgentLifecycleStatus, String, u32, u64) {
        let (status, summary) = match end {
            TurnEnd::Completed(text) => (AgentLifecycleStatus::Completed, text),
            TurnEnd::Interrupted(status) => (status, self.take_partial_text()),
        };
        (status, summary, self.iterations, self.delivered_messages)
    }

    fn completed_text(&self, text: String) -> String {
        match self.summary_limit {
            Some(limit) => retain_summary(text, limit),
            None => text,
        }
    }
}

/// Only the parent-side transports and identities used while the separate peer
/// runs. A detached turn must not own the parent's model history or tool registry.
pub(super) struct PeerTurnContext {
    pub(super) parent: AgentTurnAttribution,
    pub(super) scope: ExecutionScope,
    pub(super) inherited_mode: Option<PermissionMode>,
    events: Arc<EventEmitter>,
    approval: Arc<dyn ApprovalTransport>,
    user_input: Arc<dyn UserInputTransport>,
}

impl PeerTurnContext {
    pub(super) fn from_parent(ctx: AgentWorkflowContext, inherit_permission_mode: bool) -> Self {
        Self {
            inherited_mode: inherit_permission_mode.then_some(ctx.permission_mode),
            parent: AgentTurnAttribution::new(ctx.session_id, ctx.thread_id, ctx.turn_id),
            scope: ctx.execution.scope.child_cancellation_scope(),
            events: ctx.events,
            approval: ctx.execution.approval,
            user_input: ctx.user_input,
        }
    }

    pub(super) async fn emit(&self, thread: ThreadId, event: Event) -> Result<()> {
        let context = EventContext::new(self.parent.session_id, thread, Some(self.parent.turn_id));
        self.events.emit(context, event).await
    }
}

/// Project the peer's physical root into its logical child alias. Descendant
/// threads and source turn/execution identity survive every forwarding hop.
pub(super) struct ChildEventForwarder<'a> {
    pub(super) ctx: &'a PeerTurnContext,
    pub(super) child_thread_id: ThreadId,
    pub(super) role: String,
    pub(super) source_attribution: ExecutionAttribution,
}

impl ChildEventForwarder<'_> {
    async fn bind_session(&self, child: &ChildProcess, tracker: &mut TurnTracker) -> Result<()> {
        if !tracker.session_bound {
            if let Some(session) = child.session() {
                if let Some(source) = &tracker.source_binding {
                    source
                        .recorder
                        .subagent_session_bound(
                            self.source_attribution,
                            &crate::domain::SubagentSessionBinding {
                                source_call_id: source.call_id.clone(),
                                child_thread_id: self.child_thread_id,
                                session_id: session.session_id,
                                session_dir: session.session_dir.clone(),
                            },
                        )
                        .await?;
                }
                self.ctx
                    .emit(
                        self.child_thread_id,
                        Event::SubagentSessionBound {
                            child_thread_id: self.child_thread_id,
                            session_id: session.session_id,
                            session_dir: session.session_dir.clone(),
                        },
                    )
                    .await?;
                tracker.session_bound = true;
                tracker.source_binding = None;
            }
        }
        Ok(())
    }

    fn origin(&self, child: &ChildProcess, source: Option<RequestOrigin>) -> RequestOrigin {
        match source {
            Some(mut origin) => {
                if let Some(thread) = origin.thread_id {
                    let projected = child.project_thread(thread, self.child_thread_id);
                    if projected != thread {
                        origin.label = Some(self.role.clone());
                    }
                    origin.thread_id = Some(projected);
                }
                origin
            }
            // The contract permits transports outside runtime attribution.
            None => RequestOrigin::for_turn(
                self.ctx.scope.execution_id,
                self.child_thread_id,
                self.ctx.parent.turn_id,
            )
            .with_label(self.role.clone()),
        }
    }

    async fn forward_runtime_event(&self, child: &ChildProcess, envelope: EventEnvelope) {
        if !should_forward_child_event(&envelope.event) {
            return;
        }
        let context = EventContext::new(
            self.ctx.parent.session_id,
            child.project_thread(envelope.thread_id, self.child_thread_id),
            envelope.turn_id,
        );
        let _ = self.ctx.events.emit(context, envelope.event).await;
    }

    async fn forward_approval(
        &self,
        child: &ChildProcess,
        request: proteus_contracts::app_protocol::AppApprovalRequest,
    ) -> Option<StdioRequest> {
        // The parent transport owns the decision payload. The child-only
        // presentation preview is not needed while waiting for a human reply.
        let approval_id = request.approval_id;
        let forwarded =
            ApprovalRequest::new(request.call, request.cwd, request.reason, request.tool_spec)
                .with_origin(self.origin(child, request.origin));
        drop(request.preview);
        let response = tokio::select! {
            response = self.ctx.approval.request_approval(forwarded) => response,
            _ = self.ctx.scope.cancellation.cancelled() => return None,
        };
        let (approved, note, cache) = match response {
            Ok(response) => (response.approved, response.note, response.cache),
            Err(error) => (
                false,
                Some(format!("parent approval transport failed: {error:#}")),
                Default::default(),
            ),
        };
        Some(StdioRequest::Approval {
            id: None,
            approval_id,
            approved,
            note,
            cache,
        })
    }

    async fn forward_user_input(
        &self,
        child: &ChildProcess,
        request: crate::contracts::UserInputRequest,
    ) -> Option<StdioRequest> {
        let request_id = request.request_id.clone();
        let mut forwarded = request;
        forwarded.origin = Some(self.origin(child, forwarded.origin.take()));
        let response = tokio::select! {
            response = self.ctx.user_input.request_user_input(forwarded) => response,
            _ = self.ctx.scope.cancellation.cancelled() => return None,
        };
        let response = response.unwrap_or_else(|_| UserInputResponse::empty());
        Some(StdioRequest::UserInput {
            id: None,
            request_id,
            response,
        })
    }
}

pub(super) fn should_forward_child_event(event: &Event) -> bool {
    matches!(
        event,
        Event::ToolCallRequested { .. }
            | Event::ToolCallResolved { .. }
            | Event::ApprovalRequested { .. }
            | Event::ApprovalResolved { .. }
            | Event::ToolFinished { .. }
            | Event::SubagentStarted { .. }
            | Event::SubagentSessionBound { .. }
            | Event::SubagentFinished { .. }
            | Event::Error { .. }
    )
}

pub(crate) fn process_peer_observes(event: &Event) -> bool {
    should_forward_child_event(event)
        || matches!(
            event,
            Event::SessionStarted { .. }
                | Event::TurnStarted { .. }
                | Event::ModelRequestPrepared { .. }
                | Event::AssistantTextDelta { .. }
                | Event::ModelResponseReceived { .. }
        )
}

pub(super) async fn drive_turn(
    child: &mut ChildProcess,
    forwarder: &ChildEventForwarder<'_>,
    tracker: &mut TurnTracker,
    mailbox: &ChildMailbox,
) -> Result<TurnEnd> {
    let mut continuation = false;
    let mut reply = SendReply::Waiting;

    loop {
        if forwarder.ctx.scope.cancellation.is_cancelled() {
            return Ok(TurnEnd::Interrupted(AgentLifecycleStatus::Cancelled));
        }

        let delivery_guard = mailbox.lock_delivery().await;
        if forwarder.ctx.scope.cancellation.is_cancelled() {
            drop(delivery_guard);
            return Ok(TurnEnd::Interrupted(AgentLifecycleStatus::Cancelled));
        }
        if tracker.message_delivery.is_settled()
            && let SendReply::Primary(text) | SendReply::Superseded(text) = reply
        {
            let messages = mailbox.drain_or_close()?;
            if messages.is_empty() {
                return Ok(TurnEnd::Completed(text));
            }
            tracker.active_send_id = None;
            let continuation_id = tracker
                .message_delivery
                .start_continuation(child, messages, tracker.permission_mode)
                .await?;
            tracker.active_send_id = Some(continuation_id);
            continuation = true;
            reply = SendReply::Waiting;
        } else {
            // Keep later envelopes in FIFO while the peer still owes
            // steering receipts. Primary Send is tracked separately.
            let slots = tracker.message_delivery.available_steering_slots();
            if slots != 0 {
                let messages = mailbox.drain_up_to(slots)?;
                if !messages.is_empty() {
                    tracker.message_delivery.queue(child, messages).await?;
                }
            }
        }
        drop(delivery_guard);

        let can_send = tracker.message_delivery.available_steering_slots() != 0;
        let output = tokio::select! {
            output = child.next_output() => output,
            _ = forwarder.ctx.scope.cancellation.cancelled() => {
                return Ok(TurnEnd::Interrupted(AgentLifecycleStatus::Cancelled));
            }
            _ = mailbox.notified(), if can_send => continue,
        };
        let Some(output) = output? else {
            bail!("subagent child process exited unexpectedly");
        };

        reply = handle_output(child, forwarder, tracker, output, reply, continuation).await?;
    }
}

/// One owner for user cancellation and role timeout. Only a complete Send with
/// no ambiguous message receipts can be canceled by id and safely pooled again.
pub(super) async fn finish_interrupted(
    child: &mut ChildProcess,
    forwarder: &ChildEventForwarder<'_>,
    tracker: &mut TurnTracker,
    cancel_grace: Duration,
    status: AgentLifecycleStatus,
) -> TurnEnd {
    let clean = if child.has_complete_write() && tracker.message_delivery.is_settled() {
        if let Some(send_id) = tracker.active_send_id.clone() {
            let deadline = Instant::now() + cancel_grace;
            child.set_write_budget(Some(deadline), None);
            // The whole settlement is bounded, including event forwarding and
            // the Cancel write, not only reads from the peer's stdout.
            timeout_at(
                deadline,
                cancel_child_turn(child, forwarder, &send_id, tracker),
            )
            .await
            .unwrap_or(false)
        } else {
            false
        }
    } else {
        false
    };
    if !clean {
        child.kill().await;
    }
    TurnEnd::Interrupted(status)
}

/// A full message turn wins the text, but cannot replace the primary ACK.
/// Only Primary and Superseded can close the mailbox once all receipts settle.
enum SendReply {
    Waiting,
    EarlyMessage(String),
    Primary(String),
    Superseded(String),
}

async fn handle_output(
    child: &mut ChildProcess,
    forwarder: &ChildEventForwarder<'_>,
    tracker: &mut TurnTracker,
    output: StdioOutput,
    reply: SendReply,
    continuation: bool,
) -> Result<SendReply> {
    match output {
        StdioOutput::Event { event } => {
            let request = match *event {
                AppServerEvent::Runtime { envelope } => {
                    if matches!(envelope.event, Event::TurnStarted { .. }) {
                        forwarder.bind_session(child, tracker).await?;
                    }
                    tracker.observe(&envelope.event);
                    forwarder.forward_runtime_event(child, *envelope).await;
                    return Ok(reply);
                }
                AppServerEvent::SessionSnapshot { snapshot } => {
                    if snapshot.root_thread_id.is_some() {
                        forwarder.bind_session(child, tracker).await?;
                    }
                    return Ok(reply);
                }
                AppServerEvent::ApprovalRequested { request } => {
                    let health = child.output_health();
                    tokio::select! {
                        biased;
                        error = health.stopped() => return Err(error),
                        reply = forwarder.forward_approval(child, *request) => reply,
                    }
                }
                AppServerEvent::UserInputRequested { request } => {
                    let health = child.output_health();
                    tokio::select! {
                        biased;
                        error = health.stopped() => return Err(error),
                        reply = forwarder.forward_user_input(child, *request) => reply,
                    }
                }
                AppServerEvent::Shutdown => bail!("subagent child app-server shut down mid-turn"),
                _ => return Ok(reply),
            };
            // None means the parent cancelled. drive_turn checks it before draining again.
            if let Some(request) = request {
                child.send(&request).await?;
            }
            Ok(reply)
        }
        StdioOutput::Response {
            id: Some(id),
            ok,
            mut output,
            error,
        } => {
            if let Some(response) =
                tracker
                    .message_delivery
                    .confirm(&id, ok, &mut output, error.as_deref())?
            {
                tracker.delivered_messages = tracker.delivered_messages.saturating_add(1);
                if let PeerMessageResponse::TurnCompleted(output) = response {
                    let text = tracker.completed_text(output.text);
                    return Ok(match reply {
                        SendReply::Waiting | SendReply::EarlyMessage(_) => {
                            SendReply::EarlyMessage(text)
                        }
                        SendReply::Primary(_) | SendReply::Superseded(_) => {
                            SendReply::Superseded(text)
                        }
                    });
                }
                return Ok(reply);
            }
            if tracker.active_send_id.as_deref() != Some(id.as_str()) {
                return Ok(reply);
            }
            if ok {
                let output = output.context("subagent child returned an empty Send output")?;
                let text = serde_json::from_value::<AgentOutput>(output)
                    .context("subagent child returned an invalid Send output")?
                    .text;
                let text = tracker.completed_text(text);
                forwarder.bind_session(child, tracker).await?;
                if continuation {
                    tracker.delivered_messages = tracker.delivered_messages.saturating_add(1);
                }
                return Ok(match reply {
                    SendReply::Waiting | SendReply::Primary(_) => SendReply::Primary(text),
                    SendReply::EarlyMessage(text) | SendReply::Superseded(text) => {
                        SendReply::Superseded(text)
                    }
                });
            }
            bail!(
                "subagent child turn failed: {}",
                error.unwrap_or_else(|| "unknown error".to_owned())
            );
        }
        StdioOutput::Response { .. } => Ok(reply),
    }
}

async fn cancel_child_turn(
    child: &mut ChildProcess,
    forwarder: &ChildEventForwarder<'_>,
    send_id: &str,
    tracker: &mut TurnTracker,
) -> bool {
    if child
        .send(&StdioRequest::Cancel {
            id: None,
            target_id: send_id.to_owned(),
        })
        .await
        .is_err()
    {
        return false;
    }
    loop {
        let output = match child.next_output().await {
            Ok(Some(output)) => output,
            Ok(None) | Err(_) => return false,
        };
        match output {
            StdioOutput::Response { id, .. } if id.as_deref() == Some(send_id) => return true,
            StdioOutput::Event { event } => {
                if let AppServerEvent::Runtime { envelope } = *event {
                    tracker.observe(&envelope.event);
                    forwarder.forward_runtime_event(child, *envelope).await;
                }
            }
            _ => {}
        }
    }
}

#[cfg(all(test, unix))]
#[path = "steering_backpressure_tests.rs"]
mod steering_backpressure_tests;

#[cfg(test)]
mod summary_tests {
    use super::*;
    use crate::{domain::ModelRef, model_standard::FinishReason};

    fn text_event(text: &str) -> Event {
        Event::AssistantTextDelta {
            offset: 0,
            message_id: crate::domain::new_message_id(),
            phase: None,
            text: text.to_owned(),
        }
    }

    #[test]
    fn finishing_retires_source_owner_and_preserves_matching_summary() {
        use crate::contracts::NoopToolExecutionRecorder;
        for (end, current, expected, expected_status) in [
            (
                TurnEnd::Completed("final".into()),
                "stream",
                "final",
                AgentLifecycleStatus::Completed,
            ),
            (
                TurnEnd::Interrupted(AgentLifecycleStatus::Cancelled),
                "new",
                "new",
                AgentLifecycleStatus::Cancelled,
            ),
            (
                TurnEnd::Interrupted(AgentLifecycleStatus::TimedOut),
                "  ",
                "previous",
                AgentLifecycleStatus::TimedOut,
            ),
        ] {
            let recorder: Arc<dyn ToolExecutionRecorder> = Arc::new(NoopToolExecutionRecorder);
            let weak = Arc::downgrade(&recorder);
            let mut tracker = TurnTracker {
                source_binding: Some(SourceCallBinding {
                    call_id: "parent".into(),
                    recorder,
                }),
                iterations: 7,
                delivered_messages: 3,
                ..TurnTracker::default()
            };
            tracker.observe(&text_event("previous"));
            tracker.observe(&Event::ModelResponseReceived {
                finish_reason: FinishReason::Stop,
            });
            tracker.observe(&text_event(current));
            let (status, summary, iterations, delivered) = tracker.into_finished(end);
            assert!(
                weak.upgrade().is_none(),
                "source turn remained owned after finalization"
            );
            assert_eq!(summary, expected);
            assert_eq!((iterations, delivered), (7, 3));
            assert_eq!(status, expected_status);
        }
    }

    #[test]
    fn partial_summary_is_the_same_utf8_prefix_at_every_delta_boundary() {
        let text = "　éЮ🐙ascii";
        for split in (0..=text.len()).filter(|&split| text.is_char_boundary(split)) {
            for limit in 0..=text.len() {
                let mut tracker = TurnTracker::new(Some(limit));
                tracker.observe(&text_event(&text[..split]));
                tracker.observe(&text_event(&text[split..]));
                let summary = tracker.take_partial_text();
                assert_eq!(summary, &text[..text.floor_char_boundary(limit)]);
                assert!(summary.capacity() <= limit);
            }
        }
    }

    #[test]
    fn text_beyond_the_limit_still_decides_which_partial_summary_wins() {
        let mut tracker = TurnTracker::new(Some(5));
        tracker.observe(&text_event("previous"));
        tracker.observe(&Event::ModelResponseReceived {
            finish_reason: FinishReason::Stop,
        });
        tracker.observe(&text_event("     "));
        tracker.observe(&Event::ModelResponseReceived {
            finish_reason: FinishReason::Stop,
        });
        assert_eq!(tracker.last_text.as_deref(), Some("previ"));
        tracker.observe(&text_event("　　　 "));
        tracker.observe(&text_event("visible beyond the limit"));
        tracker.observe(&Event::ModelResponseReceived {
            finish_reason: FinishReason::Stop,
        });
        tracker.observe(&Event::ModelRequestPrepared {
            model: ModelRef::new("fake", "fake-model"),
        });
        tracker.observe(&text_event("  "));
        assert_eq!(tracker.take_partial_text(), "　");
    }

    #[test]
    fn oversized_discarded_stream_does_not_remain_during_the_next_model_call() {
        const LARGE: usize = 4 * 1024 * 1024;
        for (discarded, next) in [
            (
                " ".repeat(LARGE),
                Event::ModelResponseReceived {
                    finish_reason: FinishReason::Stop,
                },
            ),
            (
                "x".repeat(LARGE),
                Event::ModelRequestPrepared {
                    model: ModelRef::new("fake", "next"),
                },
            ),
        ] {
            let mut tracker = TurnTracker::new(None);
            tracker.observe(&text_event("previous answer"));
            tracker.observe(&Event::ModelResponseReceived {
                finish_reason: FinishReason::Stop,
            });
            tracker.observe(&text_event(&discarded));
            let before = tracker.stream_buffer.capacity();
            assert!(before >= LARGE);
            tracker.observe(&next);
            let after = tracker.stream_buffer.capacity();
            tracker.observe(&text_event(" "));
            assert_eq!(tracker.take_partial_text(), "previous answer");
            println!("discarded child stream scratch: {before} -> {after}");
            assert!(after <= 64 * 1024, "discarded stream pinned its allocation");
        }
    }

    #[test]
    fn active_agents_keep_bounded_partial_buffers_and_unlimited_roles_keep_full_output() {
        const MIB: usize = 1024 * 1024;
        let text = "я".repeat(MIB);
        let delta = text_event(&text);
        let mut trackers: Vec<_> = (0..8).map(|_| TurnTracker::new(Some(8192))).collect();
        for tracker in &mut trackers {
            tracker.observe(&delta);
            tracker.observe(&Event::ModelResponseReceived {
                finish_reason: FinishReason::Stop,
            });
            tracker.observe(&delta);
        }
        let retained: usize = trackers
            .iter()
            .map(|tracker| {
                tracker.stream_buffer.capacity() + tracker.last_text.as_ref().unwrap().capacity()
            })
            .sum();
        assert_eq!(retained, 8 * 2 * 8192);

        let mut unlimited = TurnTracker::new(None);
        unlimited.observe(&delta);
        assert_eq!(unlimited.take_partial_text(), text);
        assert_eq!(unlimited.completed_text("a".repeat(MIB)).len(), MIB);
    }
}
