use std::{fs, path::Path, sync::Arc};

use proteus_contracts::{
    contracts::CancellationToken,
    domain::{Event, ExecutionId},
};
use proteus_core::core::{AgentRuntime, AppConfig, InMemoryEventStore, JournalEntry, SessionStore};
use serde_json::json;
use tokio::time::{Duration, sleep, timeout};

use super::{test_model, workspace_file};

async fn parent_runtime(
    workspace: &Path,
    state: &Path,
    marker: &Path,
    role_deadline_ms: u64,
    parent_mode: &str,
) -> (AgentRuntime, Arc<InMemoryEventStore>) {
    let component = |mode| {
        json!({
            "command": "python3",
            "args": [
                "-B",
                workspace_file("crates/proteus-core/tests/fixtures/detached_child_workflow.py"),
                mode,
                marker,
            ],
            "exports": {"workflow": {"test-workflow": {}}},
        })
    };
    let mut storage_fixture = AppConfig::default();
    test_model::storage_config(&mut storage_fixture);
    let storage = toml::Value::try_from(&storage_fixture.components["test-session-storage"])
        .expect("fixture storage without null fields");
    let policy = json!({
        "command": "python3",
        "args": [
            "-B",
            workspace_file("crates/proteus-core/tests/fixtures/process_allow_all_policy.py"),
        ],
        "exports": {"policy": {"fixture_allow_all": {}}},
    });
    let config = json!({
        "modules": {"workflow": "test-workflow", "session_storage": "jsonl", "policy": "fixture_allow_all"},
        "components": {
            "fixture-workflow": component("parent"), "fixture-storage": storage, "fixture-policy": policy,
        },
        "permissions": {"mode": parent_mode},
        "agent_control": {
            "roles": [{
                "name": "inspect",
                "description": "Run the test Workflow",
                "execution": "workflow",
                "timeout_ms": role_deadline_ms,
                "config": {
                    "modules": {"workflow": "test-workflow", "session_storage": "jsonl"},
                    "components": {"fixture-workflow": component("child"), "fixture-storage": storage},
                    "permissions": {"mode": "full_access"},
                },
            }],
        },
    });
    let path = state.join("parent.toml");
    fs::write(&path, toml::to_string(&config).unwrap()).unwrap();
    let config = AppConfig::load(Some(&path)).await.expect("fixture config");
    let events = Arc::new(InMemoryEventStore::new());
    let runtime = AgentRuntime::builder(config, workspace.to_owned())
        .with_config_path(Some(&path))
        .with_event_sink(events.clone())
        .build_async()
        .await
        .expect("ordinary parent runtime");
    (runtime, events)
}

