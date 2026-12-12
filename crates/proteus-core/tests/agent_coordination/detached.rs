//! The parent keeps its history. An ordinary task batch carries no conversation
//! into either child, including after process loss or a coordinator replacement.
use super::*;
use proteus_core::core::{JournalEntry, PreparedAssembly, SessionConfigSnapshot, SessionStore};
use std::collections::HashSet;

async fn detached_runtime(root: &Path) -> AgentRuntime {
    let workspace = root.join("workspace");
    fs::create_dir(&workspace).unwrap();
    let child_path = root.join("child.json");
    let child = json!({
        "modules":{"workflow":"coordination_probe"},
        "components":{"workflow-probe":{
            "command":"python3",
            "args":["-B",fixture("agent_coordination_workflow.py"),"detached"],
            "exports":{"workflow":{"coordination_probe":{}}}
        }}
    });
    fs::write(&child_path, serde_json::to_vec(&child).unwrap()).unwrap();
    let mut parent = workflow_config("parent");
    parent.agent_control = serde_json::from_value(json!({
        "surface":"task", "coordinator":"small_batches", "max_parallel":2,
        "roles":[{"name":"probe", "description":"test independent work",
            "execution":"workflow", "config":child_path,
            "parallel_safe":true, "max_processes":2}]
    }))
    .unwrap();
    parent.components.insert("scheduler".into(), serde_json::from_value(json!({
        "command":"python3",
        "args":["-B",fixture("agent_coordination_recovering.py"),root.join("coordinator-calls")],
        "exports":{"agent_coordination":{"small_batches":{}}}
    })).unwrap());
    let profile = root.join("parent.json");
    fs::write(&profile, serde_json::to_vec(&parent).unwrap()).unwrap();
    AgentRuntime::builder(AppConfig::load(Some(&profile)).await.unwrap(), workspace)
        .with_config_path(Some(&profile))
        .build_async()
        .await
        .unwrap()
}

