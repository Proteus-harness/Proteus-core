//! Delivery only. Approvals and user input keep separate queues, events,
//! decisions and deadlines.
use std::{collections::HashMap, sync::Arc};
use tokio::sync::{Mutex, oneshot};

use super::{AppServerEvent, events::AppEventPublisher};

pub(super) type Queue<R> = Arc<Mutex<HashMap<String, oneshot::Sender<R>>>>;

/// Publish while holding the queue lock: resolution must not overtake the request.
pub(super) async fn publish<R>(
    queue: &Queue<R>,
    events: &AppEventPublisher,
    id: &str,
    requested: impl FnOnce() -> AppServerEvent,
) -> Option<oneshot::Receiver<R>> {
    let (tx, rx) = oneshot::channel();
    let mut pending = queue.lock().await;
    pending.insert(id.to_owned(), tx);
    if events.send_required(requested()).await.is_err() {
        pending.remove(id);
        return None;
    }
    Some(rx)
}

/// Deliver the published response, or retire only this request if its caller left.
pub(super) async fn watch<R>(
    id: String,
    mut responder: oneshot::Sender<R>,
    resolved: oneshot::Receiver<R>,
    queue: Queue<R>,
    events: AppEventPublisher,
    abandoned: impl FnOnce(String) -> AppServerEvent,
) {
    tokio::select! {
        biased;
        result = resolved => {
            if let Ok(response) = result {
                let _ = responder.send(response);
            }
        }
        _ = responder.closed() => {
            let mut pending = queue.lock().await;
            if pending.remove(&id).is_some() {
                let _ = events.send(abandoned(id));
            }
        }
    }
}

/// Keep an optional timeout owned by the same task as the responder. A settled
/// or abandoned request immediately releases the timer and everything it owns.
pub(super) fn spawn_watch(
    watch: impl Future<Output = ()> + Send + 'static,
    expiry: Option<impl Future<Output = ()> + Send + 'static>,
) {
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
