//! Transport-neutral pending projection. State, revision and publication share
//! one lock; readers never assemble a snapshot from independently sampled maps.

use std::sync::{Arc, Mutex, MutexGuard};

use tokio::sync::{broadcast, mpsc, watch};
use uuid::Uuid;

use super::{
    AppPendingRequests, AppQueuedUserMessage, AppServerEvent, StdioOutput, stdio::WriterOutput,
};

mod binding_refresh;
mod frame;
mod session;
use crate::{core::QueuedMessagesSnapshot, domain::SessionId};
pub(super) use frame::SequencedEvent;
use session::SessionView;
pub(in crate::app_server) use session::SnapshotCapture;
pub(super) use session::{RuntimeEventSink, TranscriptParts};

#[derive(Clone)]
pub(super) enum AppEventPublisher {
    Session(Arc<SessionPublisher>),
    ProcessPeer(Arc<Mutex<Option<mpsc::WeakSender<WriterOutput>>>>),
}

// Session-local projections belong only to the clients that subscribe to them.
pub(super) struct SessionPublisher {
    raw_events: Mutex<Option<broadcast::Sender<AppServerEvent>>>,
    sequenced: broadcast::Sender<SequencedEvent>,
    capacity: usize,
    view: Mutex<SessionView>,
    pending: Mutex<Pending>,
    updates: watch::Sender<Arc<AppServerEvent>>,
    queue: Option<watch::Receiver<QueuedMessagesSnapshot>>,
    binding_refresh: Mutex<binding_refresh::State>,
}

struct Pending {
    // Queue text belongs to the published event, not to this working copy.
    snapshot: AppPendingRequests,
    queue_revision: u64,
}

impl Pending {
    fn shared_event(&self, queued: Vec<AppQueuedUserMessage>) -> Arc<AppServerEvent> {
        Arc::new(AppServerEvent::PendingRequestsUpdated {
            snapshot: Box::new(self.snapshot.clone().with_queued_user_messages(queued)),
        })
    }
}

/// Both transports receive initial pending and session snapshots. Session
/// events already included in a snapshot are discarded; overflow triggers a
/// fresh baseline. Pending updates use an independent watch projection.
pub(crate) struct AppSubscription {
    publisher: AppEventPublisher,
    events: broadcast::Receiver<SequencedEvent>,
    pending: watch::Receiver<Arc<AppServerEvent>>,
    initial: bool,
    resync: bool,
    seq: u64,
}

impl AppSubscription {
    pub(crate) fn request_snapshot(&mut self) {
        self.resync = true;
    }

    // Both transports advance from the same sampled sequence, after the
    // initial pending frame. Only the wire path can borrow completed rows.
    pub(in crate::app_server) fn take_resync_capture(
        &mut self,
    ) -> anyhow::Result<Option<SnapshotCapture>> {
        if self.initial || !self.resync {
            return Ok(None);
        }
        let captured = self.publisher.capture_snapshot()?;
        self.seq = captured.seq;
        self.resync = false;
        Ok(Some(captured))
    }

    #[cfg(test)]
    pub(crate) async fn recv(&mut self) -> anyhow::Result<AppServerEvent> {
        self.recv_shared().await.map(Arc::unwrap_or_clone)
    }

    pub(crate) async fn recv_shared(&mut self) -> anyhow::Result<Arc<AppServerEvent>> {
        self.recv_published().await.map(|published| published.event)
    }

