use super::*;
use proteus_contracts::app_protocol::AppRunStatus;
use std::{future::Future, task::Poll};

#[tokio::test]
async fn http_shutdown_cancels_all_live_chats_before_waiting_for_any() {
    let (state, first, _config_dir) = test_state().await;
    first.start_session().await.unwrap();
    let opened = execute_new_session(&state, None, None, None).await;
    let StdioOutput::Response {
        ok: true,
        output: Some(opened),
        ..
    } = opened
    else {
        panic!("new chat failed: {opened:?}");
    };
    let opened: proteus_contracts::app_protocol::http::SessionOpened =
        serde_json::from_value(opened).unwrap();
    let second = state
        .server_for_session_dir(&opened.session_dir)
        .await
        .unwrap();
    assert_ne!(first.session_id(), second.session_id());

    let first_cancel = CancellationToken::new();
    let second_cancel = CancellationToken::new();
    let (first_done, first_settlement) = tokio::sync::watch::channel(false);
    let (second_done, second_settlement) = tokio::sync::watch::channel(false);
    first
        .register_test_run_until("first", first_cancel.clone(), first_settlement)
        .await;
    second
        .register_test_run_until("second", second_cancel.clone(), second_settlement)
        .await;
    let mut first_events = first.subscribe();
    let mut stop = state.shutdown.subscribe();

    let route_state = state.clone();
    let shutdown = tokio::spawn(async move {
        route_request(route_state, authed_json_request("/shutdown", json!({})))
            .await
            .unwrap()
    });
    tokio::time::timeout(Duration::from_secs(1), async {
        tokio::join!(first_cancel.cancelled(), second_cancel.cancelled());
    })
    .await
    .expect("a held session settlement must not delay canceling the other chat");

    for server in [&first, &second] {
        let rejected = server
            .dispatch_user_message(
                None,
                "must not start during shutdown".to_owned(),
                Default::default(),
                CancellationToken::new(),
            )
            .await;
        assert!(matches!(rejected, Err(error) if error.to_string().contains("shutting down")));
    }
    assert!(!shutdown.is_finished());

    first_done.send_replace(true);
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if matches!(first_events.recv().await.unwrap(), AppServerEvent::Shutdown) {
                break;
            }
        }
    })
    .await
    .expect("the first chat can finish independently");
    assert!(
        !shutdown.is_finished(),
        "the HTTP response must await both chats"
    );
    assert!(matches!(
        stop.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));

    second_done.send_replace(true);
    let response = tokio::time::timeout(Duration::from_secs(1), shutdown)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(matches!(
        response_output(response).await,
        StdioOutput::Response { ok: true, .. }
    ));
    stop.try_recv()
        .expect("service shutdown is published after both chats");
}

#[tokio::test]
async fn http_shutdown_rejects_new_chat_while_a_registered_chat_settles() {
    let (state, server, _config_dir) = test_state().await;
    server.start_session().await.unwrap();
    let cancel = CancellationToken::new();
    let (done, settlement) = tokio::sync::watch::channel(false);
    server
        .register_test_run_until("held", cancel.clone(), settlement)
        .await;
    let mut stop = state.shutdown.subscribe();
    let route_state = state.clone();
    let shutdown = tokio::spawn(async move {
        route_request(route_state, authed_json_request("/shutdown", json!({})))
            .await
            .unwrap()
    });
    tokio::time::timeout(Duration::from_secs(1), cancel.cancelled())
        .await
        .unwrap();
    let response = route_request(
        state.clone(),
        authed_json_request("/new-session", json!({})),
    )
    .await
    .unwrap();
    let born = response_output(response).await;
    let refused = matches!(&born, StdioOutput::Response {ok: false, error: Some(error), ..}
                           if error.contains("shutting down"));
    let registered = state.all_servers().await.len();
    assert!(!shutdown.is_finished());
    shutdown.abort();
    assert!(matches!(shutdown.await, Err(error) if error.is_cancelled()));
    assert!(matches!(
        stop.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));
    done.send_replace(true);
    let completed = matches!(
        tokio::time::timeout(Duration::from_secs(1), stop.recv()).await,
        Ok(Ok(()))
    );
    assert_eq!(
        (refused, registered, completed),
        (true, 1, true),
        "no new chat may register after shutdown starts, and the admitted shutdown must outlive its HTTP waiter: {born:?}"
    );
}

