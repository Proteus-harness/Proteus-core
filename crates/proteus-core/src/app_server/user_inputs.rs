//! Pending-user-input control plane app-server-а.
//!
//! Как в `approvals.rs`, map хранит каналы ответа, а общая projection —
//! публичное состояние. Регистрация/удаление и обновление projection идут
//! под одним lock map; watcher запускается после публикации Requested.
//! Он доставляет ответ tool-у или удаляет запрос при закрытии requester-а.

use std::{collections::HashMap, sync::Arc, time::Duration};

use super::events::AppEventPublisher;
use anyhow::{Result, anyhow};
use tokio::sync::{Mutex, mpsc, oneshot};

use crate::{
    contracts::{UserInputRequest, UserInputResponse},
    core::PendingUserInput,
};

use proteus_contracts::app_protocol::{AppServerEvent, AppUserInputRequestId};

pub(super) struct PendingUserInputEntry {
    /// Канал к watcher-таске; отправка ответа сюда разрешает запрос.
    resolve: oneshot::Sender<UserInputResponse>,
}

pub(super) type PendingUserInputResponders =
    Arc<Mutex<HashMap<AppUserInputRequestId, PendingUserInputEntry>>>;

/// Принимает user inputs из `ChannelUserInputTransport`, присваивает id и
/// монотонный `seq` (attribution — `origin` — уже проставлен orchestrator-ом)
/// и регистрирует запись с watcher-таской.
pub(super) fn spawn_user_input_forwarder(
    mut user_input_rx: mpsc::Receiver<PendingUserInput>,
    events: AppEventPublisher,
    pending_user_inputs: PendingUserInputResponders,
    timeout: Duration,
) {
    tokio::spawn(async move {
        let mut next_seq: u64 = 0;
        while let Some(PendingUserInput { request, responder }) = user_input_rx.recv().await {
            next_seq += 1;
            let mut request = request.with_seq(next_seq);
            // The caller's request ID is not an app-server queue identity:
            // independent peers can share local call IDs. As with approvals,
            // bind the reply to this invocation's responder, not its local ID.
            request.request_id = uuid::Uuid::new_v4().to_string();
            register_pending_user_input(&pending_user_inputs, &events, request, responder, timeout)
                .await;
        }
    });
}

/// Регистрирует и публикует запрос, затем запускает watcher.
/// Используется forwarder-ом и тестами.
pub(super) async fn register_pending_user_input(
    pending_user_inputs: &PendingUserInputResponders,
    events: &AppEventPublisher,
    request: UserInputRequest,
    responder: oneshot::Sender<UserInputResponse>,
    timeout: Duration,
) {
    let request_id = request.request_id.clone();
    let (resolve_tx, resolve_rx) = oneshot::channel();
    let mut pending = pending_user_inputs.lock().await;
    pending.insert(
        request_id.clone(),
        PendingUserInputEntry {
            resolve: resolve_tx,
        },
    );
    let delivered = events
        .send_required(AppServerEvent::UserInputRequested {
            request: Box::new(request),
        })
        .await;
    if delivered.is_err() {
        pending.remove(&request_id);
        return;
    }
    drop(pending);
    // Keep the default watcher unchanged. Only timed requests need the extra
    // future, and it must not outlive the request that it can resolve.
    let expiry = (!timeout.is_zero()).then(|| {
        let id = request_id.clone();
        let pending = pending_user_inputs.clone();
        let events = events.clone();
        async move {
            tokio::time::sleep(timeout).await;
            let _ = resolve_pending_user_input(&pending, &events, &id, UserInputResponse::empty())
                .await;
        }
    });
    let watch = watch_pending_user_input(
        request_id,
        responder,
        resolve_rx,
        pending_user_inputs.clone(),
        events.clone(),
    );
    if let Some(expiry) = expiry {
        tokio::spawn(async move {
            tokio::pin!(watch);
            tokio::select! {
                biased;
                () = &mut watch => {}
                // The winning resolver owns the response; finish delivering it.
                () = expiry => watch.await,
            }
        });
    } else {
        tokio::spawn(watch);
    }
}

/// Разрешает pending user input ответом клиента. Возвращает ошибку для
/// неизвестного id и для гонки «запросивший умер во время ответа».
pub(super) async fn resolve_pending_user_input(
    pending_user_inputs: &PendingUserInputResponders,
    events: &AppEventPublisher,
    request_id: &str,
    response: UserInputResponse,
) -> Result<()> {
    let mut pending = pending_user_inputs.lock().await;
    let entry = pending
        .remove(request_id)
        .ok_or_else(|| anyhow!("unknown user input request id: {request_id}"))?;
    let _ = events.send(AppServerEvent::UserInputResolved {
        request_id: request_id.to_owned(),
    });
    drop(pending);
    entry
        .resolve
        .send(response)
        .map_err(|_| anyhow!("user input response channel dropped"))?;
    Ok(())
}

/// Массовый resolve пустыми ответами (shutdown app-server-а).
pub(super) async fn resolve_pending_user_inputs_empty(
    pending_user_inputs: PendingUserInputResponders,
    events: &AppEventPublisher,
) {
    let mut guard = pending_user_inputs.lock().await;
    let pending = std::mem::take(&mut *guard);
    for (request_id, entry) in pending {
        let _ = events.send(AppServerEvent::UserInputResolved { request_id });
        let _ = entry.resolve.send(UserInputResponse::empty());
    }
}

/// Доставляет уже опубликованное решение tool-у либо удаляет запрос и
/// публикует его завершение при закрытии requester-а.
async fn watch_pending_user_input(
    request_id: AppUserInputRequestId,
    mut responder: oneshot::Sender<UserInputResponse>,
    resolve_rx: oneshot::Receiver<UserInputResponse>,
    pending_user_inputs: PendingUserInputResponders,
    events: AppEventPublisher,
) {
    tokio::select! {
        biased;
        resolved = resolve_rx => {
            // Err означает, что resolve_tx дропнули без ответа; записи в map
            // уже нет, событие эмитить не о чем.
            if let Ok(response) = resolved {
                let _ = responder.send(response);
            }
        }

        _ = responder.closed() => {
            let mut pending = pending_user_inputs.lock().await;
            let removed = pending.remove(&request_id).is_some();
            if removed {
                let _ = events.send(AppServerEvent::UserInputResolved { request_id });
            }
        }
    }
}

#[cfg(test)]
mod tests;