#[tokio::test]
async fn ordinary_task_runs_without_child_chat_and_cold_reads_its_result() {
    let workspace = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let marker = workspace.path().join("child-id");
    let (runtime, events) = parent_runtime(
        workspace.path(),
        state.path(),
        &marker,
        5_000,
        "full_access",
    )
    .await;

    let first = runtime.run("inspect me".into()).await.unwrap();
    assert_eq!(first.metadata["ok"], true, "{first:?}");
    let ids = &first.metadata["tool"];
    let child: ExecutionId = serde_json::from_value(ids["child_execution_id"].clone()).unwrap();
    let parent: ExecutionId = serde_json::from_value(ids["parent_execution_id"].clone()).unwrap();
    assert_ne!(child, parent);
    assert_eq!(
        ids["parent_execution_id"],
        first.metadata["parent_execution_id"]
    );
    assert_eq!(ids["resumable"], false);
    assert_eq!(fs::read_to_string(&marker).unwrap(), child.to_string());
    assert_eq!(first.text, format!("child {child}: inspect me"));
    assert!(ids.get("task_id").is_none());
    assert!(ids.get("subagent_session").is_none());

    let error = runtime.run(format!("resume {child}")).await.unwrap();
    assert_eq!(error.metadata["ok"], false);
    assert!(
        error
            .text
            .contains("detached workflow roles do not accept task_id"),
        "{error:?}"
    );
    assert_eq!(fs::read_to_string(&marker).unwrap(), child.to_string());

    let again = runtime.run("inspect again".into()).await.unwrap();
    assert_eq!(again.metadata["ok"], true, "{again:?}");
    assert_ne!(
        again.metadata["tool"]["child_execution_id"],
        ids["child_execution_id"]
    );
    let events = events.events().await;
    assert!(events.iter().any(|event| matches!(
        event, Event::SubagentStarted { child_thread_id, .. } if *child_thread_id == child.into_uuid()
    )));
    assert!(events.iter().any(|event| matches!(
        event, Event::SubagentFinished { child_thread_id, status, .. }
            if *child_thread_id == child.into_uuid() && status == "completed"
    )));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::SubagentSessionBound { .. }))
    );

    let parent_dir = runtime.session_dir().unwrap().to_owned();
    drop(runtime);
    let sessions = fs::read_dir(parent_dir.parent().unwrap())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().unwrap().is_dir())
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    assert_eq!(sessions, [parent_dir.clone()]);
    let saved = SessionStore::open(test_model::storage(workspace.path()), parent_dir)
        .unwrap()
        .load_projection()
        .unwrap();
    assert!(saved.records.iter().any(|record| {
        matches!(&record.entry, JournalEntry::ToolResultRecorded(fact)
            if fact.result.ok && fact.result.metadata["child_execution_id"] == ids["child_execution_id"]
                && fact.result.metadata["parent_execution_id"] == ids["parent_execution_id"]
                && fact.result.output == first.text)
            && record.execution_id == Some(parent)
    }));
}

#[tokio::test]
async fn ordinary_task_cancels_child_workflow_with_the_parent() {
    let workspace = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let marker = workspace.path().join("child-id");
    let (runtime, events) = parent_runtime(
        workspace.path(),
        state.path(),
        &marker,
        15_000,
        "full_access",
    )
    .await;
    let cancellation = CancellationToken::new();

    timeout(Duration::from_secs(8), async {
        let run = runtime.run_with_cancellation("hold".into(), cancellation.clone());
        let cancel = async {
            while !marker.exists() {
                sleep(Duration::from_millis(10)).await;
            }
            cancellation.cancel();
        };
        let (result, ()) = tokio::join!(run, cancel);
        assert!(result.is_err(), "cancel must not report success");
        let id = fs::read_to_string(&marker)
            .unwrap()
            .parse::<uuid::Uuid>()
            .unwrap();
        loop {
            let cancelled = events.events().await.iter().any(|event| {
                matches!(
                    event, Event::SubagentFinished { child_thread_id, status, .. }
                        if *child_thread_id == id && status == "cancelled"
                )
            });
            if cancelled && marker.with_extension("canceled").exists() {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("parent cancellation reaches the child Workflow and settles its lifecycle");

    let next = runtime.run("work after cancel".into()).await.unwrap();
    assert_eq!(next.metadata["ok"], true, "{next:?}");
}

#[tokio::test]
async fn ordinary_task_honors_the_detached_role_deadline() {
    let workspace = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let marker = workspace.path().join("child-id");
    let (runtime, _) = parent_runtime(
        workspace.path(),
        state.path(),
        &marker,
        1_500,
        "full_access",
    )
    .await;
    let output = timeout(Duration::from_secs(5), runtime.run("hold".into()))
        .await
        .expect("role deadline")
        .unwrap();
    assert_eq!(output.metadata["ok"], false, "{output:?}");
    assert_eq!(output.metadata["tool"]["status"], "timed_out", "{output:?}");
    let id = fs::read_to_string(&marker).unwrap();
    assert_eq!(output.metadata["tool"]["child_execution_id"], id);
}

#[tokio::test]
async fn ordinary_task_cannot_bypass_parent_plan_mode() {
    let workspace = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let marker = workspace.path().join("child-id");
    let (runtime, _) = parent_runtime(workspace.path(), state.path(), &marker, 5_000, "plan").await;

    let denied = runtime.run("inspect me".into()).await.unwrap();
    assert_eq!(denied.metadata["ok"], false, "{denied:?}");
    assert!(!marker.exists(), "a denied task must never start its child");
}
