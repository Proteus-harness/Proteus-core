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
use crate::app_server::{AppServerEvent, WireEvent, command_response};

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
    encode_sse_output(&WireEvent::Event { event })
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

pub(super) fn encode_sse_output(output: &impl serde::Serialize) -> Bytes {
    const PREFIX: &[u8] = b"event: output\ndata: ";
    let mut frame = Vec::with_capacity(128);
    frame.extend_from_slice(PREFIX);
    if let Err(error) = serde_json::to_writer(&mut frame, output) {
        // An error can follow a large partial event. Do not retain its buffer
        // in the small error response.
        frame = PREFIX.to_vec();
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
    }
    // A two-byte terminator should not double a nearly full large buffer.
    frame.reserve_exact(2);
    frame.extend_from_slice(b"\n\n");
    // Large snapshots can wait in a slow client's send buffer. Keep the
    // ordinary small-frame path and avoid trimming modest spare capacity,
    // but don't hand a nearly doubled allocation to the transport.
    if frame.capacity() - frame.len() >= (frame.len() / 2).max(64 * 1024) {
        frame.shrink_to_fit();
    }
    Bytes::from(frame)
}