    pub(in crate::app_server) async fn recv_published(&mut self) -> anyhow::Result<SequencedEvent> {
        if self.initial {
            self.initial = false;
            return Ok(SequencedEvent::unsequenced(self.pending_event()));
        }
        loop {
            if let Some(captured) = self.take_resync_capture()? {
                let snapshot = captured.into_snapshot();
                return Ok(SequencedEvent::unsequenced(Arc::new(
                    AppServerEvent::SessionSnapshot {
                        snapshot: Box::new(snapshot),
                    },
                )));
            }
            tokio::select! {
                biased;
                changed = self.pending.changed() => {
                    changed?;
                    return Ok(SequencedEvent::unsequenced(self.pending_event()));
                }
                event = self.events.recv() => match event {
                    Ok(event) if event.seq > self.seq || matches!(&*event.event, AppServerEvent::Shutdown) => {
                        self.seq = event.seq;
                        return Ok(event);
                    }
                    Ok(_) => {}, // Already included in the snapshot.
                    Err(broadcast::error::RecvError::Lagged(count)) => {
                        self.resync = true;
                        return Ok(SequencedEvent::unsequenced(Arc::new(AppServerEvent::EventStreamLagged { count })));
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        }
    }

    fn pending_event(&mut self) -> Arc<AppServerEvent> {
        self.pending.borrow_and_update().clone()
    }
}

impl AppEventPublisher {
    pub(super) fn new(
        capacity: usize,
        session_id: SessionId,
        queue: Option<watch::Receiver<QueuedMessagesSnapshot>>,
    ) -> Self {
        let pending = Pending {
            snapshot: AppPendingRequests::new(session_id, Uuid::new_v4().to_string()),
            queue_revision: 0,
        };
        let publisher = Self::Session(Arc::new(SessionPublisher {
            raw_events: Mutex::new(None),
            sequenced: broadcast::channel(capacity).0,
            capacity,
            view: Mutex::new(SessionView::new(
                session_id,
                pending.snapshot.stream_id.clone(),
            )),
            updates: watch::channel(pending.shared_event(Vec::new())).0,
            pending: Mutex::new(pending),
            queue: queue.clone(),
            binding_refresh: Mutex::new(binding_refresh::State::default()),
        }));
        if let Some(mut queue) = queue {
            let events = publisher.clone();
            tokio::spawn(async move {
                while queue.changed().await.is_ok() {
                    // Read the latest value under the projection lock, never
                    // replay a possibly superseded notification payload.
                    drop(events.current_pending());
                }
            });
        }
        publisher
    }

    pub(super) fn for_process_peer(output: &mpsc::Sender<WriterOutput>) -> Self {
        Self::ProcessPeer(Arc::new(Mutex::new(Some(output.downgrade()))))
    }

    fn session(&self) -> &SessionPublisher {
        let Self::Session(session) = self else {
            unreachable!("process peers forward to their stdio writer");
        };
        session
    }

    pub(super) fn subscribe(&self) -> broadcast::Receiver<AppServerEvent> {
        let session = self.session();
        session
            .raw_events
            .lock()
            .expect("raw event channel lock")
            .get_or_insert_with(|| broadcast::channel(session.capacity).0)
            .subscribe()
    }

    /// Observe published events without the session snapshot or raw-event clone.
    pub(super) fn subscribe_events(&self) -> broadcast::Receiver<SequencedEvent> {
        // Register at the same publication boundary as a raw subscriber.
        let session = self.session();
        let _publication = session.raw_events.lock().expect("raw event channel lock");
        session.sequenced.subscribe()
    }

    pub(super) fn subscribe_ordered_events(&self) -> broadcast::Receiver<SequencedEvent> {
        self.subscribe_events()
    }

    pub(super) fn subscribe_session(&self) -> AppSubscription {
        AppSubscription {
            publisher: self.clone(),
            events: self.subscribe_events(),
            pending: self.subscribe_pending(),
            initial: true,
            resync: true,
            seq: 0,
        }
    }

    fn subscribe_pending(&self) -> watch::Receiver<Arc<AppServerEvent>> {
        drop(self.current_pending());
        self.session().updates.subscribe()
    }

    pub(super) fn pending_snapshot(&self) -> AppPendingRequests {
        self.with_pending_snapshot(Clone::clone)
    }

    pub(super) fn with_pending_snapshot<T>(
        &self,
        read: impl FnOnce(&AppPendingRequests) -> T,
    ) -> T {
        let event = {
            // Queue catch-up and watch publication share the pending lock.
            let _pending = self.current_pending();
            Arc::clone(&self.session().updates.borrow())
        };
        // The captured revision is immutable; do not hold either lock
        // while cloning for an owned caller or encoding for HTTP.
        read(Self::published_pending(&event))
    }

    fn published_pending(event: &AppServerEvent) -> &AppPendingRequests {
        let AppServerEvent::PendingRequestsUpdated { snapshot } = event else {
            unreachable!("the pending watch only publishes pending snapshots");
        };
        snapshot
    }

    #[track_caller]
    fn lock_view(&self) -> MutexGuard<'_, SessionView> {
        self.session().view.lock().expect("session view lock")
    }

    #[track_caller]
    fn lock_binding_refresh(&self) -> MutexGuard<'_, binding_refresh::State> {
        self.session()
            .binding_refresh
            .lock()
            .expect("binding refresh lock")
    }

    fn current_pending(&self) -> MutexGuard<'_, Pending> {
        let mut pending = self
            .session()
            .pending
            .lock()
            .expect("pending projection lock");
        if let Some(queued) = self.queue_update(&mut pending) {
            self.publish_pending(&mut pending, Some(queued));
        }
        pending
    }

