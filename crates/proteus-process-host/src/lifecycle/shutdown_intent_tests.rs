use super::*;

#[test]
fn concurrent_shutdown_requests_keep_one_pending_intent() {
    let (commands, receiver) = LifecycleInner::command_channel();
    let pid = std::process::id();
    // This detached queue has no monitor or child. Deliberately defer
    // observation until all ordinary shutdown callers have notified it.
    let lifecycle = LifecycleInner {
        pid,
        commands,
        exit: Arc::new(ExitSignal::default()),
        commands_wake: Arc::new(MonitorWake::new(pid)),
    };
    thread::scope(|scope| {
        for _ in 0..8 {
            let lifecycle = &lifecycle;
            scope.spawn(move || {
                for _ in 0..32 {
                    lifecycle.request_termination();
                }
            });
        }
    });
    let pending = receiver.try_iter().count();
    eprintln!("queued shutdown requests: {pending} for 256 signals");
    assert_eq!(
        pending, 1,
        "idempotent shutdown intent was queued repeatedly"
    );
}

#[test]
fn last_owner_drop_still_queues_shutdown() {
    let (commands, receiver) = LifecycleInner::command_channel();
    let pid = std::process::id();
    let lifecycle = LifecycleInner {
        pid,
        commands,
        exit: Arc::new(ExitSignal::default()),
        commands_wake: Arc::new(MonitorWake::new(pid)),
    };
    drop(lifecycle);
    assert!(matches!(
        receiver.try_recv(),
        Ok(LifecycleCommand::Terminate)
    ));
    assert!(matches!(
        receiver.try_recv(),
        Err(mpsc::TryRecvError::Disconnected)
    ));
}
