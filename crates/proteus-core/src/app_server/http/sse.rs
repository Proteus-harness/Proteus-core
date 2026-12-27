use std::{convert::Infallible, sync::LazyLock, time::Duration};

use async_stream::stream;
use bytes::Bytes;
use http_body_util::{BodyExt, StreamBody};
use hyper::{
    Response, StatusCode,
    body::Frame,
    header::{CACHE_CONTROL, CONNECTION, CONTENT_TYPE},
};

use super::{HttpAppState, HttpResponse};
use crate::{
    app_server::{AppServerEvent, WireEvent, command_response},
    domain::Event,
    json_wire::JsonWireBuffer,
};

const SSE_HEARTBEAT_SECS: u64 = 15;

pub(super) async fn sse_response(
    state: HttpAppState,
    server: crate::app_server::AppServerHandle,
) -> HttpResponse {
    let mut events = server.subscribe_session();
    let activity_source = state.activity_source();
    let mut activity_events = activity_source.subscribe();
    #[cfg(unix)]
    let mut catalog_updates = crate::core::subscribe_catalog_updates();
    #[cfg(not(unix))]
    let mut catalog_updates = tokio::sync::watch::channel(0_u64).1;
    let body = StreamBody::new(stream! {
        yield Ok::<Frame<Bytes>, Infallible>(Frame::data(Bytes::from_static(b": connected\n\n")));

        // A fresh HTTP session emits SessionStarted with its first turn.
        if !server.fresh_http_session && let Err(error) = server.start_session().await {
            let bytes = encode_sse_output(&command_response(None, Err(error)));
            // A client parked at this terminal response needs only the frame.
            drop((server, state, events, activity_events, activity_source, catalog_updates));
            yield Ok(Frame::data(bytes));
            return;
        }
        state.emit_session_activity_for_server(&server).await;
        // Keep the subscription and its activity channel, not the session
        // runtime or the registry of every open chat.
        drop((server, state));

        // /sessions can finish refreshing before this connection exists.
        // Reconcile that list once, including after reconnect. Later changes
        // remain pending for the watch select below.
        let catalog_was_refreshed = *catalog_updates.borrow_and_update() != 0;
        if catalog_was_refreshed {
            yield Ok(catalog_update_frame());
        }

        let mut heartbeat = tokio::time::interval(Duration::from_secs(SSE_HEARTBEAT_SECS));
        // A slow reader needs a current keep-alive, not one for each missed period.
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut catalog_open = true;
        loop {
            tokio::select! {
                changed = catalog_updates.changed(), if catalog_open => {
                    if changed.is_err() {
                        catalog_open = false;
                        continue;
                    }
                    yield Ok(catalog_update_frame());
                }
                _ = heartbeat.tick() => {
                    yield Ok(Frame::data(Bytes::from_static(b": keep-alive\n\n")));
                }
                event = async {
                    if let Some(snapshot) = events.take_resync_capture()? {
                        return Ok((false, encode_sse_snapshot(&snapshot)));
                    }
                    let event = events.recv_published().await?;
                    let should_stop = matches!(*event.event, AppServerEvent::Shutdown);
                    let bytes = event.sse_frame(encode_sse_event);
                    Ok::<_, anyhow::Error>((should_stop, bytes))
                } => {
                    match event {
                        Ok((should_stop, bytes)) => {
                            if should_stop {
                                // A paused final frame no longer needs either
                                // subscription or its publisher.
                                drop(events);
                                drop(activity_events);
                                drop(catalog_updates);
                                drop(activity_source);
                                yield Ok(Frame::data(bytes));
                                return;
                            }
                            yield Ok(Frame::data(bytes));
                        }
                        Err(_) => break,
                    }
                }
                event = activity_events.recv() => {
                    match event {
                        Ok(event) => {
                            let bytes = event.sse_frame(encode_sse_event);
                            drop(event);
                            yield Ok(Frame::data(bytes));
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(count)) => {
                            events.request_snapshot();
                            yield Ok(Frame::data(encode_sse_event(&AppServerEvent::EventStreamLagged { count })));
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    })
    .boxed_unsync();

    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "text/event-stream")
        .header(CACHE_CONTROL, "no-cache")
        .header(CONNECTION, "keep-alive")
        .body(body)
        .expect("sse response is valid")
}

fn catalog_update_frame() -> Frame<Bytes> {
    // This notification has no request, session or user fields. Use the
    // ordinary serializer once, then share the immutable framed bytes.
    static UPDATE: LazyLock<Bytes> =
        LazyLock::new(|| encode_sse_event(&AppServerEvent::SessionCatalogUpdated));
    Frame::data((*UPDATE).clone())
}

pub(super) fn encode_sse_event(event: &AppServerEvent) -> Bytes {
    encode_sse_output_sized(
        &WireEvent::Event { event },
        completion_frame_capacity(event),
    )
}

fn completion_frame_capacity(event: &AppServerEvent) -> Option<usize> {
    let AppServerEvent::Runtime { envelope } = event else {
        return None;
    };
    let text = match &envelope.event {
        Event::AssistantMessageCompleted { text, .. }
        | Event::AssistantReasoningMessageCompleted { text, .. } => text,
        _ => return None,
    };
    // These events only add bounded fields around their text. Reserve once
    // for a plausible long run rather than letting its closing quotes grow
    // a nearly full Vec. Keep ordinary formatting for escape-heavy text.
    if text.len() < 512 * 1024
        || !JsonWireBuffer::may_help_with_text(text)
        || !JsonWireBuffer::may_help_with_text(&text[text.floor_char_boundary(text.len() / 2)..])
        || text.as_bytes()[text.len() - 128..]
            .iter()
            .copied()
            .any(sse_text_needs_escape)
        || !completion_text_needs_no_escape(text)
    {
        return None;
    }
    text.len().checked_add(4 * 1024)
}

// Only use a body-sized Vec when no escaping can grow it afterwards. Check
// chunks so ordinary code with even one line break returns to the old path.
fn completion_text_needs_no_escape(text: &str) -> bool {
    text.as_bytes().chunks(32 * 1024).all(|chunk| {
        chunk.iter().fold(0u8, |escape, &byte| {
            escape | u8::from(sse_text_needs_escape(byte))
        }) == 0
    })
}

fn sse_text_needs_escape(byte: u8) -> bool {
    (byte < b' ') | (byte == b'"') | (byte == b'\\')
}

fn encode_sse_snapshot(snapshot: &crate::app_server::events::SnapshotCapture) -> Bytes {
    #[derive(serde::Serialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum CaptureEvent<'a> {
        SessionSnapshot {
            snapshot: &'a crate::app_server::events::SnapshotCapture,
        },
    }

    encode_sse_output(&WireEvent::Event {
        event: &CaptureEvent::SessionSnapshot { snapshot },
    })
}

const SSE_OUTPUT_PREFIX: &[u8] = b"event: output\ndata: ";

pub(super) fn encode_sse_output(output: &impl serde::Serialize) -> Bytes {
    encode_sse_output_sized(output, None)
}

fn encode_sse_output_sized(output: &impl serde::Serialize, reserve: Option<usize>) -> Bytes {
    let mut frame = Vec::new();
    let tight = reserve.is_some_and(|size| frame.try_reserve_exact(size).is_ok());
    if !tight {
        frame.reserve_exact(128);
    }
    frame.extend_from_slice(SSE_OUTPUT_PREFIX);
    let encoded = serde_json::to_writer(&mut frame, output).map(|()| frame);
    finish_sse_frame(encoded, tight)
}

fn finish_sse_frame(encoded: serde_json::Result<Vec<u8>>, tight: bool) -> Bytes {
    let mut frame = encoded.unwrap_or_else(|error| {
        // An error can follow a large partial event. Do not retain its buffer
        // in the small error response.
        let mut frame = SSE_OUTPUT_PREFIX.to_vec();
        serde_json::to_writer(
            &mut frame,
            &serde_json::json!({
                "type": "response",
                "id": null,
                "ok": false,
                "output": null,
                "error": format!("{error:#}"),
            }),
        )
        .expect("fallback response serializes");
        frame
    });
    // A two-byte terminator should not double a nearly full large buffer.
    frame.reserve_exact(2);
    frame.extend_from_slice(b"\n\n");
    // Large snapshots can wait in a slow client's send buffer. Keep the
    // ordinary small-frame path and avoid trimming modest spare capacity,
    // but don't hand a nearly doubled allocation to the transport.
    if tight || frame.capacity() - frame.len() >= (frame.len() / 2).max(64 * 1024) {
        frame.shrink_to_fit();
    }
    Bytes::from(frame)
}

#[cfg(test)]
mod completion_frame_tests {
    use super::*;
    use crate::domain::{
        EventContext, EventEnvelope, new_message_id, new_session_id, new_thread_id,
    };

    #[test]
    fn dominant_completion_frame_has_exact_bytes_and_no_retained_headroom() {
        let completed = |text, reasoning| AppServerEvent::Runtime {
            envelope: Box::new(EventEnvelope::new(
                EventContext::new(new_session_id(), new_thread_id(), None),
                1,
                if reasoning {
                    Event::AssistantReasoningMessageCompleted {
                        message_id: new_message_id(),
                        text,
                    }
                } else {
                    Event::AssistantMessageCompleted {
                        message_id: new_message_id(),
                        phase: None,
                        text,
                    }
                },
            )),
        };
        for reasoning in [false, true] {
            let event = completed("é🦀 note".repeat(65_536), reasoning);
            assert!(completion_frame_capacity(&event).is_some());
            let ordinary = encode_sse_output(&WireEvent::Event { event: &event });
            let bounded = encode_sse_event(&event);
            assert_eq!(bounded, ordinary);
            let bounded = bounded.try_into_mut().unwrap();
            assert_eq!(bounded.capacity(), bounded.len());
        }
        for text in [
            "short completion".to_owned(),
            "a".repeat(512 * 1024 - 1),
            "\n\"🦀".repeat(65_536),
            format!("{}{}", "a".repeat(192 * 1024), "\n".repeat(64 * 1024)),
        ] {
            let event = completed(text, false);
            assert!(completion_frame_capacity(&event).is_none());
            assert_eq!(
                encode_sse_event(&event),
                encode_sse_output(&WireEvent::Event { event: &event })
            );
        }
    }
}
