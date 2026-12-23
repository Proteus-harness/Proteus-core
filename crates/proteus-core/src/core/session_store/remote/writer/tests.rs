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
    ReadDisplay(StorageSnapshot),
    ReadDisplayUsage(StorageSnapshot),
    OpenDisplay(StorageSnapshot),
    ReleaseDisplay(StorageSnapshot),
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
            (
                Step::ReadDisplay(expected),
                Request::ReadConversation {
                    snapshot,
                    point: StorageHistoryPoint::Current,
                },
            ) => {
                assert_eq!(snapshot, expected);
                Ok(Response::Conversation {
                    conversation: proteus_contracts::contracts::StorageConversation {
                        messages: vec![],
                        revision: START,
                        model_context: vec![],
                    },
                })
            }
            (Step::ReadDisplayUsage(expected), Request::ReadUsage { snapshot }) => {
                assert_eq!(snapshot, expected);
                Ok(Response::Usage {
                    usage: proteus_contracts::domain::SessionUsageSnapshot {
                        session_id: snapshot.session.session_id,
                        revision: 0,
                        latest_turn_id: None,
                        requests: vec![],
                    },
                })
            }
            (Step::OpenDisplay(snapshot), Request::OpenSnapshot { session }) => {
                assert_eq!(session, snapshot.session);
                Ok(Response::Snapshot { snapshot })
            }
            (Step::ReleaseDisplay(expected), Request::ReleaseSnapshot { snapshot }) => {
                assert_eq!(snapshot, expected);
                Ok(Response::Done)
            }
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

#[tokio::test]
async fn sealed_display_never_resumes_on_discard_busy_or_changed_writer_and_rechecks_end() {
    for scenario in ["discard", "busy", "lease", "revision", "digest", "same"] {
        let fixture = Arc::new(Fixture(Mutex::new(Script {
            steps: VecDeque::new(),
            submitted: None,
        })));
        let session = SessionLocator {
            session_id: Uuid::from_u128(42),
            key: "sealed-display-fixture".into(),
        };
        let store = RemoteSessionStore::from_descriptor(
            fixture.clone(),
            proteus_contracts::contracts::StorageSessionDescriptor {
                session: session.clone(),
                parent_session_id: None,
                workspace_path: PathBuf::from("/workspace"),
                local_path: Some(PathBuf::from("/sealed-display-fixture")),
                record_location: None,
                created_at_ms: 1,
                updated_at_ms: 1,
            },
        );
        let lease = StorageWriterLease {
            session: session.clone(),
            token: Uuid::from_u128(1),
            generation: Uuid::from_u128(99),
        };
        let start = StorageSnapshot {
            session: session.clone(),
            snapshot_id: "start".into(),
            revision: StorageRevision {
                session_seq: START.session_seq - 1,
                ..START
            },
            content_sha256: format!("{:064x}", 1),
        };
        let end = StorageSnapshot {
            session,
            snapshot_id: "sealed".into(),
            revision: START,
            content_sha256: format!("{:064x}", 2),
        };
        {
            let mut writer = store.handles.writer.lock().await;
            writer.revision = START;
            writer.lease = Some(lease.clone());
            writer.begin_live_display_capture(DisplayCapture {
                start: start.clone(),
                records: DisplayRecordWriter::new().unwrap(),
            });
        }
        fixture.0.lock().unwrap().steps.extend([
            Step::OpenDisplay(end.clone()),
            Step::ReleaseDisplay(end.clone()),
        ]);
        let sealed = store.defer_display_capture().await.unwrap();
        assert_eq!(sealed.start, start);
        assert_eq!(sealed.end, end);
        let base = view::RemoteCacheSource {
            snapshot: start.clone(),
        };
        assert!(!store.has_live_display_writer());
        assert!(fixture.0.lock().unwrap().steps.is_empty());

        match scenario {
            "discard" => drop(sealed),
            "busy" => {
                let _busy = store.handles.writer.lock().await;
                assert!(store.hydrate_display_capture(sealed, &base).is_none());
            }
            "lease" | "revision" => {
                {
                    let mut writer = store.handles.writer.lock().await;
                    if scenario == "lease" {
                        writer.lease.as_mut().unwrap().generation = Uuid::from_u128(100);
                    } else {
                        writer.revision.session_seq += 1;
                    }
                }
                assert!(store.hydrate_display_capture(sealed, &base).is_none());
            }
            "digest" | "same" => {
                let mut tip = end.clone();
                tip.snapshot_id = "checked-again".into();
                if scenario == "digest" {
                    tip.content_sha256 = format!("{:064x}", 3);
                }
                let mut steps = vec![Step::OpenDisplay(tip.clone())];
                if scenario == "same" {
                    steps.extend([
                        Step::ReadDisplay(tip.clone()),
                        Step::ReadDisplayUsage(tip.clone()),
                    ]);
                }
                steps.push(Step::ReleaseDisplay(tip.clone()));
                fixture.0.lock().unwrap().steps.extend(steps);
                let ready = store.hydrate_display_capture(sealed, &base);
                if scenario == "same" {
                    assert_eq!(ready.unwrap().end, tip);
                } else {
                    assert!(ready.is_none());
                }
            }
            _ => unreachable!(),
        }
        assert!(fixture.0.lock().unwrap().steps.is_empty());
        fixture.0.lock().unwrap().steps.push_back(Step::Release);
        drop(store);
        assert!(fixture.0.lock().unwrap().steps.is_empty());
    }
}

