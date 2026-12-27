//! Share large live SSE frames only while transport readers still hold them.
use std::sync::{Arc, Mutex, Weak};

use bytes::Bytes;

use super::AppServerEvent;

const SHARED_MIN_BYTES: usize = 64 * 1024;

#[derive(Clone)]
pub(in crate::app_server) struct SequencedEvent {
    pub seq: u64,
    pub event: Arc<AppServerEvent>,
    frame: Option<Arc<Mutex<Weak<Bytes>>>>,
}

impl SequencedEvent {
    pub(super) fn new(seq: u64, event: Arc<AppServerEvent>, share: impl FnOnce() -> bool) -> Self {
        let shared = match &*event {
            // A settled-turn snapshot is the same publication for all attached
            // clients, unlike each subscriber's independent resync capture.
            AppServerEvent::SessionSnapshot { snapshot } => {
                share() && snapshot_has_large_body(&snapshot.transcript)
            }
            _ => has_large_text(&event) && share(),
        };
        let frame = shared.then(|| Arc::new(Mutex::default()));
        Self { seq, event, frame }
    }

    // Initial snapshots, resyncs and lag markers belong to one subscriber.
    pub(super) fn unsequenced(event: Arc<AppServerEvent>) -> Self {
        Self {
            seq: 0,
            event,
            frame: None,
        }
    }

    pub(in crate::app_server) fn sse_frame(
        &self,
        encode: impl FnOnce(&AppServerEvent) -> Bytes,
    ) -> Bytes {
        let Some(frame) = &self.frame else {
            return encode(&self.event);
        };
        let mut slot = frame.lock().expect("live SSE frame lock");
        let shared = slot.upgrade().unwrap_or_else(|| {
            let bytes = Arc::new(encode(&self.event));
            *slot = Arc::downgrade(&bytes);
            bytes
        });
        // The ring can retain the raw event, but never owns the encoded
        // bytes. Once all transport frames drain, their payload can free.
        Bytes::from_owner(FrameOwner(shared))
    }
}

struct FrameOwner(Arc<Bytes>);

impl AsRef<[u8]> for FrameOwner {
    fn as_ref(&self) -> &[u8] {
        self.0.as_ref().as_ref()
    }
}

fn snapshot_has_large_body(rows: &[proteus_contracts::app_protocol::AppTranscriptMessage]) -> bool {
    // Keep the hint cheap: long row lists exceed this size in structure
    // alone. For ordinary windows count visible text and tool output, without
    // walking arbitrary metadata or serializing to compute a size.
    if rows.len() >= 512 {
        return true;
    }
    let mut bytes = 0usize;
    for row in rows {
        bytes = bytes.saturating_add(row.text.len()).saturating_add(
            row.tool
                .as_ref()
                .and_then(|tool| tool.result.as_ref())
                .map_or(0, String::len),
        );
        if bytes >= SHARED_MIN_BYTES {
            return true;
        }
    }
    false
}

