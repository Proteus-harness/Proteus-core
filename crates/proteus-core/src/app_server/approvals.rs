//! Pending-approval control plane app-server-а.
//!
//! Map хранит только каналы ответа. Публичный pending snapshot принадлежит
//! общей projection в `events.rs`. Регистрация и удаление публикуются под
//! lock map до передачи управления watcher-у, поэтому Requested не может
//! прийти после Resolved. Watcher владеет runtime responder-ом и удаляет
//! запрос при закрытии requester-а. Закрытие UI не закрывает requester.

use std::time::Duration;

use super::{events::AppEventPublisher, responders};
use anyhow::{Result, anyhow};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use crate::{contracts::ApprovalResponse, core::PendingApproval};

use super::approval_preview::approval_preview_for;
use proteus_contracts::app_protocol::{AppApprovalRequest, AppServerEvent};

pub(super) type PendingApprovalResponders = responders::Queue<ApprovalResponse>;

/// Принимает approvals из `ChannelApprovalTransport`, присваивает id и
/// монотонный `seq`, прокидывает attribution (`origin`) из contract-запроса
/// и регистрирует запись с watcher-таской.
pub(super) fn spawn_approval_forwarder(
    mut approval_rx: mpsc::Receiver<PendingApproval>,
    events: AppEventPublisher,
    pending_approvals: PendingApprovalResponders,
    approval_timeout: Duration,
) {
    tokio::spawn(async move {
        let mut next_seq: u64 = 0;
        while let Some(PendingApproval { request, responder }) = approval_rx.recv().await {
            next_seq += 1;
            let (request, preview) = if request.call.name == "write_file" {
                // Reading the existing file can wait on the filesystem. Keep
                // approval ordering here without blocking the async executor.
                tokio::task::spawn_blocking(move || {
                    let preview = approval_preview_for(&request.call, &request.cwd);
                    (request, preview)
                })
                .await
                .expect("write-file approval preview task failed")
            } else {
                let preview = approval_preview_for(&request.call, &request.cwd);
                (request, preview)
            };
            let app_request = AppApprovalRequest::new(
                Uuid::new_v4().to_string(),
                request.call,
                request.cwd,
                request.reason,
                request.tool_spec,
            )
            .with_preview(preview)
            .with_origin(request.origin)
            .with_seq(next_seq);

            register_pending_approval(
                &pending_approvals,
                &events,
                app_request,
                responder,
                approval_timeout,
            )
            .await;
        }
    });
}

/// Регистрирует и публикует запрос, затем запускает watcher.
/// Используется forwarder-ом и тестами.
pub(super) async fn register_pending_approval(
    pending_approvals: &PendingApprovalResponders,
    events: &AppEventPublisher,
    app_request: AppApprovalRequest,
    responder: oneshot::Sender<ApprovalResponse>,
    timeout: Duration,
) {
    let approval_id = app_request.approval_id.clone();
    let Some(resolved) = responders::publish(pending_approvals, events, &approval_id, || {
        AppServerEvent::ApprovalRequested {
            request: Box::new(app_request),
        }
    })
    .await
    else {
        return;
    };
    let expiry = (!timeout.is_zero()).then(|| {
        let id = approval_id.clone();
        let pending = pending_approvals.clone();
        let events = events.clone();
        async move {
            tokio::time::sleep(timeout).await;
            let timeout_ms = timeout.as_millis() as u64;
            let _ = resolve_pending_approval(
                &pending,
                &events,
                &id,
                ApprovalResponse::deny(format!("approval request timed out after {timeout_ms}ms")),
            )
            .await;
        }
    });
    let watch = responders::watch(
        approval_id,
        responder,
        resolved,
        pending_approvals.clone(),
        events.clone(),
        |approval_id| AppServerEvent::ApprovalResolved {
            approval_id,
            approved: false,
        },
    );
    responders::spawn_watch(watch, expiry);
}

/// Разрешает pending approval ответом клиента. Возвращает ошибку для
/// неизвестного id и для гонки «запросивший умер во время ответа».
pub(super) async fn resolve_pending_approval(
    pending_approvals: &PendingApprovalResponders,
    events: &AppEventPublisher,
    approval_id: &str,
    response: ApprovalResponse,
) -> Result<()> {
    let mut pending = pending_approvals.lock().await;
    let resolve = pending
        .remove(approval_id)
        .ok_or_else(|| anyhow!("unknown approval id: {approval_id}"))?;
    let _ = events.send(AppServerEvent::ApprovalResolved {
        approval_id: approval_id.to_owned(),
        approved: response.approved,
    });
    drop(pending);
    resolve
        .send(response)
        .map_err(|_| anyhow!("approval response channel dropped"))?;
    Ok(())
}

/// Массовый deny всех pending approvals (shutdown app-server-а).
pub(super) async fn deny_pending_approvals(
    pending_approvals: PendingApprovalResponders,
    events: &AppEventPublisher,
    note: String,
) {
    let mut guard = pending_approvals.lock().await;
    let pending = std::mem::take(&mut *guard);
    for (approval_id, resolve) in pending {
        let _ = events.send(AppServerEvent::ApprovalResolved {
            approval_id,
            approved: false,
        });
        let _ = resolve.send(ApprovalResponse::deny(note.clone()));
    }
}