#[tokio::test]
async fn accepted_destructive_history_disables_append_but_keeps_live_capture() {
    for (mutation, compaction, publishable) in [
        (HistoryMutationKind::Append, None, true),
        (HistoryMutationKind::Replace, None, false),
        (
            HistoryMutationKind::Checkpoint,
            Some(crate::domain::HistoryCompactionReport::unchanged(1, None)),
            false,
        ),
    ] {
        let fixture = Arc::new(Fixture(Mutex::new(Script {
            steps: [Step::Acquire(1, START), Step::Commit, Step::Release].into(),
            submitted: None,
        })));
        let session = SessionLocator {
            session_id: Uuid::from_u128(42),
            key: "display-veto-fixture".into(),
        };
        let mut writer = RemoteWriter::new(fixture.clone(), session.clone());
        writer.acquire().await.unwrap();
        let start = StorageSnapshot {
            session,
            snapshot_id: "capture-start".into(),
            revision: START,
            content_sha256: "0".repeat(64),
        };
        writer.display_capture = Some(DisplayCapture {
            start: start.clone(),
            records: DisplayRecordWriter::new().unwrap(),
        });
        let ack = writer
            .commit(
                StorageRecordAttribution {
                    execution_id: None,
                    thread_id: Some(Uuid::from_u128(10)),
                    turn_id: None,
                },
                JournalEntry::HistoryMutated(HistoryMutated {
                    previous_revision: START.history_revision,
                    new_revision: START.history_revision + 1,
                    mutation,
                    messages: vec![CanonicalMessage::text(MessageRole::User, "saved")],
                    compaction,
                    tool_results: Vec::new(),
                }),
            )
            .await
            .unwrap();
        assert_eq!(writer.revision.session_seq, START.session_seq + 1);
        assert!(writer.lease.is_some());
        let capture = writer.display_capture.take().expect("capture remains live");
        assert_eq!(capture.start, start);
        match capture.records.finish() {
            Some(mut staged) => {
                assert!(publishable);
                let mut rows = 0;
                staged
                    .scan(|record| {
                        assert_eq!(record, ack);
                        rows += 1;
                        Ok(())
                    })
                    .unwrap();
                assert_eq!(rows, 1);
            }
            None => assert!(!publishable),
        }
        drop(writer);
        assert!(fixture.0.lock().unwrap().steps.is_empty());
    }
}

