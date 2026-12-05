//! Последнее состояние очереди публикуется под её mutation lock. Watch
//! сохраняет его даже без читателей и не зависит от доставки runtime events.

use tokio::sync::watch;

use super::{QueuedUserMessage, SessionSteering, SteeringQueueState};
use crate::domain::MessageId;
use crate::model_standard::ContentPart;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct QueuedMessagesSnapshot {
    pub(crate) revision: u64,
    pub(crate) messages: Vec<(MessageId, String, usize)>,
    pub(crate) retained: Vec<(MessageId, String, usize)>,
}

impl SessionSteering {
    pub(crate) fn subscribe_queue(&self) -> watch::Receiver<QueuedMessagesSnapshot> {
        self.snapshots.subscribe()
    }

    pub(super) fn publish_queue_snapshot(&self, state: &SteeringQueueState) {
        let messages: Vec<_> = state.queued.iter().map(snapshot_row).collect();
        let retained: Vec<_> = state.retained.iter().map(snapshot_row).collect();
        self.snapshots.send_if_modified(|snapshot| {
            if snapshot.messages == messages && snapshot.retained == retained {
                return false;
            }
            snapshot.revision = snapshot.revision.checked_add(1).expect("queue revision");
            snapshot.messages = messages;
            snapshot.retained = retained;
            true
        });
    }
}

fn snapshot_row(queued: &QueuedUserMessage) -> (MessageId, String, usize) {
    let image_count = queued
        .message
        .parts
        .iter()
        .filter(|part| matches!(part.payload, ContentPart::Image { .. }))
        .count();
    (queued.message.id, queued.text.clone(), image_count)
}
