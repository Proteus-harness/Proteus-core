use std::{path::Path, sync::Arc};

use crate::{
    contracts::{
        SessionLocator, SessionStorage, SessionStorageRequest, SessionStorageResponse,
        StorageCommit, StorageRecordAttribution, StorageRevision, StorageWriterLease,
    },
    core::{AppConfig, ModuleCatalog},
    domain::{new_record_id, new_session_id, new_thread_id},
    model_standard::{CanonicalMessage, MessageRole},
};
use proteus_contracts::storage::journal::{
    HistoryMutated, HistoryMutationKind, JOURNAL_SCHEMA_VERSION, JournalEntry,
};
use serde_json::{Value, json};

const WORKER: &str = r#"import base64, hashlib, json, sys
log = sys.argv[1]
init = json.loads(sys.stdin.readline())
binding = init['params']
config = binding['exports'][0]['module_config']
mode = config.get('commit_reply')
feature = 'compact_commit_ack'
exports = [{ 'slot': e['slot'], 'module_id': e['module_id'],
 'contract_version': e['contract_version'], 'composition': e['composition'],
 'module_features': [feature, 'commit_prefix_v1'] if mode in ('prefix', 'miss') else [feature] if mode in ('compact','wrong_entry','wrong_revision') and feature in e['host_features'] else [],
 'config_schema': None } for e in binding['exports']]
print(json.dumps({'jsonrpc':'2.0','id':init['id'],'result':{
 'protocol_version':'proteus.component/v1','component_id':binding['component_id'],'exports':exports}}), flush=True)
bad = config.get('bad_response', False)
for line in sys.stdin:
    req = json.loads(line)
    if 'id' not in req:
        continue
    with open(log,'a') as output:
        output.write(req['method']+'\n')
    params = req['params']['params']
    if params['operation'] == 'put_blob':
        data = base64.b64decode(params['data_base64'], validate=True)
        digest = hashlib.sha256(data).hexdigest()
        assert params['expected'] == {'sha256': digest, 'bytes': len(data)}
        result = {'result':'blob', 'blob': {'sha256': ('0'*64 if bad else digest), 'bytes': len(data)}}
    else:
        result = {'result':'done'} if bad else {'result':'sessions','sessions':[]}
    if mode:
        commit = req['params']['params']['commit']
        if mode in ('prefix', 'miss'):
            suffix = req['params']['params'].get('prefix')
            messages = commit['entry']['payload']['messages']
            if suffix:
                assert len(suffix['references']) == 10 and len(messages) == 2
                assert suffix['entry_sha256'] == config['entry_sha256']
                assert [row[0] for row in suffix['references']] == list(range(10))
                if mode == 'miss':
                    first = commit['operation_id']
                    print(json.dumps({'jsonrpc':'2.0','id':req['id'],'result':{'result':'prefix_miss'}}), flush=True)
                    continue
            else:
                assert mode == 'miss' and len(messages) == 12 and commit['operation_id'] == first
        record = {
            'schema_version': config['journal_schema'],
            'record_id': commit['operation_id'],
            'session_seq': commit['expected']['session_seq'] + 1,
            'session_id': commit['lease']['session']['session_id'],
            'timestamp_ms': commit['timestamp_ms'],
        }
        revision = {'session_seq': record['session_seq'], 'history_revision': commit['entry']['payload']['new_revision']}
        ack = {'operation_id': commit['operation_id'], 'revision': revision}
        if mode == 'full':
            entry = commit['entry']
            entry['payload']['messages'] = []
            record.update(commit['attribution'], entry=entry)
            result = {'result': 'committed', 'ack': dict(ack, record=record)}
        else:
            if mode == 'wrong_revision':
                revision['history_revision'] += 1
            result = dict(ack, **record, result='committed_unchanged', attribution=commit['attribution'],
                          entry_sha256=('0' * 64 if mode == 'wrong_entry' else config['entry_sha256']))
    print(json.dumps({'jsonrpc':'2.0','id':req['id'],'result':result}),flush=True)
"#;

fn config(root: &Path, module_config: Value) -> AppConfig {
    let script = root.join("storage.py");
    std::fs::write(&script, WORKER).unwrap();
    serde_json::from_value(json!({
        "modules":{"session_storage":"records"},
        "components":{
            "storage":{"command":"python3","args":[script,root.join("requests.log")],
                "exports":{"session_storage":{"records":{}}}},
            "unselected-model":{"command":"missing-unselected-model-worker",
                "exports":{"model":{"unused":{}}}}
        },
        "module_config":{"session_storage":{"records":module_config}}
    }))
    .unwrap()
}

fn list(root: &Path) -> SessionStorageRequest {
    SessionStorageRequest::List {
        config_root: root.to_owned(),
        workspace_path: None,
        audit: false,
    }
}

fn service(root: &Path, bad_response: bool) -> Arc<dyn SessionStorage> {
    ModuleCatalog::selected_session_storage(
        &config(root, json!({"bad_response":bad_response})),
        root,
    )
    .unwrap()
    .unwrap()
}

