use super::*;
use crate::process_adapters::{ProcessComponentConfig, ProcessComponentLauncher};
use proteus_module_protocol::{ProcessComponentBinding, ProcessExportBinding};
use serde_json::json;
use tokio::{sync::oneshot, time::timeout};

fn model(workspace: &Path) -> Arc<ProcessModel> {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/process_model.py");
    let launch: ProcessComponentConfig = serde_json::from_value(json!({
        "command": "python3",
        "args": ["-B", fixture],
        "handshake_timeout_ms": 7_000,
        "exports": {"model": {"fixture": {}}},
    }))
    .unwrap();
    let binding = ProcessExportBinding::new(
        "model",
        "fixture",
        PROCESS_MODEL_CONTRACT_VERSION,
        json!({
            "descriptor": {
                "adapter_id":"fixture",
                "capabilities": ModelCapabilities::basic_text_and_tools(),
                "hosted_tools": [],
                "session_options": [],
            },
            "quota_wait": true,
            "quota_marker": workspace.join("quota"),
            "catalog": {"models": []},
            "pid_marker": workspace.join("pids"),
            "test_restart_gate": {
                "first": workspace.join("first"),
                "ready": workspace.join("ready"),
                "release": workspace.join("release"),
            },
        }),
    )
    .unwrap();
    let binding = ProcessComponentBinding::new(
        "fixture-model",
        [binding],
        proteus_contracts::standard_process_authority::PROCESS_CONTRACT_AUTHORITIES,
    )
    .unwrap();
    let launcher = ProcessComponentLauncher::new(launch, binding).unwrap();
    Arc::new(
        ProcessModel::new(
            launcher.export("model", "fixture").unwrap(),
            workspace,
            false,
            7_000,
            ModelRef::new("fixture", "model"),
        )
        .unwrap(),
    )
}

async fn observe(mut ready: impl FnMut() -> bool) {
    timeout(Duration::from_secs(4), async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropped_quota_lookup_does_not_wait_for_a_replacement_handshake() {
    let workspace = tempfile::tempdir().unwrap();
    let model = model(workspace.path());
    let quota = workspace.path().join("quota");
    // A healthy worker must still see ordinary cooperative cancellation.
    let healthy = model.clone();
    let ongoing = tokio::spawn(async move { healthy.quota().await });
    observe(|| std::fs::read_to_string(&quota).ok().as_deref() == Some("started")).await;
    ongoing.abort();
    assert!(ongoing.await.unwrap_err().is_cancelled());
    observe(|| std::fs::read_to_string(&quota).ok().as_deref() == Some("canceled")).await;
    assert!(model.catalog().await.unwrap().unwrap().models.is_empty());
    let launches = workspace.path().join("pids");
    assert_eq!(
        std::fs::read_to_string(&launches).unwrap().lines().count(),
        1
    );
    std::fs::remove_file(&quota).unwrap();

    let (started_tx, started_rx) = oneshot::channel();
    let (drop_tx, drop_rx) = oneshot::channel();
    let (dropped_tx, dropped_rx) = oneshot::channel();
    let old = model.clone();
    let retained = tokio::spawn(async move {
        let mut lookup = Box::pin(old.quota());
        tokio::select! {
            _ = observe(|| std::fs::read_to_string(&quota).ok().as_deref() == Some("started")) => {}
            outcome = &mut lookup => panic!("quota returned before cancellation: {outcome:?}"),
        }
        started_tx.send(()).unwrap();
        drop_rx.await.unwrap();
        // The caller stopped polling this metadata request. Drop must not
        // synchronously wait on the broker for a dead generation's ACK.
        drop(lookup);
        dropped_tx.send(()).unwrap();
    });
    started_rx.await.unwrap();
    model.client.reset();
    let replacement = model.clone();
    let sibling = tokio::spawn(async move { replacement.catalog().await });
    observe(|| workspace.path().join("ready").exists()).await;
    drop_tx.send(()).unwrap();
    let mut dropped_rx = dropped_rx;
    let before_handshake = timeout(Duration::from_millis(750), &mut dropped_rx).await;
    // Unblock and settle the legitimate sibling before asserting ordering,
    // including on the pre-fix failure path.
    std::fs::write(workspace.path().join("release"), []).unwrap();
    retained.await.unwrap();
    assert!(sibling.await.unwrap().unwrap().unwrap().models.is_empty());
    assert_eq!(
        std::fs::read_to_string(launches).unwrap().lines().count(),
        2
    );
    assert!(
        matches!(before_handshake, Ok(Ok(()))),
        "discarding metadata blocked on another worker generation"
    );
}