    pub(super) fn send(
        &self,
        event: AppServerEvent,
    ) -> Result<usize, broadcast::error::SendError<AppServerEvent>> {
        if !self.projects_transcript() {
            return Ok(0);
        }
        let idle = matches!(&event, AppServerEvent::ExecutionUpdated { execution } if execution.active.is_none());
        let result = self.send_with_history(event, None);
        if idle {
            self.drain_child_bindings();
        }
        result
    }

    pub(super) fn projects_transcript(&self) -> bool {
        matches!(self, Self::Session(_))
    }

    pub(super) fn detach_process_peer(&self) {
        if let Self::ProcessPeer(output) = self {
            output.lock().expect("process peer output lock").take();
        }
    }

    /// Peer events and command replies share one ordered writer queue. Interactive
    /// requests wait for queue space and cannot be overwritten by runtime events.
    pub(super) async fn send_required(&self, event: AppServerEvent) -> anyhow::Result<()> {
        match self {
            Self::ProcessPeer(output) => {
                let writer = {
                    let route = output.lock().expect("process peer output lock");
                    let Some(writer) = route.as_ref() else {
                        // A retired session can still have a background producer.
                        return Ok(());
                    };
                    writer.upgrade()
                };
                let writer = writer
                    .ok_or_else(|| anyhow::anyhow!("process peer stdout writer is closed"))?;
                let permit = writer
                    .reserve()
                    .await
                    .map_err(|_| anyhow::anyhow!("process peer stdout writer is closed"))?;
                let route = output.lock().expect("process peer output lock");
                if route.is_some() {
                    // Retiring a session fences writers that were waiting for space.
                    permit.send(WriterOutput::Owned(StdioOutput::Event {
                        event: Box::new(event),
                    }));
                }
                Ok(())
            }
            Self::Session(_) => {
                let _ = self.send(event);
                Ok(())
            }
        }
    }

    fn send_with_history(
        &self,
        event: AppServerEvent,
        history: Option<super::read_model::CompletedTranscript>,
    ) -> Result<usize, broadcast::error::SendError<AppServerEvent>> {
        let mut view = self.lock_view();
        let retired = history.map(|history| view.install_followup_prefix(history));
        view.apply(&event);
        let mut pending = self
            .session()
            .pending
            .lock()
            .expect("pending projection lock");
        let queued = self.queue_update(&mut pending);
        let changed = match &event {
            AppServerEvent::ApprovalRequested { request } => {
                let items = &mut pending.snapshot.approvals;
                items.retain(|item| item.approval_id != request.approval_id);
                items.push((**request).clone());
                items.sort_by(|a, b| a.seq.cmp(&b.seq).then(a.approval_id.cmp(&b.approval_id)));
                true
            }
            AppServerEvent::ApprovalResolved { approval_id, .. } => {
                let items = &mut pending.snapshot.approvals;
                let before = items.len();
                items.retain(|item| &item.approval_id != approval_id);
                items.len() != before
            }
            AppServerEvent::UserInputRequested { request } => {
                let items = &mut pending.snapshot.user_inputs;
                items.retain(|item| item.request_id != request.request_id);
                items.push((**request).clone());
                items.sort_by(|a, b| a.seq.cmp(&b.seq).then(a.request_id.cmp(&b.request_id)));
                true
            }
            AppServerEvent::UserInputResolved { request_id } => {
                let items = &mut pending.snapshot.user_inputs;
                let before = items.len();
                items.retain(|item| &item.request_id != request_id);
                items.len() != before
            }
            _ => false,
        };
        let result = self.publish_event(view.seq, event);
        if changed || queued.is_some() {
            // A request-only update carries the same queue revision. Do not
            // resample steering after publishing the sequenced event.
            self.publish_pending(&mut pending, queued);
        }
        // The new prefix and its first event already share one sequenced
        // publication. Dropping large former rows needs neither lock.
        drop(pending);
        drop(view);
        drop(retired);
        result
    }