#[tokio::test]
async fn live_display_ownership_follows_the_writer_not_mutex_contention() {
    let fixture = Arc::new(Fixture(Mutex::new(Script {
        steps: VecDeque::new(),
        submitted: None,
    })));
    let session = SessionLocator {
        session_id: Uuid::from_u128(42),
        key: "live-display-contention-fixture".into(),
    };
    let descriptor = proteus_contracts::contracts::StorageSessionDescriptor {
        session: session.clone(),
        parent_session_id: None,
        workspace_path: PathBuf::from("/workspace"),
        local_path: Some(PathBuf::from("/live-display-contention-fixture")),
        record_location: None,
        created_at_ms: 1,
        updated_at_ms: 1,
    };
    let store = RemoteSessionStore::from_descriptor(fixture.clone(), descriptor.clone());
    let peer = RemoteSessionStore::from_descriptor(fixture.clone(), descriptor);
    let start = StorageSnapshot {
        session: session.clone(),
        snapshot_id: "capture".into(),
        revision: START,
        content_sha256: "0".repeat(64),
    };
    {
        let mut writer = store.handles.writer.lock().await;
        assert!(!peer.has_live_display_writer());
        writer.lease = Some(StorageWriterLease {
            session,
            token: Uuid::from_u128(1),
            generation: Uuid::from_u128(99),
        });
        writer.revision = START;
        assert!(
            !peer.has_live_display_writer(),
            "a lease alone is not a capture"
        );
        writer.begin_live_display_capture(DisplayCapture {
            start: start.clone(),
            records: DisplayRecordWriter::new().unwrap(),
        });
        assert!(peer.has_live_display_writer());
        writer.display_capture.as_mut().unwrap().records.discard();
        assert!(
            peer.has_live_display_writer(),
            "vetoing an append is not retiring its owner"
        );
    }
    assert!(peer.has_live_display_writer());
    assert!(store.defer_display_capture().await.is_none());
    assert!(!peer.has_live_display_writer());
    {
        let mut writer = store.handles.writer.lock().await;
        writer.begin_live_display_capture(DisplayCapture {
            start,
            records: DisplayRecordWriter::new().unwrap(),
        });
        assert!(peer.has_live_display_writer());
        writer.clear_lease();
        assert!(!peer.has_live_display_writer());
        assert!(writer.display_capture.is_none());
    }
    assert!(fixture.0.lock().unwrap().steps.is_empty());
}