#[tokio::test]
async fn deleting_session_survives_waiter_cancel_without_blocking_other_sessions() {
    let (state, server, _config_dir) = test_state().await;
    server.start_session().await.expect("start A");
    let session_a = server.session_dir_path().expect("session A");
    let cancellation = CancellationToken::new();
    let (settled, settlement) = tokio::sync::watch::channel(false);
    server
        .register_test_run_until("held-settlement", cancellation.clone(), settlement)
        .await;

    let deleting = {
        let state = state.clone();
        let session_a = session_a.clone();
        tokio::spawn(async move { execute_delete_session(&state, None, session_a).await })
    };
    tokio::time::timeout(Duration::from_secs(5), cancellation.cancelled())
        .await
        .expect("delete reached settlement");
    assert!(!deleting.is_finished(), "delete must await its own run");
    // Disconnecting the requester does not cancel the admitted deletion. Its
    // owner must keep both the closing runtime and path gate until completion.
    deleting.abort();
    assert!(
        deleting
            .await
            .expect_err("request waiter aborted")
            .is_cancelled()
    );

    // The journal spelling and directory spelling must share one gate, even
    // while this unsaved session has no physical directory yet.
    let mut resuming = Box::pin(execute_resume(
        &state,
        None,
        session_a.join("journal.jsonl"),
    ));
    assert!(
        std::future::poll_fn(|cx| Poll::Ready(resuming.as_mut().poll(cx)))
            .await
            .is_pending(),
        "resume cannot return the retiring generation"
    );

    let unrelated = async {
        let opened = execute_new_session(&state, None, None, None).await;
        let StdioOutput::Response {
            ok: true,
            output: Some(opened),
            ..
        } = opened
        else {
            panic!("new B failed: {opened:?}");
        };
        let session_b: proteus_contracts::app_protocol::http::SessionOpened =
            serde_json::from_value(opened).expect("opened B");
        assert_ne!(session_b.session_dir, session_a);
        assert!(matches!(
            execute_resume(&state, None, session_b.session_dir.clone()).await,
            StdioOutput::Response { ok: true, .. }
        ));
        assert!(matches!(
            execute_delete_session(&state, None, session_b.session_dir.clone()).await,
            StdioOutput::Response { ok: true, .. }
        ));
        assert!(
            state
                .server_for_session_dir(&session_b.session_dir)
                .await
                .is_none()
        );
    };
    tokio::time::timeout(Duration::from_secs(5), unrelated)
        .await
        .expect("other lifecycle operations must not wait for A");
    assert!(state.server_for_session_dir(&session_a).await.is_some());

    settled.send_replace(true);
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(5), resuming)
            .await
            .expect("resume waits for owned deletion to complete"),
        StdioOutput::Response { ok: false, .. }
    ));
    assert!(state.server_for_session_dir(&session_a).await.is_none());
    assert!(
        !session_a.exists(),
        "resume must not recreate deleted storage"
    );
}

#[tokio::test]
async fn delete_waits_for_settlement_and_closes_admission_on_existing_handles() {
    let (state, server, _config_dir) = dogfood_loop_state().await;
    let mut events = server.subscribe();
    let output = execute_send_async(
        &state,
        Some("delete-run".into()),
        "apply_patch".into(),
        Default::default(),
        server.session_dir_path().unwrap(),
    )
    .await;
    assert!(matches!(output, StdioOutput::Response { ok: true, .. }));
    wait_for_approval_request(&mut events).await;
    let before_mode = server.permission_mode().await;
    let rejected = execute_send_async(
        &state,
        Some("queued-options".into()),
        "planning must not become steering".into(),
        crate::domain::RunOptions {
            intent: Some("planning.start".into()),
            permission_mode: Some(PermissionMode::Plan),
        },
        server.session_dir_path().unwrap(),
    )
    .await;
    assert!(matches!(rejected, StdioOutput::Response { ok: false, .. }));
    assert!(
        server
            .pending_requests()
            .await
            .queued_user_messages
            .is_empty()
    );
    assert_eq!(server.permission_mode().await, before_mode);

    server
        .clear_history()
        .await
        .expect_err("cannot clear an active run");
    let session_dir = server.session_dir_path().unwrap();
    let response = tokio::time::timeout(
        Duration::from_secs(5),
        route_request(
            state.clone(),
            authed_json_request("/delete-session", json!({"session_dir":session_dir})),
        ),
    )
    .await
    .expect("delete settles")
    .unwrap();
    assert!(matches!(
        response_output(response).await,
        StdioOutput::Response { ok: true, .. }
    ));
    assert!(server.running_run_ids().await.is_empty());
    let terminal = loop {
        if let AppServerEvent::ExecutionUpdated { execution } =
            events.try_recv().expect("terminal published before delete")
        {
            if let Some(last) = execution.last {
                break last;
            }
        }
    };
    assert_eq!(terminal.status, AppRunStatus::Canceled);
    assert!(
        !session_dir.exists(),
        "all settlement writes completed before storage deletion"
    );
    assert!(state.server_for_session_dir(&session_dir).await.is_none());
    assert!(
        server
            .dispatch_user_message(
                Some("late".into()),
                "must not run".to_owned(),
                Default::default(),
                CancellationToken::new()
            )
            .await
            .is_err()
    );
    assert!(
        !session_dir.exists(),
        "a cached handle cannot recreate deleted storage"
    );
}
