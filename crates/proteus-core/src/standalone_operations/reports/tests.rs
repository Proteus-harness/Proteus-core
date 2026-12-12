use super::*;
use crate::core::AppConfig;
use proteus_contracts::{
    app_protocol::execution::SubmitAggregateExecution, record_store::AggregateResult,
};
use serde_json::json;
use std::fs;

fn row(value: i32) -> Row {
    Row {
        execution_id: ExecutionId::from_uuid(Uuid::new_v4()),
        result: AggregateResult {
            count: 1,
            sum: i64::from(value),
            min: value,
            max: value,
        },
    }
}

#[test]
fn staging_drop_and_competing_publications_never_replace_a_winner() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_owned();
    fs::set_permissions(&root, crate::aggregate_execution::private_permissions()).unwrap();
    let id = Uuid::new_v4();
    let stage = |value| artifact::Staged::prepare(root.clone(), id, vec![row(value)]).unwrap();
    drop(stage(1));
    assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
    let first = stage(2);
    let racing = stage(3);
    let (published, created) = first.publish().unwrap();
    assert!(created);
    let (other, created) = racing.publish().unwrap();
    assert!(!created);
    assert_eq!(published, other);
    assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
    assert_eq!(artifact::read(&root, id).unwrap().unwrap(), published);

    let path = fs::read_dir(&root).unwrap().next().unwrap().unwrap().path();
    let bytes = fs::read(&path).unwrap();
    let mut damaged: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    damaged["report"]["rows"][0]["result"]["sum"] = json!(99);
    fs::write(&path, serde_json::to_vec(&damaged).unwrap()).unwrap();
    assert!(artifact::read(&root, id).is_err());
    fs::write(&path, vec![b' '; 32 * 1024 + 1]).unwrap();
    assert!(artifact::read(&root, id).is_err());
    fs::write(&path, &bytes).unwrap();
    let other_path = root.join("moved");
    fs::rename(&path, &other_path).unwrap();
    std::os::unix::fs::symlink(&other_path, &path).unwrap();
    assert!(artifact::read(&root, id).is_err());
    assert!(stage(4).publish().is_err());
    assert_eq!(fs::read(other_path).unwrap(), bytes);
}

#[tokio::test]
#[ignore = "requires a paired private record-store worker and Python 3"]
async fn dropping_a_stream_after_its_last_row_cannot_publish_without_the_terminal() {
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path().join("operations");
    let worker =
        fs::canonicalize(std::env::var_os("PROTEUS_TEST_PRIVATE_RECORD_STORE_MODULE").unwrap())
            .unwrap();
    // The libtest binary does not have the server's built-in worker mode.
    // Use an independent aggregate component, with the real log adapter.
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/aggregate_component.py");
    let config: AppConfig = serde_json::from_value(json!({
        "app_server": {"standalone_operations": {
            "root": root, "store_worker": worker, "aggregate": {"component":"numbers"},
        }},
        "components": {"calculator": {
            "command":"python3","args":["-B",fixture,workspace.path()],
            "exports":{"aggregate":{"numbers":{}}}
        }},
        "module_config":{"aggregate":{"numbers":{"version":"B"}}}
    }))
    .unwrap();
    let generation = Generation::from_config(&config, workspace.path()).unwrap();
    let ExecutionResult::Completed { execution_id, .. } = super::super::submit(
        generation.clone(),
        None,
        SubmitAggregateExecution {
            submission_id: Uuid::new_v4(),
            values: vec![12, 45],
        },
    )
    .await
    .unwrap() else {
        panic!("expected completed source")
    };
    let request = CreateExecutionReport {
        report_id: Uuid::new_v4(),
        execution_ids: vec![execution_id],
    };
    let start = || ReportStream::start(generation.clone(), None, request.clone()).unwrap();
    let mut interrupted = start();
    assert!(matches!(interrupted.next().await, Some(Update::Row { .. })));
    drop(interrupted);
    tokio::task::yield_now().await;
    assert!(
        get(generation.clone(), None, request.report_id)
            .unwrap()
            .is_none()
    );
    assert_eq!(fs::read_dir(&root).unwrap().count(), 1);

    let mut retry = start();
    assert!(matches!(retry.next().await, Some(Update::Row { .. })));
    assert!(matches!(
        retry.next().await,
        Some(Update::Completed { count: 1, .. })
    ));
    assert_eq!(retry.next().await, None);
    let saved = get(generation, None, request.report_id).unwrap().unwrap();
    assert_eq!(saved.rows[0].execution_id, execution_id);
    assert_eq!(saved.rows[0].result.sum, 57);
    assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
}