#[tokio::test]
async fn explicit_storage_service_supports_blocking_and_async_reads_without_other_modules() {
    let root = tempfile::tempdir().unwrap();
    let storage = service(root.path(), false);
    assert!(
        matches!(storage.execute_blocking(list(root.path())).unwrap(), SessionStorageResponse::Sessions { sessions } if sessions.is_empty())
    );
    assert!(
        matches!(storage.execute(list(root.path())).await.unwrap(), SessionStorageResponse::Sessions { sessions } if sessions.is_empty())
    );
    assert_eq!(
        std::fs::read_to_string(root.path().join("requests.log")).unwrap(),
        "execute\nexecute\n"
    );
    let invalid = SessionStorageRequest::ReadMetadata {
        session: crate::contracts::SessionLocator {
            session_id: crate::domain::new_session_id(),
            key: "fixture".into(),
        },
        key: "../outside".into(),
    };
    assert!(storage.execute_blocking(invalid).is_err());
    assert_eq!(
        std::fs::read_to_string(root.path().join("requests.log")).unwrap(),
        "execute\nexecute\n"
    );
}

#[test]
fn storage_response_cannot_claim_an_unrelated_operation_result() {
    let root = tempfile::tempdir().unwrap();
    let storage = service(root.path(), true);
    assert!(storage.execute_blocking(list(root.path())).is_err());
}

fn put_blob(bytes: &[u8]) -> SessionStorageRequest {
    use crate::contracts::{SessionLocator, StorageBlobRef, StorageWriterLease};
    use base64::Engine as _;
    let sha256 = ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    SessionStorageRequest::PutBlob {
        lease: StorageWriterLease {
            session: SessionLocator {
                session_id: crate::domain::new_session_id(),
                key: "fixture".to_owned(),
            },
            token: uuid::Uuid::new_v4(),
            generation: uuid::Uuid::new_v4(),
        },
        operation_id: uuid::Uuid::new_v4(),
        data_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
        expected: StorageBlobRef {
            sha256,
            bytes: bytes.len() as u64,
        },
    }
}

#[tokio::test]
async fn owned_and_borrowed_blob_requests_keep_validated_payload_and_response() {
    let root = tempfile::tempdir().unwrap();
    let storage = service(root.path(), false);
    let bytes = [0, 1, 127, 128, 255].repeat(32_769);
    let request = put_blob(&bytes);
    let SessionStorageRequest::PutBlob { expected, .. } = &request else {
        unreachable!()
    };
    let owned = storage.execute(request.clone()).await.unwrap();
    let borrowed = storage.execute_borrowed(&request).await.unwrap();
    assert_eq!(owned, borrowed);
    assert!(
        matches!(owned, SessionStorageResponse::Blob { blob, local_path: None } if &blob == expected)
    );
    let mut oversized = put_blob(&[]);
    let SessionStorageRequest::PutBlob { expected, .. } = &mut oversized else {
        unreachable!()
    };
    expected.bytes = crate::contracts::SESSION_STORAGE_MAX_BLOB_BYTES + 1;
    assert_eq!(
        storage.execute(oversized).await.unwrap_err().to_string(),
        "storage blob is too large",
    );
    assert_eq!(
        std::fs::read_to_string(root.path().join("requests.log")).unwrap(),
        "execute\nexecute\n",
    );
}

#[tokio::test]
async fn owned_blob_request_rejects_wrong_worker_receipt() {
    let root = tempfile::tempdir().unwrap();
    let storage = service(root.path(), true);
    let error = storage.execute(put_blob(b"fixture")).await.unwrap_err();
    assert_eq!(error.to_string(), "storage returned another blob");
}

#[test]
fn owned_blob_encodes_the_original_string_allocation_without_changing_json() {
    use super::encode_request;
    use std::borrow::Cow;
    for bytes in [vec![], [0, 1, 127, 128, 255].repeat(32_769)] {
        let request = put_blob(&bytes);
        let SessionStorageRequest::PutBlob { data_base64, .. } = &request else {
            unreachable!()
        };
        let original = data_base64.as_ptr();
        let expected = serde_json::to_value(&request).unwrap();

        let mut owned = Cow::Owned(request);
        let encoded =
            encode_request(&mut owned, |request| Ok(serde_json::to_value(request)?)).unwrap();
        assert_eq!(
            serde_json::to_vec(&encoded).unwrap(),
            serde_json::to_vec(&expected).unwrap(),
        );
        assert_eq!(encoded["data_base64"].as_str().unwrap().as_ptr(), original);
        assert!(
            matches!(owned.as_ref(), SessionStorageRequest::PutBlob { data_base64,.. } if data_base64.is_empty())
        );
    }
}

