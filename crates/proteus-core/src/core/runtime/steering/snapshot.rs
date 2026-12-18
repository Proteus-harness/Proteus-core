//! Последнее состояние очереди публикуется под её mutation lock. Watch
//! сохраняет его даже без читателей и не зависит от доставки runtime events.

use std::sync::{Arc, atomic::Ordering};
use tokio::sync::watch;

use super::{QueuedUserMessage, SessionSteering, SteeringQueueState};
use crate::domain::MessageId;

type SnapshotRow = (MessageId, Arc<String>, usize);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct QueuedMessagesSnapshot {
    pub(crate) revision: u64,
    // One ordered snapshot: live queue first, then retained drafts.
    pub(crate) queued: usize,
    pub(crate) rows: Vec<SnapshotRow>,
}

impl SessionSteering {
    pub(crate) fn subscribe_queue(&self) -> watch::Receiver<QueuedMessagesSnapshot> {
        self.snapshots.subscribe()
    }

    // The workflow's lock-free count and the UI's watch describe one mutation.
    pub(super) fn publish_queue_state(&self, state: &SteeringQueueState) -> usize {
        let queued = state.queued.len();
        self.queued_count.store(queued, Ordering::Release);
        let rows = state
            .queued
            .iter()
            .chain(&state.retained)
            .map(snapshot_row)
            .collect();
        self.snapshots.send_if_modified(|snapshot| {
            if snapshot.queued == queued && snapshot.rows == rows {
                return false;
            }
            snapshot.revision = snapshot.revision.checked_add(1).expect("queue revision");
            snapshot.queued = queued;
            snapshot.rows = rows;
            true
        });
        queued
    }
}

fn snapshot_row(queued: &QueuedUserMessage) -> SnapshotRow {
    (
        queued.message.id,
        Arc::clone(&queued.text),
        queued.image_count,
    )
}