async fn replace(runtime: &AgentRuntime, root: &Path, module: &Path, limit: u16) {
    let profile = root.join("parent.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&profile).unwrap()).unwrap();
    config["components"]["scheduler"] = json!({
        "command":module,
        "exports":{"agent_coordination":{"small_batches":{}}}
    });
    config["module_config"]["agent_coordination"]["small_batches"] =
        json!({"max_parallel_batch":limit});
    fs::write(&profile, serde_json::to_vec(&config).unwrap()).unwrap();
    let config = AppConfig::load(Some(&profile)).await.unwrap();
    let workspace = root.join("workspace");
    let assembly = tokio::task::spawn_blocking(move || {
        PreparedAssembly::from_config(config, workspace, Some(&profile))
    })
    .await
    .unwrap()
    .unwrap();
    let config = assembly.plan().config();
    let snapshot = SessionConfigSnapshot::from_runtime_config(
        config,
        assembly.registry(),
        config.permissions.mode,
        false,
    );
    let report = runtime
        .reload_assembly(assembly, Some(snapshot))
        .await
        .unwrap();
    assert!(report.new_epoch > report.old_epoch);
}

async fn batch(runtime: &AgentRuntime, root: &Path, overlap: bool, lose_first: bool) {
    let workspace = root.join("workspace");
    for file in ["child-order", "started-first", "started-second"] {
        let path = workspace.join(file);
        if path.exists() {
            fs::remove_file(path).unwrap();
        }
    }
    if lose_first {
        fs::write(workspace.join("lose-first-reply"), b"once").unwrap();
    }
    let output = tokio::time::timeout(Duration::from_secs(20), runtime.run("batch".into()))
        .await
        .unwrap()
        .unwrap();
    let results: Vec<(String, bool, String)> = serde_json::from_str(&output.text).unwrap();
    assert_eq!(results.len(), 2);
    for (result, label) in results.iter().zip(["first", "second"]) {
        assert_eq!(result.0, label);
        if lose_first && label == "first" {
            assert!(
                !result.1 && result.2.contains("completion was not confirmed"),
                "{result:?}"
            );
        } else {
            assert!(result.1, "{result:?}");
            assert_eq!(result.2, label);
        }
    }
    let trace = fs::read_to_string(workspace.join("child-order")).unwrap();
    let events: Vec<_> = trace.lines().collect();
    if lose_first {
        assert_eq!(events, ["start:second", "end:second"]);
    } else if overlap {
        assert_eq!(events.len(), 4, "{trace}");
        assert!(
            events[..2].iter().all(|event| event.starts_with("start:")),
            "{trace}"
        );
        assert!(
            events[2..].iter().all(|event| event.starts_with("end:")),
            "{trace}"
        );
    } else {
        assert_eq!(
            events,
            ["start:first", "end:first", "start:second", "end:second"]
        );
    }
}

fn assert_distinct_children(root: &Path, count: usize) {
    let trace = fs::read_to_string(root.join("workspace/child-executions")).unwrap();
    let ids = trace
        .lines()
        .map(|line| {
            let (_, id): (String, uuid::Uuid) = serde_json::from_str(line).unwrap();
            id
        })
        .collect::<HashSet<_>>();
    assert_eq!(trace.lines().count(), count, "a child request was replayed");
    assert_eq!(ids.len(), count);
}

#[tokio::test]
async fn failed_scheduling_falls_back_once_and_new_batches_recover_without_child_sessions() {
    let root = tempfile::tempdir().unwrap();
    let runtime = detached_runtime(root.path()).await;
    batch(&runtime, root.path(), false, false).await;
    assert_eq!(coordinator_requests(root.path()).len(), 1);
    batch(&runtime, root.path(), true, false).await;
    assert_eq!(coordinator_requests(root.path()).len(), 2);
    batch(&runtime, root.path(), true, true).await;
    let parent = runtime.session_dir().unwrap().to_owned();
    let history = runtime.history().await.unwrap();
    let session_id = runtime.session_id();
    let workspace = runtime.cwd().to_owned();
    drop(runtime);

    // A fresh storage service must see the unconfirmed child and its successful
    // sibling. Reopening the parent must not redispatch either task.
    let cold = SessionStore::open(test_model::storage(&workspace), parent.clone()).unwrap();
    let projection = cold.load_projection().unwrap();
    let mut children = HashSet::new();
    let mut errors = 0;
    for record in &projection.records {
        let JournalEntry::ToolResultRecorded(fact) = &record.entry else {
            continue;
        };
        let result = &fact.result;
        let child: uuid::Uuid =
            serde_json::from_value(result.metadata["child_execution_id"].clone()).unwrap();
        assert!(children.insert(child));
        assert_eq!(
            result.metadata["parent_execution_id"],
            json!(record.execution_id.unwrap())
        );
        assert_eq!(result.metadata["resumable"], false);
        if !result.ok {
            errors += 1;
            assert_eq!(result.metadata["status"], "errored");
        }
    }
    assert_eq!((children.len(), errors), (6, 1));
    assert!(projection.interrupted_turns.is_empty());
    drop(cold);
    let profile = root.path().join("parent.json");
    let runtime = AgentRuntime::builder(AppConfig::load(Some(&profile)).await.unwrap(), workspace)
        .with_config_path(Some(&profile))
        .resume_from_session_dir(&parent, proteus_contracts::domain::new_thread_id())
        .unwrap()
        .build_async()
        .await
        .unwrap();
    assert_eq!(runtime.session_id(), session_id);
    assert_eq!(runtime.history().await.unwrap(), history);
    assert_distinct_children(root.path(), 6);
    assert_eq!(coordinator_requests(root.path()).len(), 3);
    batch(&runtime, root.path(), true, false).await;
    assert_eq!(coordinator_requests(root.path()).len(), 4);
    assert_distinct_children(root.path(), 8);
    assert_eq!(runtime.session_dir(), Some(parent.as_path()));
    drop(runtime);
    let directories: Vec<_> = fs::read_dir(parent.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect();
    assert_eq!(directories, [parent]);
}

#[tokio::test]
#[ignore = "requires the independent PROTEUS_TEST_COORDINATOR_MODULE package"]
async fn installed_coordinator_and_its_threshold_can_replace_the_same_export_in_place() {
    let package =
        fs::canonicalize(std::env::var_os("PROTEUS_TEST_COORDINATOR_MODULE").unwrap()).unwrap();
    let root = tempfile::tempdir().unwrap();
    let runtime = detached_runtime(root.path()).await;
    // Skip the fixture's intentional crash in this success-path comparison.
    fs::write(root.path().join("coordinator-calls.crashed"), b"ok").unwrap();
    batch(&runtime, root.path(), true, false).await;
    assert_eq!(coordinator_requests(root.path()).len(), 1);
    replace(&runtime, root.path(), &package, 1).await;
    batch(&runtime, root.path(), false, false).await;
    replace(&runtime, root.path(), &package, 2).await;
    batch(&runtime, root.path(), true, false).await;
    assert_eq!(coordinator_requests(root.path()).len(), 1);
    assert_distinct_children(root.path(), 6);
}
