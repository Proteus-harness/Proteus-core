use super::*;

#[test]
fn sse_output_wraps_protocol_output_as_json_data() {
    let bytes = encode_sse_output(&StdioOutput::Response {
        id: Some("req-1".to_owned()),
        ok: true,
        output: None,
        error: None,
    });
    let text = std::str::from_utf8(&bytes).expect("utf8");

    assert!(text.starts_with("event: output\ndata: "));
    assert!(text.contains(r#""type":"response""#));
    assert!(text.contains(r#""id":"req-1""#));
    assert!(text.ends_with("\n\n"));

    let event = AppServerEvent::Error {
        message: "строка\nс \"кавычками\"".to_owned(),
    };
    assert_eq!(
        super::super::sse::encode_sse_event(&event),
        encode_sse_output(&StdioOutput::Event {
            event: Box::new(event.clone()),
        }),
    );
}

#[tokio::test]
async fn live_sse_clients_hold_one_large_frame_per_publication() {
    let (state, server, _root) = test_state().await;
    let mut receivers = vec![
        super::super::sse::sse_response(state.clone(), server.clone())
            .await
            .into_body(),
        super::super::sse::sse_response(state, server.clone())
            .await
            .into_body(),
    ];
    async fn read_type(body: &mut crate::app_server::http::HttpBody, kind: &str) -> bytes::Bytes {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(frame) = body.frame().await {
                let bytes = frame.unwrap().into_data().unwrap();
                let Some(data) = bytes.strip_prefix(b"event: output\ndata: ") else {
                    continue;
                };
                let event: serde_json::Value = serde_json::from_slice(data).unwrap();
                if event["event"]["type"] == kind {
                    return bytes;
                }
            }
            panic!("missing {kind}");
        })
        .await
        .unwrap()
    }
    for body in &mut receivers {
        read_type(body, "session_snapshot").await;
    }
    let event = AppServerEvent::UserMessageSubmitted {
        text: "line\n🦀".repeat(12_000),
        images: vec![],
    };
    let expected = super::super::sse::encode_sse_event(&event);
    server.events.send(event).unwrap();
    let first = read_type(&mut receivers[0], "user_message_submitted").await;
    let second = read_type(&mut receivers[1], "user_message_submitted").await;
    assert_eq!(first, expected);
    assert_eq!(second, expected);
    assert_eq!(first.as_ptr(), second.as_ptr());
    drop(receivers);
    server.shutdown().await;
}

#[tokio::test]
async fn activity_subscribers_share_the_same_event_bytes() {
    let (state, server, _root) = test_state().await;
    let mut receivers: Vec<_> = (0..8)
        .map(|_| state.activity_source().subscribe())
        .collect();
    state.emit_session_activity_for_server(&server).await;
    let encodes = std::cell::Cell::new(0);
    let encode = |event: &AppServerEvent| {
        encodes.set(encodes.get() + 1);
        super::super::sse::encode_sse_event(event)
    };
    let frames: Vec<_> = receivers
        .iter_mut()
        .map(|receiver| receiver.try_recv().unwrap().sse_frame(encode))
        .collect();
    let expected = encode_sse_output(&StdioOutput::Event {
        event: Box::new(AppServerEvent::SessionActivityUpdated {
            session_dir: server.session_dir_path().unwrap(),
            activity: server.current_session_activity().await,
        }),
    });
    assert_eq!(encodes.get(), 1);
    for frame in &frames {
        assert_eq!(frame, &expected);
        assert_eq!(frame.as_ptr(), frames[0].as_ptr());
    }

    // Cache only this publication, not later events on the same channel.
    state.emit_session_activity_for_server(&server).await;
    let next = receivers[0].try_recv().unwrap().sse_frame(encode);
    assert_eq!(encodes.get(), 2);
    assert_eq!(next, expected);
    assert_ne!(next.as_ptr(), frames[0].as_ptr());
    server.shutdown().await;
}

#[tokio::test]
async fn activity_uses_the_registered_directory_for_equivalent_ordinary_paths() {
    let (state, server, root) = test_state().await;
    let session_dir = server.session_dir_path().unwrap();
    let mut receiver = state.activity_source().subscribe();
    let expected = encode_sse_output(&StdioOutput::Event {
        event: Box::new(AppServerEvent::SessionActivityUpdated {
            session_dir: session_dir.clone(),
            activity: server.current_session_activity().await,
        }),
    });
    for dir in [session_dir.clone(), session_dir.join(".")] {
        state.emit_session_activity_for_dir(&dir).await;
        let frame = receiver
            .try_recv()
            .unwrap()
            .sse_frame(super::super::sse::encode_sse_event);
        assert_eq!(frame, expected);
    }
    state
        .emit_session_activity_for_dir(&root.path().join("unknown"))
        .await;
    assert!(matches!(
        receiver.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));
    server.shutdown().await;
}

#[tokio::test]
async fn failed_sse_start_releases_owners_before_the_reader_polls_eof() {
    let root = tempfile::tempdir().unwrap();
    let mut config = crate::test_model::config();
    // A directory where an event-log file is expected produces a real I/O error.
    config.event_log.path = root.path().join("not-a-log-file");
    std::fs::create_dir(&config.event_log.path).unwrap();
    let config_path = root.path().join("config.toml");
    let server = AgentAppServer::launch(config, root.path().to_owned(), Some(&config_path))
        .await
        .unwrap();
    let state = HttpAppState::new(server.clone(), broadcast::channel(1).0, test_security()).await;
    let owner = Arc::downgrade(&server.inner);
    let session_dir = server.session_dir_path().unwrap();
    let mut body = super::super::sse::sse_response(state.clone(), server)
        .await
        .into_body();
    let greeting = body.frame().await.unwrap().unwrap().into_data().unwrap();
    assert_eq!(greeting.as_ref(), b": connected\n\n");
    let error = body.frame().await.unwrap().unwrap().into_data().unwrap();
    let payload = error.strip_prefix(b"event: output\ndata: ").unwrap();
    assert!(matches!(
        serde_json::from_slice::<StdioOutput>(payload).unwrap(),
        StdioOutput::Response { ok: false, error: Some(reason), .. }
            if reason.contains("failed to open event log")
    ));
    drop(state.remove_session_server(&session_dir).await.unwrap());
    tokio::time::timeout(Duration::from_secs(5), async {
        while owner.strong_count() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("unpolled terminal error must not own the retired session");
    assert!(body.frame().await.is_none());
}

#[tokio::test]
async fn parked_sse_body_does_not_retain_shutdown_session() {
    fn event(data: &Bytes) -> Option<Box<AppServerEvent>> {
        let payload = data.strip_prefix(b"event: output\ndata: ")?;
        match serde_json::from_slice::<StdioOutput>(payload).unwrap() {
            StdioOutput::Event { event } => Some(event),
            StdioOutput::Response { error, .. } => panic!("unexpected SSE response: {error:?}"),
        }
    }

    let (state, server, _root) = test_state().await;
    let opened = execute_new_session(&state, None, None, None).await;
    let StdioOutput::Response {
        ok: true,
        output: Some(opened),
        ..
    } = opened
    else {
        panic!("second chat failed to open: {opened:?}");
    };
    let opened: proteus_contracts::app_protocol::http::SessionOpened =
        serde_json::from_value(opened).unwrap();
    let other = state
        .server_for_session_dir(&opened.session_dir)
        .await
        .unwrap();
    let other_owner = Arc::downgrade(&other.inner);
    let owner = Arc::downgrade(&server.inner);
    let session_dir = server.session_dir_path().unwrap();
    let request = authed_get_request(&session_uri("/events", &server));
    let response = route_request(state.clone(), request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    let connected = body.frame().await.unwrap().unwrap().into_data().unwrap();
    assert_eq!(connected.as_ref(), b": connected\n\n");
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(frame) = body.frame().await {
            let data = frame.unwrap().into_data().unwrap();
            if event(&data)
                .is_some_and(|event| matches!(*event, AppServerEvent::SessionSnapshot { .. }))
            {
                return;
            }
        }
        panic!("missing initial session snapshot");
    })
    .await
    .expect("initial SSE handshake completes");

    // The reader is parked after bootstrap. Both chats close but it has not yet
    // requested even the terminal frame of its own chat.
    server.shutdown().await;
    other.shutdown().await;
    drop(server);
    drop(other);
    drop(state.remove_session_server(&session_dir).await.unwrap());
    let registry = Arc::downgrade(&state.session_servers);
    drop(state);
    tokio::time::timeout(Duration::from_secs(1), async {
        while registry.strong_count() != 0
            || owner.strong_count() != 0
            || other_owner.strong_count() != 0
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect(
        "the parked SSE body must release the registry and the other chat before reading Shutdown",
    );

    let shutdown_frames = tokio::time::timeout(Duration::from_secs(5), async {
        let mut shutdown_frames = 0;
        while let Some(frame) = body.frame().await {
            let data = frame.unwrap().into_data().unwrap();
            if event(&data).is_some_and(|event| matches!(*event, AppServerEvent::Shutdown)) {
                shutdown_frames += 1;
            }
        }
        shutdown_frames
    })
    .await
    .expect("SSE reaches EOF after shutdown");
    assert_eq!(
        shutdown_frames, 1,
        "retired stream must deliver one Shutdown"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn stored_summary_updates_notify_the_http_stream() {
    use crate::{
        core::{SessionStore, list_workspace_session_summaries},
        domain::{new_session_id, new_thread_id},
        model_standard::{CanonicalMessage, MessageRole},
    };
    let (state, server, root) = test_state().await;
    let store = SessionStore::new(
        crate::test_support::storage(std::path::Path::new(".")),
        root.path(),
        root.path(),
        new_session_id(),
    )
    .unwrap();
    store
        .append_history(
            new_thread_id(),
            None,
            &[CanonicalMessage::text(MessageRole::User, "saved summary")],
        )
        .await
        .unwrap();
    assert_eq!(
        list_workspace_session_summaries(
            crate::test_support::storage(std::path::Path::new(".")),
            root.path(),
            root.path()
        )
        .unwrap()[0]
            .message_count,
        1
    );
    store
        .append_history(
            new_thread_id(),
            None,
            &[CanonicalMessage::text(
                MessageRole::Assistant,
                "external update",
            )],
        )
        .await
        .unwrap();
    let mut response = super::super::sse::sse_response(state, server.clone()).await;
    response.body_mut().frame().await.unwrap().unwrap();
    assert_eq!(
        list_workspace_session_summaries(
            crate::test_support::storage(std::path::Path::new(".")),
            root.path(),
            root.path()
        )
        .unwrap()[0]
            .message_count,
        2
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let frame = response.body_mut().frame().await.unwrap().unwrap();
            let Ok(data) = frame.into_data() else { continue };
            let text = std::str::from_utf8(&data).unwrap();
            let Some(data) = text.lines().find_map(|line| line.strip_prefix("data: ")) else { continue };
            if matches!(serde_json::from_str::<StdioOutput>(data).unwrap(), StdioOutput::Event { event }
                if matches!(*event, AppServerEvent::SessionCatalogUpdated))
                && list_workspace_session_summaries(crate::test_support::storage(std::path::Path::new(".")), root.path(), root.path()).unwrap()[0].message_count == 2 {
                break;
            }
        }
    }).await.expect("background catalog refresh reaches the HTTP client");
    drop(response);
    // A connection established after the refresh must reconcile a list read
    // before subscribing, without waiting for another refresh.
    let (shutdown, _) = broadcast::channel(1);
    let state = HttpAppState::new(server.clone(), shutdown, test_security()).await;
    let mut reconnected = super::super::sse::sse_response(state, server.clone()).await;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let frame = reconnected.body_mut().frame().await.unwrap().unwrap();
            let Ok(data) = frame.into_data() else {
                continue;
            };
            if std::str::from_utf8(&data)
                .unwrap()
                .contains("session_catalog_updated")
            {
                break;
            }
        }
    })
    .await
    .expect("completed refresh remains visible to a new connection");
    server.shutdown().await;
}