#[test]
fn live_usage_summary_pins_once_without_fetching_a_stale_display_or_ledger() {
    use crate::contracts::{UsageSummary, UsageSummaryQuery};

    struct Compact {
        pin: StorageSnapshot,
        pending: Mutex<VecDeque<&'static str>>,
    }
    #[async_trait]
    impl SessionStorage for Compact {
        fn supports_display_tail(&self) -> bool {
            true
        }
        fn supports_usage_summary(&self) -> bool {
            true
        }
        async fn execute(&self, request: Request) -> Result<Response> {
            self.execute_blocking(request)
        }
        fn execute_blocking(&self, request: Request) -> Result<Response> {
            match (self.pending.lock().unwrap().pop_front(), request) {
                (Some("open"), Request::OpenSnapshot { session })
                    if session == self.pin.session =>
                {
                    Ok(Response::Snapshot {
                        snapshot: self.pin.clone(),
                    })
                }
                (Some("close"), Request::ReleaseSnapshot { snapshot }) if snapshot == self.pin => {
                    Ok(Response::Done)
                }
                (Some("release"), Request::ReleaseWriter { lease })
                    if lease.session == self.pin.session =>
                {
                    Ok(Response::Done)
                }
                _ => panic!("unexpected live summary operation"),
            }
        }
        fn read_usage_summary_blocking(
            &self,
            snapshot: &StorageSnapshot,
            query: &UsageSummaryQuery,
        ) -> Result<UsageSummary> {
            assert_eq!(snapshot, &self.pin);
            assert_eq!(self.pending.lock().unwrap().pop_front(), Some("summary"));
            Ok(query.summarize(&[]))
        }
    }
    let session = SessionLocator {
        session_id: Uuid::from_u128(42),
        key: "usage-live".into(),
    };
    let backend = Arc::new(Compact {
        pin: StorageSnapshot {
            session: session.clone(),
            snapshot_id: "current".into(),
            revision: START,
            content_sha256: "a".repeat(64),
        },
        pending: Mutex::new(["open", "summary", "close", "open", "close", "release"].into()),
    });
    let store = RemoteSessionStore::from_descriptor(
        backend.clone(),
        StorageSessionDescriptor {
            session,
            parent_session_id: None,
            workspace_path: PathBuf::from("/workspace"),
            local_path: None,
            record_location: None,
            created_at_ms: 1,
            updated_at_ms: 1,
        },
    );
    let mut old = view::RemoteCacheSource {
        snapshot: backend.pin.clone(),
    };
    old.snapshot.revision.session_seq -= 1;
    old.snapshot.content_sha256 = "b".repeat(64);
    {
        let mut writer = store.handles.writer.blocking_lock();
        writer.lease = Some(StorageWriterLease {
            session: backend.pin.session.clone(),
            token: Uuid::from_u128(1),
            generation: Uuid::from_u128(99),
        });
        writer.revision = backend.pin.revision;
        writer.begin_live_display_capture(DisplayCapture {
            start: old.snapshot.clone(),
            records: DisplayRecordWriter::new().unwrap(),
        });
    }
    let query = UsageSummaryQuery {
        window: 20,
        split: 100,
        models: vec![],
    };
    let read = |source: &view::RemoteCacheSource| {
        store
            .project_usage_if_changed(source.revision().as_deref(), Some(source), &query)
            .unwrap()
    };
    let (fresh, totals) = read(&old);
    assert_eq!(fresh.snapshot, backend.pin);
    assert_eq!(totals, Some(query.summarize(&[])));
    assert_eq!(read(&fresh), (fresh, None));
    drop(store);
    assert!(backend.pending.lock().unwrap().is_empty());
}

#[test]
fn shared_handles_keep_service_and_full_locator_identity() {
    let service = || -> StorageService {
        Arc::new(Fixture(Mutex::new(Script {
            steps: VecDeque::new(),
            submitted: None,
        })))
    };
    let first = service();
    let other = service();
    let locator = SessionLocator {
        session_id: crate::domain::new_session_id(),
        key: "generation-a".into(),
    };
    let replacement = SessionLocator {
        key: "generation-b".into(),
        ..locator.clone()
    };
    let handles = shared_handles(&first, &locator);
    assert!(Arc::ptr_eq(&handles, &shared_handles(&first, &locator)));
    assert!(!Arc::ptr_eq(&handles, &shared_handles(&other, &locator)));
    assert!(!Arc::ptr_eq(
        &handles,
        &shared_handles(&first, &replacement)
    ));
    let expired = Arc::downgrade(&handles);
    drop(handles);
    assert!(expired.upgrade().is_none());
    let fresh = shared_handles(&first, &locator);
    assert!(!std::sync::Weak::ptr_eq(&expired, &Arc::downgrade(&fresh)));
}

struct PausedDisplayProbe {
    snapshot: StorageSnapshot,
    entered_open: tokio::sync::Notify,
    deliver_open: tokio::sync::Notify,
    released: tokio::sync::Notify,
}

#[async_trait]
impl SessionStorage for PausedDisplayProbe {
    async fn execute(&self, request: Request) -> Result<Response> {
        match request {
            Request::OpenSnapshot { session } => {
                assert_eq!(session, self.snapshot.session);
                // The server now owns a pin; the open response hasn't arrived.
                self.entered_open.notify_one();
                self.deliver_open.notified().await;
                Ok(Response::Snapshot {
                    snapshot: self.snapshot.clone(),
                })
            }
            Request::ReleaseSnapshot { snapshot } => {
                assert_eq!(snapshot, self.snapshot);
                self.released.notify_one();
                Ok(Response::Done)
            }
            _ => unreachable!("display probe requested unrelated state"),
        }
    }

