use std::{collections::VecDeque, sync::Mutex};

use async_trait::async_trait;
use proteus_contracts::{
    contracts::SessionLocator, domain::ExecutionId, model_standard::MessageRole,
    storage::journal::JOURNAL_SCHEMA_VERSION,
};
use uuid::Uuid;

use super::*;

const START: StorageRevision = StorageRevision {
    session_seq: 4,
    history_revision: 2,
};

enum Step {
    Acquire(u128, StorageRevision),
    LoseCommit(ProcessInvocationFailure),
    RejectLease,
    Commit,
    Missing,
    Found,
    Unknown,
    Release,
}

struct Script {
    steps: VecDeque<Step>,
    submitted: Option<StorageCommit>,
}

impl Script {
    fn remember_commit(&mut self, commit: StorageCommit) {
        if let Some(mut expected) = self.submitted.clone() {
            assert_ne!(commit.lease.token, expected.lease.token);
            expected.lease = commit.lease.clone();
            assert_eq!(commit, expected);
        }
        self.submitted = Some(commit);
    }

    fn ack(&self) -> StorageCommitAck {
        let commit = self.submitted.as_ref().expect("commit was attempted");
        StorageCommitAck {
            operation_id: commit.operation_id,
            revision: StorageRevision {
                session_seq: commit.expected.session_seq + 1,
                history_revision: commit.expected.history_revision + 1,
            },
            record: JournalRecord {
                schema_version: JOURNAL_SCHEMA_VERSION,
                record_id: commit.operation_id,
                session_seq: commit.expected.session_seq + 1,
                timestamp_ms: commit.timestamp_ms,
                session_id: commit.lease.session.session_id,
                execution_id: commit.attribution.execution_id,
                thread_id: commit.attribution.thread_id,
                turn_id: commit.attribution.turn_id,
                entry: commit.entry.clone(),
            },
        }
    }
}

struct Fixture(Mutex<Script>);

#[async_trait]
impl SessionStorage for Fixture {
    async fn execute(&self, request: Request) -> Result<Response> {
        self.execute_blocking(request)
    }

    fn execute_blocking(&self, request: Request) -> Result<Response> {
        let mut script = self.0.lock().unwrap();
        let step = script
            .steps
            .pop_front()
            .expect("unexpected storage request");
        match (step, request) {
            (Step::Acquire(token, revision), Request::AcquireWriter { session }) => {
                Ok(Response::Writer {
                    lease: StorageWriterLease {
                        session,
                        token: Uuid::from_u128(token),
                        // Durable generation stays fixed across a worker reset.
                        generation: Uuid::from_u128(99),
                    },
                    revision,
                })
            }
            (Step::LoseCommit(failure), Request::Commit { commit }) => {
                script.remember_commit(commit);
                Err(ProcessInvocationError::new("jsonl", "execute", failure).into())
            }
            (Step::RejectLease, Request::Commit { commit }) => {
                script.remember_commit(commit);
                Err(SessionStorageFailure::InvalidWriterLease.into())
            }
            (Step::Commit, Request::Commit { commit }) => {
                script.remember_commit(commit);
                Ok(Response::Committed { ack: script.ack() })
            }
            (
                step @ (Step::Missing | Step::Found | Step::Unknown),
                Request::CommitStatus {
                    session,
                    operation_id,
                },
            ) => {
                let commit = script.submitted.as_ref().expect("commit was attempted");
                assert_eq!(session, commit.lease.session);
                assert_eq!(operation_id, commit.operation_id);
                match step {
                    Step::Found => Ok(Response::CommitStatus {
                        ack: Some(script.ack()),
                    }),
                    Step::Missing => Ok(Response::CommitStatus { ack: None }),
                    _ => bail!("status unavailable"),
                }
            }
            (Step::Release, Request::ReleaseWriter { .. }) => Ok(Response::Done),
            _ => panic!("unexpected operation in recovery sequence"),
        }
    }
}

fn collateral_loss() -> Step {
    Step::LoseCommit(ProcessInvocationFailure::ComponentLost(
        ComponentFailure::CancelGrace,
    ))
}

