//! Swaps scheduling packages on the same Core and exercises real task peers.

#[path = "support/model.rs"]
mod test_model;

use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use proteus_contracts::contracts::CancellationToken;
use proteus_core::core::{AgentRuntime, AppConfig};
use serde_json::{Value, json};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn workflow_config(role: &str) -> AppConfig {
    let mut config = test_model::config();
    config.modules.workflow = Some("coordination_probe".into());
    config.modules.policy = Some("fixture_allow_all".into());
    config.components.insert(
        "workflow-probe".into(),
        serde_json::from_value(json!({
            "command": "python3",
            "args": ["-B", fixture("agent_coordination_workflow.py"), role],
            "exports": {"workflow": {"coordination_probe": {}}}
        }))
        .unwrap(),
    );
    config.components.insert(
        "policy-probe".into(),
        serde_json::from_value(json!({
            "command": "python3",
            "args": ["-B", fixture("process_allow_all_policy.py")],
            "exports": {"policy": {"fixture_allow_all": {}}}
        }))
        .unwrap(),
    );
    config
}

async fn runtime(root: &Path, selection: Option<&str>, eligible: bool) -> AgentRuntime {
    let workspace = root.join("workspace");
    fs::create_dir(&workspace).unwrap();
    let child_path = root.join("child.json");
    fs::write(
        &child_path,
        serde_json::to_vec(&workflow_config("child")).unwrap(),
    )
    .unwrap();
    let mut config = workflow_config("parent");
    config.agent_control = serde_json::from_value(json!({
        "surface": "task",
        "coordinator": selection,
        "binary": env!("CARGO_BIN_EXE_proteus"),
        "max_parallel": 2,
        "max_idle_processes": 0,
        "roles": [{
            "name": "probe",
            "description": "Paired scheduling probe",
            "config": child_path,
            "parallel_safe": eligible,
            "max_processes": 2
        }]
    }))
    .unwrap();
    for (id, script) in [
        ("serial", "agent_coordination_serial.py"),
        ("parallel", "agent_coordination_parallel.py"),
        ("slow", "agent_coordination_worker.py"),
    ] {
        config.components.insert(
            id.into(),
            serde_json::from_value(json!({
                "command": "python3",
                "args": ["-B", fixture(script), root.join("coordinator-calls")],
                "exports": {"agent_coordination": {(id): {}}}
            }))
            .unwrap(),
        );
    }
    config.components.insert(
        "unavailable".into(),
        serde_json::from_value(json!({
            "command": root.join("no-such-coordinator"),
            "exports": {"agent_coordination": {"unavailable": {}}}
        }))
        .unwrap(),
    );
    let profile = root.join("parent.json");
    fs::write(&profile, serde_json::to_vec(&config).unwrap()).unwrap();
    let config = AppConfig::load(Some(profile.as_path())).await.unwrap();
    AgentRuntime::builder(config, workspace)
        .with_config_path(Some(&profile))
        .build_async()
        .await
        .unwrap()
}

fn coordinator_requests(root: &Path) -> Vec<Value> {
    fs::read_to_string(root.join("coordinator-calls"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[tokio::test]
async fn profile_swaps_process_coordinators_without_transferring_task_authority() {
    for (selection, eligible, overlap, notified) in [
        (None, true, true, false),
        (Some("serial"), true, false, true),
        (Some("parallel"), true, true, true),
        (Some("parallel"), false, false, false),
        (Some("unavailable"), true, false, false),
        (Some("slow"), true, false, true),
    ] {
        let root = tempfile::tempdir().unwrap();
        let runtime = runtime(root.path(), selection, eligible).await;
        let output = tokio::time::timeout(Duration::from_secs(20), runtime.run("batch".into()))
            .await
            .unwrap()
            .unwrap();
        let results: Vec<(String, bool, String)> = serde_json::from_str(&output.text).unwrap();
        assert_eq!(results.len(), 2);
        for (result, label) in results.iter().zip(["first", "second"]) {
            assert_eq!(result.0, label);
            assert!(result.1, "{selection:?}: {}", result.2);
            assert_eq!(result.2.lines().next(), Some(label));
        }
        let trace = fs::read_to_string(root.path().join("workspace/child-order")).unwrap();
        let events: Vec<_> = trace.lines().collect();
        if overlap {
            assert_eq!(events.len(), 4, "{trace}");
            assert!(events[..2].iter().all(|event| event.starts_with("start:")));
            assert!(events[2..].iter().all(|event| event.starts_with("end:")));
        } else {
            assert_eq!(
                events,
                ["start:first", "end:first", "start:second", "end:second"]
            );
        }
        let requests = coordinator_requests(root.path());
        if notified {
            assert_eq!(requests, [json!([selection, {"count":2}])]);
        } else {
            assert!(requests.is_empty());
        }
    }
}

#[tokio::test]
async fn cancel_during_coordination_does_not_dispatch_a_child() {
    let root = tempfile::tempdir().unwrap();
    let runtime = runtime(root.path(), Some("slow"), true).await;
    let cancellation = CancellationToken::new();
    let (result, ()) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(
            runtime.run_with_cancellation("batch".into(), cancellation.clone()),
            async {
                let marker = root.path().join("coordinator-calls");
                while !fs::metadata(&marker).is_ok_and(|file| file.len() != 0) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                cancellation.cancel();
            }
        )
    })
    .await
    .unwrap();
    assert!(format!("{:#}", result.unwrap_err()).contains("cancel"));
    assert_eq!(
        coordinator_requests(root.path()),
        [json!(["slow", {"count":2}])]
    );
    assert!(!root.path().join("workspace/child-order").exists());
}

#[path = "agent_coordination/detached.rs"]
mod detached;
