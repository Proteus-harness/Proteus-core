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
async fn activity_subscribers_share_the_same_event_bytes() {
    let (state, server, _root) = test_state().await;
    let mut first = state.subscribe_activity();
    let mut second = state.subscribe_activity();
    state.emit_session_activity_for_server(&server).await;
    let first = first.try_recv().unwrap();
    let second = second.try_recv().unwrap();
    assert!(std::sync::Arc::ptr_eq(&first, &second));
    assert!(
        matches!(&*first, AppServerEvent::SessionActivityUpdated { session_dir, .. }
        if Some(session_dir) == server.session_dir_path().as_ref())
    );
    assert_eq!(
        super::super::sse::encode_sse_event(&first),
        encode_sse_output(&StdioOutput::Event {
            event: Box::new((*second).clone()),
        }),
    );
    server.shutdown().await;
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