async fn run_commit(steps: impl IntoIterator<Item = Step>) -> Result<JournalRecord> {
    let fixture = Arc::new(Fixture(Mutex::new(Script {
        steps: [Step::Acquire(1, START)].into_iter().chain(steps).collect(),
        submitted: None,
    })));
    let mut writer = RemoteWriter::new(
        fixture.clone(),
        SessionLocator {
            session_id: Uuid::from_u128(42),
            key: "recovery-fixture".into(),
        },
    );
    let attribution = StorageRecordAttribution {
        execution_id: Some(ExecutionId::from_uuid(Uuid::from_u128(9))),
        thread_id: Some(Uuid::from_u128(10)),
        turn_id: Some(Uuid::from_u128(11)),
    };
    let entry = JournalEntry::HistoryMutated(HistoryMutated {
        previous_revision: START.history_revision,
        new_revision: START.history_revision + 1,
        mutation: HistoryMutationKind::Append,
        messages: vec![CanonicalMessage::text(
            MessageRole::User,
            "immutable payload",
        )],
        compaction: None,
        tool_results: Vec::new(),
    });
    let result = writer.commit(attribution, entry).await;
    drop(writer);
    let script = fixture.0.lock().unwrap();
    assert!(
        script.steps.is_empty(),
        "recovery ended before an expected operation"
    );
    if let Ok(record) = &result {
        assert_eq!(record, &script.ack().record);
    }
    result
}

#[tokio::test]
async fn absent_commit_after_collateral_loss_reuses_the_original_operation_with_a_fresh_lease() {
    run_commit([
        collateral_loss(),
        Step::Missing,
        Step::Acquire(2, START),
        Step::Commit,
        Step::Release,
    ])
    .await
    .unwrap();
}

#[tokio::test]
async fn stale_lease_replays_the_original_commit_without_a_status_scan() {
    run_commit([
        Step::RejectLease,
        Step::Acquire(2, START),
        Step::Commit,
        Step::Release,
    ])
    .await
    .unwrap();
}

#[tokio::test]
async fn stale_lease_recovery_requires_an_unchanged_revision_and_a_new_token() {
    let newer = StorageRevision {
        session_seq: START.session_seq + 1,
        ..START
    };
    for (token, revision, reason) in [
        (2, newer, "writer revision changed"),
        (1, START, "writer did not renew its token"),
    ] {
        let error = run_commit([
            Step::RejectLease,
            Step::Acquire(token, revision),
            Step::Release,
        ])
        .await
        .unwrap_err();
        assert!(error.to_string().contains(reason));
    }
}

#[tokio::test]
async fn lost_ack_during_stale_lease_recovery_still_checks_the_original_operation() {
    run_commit([
        Step::RejectLease,
        Step::Acquire(2, START),
        collateral_loss(),
        Step::Found,
    ])
    .await
    .unwrap();
}

#[tokio::test]
async fn committed_operation_survives_a_lost_ack_without_repeating_the_commit() {
    run_commit([collateral_loss(), Step::Found]).await.unwrap();
}

#[tokio::test]
async fn recovery_refuses_to_write_if_the_new_lease_returns_a_different_revision() {
    let newer = StorageRevision {
        session_seq: START.session_seq + 1,
        ..START
    };
    let error = run_commit([
        collateral_loss(),
        Step::Missing,
        Step::Acquire(2, newer),
        Step::Release,
    ])
    .await
    .unwrap_err();
    assert!(error.to_string().contains("writer revision changed"));
}

#[tokio::test]
async fn unknown_status_or_individual_timeout_does_not_authorize_a_retry() {
    let error = run_commit([collateral_loss(), Step::Unknown])
        .await
        .unwrap_err();
    assert!(error.to_string().contains("status unavailable"));
    let error = run_commit([
        Step::LoseCommit(ProcessInvocationFailure::TimedOut),
        Step::Missing,
        Step::Release,
    ])
    .await
    .unwrap_err();
    assert!(error.to_string().contains("operation not found"));
}

#[tokio::test]
async fn loss_during_the_single_retry_still_checks_for_a_committed_record() {
    run_commit([
        collateral_loss(),
        Step::Missing,
        Step::Acquire(2, START),
        collateral_loss(),
        Step::Found,
    ])
    .await
    .unwrap();
    let error = run_commit([
        collateral_loss(),
        Step::Missing,
        Step::Acquire(2, START),
        collateral_loss(),
        Step::Missing,
    ])
    .await
    .unwrap_err();
    assert!(error.to_string().contains("operation not found"));
}