fn checkpoint_request(messages: Vec<CanonicalMessage>) -> SessionStorageRequest {
    let commit = StorageCommit {
        lease: StorageWriterLease {
            session: SessionLocator {
                session_id: new_session_id(),
                key: "fixture".into(),
            },
            token: uuid::Uuid::new_v4(),
            generation: uuid::Uuid::new_v4(),
        },
        operation_id: new_record_id(),
        expected: StorageRevision::default(),
        timestamp_ms: 42,
        attribution: StorageRecordAttribution {
            execution_id: None,
            turn_id: None,
            thread_id: Some(new_thread_id()),
        },
        entry: JournalEntry::HistoryMutated(HistoryMutated {
            previous_revision: 0,
            new_revision: 1,
            mutation: HistoryMutationKind::Checkpoint,
            messages,
            compaction: None,
            tool_results: Vec::new(),
        }),
    };
    SessionStorageRequest::Commit { commit }
}

#[test]
fn checkpoint_prefix_matches_the_entire_previous_wire_at_the_size_gate() {
    use crate::{
        contracts::WorkflowToolResultBinding,
        domain::{ToolCall, new_call_id},
    };

    for (rows, bytes) in [(9, 131_072), (10, 65_535), (10, 65_536), (24, 256 * 1024)] {
        let mut request = checkpoint_request(
            (0..rows)
                .map(|index| {
                    let role = if index % 2 == 0 {
                        MessageRole::User
                    } else {
                        MessageRole::Assistant
                    };
                    CanonicalMessage::text(role, format!("row {index}\n\"🦀"))
                        .with_metadata(json!({"sequence": index}))
                })
                .collect(),
        );
        let SessionStorageRequest::Commit { commit } = &mut request else {
            unreachable!()
        };
        let JournalEntry::HistoryMutated(change) = &mut commit.entry else {
            unreachable!()
        };
        change
            .tool_results
            .push(WorkflowToolResultBinding::new(ToolCall::new(
                new_call_id(),
                "read_file",
                json!({"path": "данные.txt"}),
            )));
        let padding = bytes - serde_json::to_vec(&commit.entry).unwrap().len();
        let JournalEntry::HistoryMutated(change) = &mut commit.entry else {
            unreachable!()
        };
        change.messages[0].metadata["sequence"] =
            serde_json::Value::String("x".repeat(padding - 1));
        let SessionStorageRequest::Commit { commit } = &request else {
            unreachable!()
        };
        let body = serde_json::to_vec(&commit.entry).unwrap();
        assert_eq!(body.len(), bytes);
        let actual = super::prefix_request(&request, commit);
        if rows < 10 || bytes < 65_536 {
            assert!(actual.is_none());
            continue;
        }
        let (actual, digest) = actual.unwrap();
        let expected_digest = crate::digest_hex::sha256(&body);
        let mut expected = serde_json::to_value(&request).unwrap();
        let archived: Vec<_> = expected["commit"]["entry"]["payload"]["messages"]
            .as_array_mut()
            .unwrap()
            .drain(..rows - 2)
            .enumerate()
            .map(|(index, mut row)| (index, row["id"].take()))
            .collect();
        expected["prefix"] = json!({"references": archived, "entry_sha256": expected_digest});
        assert_eq!(digest, expected_digest);
        assert_eq!(
            serde_json::to_vec(&actual).unwrap(),
            serde_json::to_vec(&expected).unwrap()
        );
        assert_eq!(body, serde_json::to_vec(&commit.entry).unwrap());
    }
}

#[tokio::test]
async fn compact_commit_ack_reconstructs_only_the_negotiated_and_verified_entry() {
    let request = checkpoint_request(
        (0..12)
            .map(|_| CanonicalMessage::text(MessageRole::User, "x".repeat(8192)))
            .collect(),
    );
    let SessionStorageRequest::Commit { commit } = &request else {
        unreachable!()
    };
    let entry = commit.entry.clone();
    let entry_sha256 = crate::digest_hex::json_sha256_hex(&entry).unwrap();

    for mode in [
        "compact",
        "full",
        "unnegotiated",
        "wrong_entry",
        "wrong_revision",
        "prefix",
        "miss",
    ] {
        let root = tempfile::tempdir().unwrap();
        let config = config(
            root.path(),
            json!({
                "commit_reply": mode,
                "journal_schema": JOURNAL_SCHEMA_VERSION,
                "entry_sha256": entry_sha256,
            }),
        );
        let storage = ModuleCatalog::selected_session_storage(&config, root.path())
            .unwrap()
            .unwrap();
        let response = storage.execute_borrowed(&request).await;
        match mode {
            "compact" | "full" | "prefix" | "miss" => {
                let SessionStorageResponse::Committed { ack } = response.unwrap() else {
                    panic!("expected a committed entry");
                };
                assert_eq!(ack.record.entry == entry, mode != "full");
            }
            "unnegotiated" => assert!(
                response
                    .unwrap_err()
                    .to_string()
                    .contains("unnegotiated compact storage ACK")
            ),
            "wrong_entry" => assert!(response.unwrap_err().to_string().contains("entry differs")),
            "wrong_revision" => assert!(
                response
                    .unwrap_err()
                    .to_string()
                    .contains("wrong history revision")
            ),
            _ => unreachable!(),
        }
    }
}