    // The view lock orders the single sequenced stream and any raw subscribers.
    fn publish_event(
        &self,
        seq: u64,
        event: AppServerEvent,
    ) -> Result<usize, broadcast::error::SendError<AppServerEvent>> {
        let Self::Session(session) = self else {
            return Ok(0);
        };
        let mut raw = session.raw_events.lock().expect("raw event channel lock");
        let share = || session.sequenced.receiver_count() > 1;
        let Some(sender) = raw.as_ref().filter(|sender| sender.receiver_count() != 0) else {
            *raw = None;
            return session
                .sequenced
                .send(SequencedEvent::new(seq, Arc::new(event), share))
                .map_err(|error| broadcast::error::SendError(Arc::unwrap_or_clone(error.0.event)));
        };

        let event = Arc::new(event);
        let count = session
            .sequenced
            .send(SequencedEvent::new(seq, Arc::clone(&event), share))
            .unwrap_or(0);
        match sender.send(Arc::unwrap_or_clone(event)) {
            Ok(raw_count) => Ok(count + raw_count),
            Err(_) if count != 0 => Ok(count),
            result => result,
        }
    }

    fn queue_update(&self, pending: &mut Pending) -> Option<Vec<AppQueuedUserMessage>> {
        let queue = self.session().queue.as_ref()?.borrow();
        if queue.revision == pending.queue_revision {
            return None;
        }
        pending.queue_revision = queue.revision;
        let queued = queue
            .rows
            .iter()
            .enumerate()
            .map(|(index, (id, text, image_count))| AppQueuedUserMessage {
                message_id: *id,
                text: text.as_str().to_owned(),
                image_count: *image_count,
                retained: index >= queue.queued,
            })
            .collect();
        Some(queued)
    }

    fn publish_pending(&self, pending: &mut Pending, queued: Option<Vec<AppQueuedUserMessage>>) {
        pending.snapshot.seq = pending
            .snapshot
            .seq
            .checked_add(1)
            .expect("pending sequence");
        let updates = &self.session().updates;
        // Coalesce intermediate revisions in the watch and share each
        // immutable payload across subscribers instead of copying on receive.
        if let Some(queued) = queued {
            updates.send_replace(pending.shared_event(queued));
            return;
        }

        let mut next = pending.shared_event(Vec::new());
        if updates.send_if_modified(|previous| {
            // Request-only updates keep the same queue revision. Move the
            // text only if no reader needs that immutable old snapshot.
            let Some(previous_queue) = Self::writable_pending_queue(previous) else {
                return false;
            };
            std::mem::swap(
                previous_queue,
                Self::writable_pending_queue(&mut next).expect("private pending snapshot"),
            );
            std::mem::swap(previous, &mut next);
            true
        }) {
            // The old request payload in next drops outside the watch lock.
            return;
        }
        // The pending mutex still serializes publishers. Copy a retained
        // queue outside the watch lock before releasing the next revision.
        let previous = Arc::clone(&updates.borrow());
        *Self::writable_pending_queue(&mut next).expect("private pending snapshot") =
            Self::published_pending(&previous)
                .queued_user_messages
                .clone();
        drop(previous);
        updates.send_replace(next);
    }

    fn writable_pending_queue(
        event: &mut Arc<AppServerEvent>,
    ) -> Option<&mut Vec<AppQueuedUserMessage>> {
        let AppServerEvent::PendingRequestsUpdated { snapshot } = Arc::get_mut(event)? else {
            unreachable!("the pending watch only publishes pending snapshots")
        };
        Some(&mut snapshot.queued_user_messages)
    }
}

#[cfg(test)]
pub(super) fn test_event_channel(
    capacity: usize,
) -> (AppEventPublisher, broadcast::Receiver<AppServerEvent>) {
    let events = AppEventPublisher::new(capacity, crate::domain::new_session_id(), None);
    let receiver = events.subscribe();
    (events, receiver)
}

#[cfg(test)]
mod tests;
