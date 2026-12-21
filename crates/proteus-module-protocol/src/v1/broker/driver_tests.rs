//! The reactor must not lose an admission or an old-generation control when
//! shutting down its thread. No subprocess is needed for parked metadata.
use super::*;

fn parked_broker() -> ComponentBroker {
    let wake = ProcessWake::default();
    let (root_tx, root) = signal::channel(4, &wake);
    let (control_tx, control) = signal::channel(4, &wake);
    let stopped = Arc::new(AtomicBool::new(false));
    let options = ComponentBrokerOptions::default();
    let binding = super::drop_tests::binding();
    let mut state = LoopState::new(
        ProcessSpec::new("must-not-start"),
        binding.clone(),
        options,
        control_tx.clone(),
        wake,
    );
    state.retired_manifest = Some(proteus_contracts::contracts::ProcessComponentManifest {
        protocol_version: "proteus.component/v1".into(),
        component_id: binding.component_id().into(),
        exports: Vec::new(),
        metadata: Default::default(),
    });
    state.generation = 42;
    let thread = Slot::start(driver::Driver {
        state,
        root,
        control,
        stopped: stopped.clone(),
    })
    .unwrap();
    ComponentBroker {
        inner: Arc::new(BrokerInner {
            root_tx,
            control_tx,
            binding,
            options,
            stopped,
            thread,
        }),
    }
}

fn wait_for_park(broker: &ComponentBroker) {
    let deadline = Instant::now() + Duration::from_secs(4);
    while !broker.inner.thread.lock().unwrap().is_parked() {
        assert!(
            Instant::now() < deadline,
            "broker did not release its thread"
        );
        thread::sleep(Duration::from_millis(1));
    }
}

#[tokio::test]
async fn both_lanes_resume_retired_driver_without_restarting_worker() {
    let broker = parked_broker();
    for _ in 0..6 {
        wait_for_park(&broker);
        assert!(!broker.release_if_idle().await.unwrap());
        wait_for_park(&broker);
        let snapshot = broker.snapshot().unwrap();
        assert_eq!(snapshot.generation, 42);
        assert!(snapshot.pid.is_none());
        assert_eq!(
            broker.discovery_manifest().unwrap().component_id,
            "drop-owner"
        );
    }
    wait_for_park(&broker);
    let slot = Arc::downgrade(&broker.inner.thread);
    let late = broker.inner.control_tx.clone();
    drop(broker);
    assert!(slot.upgrade().is_none());
    assert!(late.try_send(ControlCommand::Shutdown).is_err());
}

#[tokio::test]
async fn concurrent_commands_cannot_be_stranded_at_handoff() {
    let broker = parked_broker();
    wait_for_park(&broker);
    let control = broker.clone();
    let reader = thread::spawn(move || {
        for _ in 0..100 {
            assert_eq!(control.snapshot().unwrap().generation, 42);
        }
    });
    for _ in 0..100 {
        assert!(!broker.release_if_idle().await.unwrap());
    }
    reader.join().unwrap();
    wait_for_park(&broker);
}
