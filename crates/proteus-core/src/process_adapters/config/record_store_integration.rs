//! Native private composition proof. No Program owner or public execution entry.
use super::RecordStoreClient;
use super::*;
use crate::core::ModuleCatalog;
use proteus_contracts::record_store::{
    AcceptedRead, AggregateCandidate, AppendAccepted, LogId, ReadAccepted, RecordStoreFormat,
    RecordStoreInit, RecordStoreMode, SLOT,
};
use serde_json::json;
use uuid::Uuid;

#[test]
fn normal_catalog_and_environment_cannot_admit_private_store() {
    for format in [
        RecordStoreFormat::SqliteAggregateV1,
        RecordStoreFormat::JsonlAggregateV1,
    ] {
        let desired: crate::core::AppConfig = serde_json::from_value(json!({
        "components": {"public-choice": {"command": "unused", "exports": { (SLOT): {(format.module_id()): {}}}}}
    }))
    .unwrap();
        let error = ModuleCatalog::from_config(&desired)
            .err()
            .expect("private slot admitted");
        assert!(error.to_string().contains("unsupported component slot"));
    }
    for config in [
        json!({"command":"unused","exports":{"tool":{"probe":{}}},"env":{ (INTERNAL_WORKER_ENV):"1"}}),
        json!({"command":"unused","exports":{"tool":{"probe":{}}},"env":{ (INTERNAL_WORKER_ENV):"jsonl-v1"}}),
        json!({"command":"unused","exports":{"tool":{"probe":{}}},"env_allowlist":[INTERNAL_WORKER_ENV]}),
    ] {
        let config: ProcessComponentConfig = serde_json::from_value(config).unwrap();
        assert!(
            config
                .process_spec(Path::new("."))
                .unwrap_err()
                .to_string()
                .contains("reserved for private host control")
        );
    }
}

#[test]
fn private_store_reports_unrepresentable_worker_before_startup() {
    use std::os::unix::ffi::OsStrExt;
    let dir = tempfile::tempdir().unwrap();
    let worker = dir.path().join(std::ffi::OsStr::from_bytes(b"worker\xff"));
    std::fs::write(&worker, []).unwrap();
    let root = dir.path().join("store");
    std::fs::create_dir(&root).unwrap();
    std::fs::set_permissions(&root, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    let init = RecordStoreInit {
        scope: Uuid::from_u128(1),
        log_id: LogId::from_uuid(Uuid::from_u128(2)),
        incarnation: Uuid::from_u128(3),
        format: RecordStoreFormat::SqliteAggregateV1,
        mode: RecordStoreMode::OpenExisting,
    };
    let error = RecordStoreClient::connect(&worker, &root, init, true)
        .err()
        .unwrap();
    assert!(error.to_string().contains("UTF-8"));
    assert!(std::fs::read_dir(&root).unwrap().next().is_none());
}

#[tokio::test]
#[ignore = "requires exact native Modules RecordStore worker and native aggregate candidate"]
async fn real_worker_accepts_once_and_reopens_same_private_store() -> Result<()> {
    let worker = PathBuf::from(
        std::env::var_os("PROTEUS_TEST_RECORD_STORE_WORKER")
            .context("exact Modules worker required")?,
    );
    let candidate = std::env::var_os("PROTEUS_TEST_RECORD_STORE_CANDIDATE")
        .context("synthetic native Program candidate required")?;
    let accepted: AggregateCandidate = serde_json::from_slice(&std::fs::read(candidate)?)?;
    anyhow::ensure!(
        accepted.input_sha256 == "dd721bd49cefea019e37a73f8fe14a51996bb435d171930cb8d9c042ab3c736a",
        "candidate must be the fixed native proof input"
    );
    assert_eq!(
        (
            accepted.result.count,
            accepted.result.sum,
            accepted.result.min,
            accepted.result.max
        ),
        (4, 11, -4, 10)
    );

    let root = tempfile::tempdir()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))?;
    }
    let init = RecordStoreInit {
        scope: Uuid::from_u128(0x401),
        log_id: LogId::from_uuid(Uuid::from_u128(0x402)),
        incarnation: Uuid::from_u128(0x403),
        format: RecordStoreFormat::SqliteAggregateV1,
        mode: RecordStoreMode::OpenExisting,
    };
    assert!(RecordStoreClient::connect(&worker, root.path(), init, true).is_err());
    assert!(
        std::fs::read_dir(root.path())?.next().is_none(),
        "open must not create a store"
    );

    let operation_id = Uuid::from_u128(0x404);
    let request = AppendAccepted {
        operation_id,
        expected_sequence: 0,
        accepted,
    };
    let read = ReadAccepted { operation_id };
    let create = RecordStoreInit {
        mode: RecordStoreMode::CreateNew,
        ..init
    };
    assert!(
        RecordStoreClient::connect(&worker, root.path(), create, false).is_err(),
        "the standard worker's SDK path must reject the private family"
    );
    assert!(std::fs::read_dir(root.path())?.next().is_none());
    let writer = RecordStoreClient::connect(&worker, root.path(), create, true)?;
    assert_eq!(
        writer.accepted(read).await?,
        AcceptedRead::VerifiedAbsent {}
    );
    let committed = writer.append_accepted(&request).await?;
    assert_eq!(committed.sequence, 1);
    drop(writer);

    assert!(
        RecordStoreClient::connect(&worker, root.path(), create, true).is_err(),
        "create must never replace an initialized store"
    );
    let incorrect = RecordStoreInit {
        incarnation: Uuid::from_u128(0x405),
        ..init
    };
    assert!(RecordStoreClient::connect(&worker, root.path(), incorrect, true).is_err());
    let reopened = RecordStoreClient::connect(&worker, root.path(), init, true)?;
    assert_eq!(
        reopened.accepted(read).await?,
        AcceptedRead::VerifiedAccepted {
            receipt: committed.clone()
        }
    );
    assert_eq!(reopened.append_accepted(&request).await?, committed);
    let mut conflict = request;
    conflict.accepted.input_sha256 = "c".repeat(64);
    assert!(reopened.append_accepted(&conflict).await.is_err());
    assert_eq!(
        reopened.accepted(read).await?,
        AcceptedRead::VerifiedAccepted { receipt: committed }
    );
    Ok(())
}
