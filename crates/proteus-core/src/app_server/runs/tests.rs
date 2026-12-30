use super::*;
use std::time::Duration;

mod preparation;

async fn bounded<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), future)
        .await
        .expect("operation must stay responsive")
}

fn finalization_config() -> crate::core::AppConfig {
    let mut config = crate::core::AppConfig::default();
    crate::test_support::storage_config(&mut config);
    config.active_provider = None;
    config.providers.clear();
    config.modules.workflow = Some("finalization_probe".into());
    config.components.insert("finalization".into(), serde_json::from_value(serde_json::json!({
        "command":"python3", "args":[std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/finalization_workflow.py")],
        "exports":{"workflow":{"finalization_probe":{}}}
    })).unwrap());
    config
}

#[tokio::test]
async fn finalization_defers_send_without_blocking_completion_or_cancel() {
    for (previous, cancelled, successful) in [
        ("previous", false, true),
        ("fail", false, false),
        ("previous", true, false),
    ] {
        let root = tempfile::tempdir().unwrap();
        let server = crate::app_server::AgentAppServer::launch(
            finalization_config(),
            root.path().into(),
            None,
        )
        .await
        .unwrap();
        let reserved = match server
            .reserve_user_message(previous.to_owned(), Default::default())
            .await
            .unwrap()
        {
            UserMessageReservation::Start(reserved) => reserved,
            _ => panic!("first message must start"),
        };
        let cancellation = CancellationToken::new();
        if cancelled {
            cancellation.cancel();
        }
        let completion = server
            .runtime
            .run_reserved_completion(reserved, cancellation.clone(), true)
            .await
            .unwrap();
        assert_eq!(completion.output().is_some(), successful);
        server.register_test_run("previous", cancellation).await;
        let mut events = server.subscribe();
        let next_server = server.clone();
        let next = tokio::spawn(async move {
            next_server
                .dispatch_user_message(
                    Some("next".into()),
                    "next".to_owned(),
                    Default::default(),
                    CancellationToken::new(),
                )
                .await
        });
        bounded(server.runtime.wait_deferred_admission_for_test()).await;
        // The previous completion owns the gate. Cancel still gets the registry;
        // the former `runs -> gate` inversion made this request wait forever.
        bounded(server.cancel_run("previous")).await.unwrap();
        {
            let mut runs = bounded(server.runs.lock()).await;
            assert_eq!(runs.active.as_ref().unwrap().info.run_id, "previous");
            let result = server.publish_turn_completion(Ok(completion), true);
            assert_eq!(result.is_ok(), successful);
            runs.active = None;
            runs.publish(&server);
        }
        let SendDispatch::Started(result) = bounded(next).await.unwrap().unwrap() else {
            panic!("send after finalization must start a new run")
        };
        bounded(result).await.unwrap().unwrap();
        let mut terminal_before_echo = false;
        let mut seen_echo = false;
        while let Ok(event) = events.try_recv() {
            match event {
                AppServerEvent::TurnOutput { .. } | AppServerEvent::Error { .. } => {
                    terminal_before_echo = true
                }
                AppServerEvent::UserMessageSubmitted { text, .. } if text == "next" => {
                    assert!(
                        terminal_before_echo,
                        "new admission overtook previous terminal output"
                    );
                    seen_echo = true;
                    break;
                }
                _ => {}
            }
        }
        assert!(seen_echo, "second message must publish its admission");
        server.shutdown().await;
    }
}

#[tokio::test]
async fn shutdown_closes_admission_while_send_waits_for_finalization() {
    let root = tempfile::tempdir().unwrap();
    let server =
        crate::app_server::AgentAppServer::launch(finalization_config(), root.path().into(), None)
            .await
            .unwrap();
    let reserved = match server
        .reserve_user_message("previous".to_owned(), Default::default())
        .await
        .unwrap()
    {
        UserMessageReservation::Start(reserved) => reserved,
        _ => panic!("first message must start"),
    };
    let completion = server
        .runtime
        .run_reserved_completion(reserved, CancellationToken::new(), true)
        .await
        .unwrap();
    let (settled_tx, settled) = watch::channel(false);
    server
        .register_test_run_until("previous", CancellationToken::new(), settled)
        .await;
    let next_server = server.clone();
    let next = tokio::spawn(async move {
        next_server
            .dispatch_user_message(
                Some("late".into()),
                "late".to_owned(),
                Default::default(),
                CancellationToken::new(),
            )
            .await
    });
    bounded(server.runtime.wait_deferred_admission_for_test()).await;
    let close_server = server.clone();
    let close = tokio::spawn(async move { close_server.close_runs().await });
    // Wait on the cancellation notification, not a timing sleep, before allowing
    // the already completed turn to publish its final state.
    let cancellation = {
        let runs = bounded(server.runs.lock()).await;
        runs.active.as_ref().unwrap().cancellation.clone()
    };
    bounded(cancellation.cancelled()).await;
    {
        let mut runs = bounded(server.runs.lock()).await;
        server
            .publish_turn_completion(Ok(completion), true)
            .unwrap();
        runs.active = None;
        runs.publish(&server);
    }
    settled_tx.send_replace(true);
    bounded(close).await.unwrap();
    assert!(
        matches!(bounded(next).await.unwrap(), Err(error) if error.to_string().contains("shutting down"))
    );
    server.shutdown().await;
}

#[tokio::test]
async fn rotation_waits_for_post_response_maintenance_without_rejecting_an_idle_peer() {
    let root = tempfile::tempdir().unwrap();
    let server = crate::app_server::AgentAppServer::launch(
        finalization_config(),
        root.path().into(),
        Some(&root.path().join("config.toml")),
    )
    .await
    .unwrap();
    let admission = server.message_admission.lock().await;
    let rotation = server.close_idle_runs();
    tokio::pin!(rotation);
    assert!(futures_util::poll!(&mut rotation).is_pending());
    drop(admission);
    bounded(rotation).await.unwrap();
    assert!(server.runs.lock().await.closed);
    server.shutdown().await;
}

#[tokio::test]
async fn rotation_reserves_only_idle_registry_and_closes_future_admission() {
    let root = tempfile::tempdir().unwrap();
    let server = crate::app_server::AgentAppServer::launch(
        finalization_config(),
        root.path().into(),
        Some(&root.path().join("config.toml")),
    )
    .await
    .unwrap();
    server
        .register_test_run("active", CancellationToken::new())
        .await;
    assert!(server.close_idle_runs().await.is_err());
    {
        let mut runs = server.runs.lock().await;
        assert!(
            !runs.closed,
            "rejected rotation must not alter active session"
        );
        runs.active.as_mut().unwrap().is_command = true;
    }
    assert!(matches!(
        server.dispatch_user_message(
            Some("queued".into()),
            "queued",
            Default::default(),
            CancellationToken::new(),
        ).await,
        Err(error) if error.to_string().contains("active command")
    ));
    assert!(server.close_idle_runs().await.is_err());
    server.runs.lock().await.active = None;
    server.close_idle_runs().await.unwrap();
    assert!(
        server
            .send_user_message("late admission".into())
            .await
            .is_err()
    );
    assert!(server.close_idle_runs().await.is_err());
    server.shutdown().await;
}

#[tokio::test]
async fn worker_reclamation_ignores_a_deadline_from_an_earlier_idle_period() {
    let root = tempfile::tempdir().unwrap();
    let mut config = finalization_config();
    let workflow = config.components.get_mut("finalization").unwrap();
    let mut descriptor = serde_json::to_value(&workflow).unwrap();
    descriptor["release_when_idle"] = true.into();
    *workflow = serde_json::from_value(descriptor).unwrap();
    let server = crate::app_server::AgentAppServer::launch(config, root.path().into(), None)
        .await
        .unwrap();

    let mut idle = server.watch_worker_idle().await;
    let expired = idle.borrow_and_update().unwrap();
    server.local_config_summary().await;
    assert!(!idle.has_changed().unwrap());
    server.config_summary().await;
    assert!(idle.has_changed().unwrap());
    let after_discovery = idle.borrow_and_update().unwrap();
    assert!(after_discovery >= expired);
    server
        .register_test_run("active", CancellationToken::new())
        .await;
    assert!(idle.borrow_and_update().is_none());
    server.rearm_idle_worker_retirement().await;
    assert!(!idle.has_changed().unwrap());
    assert_eq!(
        server
            .release_idle_component_workers_since(Some(expired))
            .await
            .unwrap(),
        (0, None)
    );
    {
        let mut runs = server.runs.lock().await;
        runs.active = None;
        runs.publish_worker_idle();
    }
    let settled = idle.borrow_and_update().unwrap();
    assert!(settled > expired);
    assert_eq!(
        server
            .release_idle_component_workers_since(Some(expired))
            .await
            .unwrap(),
        (0, None),
        "a quick run must still restart the idle interval"
    );
    assert_eq!(
        server
            .release_idle_component_workers_since(Some(settled))
            .await
            .unwrap(),
        (1, None)
    );
    server.close_idle_runs().await.unwrap();
    assert!(idle.borrow_and_update().is_none());
    assert_eq!(
        server
            .release_idle_component_workers_since(Some(settled))
            .await
            .unwrap(),
        (0, None)
    );
    server.shutdown().await;
}

fn idle_model_config(marker: &std::path::Path) -> serde_json::Value {
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/process_model.py");
    serde_json::json!({
        "active_provider": "chosen",
        "providers": {"chosen":{"provider":"fixture","model":"test","stream":true}},
        "components": {"model-worker": {
            "command":"python3","args":["-B", fixture], "http_model_idle_ms":300_000,
            "exports":{"model":{"fixture":{}}}
        }},
        "module_config": {"model":{"fixture":{
            "pid_marker":marker,
            "descriptor":{"adapter_id":"fixture",
                "capabilities":crate::model_standard::ModelCapabilities::basic_text_and_tools(),
                "hosted_tools":[],"session_options":[]}
        }}}
    })
}

#[tokio::test]
async fn http_model_idle_keeps_warm_runs_but_retires_read_only_sessions_and_restarts() {
    let root = tempfile::tempdir().unwrap();
    let marker = root.path().join("model-pids");
    let config = serde_json::from_value(idle_model_config(&marker)).unwrap();
    let server = crate::app_server::AgentAppServer::launch(config, root.path().into(), None)
        .await
        .unwrap();
    let starts = || std::fs::read_to_string(&marker).unwrap().lines().count();
    let mut idle = server.watch_worker_idle().await;

    // A child peer keeps this process between replies. HTTP can release a
    // newly opened model at the first deadline, even after a metadata read.
    assert_eq!(server.release_idle_component_workers().await.unwrap(), 0);
    assert!(server.model_quota().await.unwrap().is_none());
    assert_eq!(starts(), 1);
    let cold = idle.borrow_and_update().unwrap();
    assert_eq!(
        server
            .release_idle_component_workers_since(Some(cold))
            .await
            .unwrap(),
        (1, None)
    );
    assert!(server.model_quota().await.unwrap().is_none());
    assert_eq!(starts(), 2);
    assert!(idle.has_changed().unwrap());

    // Simulate the watcher without sleeping for the model retention window.
    server
        .register_test_run("turn", CancellationToken::new())
        .await;
    let timeout = Duration::from_secs(300);
    let finished = Instant::now();
    let expired = finished - timeout;
    {
        let mut runs = server.runs.lock().await;
        let mut last = runs.active.take().unwrap().info;
        last.status = AppRunStatus::Success;
        runs.last = Some((last, finished));
        runs.publish_worker_idle();
    }
    let settled = idle.borrow_and_update().unwrap();
    assert_eq!(
        server
            .release_idle_component_workers_since(Some(settled))
            .await
            .unwrap(),
        (0, Some(finished + timeout))
    );
    assert_eq!(
        server
            .release_idle_component_workers_since(Some(expired))
            .await
            .unwrap(),
        (0, None)
    );
    assert!(server.model_quota().await.unwrap().is_none());
    assert_eq!(starts(), 2);
    let after_poll = idle.borrow_and_update().unwrap();
    assert_eq!(
        server
            .release_idle_component_workers_since(Some(after_poll))
            .await
            .unwrap(),
        (0, Some(finished + timeout)),
        "metadata must not extend the continuation"
    );
    server.runs.lock().await.last.as_mut().unwrap().1 = expired;
    assert_eq!(
        server
            .release_idle_component_workers_since(Some(after_poll))
            .await
            .unwrap(),
        (1, None)
    );
    assert!(server.model_quota().await.unwrap().is_none());
    assert_eq!(starts(), 3);
    server.shutdown().await;
}

#[tokio::test]
async fn http_model_warm_limit_is_per_route_and_rechecks_admission_before_retiring() {
    use crate::core::model_residency::WarmModels;

    let root = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let marker = root.path().join("model-pids");
    let starts = || std::fs::read_to_string(&marker).unwrap().lines().count();
    let launch = async |cwd: &std::path::Path, endpoint: &str| {
        let mut config = idle_model_config(&marker);
        config["components"]["model-worker"]["http_model_warm_limit"] = 1.into();
        config["module_config"]["model"]["fixture"]["endpoint"] = endpoint.into();
        crate::app_server::AgentAppServer::launch(
            serde_json::from_value(config).unwrap(),
            cwd.to_owned(),
            None,
        )
        .await
        .unwrap()
    };
    let settle = async |server: &AppServerHandle, finished: Instant| {
        server
            .register_test_run("first", CancellationToken::new())
            .await;
        let mut runs = server.runs.lock().await;
        let mut last = runs.active.take().unwrap().info;
        last.status = AppRunStatus::Success;
        runs.last = Some((last, finished));
        runs.publish_worker_idle();
        drop(runs);
        server
            .watch_worker_idle()
            .await
            .borrow_and_update()
            .unwrap()
    };
    let current = launch(root.path(), "a").await;
    let newer = launch(root.path(), "a").await;
    let alternate = launch(root.path(), "b").await;
    let elsewhere = launch(other.path(), "a").await;
    assert_eq!(starts(), 4, "requests still have independent processes");
    let pool = WarmModels::default();
    let mut old_watch = pool.watch();
    let mut new_watch = pool.watch();
    let now = Instant::now();
    let earlier = now - Duration::from_secs(2);
    let expiry = |time| (0, Some(time + Duration::from_secs(300)));
    let first = settle(&current, earlier).await;
    assert_eq!(
        current
            .retire_workers(Some(first), Some(&mut old_watch))
            .await
            .unwrap(),
        expiry(earlier)
    );
    let second = settle(&newer, now).await;
    assert_eq!(
        newer
            .retire_workers(Some(second), Some(&mut new_watch))
            .await
            .unwrap(),
        expiry(now)
    );
    bounded(old_watch.wait_until(now + Duration::from_secs(300))).await;
    old_watch.clear();
    for independent in [&alternate, &elsewhere] {
        let since = settle(independent, earlier).await;
        assert_eq!(
            independent
                .retire_workers(Some(since), Some(&mut pool.watch()))
                .await
                .unwrap(),
            expiry(earlier)
        );
    }
    // A stale wakeup cannot undo an intervening metadata read or new admission.
    let mut idle = current.watch_worker_idle().await;
    current.rearm_idle_worker_retirement().await;
    assert_eq!(
        current
            .retire_workers(Some(first), Some(&mut old_watch))
            .await
            .unwrap(),
        (0, None)
    );
    let updated = idle.borrow_and_update().unwrap();
    assert_eq!(
        current
            .retire_workers(Some(updated), Some(&mut old_watch))
            .await
            .unwrap(),
        (1, None)
    );
    assert!(newer.model_quota().await.unwrap().is_none());
    assert_eq!(starts(), 4, "the winner's process must survive");
    assert!(current.model_quota().await.unwrap().is_none());
    assert_eq!(starts(), 5, "only the displaced worker restarts");
    assert_eq!(
        current.release_idle_component_workers().await.unwrap(),
        0,
        "stdio peers keep their worker"
    );
    let since = idle.borrow_and_update().unwrap();
    current
        .register_test_run("running", CancellationToken::new())
        .await;
    assert_eq!(
        current
            .retire_workers(Some(since), Some(&mut old_watch))
            .await
            .unwrap(),
        (0, None)
    );
    current.runs.lock().await.active = None;
    for server in [current, newer, alternate, elsewhere] {
        server.shutdown().await;
    }
}

#[tokio::test]
async fn profile_stop_releases_post_turn_display_wait_before_newer_run_settles() {
    let root = tempfile::tempdir().unwrap();
    // A fresh runtime without a config path is memory-only and skips display repair.
    let server = crate::app_server::AgentAppServer::launch(
        finalization_config(),
        root.path().into(),
        Some(&root.path().join("config.toml")),
    )
    .await
    .unwrap();
    assert!(server.runtime.session_store().is_some());
    assert!(server.display_refresh.is_none());
    let ticket = server.events.completed_history_identity().unwrap();
    let (settled_tx, settled) = watch::channel(false);
    server
        .register_test_run_until("newer", CancellationToken::new(), settled)
        .await;
    let mut cleanup = std::pin::pin!(crate::app_server::read_model::refresh_after_turn(
        &server,
        ticket,
        None,
        CancellationToken::new(),
    ));
    // Enter the watch first; canceling earlier would exercise startup's
    // already-cancelable wait instead of the newer-run barrier.
    std::future::poll_fn(|context| {
        assert!(cleanup.as_mut().poll(context).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    server.profile_stop.cancel();
    std::future::poll_fn(|context| {
        assert!(cleanup.as_mut().poll(context).is_ready());
        std::task::Poll::Ready(())
    })
    .await;
    assert!(!*settled_tx.borrow());
    settled_tx.send_replace(true);
    server.shutdown().await;
}
