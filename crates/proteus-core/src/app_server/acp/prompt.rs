//! Turn admission, ordered event delivery and the existing approval transport.
use std::sync::Arc;

use super::{
    AppServerHandle, input, internal,
    projection::{self, Projection},
};
use crate::app_server::{AppServerEvent, events::SequencedEvent, runs::SendDispatch};
use crate::{
    contracts::{ApprovalCacheScope, CancellationToken, UserInputResponse},
    domain::AgentOutput,
};
use agent_client_protocol::{Client, ConnectionTo, Result, schema::v1::*};
use tokio::sync::{broadcast, oneshot};

pub(super) struct Prompt {
    server: AppServerHandle,
    session: SessionId,
    cancellation: CancellationToken,
    finished: CancellationToken,
    result: oneshot::Receiver<anyhow::Result<AgentOutput>>,
    events: broadcast::Receiver<SequencedEvent>,
    projection: Projection,
    settled: bool,
}

pub(super) async fn prepare(
    server: AppServerHandle,
    request: PromptRequest,
    cancellation: CancellationToken,
) -> Result<Prompt> {
    let text = input::prompt_text(request.prompt)?;
    // Subscribe before admission and keep the unfiltered cursor so lag is
    // reported at the same boundary as on the raw AppServerHandle stream.
    let events = server.events.subscribe_ordered_events();
    let SendDispatch::Started(result) = server
        .admit_user_message(None, text, Default::default(), cancellation.clone(), false)
        .await
        .map_err(super::invalid)?
    else {
        return Err(internal("ACP prompt was unexpectedly queued"));
    };
    Ok(Prompt {
        projection: Projection::new(server.session_id()),
        server,
        session: request.session_id,
        cancellation,
        finished: CancellationToken::new(),
        result,
        events,
        settled: false,
    })
}

impl Prompt {
    pub(super) async fn finish(mut self, cx: ConnectionTo<Client>) -> Result<PromptResponse> {
        let result = self.drive(&cx).await;
        self.finished.cancel();
        if result.is_err() {
            self.cancellation.cancel();
            if !self.settled {
                let _ = (&mut self.result).await;
            }
        }
        result
    }

    async fn drive(&mut self, cx: &ConnectionTo<Client>) -> Result<PromptResponse> {
        let result = loop {
            tokio::select! {
                biased;
                result = &mut self.result => {
                    self.settled = true;
                    break result;
                }
                event = self.events.recv() => {
                    self.event(event.map_err(internal)?.event, cx).await?;
                }
            }
        };
        // Runtime publishes all terminal events before completing the receiver.
        // Drain that pending prefix but don't chase background subagents that
        // publish to the same session after the parent's turn has settled.
        let pending_at_settlement = self.events.len();
        for _ in 0..pending_at_settlement {
            match self.events.try_recv() {
                Ok(event) => self.event(event.event, cx).await?,
                Err(broadcast::error::TryRecvError::Empty) => break,
                Err(error) => return Err(internal(error)),
            }
        }
        if self.events.is_closed() {
            return Err(internal(broadcast::error::TryRecvError::Closed));
        }
        let result = result.map_err(internal)?;
        for update in self.projection.settle_tools() {
            Self::send(cx, &self.session, update)?;
        }
        // Runtime deadlines also cancel the token to stop child work. Preserve
        // the typed settlement cause instead of misreporting them as client cancel.
        let output = match result {
            Err(error)
                if crate::core::turn_settlement_status(
                    &error,
                    self.cancellation.is_cancelled(),
                ) == crate::core::TurnSettlementStatus::Canceled =>
            {
                return Ok(PromptResponse::new(StopReason::Cancelled));
            }
            Err(error) => return Err(internal(error)),
            Ok(_) if self.cancellation.is_cancelled() => {
                return Ok(PromptResponse::new(StopReason::Cancelled));
            }
            Ok(output) => output,
        };
        if let Some(update) = self.projection.fallback_output(output.text) {
            Self::send(cx, &self.session, update)?;
        }
        Ok(PromptResponse::new(StopReason::EndTurn))
    }

    fn send(cx: &ConnectionTo<Client>, session: &SessionId, update: SessionUpdate) -> Result<()> {
        cx.send_notification(SessionNotification::new(session.clone(), update))
    }

    async fn event(&mut self, event: Arc<AppServerEvent>, cx: &ConnectionTo<Client>) -> Result<()> {
        match event.as_ref() {
            AppServerEvent::Runtime { .. } => {
                self.projection
                    .event(event, |update| Self::send(cx, &self.session, update))?;
            }
            AppServerEvent::ApprovalRequested { request } => {
                let mut content = vec![ToolCallContent::Content(Content::new(ContentBlock::Text(
                    TextContent::new(request.reason.clone()),
                )))];
                if let Some(preview) = request.preview.as_ref().and_then(|p| p.body.as_ref()) {
                    content.push(ToolCallContent::Content(Content::new(ContentBlock::Text(
                        TextContent::new(preview.clone()),
                    ))));
                }
                let permission = RequestPermissionRequest::new(
                    self.session.clone(),
                    ToolCallUpdate::new(
                        request.call.id.to_string(),
                        ToolCallUpdateFields::new()
                            .title(request.call.name.clone())
                            .status(ToolCallStatus::Pending)
                            .raw_input(request.call.args.clone())
                            .content(content),
                    ),
                    vec![
                        PermissionOption::new(
                            "allow_once",
                            "Allow once",
                            PermissionOptionKind::AllowOnce,
                        ),
                        PermissionOption::new(
                            "reject_once",
                            "Reject",
                            PermissionOptionKind::RejectOnce,
                        ),
                    ],
                );
                let approval_id = request.approval_id.clone();
                let connection = cx.clone();
                let server = self.server.clone();
                let cancellation = self.cancellation.clone();
                let finished = self.finished.clone();
                cx.spawn(async move {
                    let response = tokio::select! {
                        biased;
                        _ = cancellation.cancelled() => None,
                        _ = finished.cancelled() => None,
                        response = connection.send_request(permission).block_task() => response.ok(),
                    };
                    let approved = matches!(response.map(|r| r.outcome), Some(RequestPermissionOutcome::Selected(selected))
                        if selected.option_id.0.as_ref() == "allow_once");
                    // Expired/cancelled prompts may already have removed this responder.
                    let _ = server.respond_approval(&approval_id, approved,
                        (!approved).then(|| "Permission rejected or cancelled by ACP client".to_owned()),
                        ApprovalCacheScope::None).await;
                    Ok(())
                })?;
            }
            AppServerEvent::UserInputRequested { request } => {
                // ACP's baseline permission UI cannot express arbitrary question forms.
                // Resolve explicitly instead of leaving the workflow waiting indefinitely.
                let text = format!(
                    "This ACP connection cannot answer structured questions: {}",
                    request
                        .questions
                        .iter()
                        .map(|q| q.question.as_str())
                        .collect::<Vec<_>>()
                        .join("\n")
                );
                if let Some(update) = projection::message(text) {
                    Self::send(cx, &self.session, update)?;
                }
                let _ = self
                    .server
                    .respond_user_input(&request.request_id, UserInputResponse::empty())
                    .await;
            }
            _ => {}
        }
        Ok(())
    }
}
