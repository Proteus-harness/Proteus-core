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

const WORKER: &str = r#"import json, sys
log = sys.argv[1]
init = json.loads(sys.stdin.readline())
binding = init['params']
config = binding['exports'][0]['module_config']
mode = config.get('commit_reply')
feature = 'compact_commit_ack'
exports = [{ 'slot': e['slot'], 'module_id': e['module_id'],
 'contract_version': e['contract_version'], 'composition': e['composition'],
 'module_features': [feature, 'commit_prefix_v1'] if mode == 'miss' else [feature] if mode in ('compact','wrong_entry','wrong_revision') and feature in e['host_features'] else [],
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
    result = {'result':'done'} if bad else {'result':'sessions','sessions':[]}
    if mode:
        commit = req['params']['params']['commit']
        if mode == 'miss':
            suffix = req['params']['params'].get('prefix')
            messages = commit['entry']['payload']['messages']
            if suffix:
                assert len(suffix['references']) == 10 and len(messages) == 2
                first = commit['operation_id']
                print(json.dumps({'jsonrpc':'2.0','id':req['id'],'result':{'result':'prefix_miss'}}), flush=True)
                continue
            assert len(messages) == 12 and commit['operation_id'] == first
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

#[tokio::test]
async fn compact_commit_ack_reconstructs_only_the_negotiated_and_verified_entry() {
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
            messages: (0..12)
                .map(|_| CanonicalMessage::text(MessageRole::User, "x".repeat(8192)))
                .collect(),
            compaction: None,
            tool_results: Vec::new(),
        }),
    };
    let entry = commit.entry.clone();
    let request = SessionStorageRequest::Commit { commit };
    let entry_sha256 = crate::digest_hex::json_sha256_hex(&entry).unwrap();

    for mode in [
        "compact",
        "full",
        "unnegotiated",
        "wrong_entry",
        "wrong_revision",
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
            "compact" | "full" | "miss" => {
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