fn has_large_text(event: &AppServerEvent) -> bool {
    use crate::domain::Event;
    let size = match event {
        AppServerEvent::TurnOutput { output } => output.text.len(),
        AppServerEvent::UserMessageSubmitted { text, .. } => text.len(),
        AppServerEvent::Runtime { envelope } => match &envelope.event {
            Event::AssistantMessageCompleted { text, .. }
            | Event::AssistantReasoningMessageCompleted { text, .. } => text.len(),
            Event::ToolFinished { result } => {
                result.output.len() + result.error.as_ref().map_or(0, String::len)
            }
            _ => 0,
        },
        _ => 0,
    };
    size >= SHARED_MIN_BYTES
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{
        Event, EventContext, EventEnvelope, ToolResult, new_session_id, new_thread_id,
    };
    use std::cell::Cell;

    #[test]
    fn published_snapshot_reuses_the_wire_only_while_matching_readers_hold_it() {
        use proteus_contracts::app_protocol::{AppSessionSnapshot, AppTranscriptMessage};

        let event = Arc::new(AppServerEvent::SessionSnapshot {
            snapshot: Box::new(AppSessionSnapshot {
                session_id: new_session_id(),
                stream_id: "fixture".into(),
                seq: 25,
                root_thread_id: None,
                transcript: (0..50)
                    .map(|row| AppTranscriptMessage {
                        message_id: None,
                        timestamp_ms: Some(row),
                        phase: None,
                        role: "assistant".into(),
                        text: "tool note 🦀\n".repeat(128),
                        images: Vec::new(),
                        tool: None,
                        subagent: None,
                        streaming: false,
                        turn_metrics: None,
                    })
                    .collect(),
                history: None,
                execution: Default::default(),
            }),
        });
        let encodes = Cell::new(0);
        let encode = |event: &AppServerEvent| {
            encodes.set(encodes.get() + 1);
            Bytes::from(serde_json::to_vec(event).unwrap())
        };
        let live = SequencedEvent::new(25, event.clone(), || true);
        let first = live.sse_frame(encode);
        let second = live.clone().sse_frame(encode);
        assert_eq!(first, second);
        assert_eq!(first.as_ptr(), second.as_ptr());
        assert_eq!(encodes.get(), 1);

        let one_client = SequencedEvent::new(25, event.clone(), || false);
        let private = one_client.sse_frame(encode);
        assert_eq!(first, private);
        assert_ne!(first.as_ptr(), private.as_ptr());
        let resync = SequencedEvent::unsequenced(event);
        let private = resync.sse_frame(encode);
        assert_eq!(first, private);
        assert_ne!(first.as_ptr(), private.as_ptr());
        assert_eq!(encodes.get(), 3);

        drop((first, second));
        assert!(
            live.frame
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .upgrade()
                .is_none()
        );
        assert_eq!(live.sse_frame(encode), private);
        assert_eq!(encodes.get(), 4);
    }

    #[test]
    fn held_live_frames_share_only_their_own_transport_allocation() {
        let result = ToolResult::ok("read".into(), "🦀\n\"".repeat(22_000));
        let envelope = EventEnvelope::new(
            EventContext::new(new_session_id(), new_thread_id(), None),
            1,
            Event::ToolFinished { result },
        );
        let event = Arc::new(AppServerEvent::Runtime {
            envelope: Box::new(envelope),
        });
        let pending = SequencedEvent::new(1, Arc::clone(&event), || true);
        let reader = pending.clone();
        let encodes = Cell::new(0);
        let encode = |event: &AppServerEvent| {
            encodes.set(encodes.get() + 1);
            let mut wire = b"event: output\ndata: ".to_vec();
            serde_json::to_writer(&mut wire, &crate::app_server::WireEvent::Event { event })
                .unwrap();
            wire.extend_from_slice(b"\n\n");
            Bytes::from(wire)
        };
        let first = pending.sse_frame(encode);
        let second = reader.sse_frame(encode);
        assert_eq!(first, second);
        assert_eq!(first.as_ptr(), second.as_ptr());
        assert_eq!(encodes.get(), 1);
        let wire = &first.as_ref()[b"event: output\ndata: ".len()..];
        let decoded: crate::app_server::StdioOutput = serde_json::from_slice(wire).unwrap();
        assert!(matches!(
            decoded,
            crate::app_server::StdioOutput::Event { .. }
        ));
        // Same payload in a later publication never aliases the old one.
        let next = SequencedEvent::new(2, Arc::clone(&event), || true);
        let other = next.sse_frame(encode);
        assert_eq!(first, other);
        assert_ne!(first.as_ptr(), other.as_ptr());
        drop((first, second, other));
        assert!(
            pending
                .frame
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .upgrade()
                .is_none()
        );
        drop(reader);
        // The ring can still offer the event to a late reader.
        assert!(!pending.sse_frame(encode).is_empty());
        assert_eq!(encodes.get(), 3);

        let solo = SequencedEvent::new(3, event, || false);
        assert!(solo.frame.is_none());
        let small = SequencedEvent::new(4, Arc::new(AppServerEvent::Shutdown), || {
            panic!("small event should not count readers")
        });
        assert!(small.frame.is_none());
    }
}