    fn execute_blocking(&self, _: Request) -> Result<Response> {
        unreachable!("the display writer probe uses asynchronous storage")
    }
}

#[tokio::test]
async fn canceled_display_probe_cannot_strand_the_open_snapshot() {
    let session = SessionLocator {
        session_id: crate::domain::new_session_id(),
        key: "fixture".into(),
    };
    let storage = Arc::new(PausedDisplayProbe {
        snapshot: StorageSnapshot {
            session: session.clone(),
            snapshot_id: "fixture-pinned-view".into(),
            revision: START,
            content_sha256: "a".repeat(64),
        },
        entered_open: Default::default(),
        deliver_open: Default::default(),
        released: Default::default(),
    });
    let mut writer = RemoteWriter::new(storage.clone(), session);
    writer.revision = START;
    let caller = tokio::spawn(async move { writer.display_source().await });
    storage.entered_open.notified().await;
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    storage.deliver_open.notify_one();
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        storage.released.notified(),
    )
    .await
    .expect("admitted probe must release its snapshot even after its waiter canceled");
}

#[tokio::test]
async fn display_probe_releases_a_stale_snapshot_without_publishing_it() {
    let session = SessionLocator {
        session_id: crate::domain::new_session_id(),
        key: "fixture".into(),
    };
    let storage = Arc::new(PausedDisplayProbe {
        snapshot: StorageSnapshot {
            session: session.clone(),
            snapshot_id: "fixture-stale-pinned-view".into(),
            revision: StorageRevision {
                session_seq: START.session_seq + 1,
                ..START
            },
            content_sha256: "a".repeat(64),
        },
        entered_open: Default::default(),
        deliver_open: Default::default(),
        released: Default::default(),
    });
    let mut writer = RemoteWriter::new(storage.clone(), session);
    writer.revision = START;
    storage.deliver_open.notify_one();
    assert!(writer.display_source().await.is_none());
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        storage.released.notified(),
    )
    .await
    .expect("an unusable snapshot still has to be released");
}

#[tokio::test]
async fn display_probe_retries_do_not_queue_behind_a_canceled_waiter() {
    let session = SessionLocator {
        session_id: crate::domain::new_session_id(),
        key: "fixture-probe-retry".into(),
    };
    let storage = Arc::new(PausedDisplayProbe {
        snapshot: StorageSnapshot {
            session: session.clone(),
            snapshot_id: "fixture-pinned-view".into(),
            revision: START,
            content_sha256: "a".repeat(64),
        },
        entered_open: Default::default(),
        deliver_open: Default::default(),
        released: Default::default(),
    });
    let service: StorageService = storage.clone();
    let mut writer = RemoteWriter::new(service.clone(), session.clone());
    writer.revision = START;
    let caller = tokio::spawn(async move { writer.display_source().await });
    storage.entered_open.notified().await;
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());

    // A newly opened writer must see the canceled reader's in-flight probe
    // even though that reader no longer owns a writer.
    let mut writer = RemoteWriter::new(service, session);
    writer.revision = START;
    for _ in 0..32 {
        let result = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            writer.display_source(),
        )
        .await
        .expect("optional capture must not wait behind canceled capture");
        assert!(result.is_none());
    }
    storage.deliver_open.notify_one();
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        storage.released.notified(),
    )
    .await
    .expect("the original open must be released");
    storage.deliver_open.notify_one();
    let next = tokio::time::timeout(std::time::Duration::from_secs(1), writer.display_source())
        .await
        .expect("the probe gate must reopen once release completes");
    assert_eq!(next, Some(storage.snapshot.clone()));
}
