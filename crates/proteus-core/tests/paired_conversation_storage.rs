#![cfg(unix)]
use std::{fs, path::PathBuf};

use proteus_contracts::{
    contracts::StorageRevision,
    domain::{ExecutionId, new_record_id},
    record_store::conversation::{
        AttemptOwner, BoundedBody, ExpectedHead, Launch, Operation, Outcome,
    },
};
use proteus_core::process_adapters::ConversationClient;
use proteus_kernel::CancellationToken;
use serde::Deserialize;
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PreparedReceipt {
    source_revision: StorageRevision,
    rows: u64,
    launch: Launch,
}

#[tokio::test]
#[ignore = "requires the packaged conversation worker and a fresh prepared legacy session"]
async fn real_worker_continues_prepared_history_and_cold_reads_the_same_terminal() {
    let worker =
        PathBuf::from(std::env::var_os("PROTEUS_TEST_CONVERSATION_WORKER").expect("worker"))
            .canonicalize()
            .unwrap();
    let prepared = PathBuf::from(
        std::env::var_os("PROTEUS_TEST_PREPARED_CONVERSATION").expect("prepared session"),
    )
    .canonicalize()
    .unwrap();
    let receipt: PreparedReceipt =
        serde_json::from_slice(&fs::read(prepared.join("prepared-conversation.json")).unwrap())
            .unwrap();
    let launch = receipt.launch;
    let predecessor = launch.expected_revision();
    assert!(receipt.rows > 0);
    assert_eq!(receipt.rows, receipt.source_revision.session_seq);
    assert_eq!(
        predecessor.history_revision,
        receipt.source_revision.history_revision
    );
    assert_eq!(predecessor.session_seq, 0);

    let writer = ConversationClient::connect(&worker, &prepared, launch.clone()).unwrap();
    let owner = AttemptOwner {
        opened_id: new_record_id(),
        execution_id: ExecutionId::from_uuid(Uuid::new_v4()),
        terminal_operation_id: new_record_id(),
    };
    let open = Operation::Open {
        owner,
        predecessor,
        body: BoundedBody::new(r#"{"input":"continue prepared session"}"#.into()).unwrap(),
    };
    let canceled = CancellationToken::new();
    canceled.cancel();
    assert!(
        writer
            .open_or_record(open.clone(), &canceled)
            .await
            .is_err()
    );
    assert_eq!(
        writer.terminal_status(owner).await.unwrap(),
        Outcome::Absent { owner }
    );

    let running = CancellationToken::new();
    assert_eq!(
        writer.open_or_record(open, &running).await.unwrap(),
        Outcome::Opened { owner, predecessor },
    );
    let fact_id = new_record_id();
    assert!(matches!(
        writer.open_or_record(Operation::Fact {
            owner,
            fact_id,
            prior_count: 0,
            body: BoundedBody::new(r#"{"fact":"synthetic result evidence"}"#.into()).unwrap(),
        }, &running).await.unwrap(),
        Outcome::FactStored { owner: actual, fact_id: stored, fact_count: 1, .. }
            if actual == owner && stored == fact_id,
    ));
    let body = BoundedBody::new(r#"{"response":"committed conversation result"}"#.into()).unwrap();
    let Outcome::Finished { terminal } = writer
        .finish_admitted(Operation::Finish {
            owner,
            predecessor,
            fact_count: 1,
            next_history_revision: predecessor.history_revision + 1,
            body: body.clone(),
        })
        .await
        .unwrap()
    else {
        panic!("the prepared receiver did not commit");
    };
    assert_eq!(terminal.body, body);
    assert_eq!(terminal.receipt.owner, owner);
    drop(writer);

    assert!(ConversationClient::connect(&worker, &prepared, launch.clone()).is_err());
    let expected_head = ExpectedHead::Terminal {
        receipt: terminal.receipt.clone(),
    };
    let reader = ConversationClient::connect(
        &worker,
        &prepared,
        Launch {
            expected_head,
            ..launch
        },
    )
    .unwrap();
    assert_eq!(
        reader.terminal_status(owner).await.unwrap(),
        Outcome::Committed { terminal }
    );
}
