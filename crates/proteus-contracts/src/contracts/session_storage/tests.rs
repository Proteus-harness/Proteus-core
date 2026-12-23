use super::*;
use crate::{
    domain::{ToolResult, new_record_id, new_session_id, new_thread_id},
    model_standard::MessageRole,
    storage::journal::{
        HistoryMutated, HistoryMutationKind, JOURNAL_SCHEMA_VERSION, ToolResultRecorded,
        TurnSettled, TurnSettlementStatus,
    },
};

fn session() -> SessionLocator {
    SessionLocator {
        session_id: new_session_id(),
        key: "opaque-storage-key".into(),
    }
}

fn snapshot() -> StorageSnapshot {
    StorageSnapshot {
        session: session(),
        snapshot_id: "immutable-prefix".into(),
        revision: StorageRevision {
            session_seq: 2,
            history_revision: 1,
        },
        content_sha256: "a".repeat(64),
    }
}

fn commit_fixture() -> (StorageCommit, StorageCommitAck) {
    let operation_id = new_record_id();
    let session = session();
    let entry = JournalEntry::HistoryMutated(HistoryMutated {
        previous_revision: 0,
        new_revision: 1,
        mutation: HistoryMutationKind::Append,
        messages: vec![CanonicalMessage::text(MessageRole::User, "canonical user")],
        compaction: None,
        tool_results: vec![],
    });
    let attribution = StorageRecordAttribution {
        execution_id: None,
        thread_id: Some(new_thread_id()),
        turn_id: None,
    };
    let commit = StorageCommit {
        lease: StorageWriterLease {
            session: session.clone(),
            token: Uuid::new_v4(),
            generation: Uuid::new_v4(),
        },
        operation_id,
        expected: StorageRevision::default(),
        timestamp_ms: 42,
        attribution,
        entry: entry.clone(),
    };
    let ack = StorageCommitAck {
        operation_id,
        revision: StorageRevision {
            session_seq: 1,
            history_revision: 1,
        },
        record: JournalRecord {
            schema_version: JOURNAL_SCHEMA_VERSION,
            record_id: operation_id,
            session_seq: 1,
            timestamp_ms: 42,
            session_id: session.session_id,
            execution_id: None,
            thread_id: attribution.thread_id,
            turn_id: None,
            entry,
        },
    };
    (commit, ack)
}

#[test]
fn durable_ack_is_bound_to_the_requested_record_and_both_revisions() {
    let (commit, ack) = commit_fixture();
    let request = SessionStorageRequest::Commit { commit };
    request
        .validate_response(&SessionStorageResponse::Committed { ack: ack.clone() })
        .unwrap();
    for variant in 0..5 {
        let mut wrong = ack.clone();
        match variant {
            0 => wrong.operation_id = new_record_id(),
            1 => wrong.record.session_id = new_session_id(),
            2 => wrong.record.session_seq += 1,
            3 => wrong.revision.history_revision += 1,
            _ => wrong.record.thread_id = Some(new_thread_id()),
        }
        assert!(
            request
                .validate_response(&SessionStorageResponse::Committed { ack: wrong })
                .is_err()
        );
    }
    assert!(
        request
            .validate_response(&SessionStorageResponse::Done)
            .is_err()
    );
}

#[test]
fn commit_ack_allows_only_history_changes_caused_by_the_record_kind() {
    let (mut commit, mut ack) = commit_fixture();
    commit.expected = StorageRevision {
        session_seq: 16,
        history_revision: 7,
    };
    ack.record.session_seq = 17;
    ack.revision.session_seq = 17;
    let result = ToolResultRecorded {
        result: ToolResult::ok("call".into(), "captured output"),
    };
    for (entry, valid) in [
        (JournalEntry::ToolEffectRecorded(result.clone()), 7..=7),
        (JournalEntry::ToolResultRecorded(result), 7..=8),
        (
            JournalEntry::TurnSettled(TurnSettled {
                status: TurnSettlementStatus::Canceled,
                output: None,
                error: None,
            }),
            7..=17,
        ),
    ] {
        commit.entry = entry.clone();
        ack.record.entry = entry;
        let request = SessionStorageRequest::Commit {
            commit: commit.clone(),
        };
        for history_revision in [6, 7, 8, 9, 17, 18] {
            ack.revision.history_revision = history_revision;
            let accepted =
                request.validate_response(&SessionStorageResponse::Committed { ack: ack.clone() });
            assert_eq!(accepted.is_ok(), valid.contains(&history_revision));
            assert_eq!(
                commit.validate_acknowledgement(&ack).is_ok(),
                accepted.is_ok()
            );
        }
    }
}

#[test]
fn fixed_prefix_pages_reject_nonadvancing_cursors_and_another_snapshot() {
    let snapshot = snapshot();
    let request = SessionStorageRequest::ReadRecords {
        snapshot: snapshot.clone(),
        after_seq: 1,
        limit: 1,
    };
    let (_, mut ack) = commit_fixture();
    ack.record.session_id = snapshot.session.session_id;
    ack.record.session_seq = 2;
    let page = StorageRecordPage {
        snapshot: snapshot.clone(),
        records: vec![ack.record],
        next_after_seq: None,
    };
    request
        .validate_response(&SessionStorageResponse::Records { page: page.clone() })
        .unwrap();
    let mut wrong = page.clone();
    wrong.snapshot.snapshot_id.push('!');
    assert!(
        request
            .validate_response(&SessionStorageResponse::Records { page: wrong })
            .is_err()
    );
    let empty = StorageRecordPage {
        snapshot,
        records: vec![],
        next_after_seq: Some(1),
    };
    assert!(
        request
            .validate_response(&SessionStorageResponse::Records { page: empty })
            .is_err()
    );
}

#[test]
fn display_pages_allow_skipped_diagnostics_and_still_require_progress() {
    let mut snapshot = snapshot();
    snapshot.revision.session_seq = 3;
    let (_, mut ack) = commit_fixture();
    ack.record.session_id = snapshot.session.session_id;
    ack.record.session_seq = 2;
    let display = SessionStorageRequest::ReadDisplayRecords {
        snapshot: snapshot.clone(),
        after_seq: 0,
        limit: 1,
    };
    let page = StorageRecordPage {
        snapshot: snapshot.clone(),
        records: vec![ack.record],
        next_after_seq: None,
    };
    display
        .validate_response(&SessionStorageResponse::Records { page: page.clone() })
        .unwrap();
    let replay = SessionStorageRequest::ReadRecords {
        snapshot: snapshot.clone(),
        after_seq: 0,
        limit: 1,
    };
    assert!(
        replay
            .validate_response(&SessionStorageResponse::Records { page })
            .is_err()
    );
    let stalled = StorageRecordPage {
        snapshot,
        records: vec![],
        next_after_seq: Some(0),
    };
    assert!(
        display
            .validate_response(&SessionStorageResponse::Records { page: stalled })
            .is_err()
    );
}

#[test]
fn storage_wire_is_strict_and_requests_are_bounded() {
    let (commit, _) = commit_fixture();
    let value = serde_json::to_value(SessionStorageRequest::Commit { commit }).unwrap();
    let mut unknown = value.clone();
    unknown["commit"]["entry"]["payload"]["legacy"] = serde_json::json!(true);
    assert!(serde_json::from_value::<SessionStorageRequest>(unknown).is_err());
    serde_json::from_value::<SessionStorageRequest>(value).unwrap();
    assert!(
        SessionStorageRequest::ReadRecords {
            snapshot: snapshot(),
            after_seq: 0,
            limit: 0
        }
        .validate()
        .is_err()
    );
    assert!(
        SessionStorageRequest::ReadRecords {
            snapshot: snapshot(),
            after_seq: 0,
            limit: SESSION_STORAGE_MAX_PAGE_RECORDS + 1
        }
        .validate()
        .is_err()
    );
    assert!(
        SessionStorageRequest::ReadMetadata {
            session: session(),
            key: "../another-session".into()
        }
        .validate()
        .is_err()
    );
    let (commit, _) = commit_fixture();
    let metadata = SessionStorageRequest::CompareExchangeMetadata {
        lease: commit.lease,
        operation_id: Uuid::new_v4(),
        key: "selection".into(),
        expected_etag: None,
        value: Some(serde_json::json!({"model":"selected"})),
    };
    assert!(
        metadata
            .validate_response(&SessionStorageResponse::Metadata { document: None })
            .is_err()
    );
}

#[test]
fn journal_wire_roundtrip_preserves_existing_canonical_payload_and_schema() {
    let (_, ack) = commit_fixture();
    let encoded = serde_json::to_value(&ack.record).unwrap();
    assert_eq!(encoded["schema_version"], 21);
    let decoded: JournalRecord = serde_json::from_value(encoded).unwrap();
    let payload = decoded.entry.payload_value().unwrap();
    let from_payload = JournalEntry::from_kind_and_bytes(
        decoded.entry.kind(),
        &serde_json::to_vec(&payload).unwrap(),
    )
    .unwrap();
    assert_eq!(from_payload, ack.record.entry);
    assert_eq!(decoded, ack.record);
}

#[test]
fn prefix_comparison_is_session_bound_and_cache_read_can_request_stale_data() {
    let current = snapshot();
    let mut prefix = current.clone();
    prefix.snapshot_id = "expired-handle-with-known-fingerprint".into();
    prefix.revision.session_seq = 1;
    let comparison = SessionStorageRequest::CompareSnapshots {
        snapshot: current.clone(),
        prefix: prefix.clone(),
    };
    comparison.validate().unwrap();
    comparison
        .validate_response(&SessionStorageResponse::SnapshotPrefix { matches: true })
        .unwrap();
    prefix.session.session_id = new_session_id();
    assert!(
        SessionStorageRequest::CompareSnapshots {
            snapshot: current.clone(),
            prefix
        }
        .validate()
        .is_err()
    );
    let cache = SessionStorageRequest::ReadCache {
        session: current.session.clone(),
        key: "view-head".into(),
        source: None,
    };
    cache.validate().unwrap();
    cache
        .validate_response(&SessionStorageResponse::Metadata {
            document: Some(StorageMetadataDocument {
                etag: "old-generation".into(),
                value: serde_json::json!({"source": current, "stale": true}),
            }),
        })
        .unwrap();
    assert!(
        SessionStorageRequest::WriteCache {
            session: session(),
            key: "view-head".into(),
            source: snapshot(),
            value: serde_json::Value::Null
        }
        .validate()
        .is_err()
    );
}

#[test]
fn record_page_byte_budget_is_bounded_without_rejecting_one_large_record() {
    let (_, mut ack) = commit_fixture();
    let JournalEntry::HistoryMutated(mutation) = &mut ack.record.entry else {
        unreachable!()
    };
    mutation.messages = vec![CanonicalMessage::text(
        MessageRole::User,
        "x".repeat(3 * 1024 * 1024),
    )];
    let mut snapshot = snapshot();
    snapshot.session.session_id = ack.record.session_id;
    snapshot.revision.session_seq = 1;
    let request = SessionStorageRequest::ReadRecords {
        snapshot: snapshot.clone(),
        after_seq: 0,
        limit: 2,
    };
    let mut response = SessionStorageResponse::Records {
        page: StorageRecordPage {
            snapshot,
            records: vec![ack.record],
            next_after_seq: None,
        },
    };
    request.validate_response(&response).unwrap();

    let SessionStorageResponse::Records { page } = &mut response else {
        unreachable!()
    };
    let mut second = page.records[0].clone();
    second.record_id = new_record_id();
    second.session_seq = 2;
    page.snapshot.revision.session_seq = 2;
    page.records.push(second);
    let request = SessionStorageRequest::ReadRecords {
        snapshot: page.snapshot.clone(),
        after_seq: 0,
        limit: 2,
    };
    assert_eq!(
        request
            .validate_response(&response)
            .unwrap_err()
            .to_string(),
        "storage record page exceeds its byte budget",
    );
}

#[test]
fn cache_write_receipt_binds_content_without_echoing_the_projection() {
    let source = snapshot();
    let value = serde_json::json!({"z":2,"a":[1,true]});
    let etag = storage_value_etag(&value).unwrap();
    assert_eq!(
        etag,
        "cab2365c93b4de12e8e2b0ec8b7a41a801a294b46c571adfdf87eed1d2342b2a"
    );
    let request = SessionStorageRequest::WriteCache {
        session: source.session.clone(),
        key: "header".into(),
        source,
        value,
    };
    request
        .validate_response(&SessionStorageResponse::CacheWritten { etag: Some(etag) })
        .unwrap();
    request
        .validate_response(&SessionStorageResponse::CacheWritten { etag: None })
        .unwrap();
    assert!(
        request
            .validate_response(&SessionStorageResponse::CacheWritten {
                etag: Some("wrong-value".into())
            })
            .is_err()
    );
    assert!(
        request
            .validate_response(&SessionStorageResponse::Metadata { document: None })
            .is_err()
    );
}

#[test]
fn writer_model_context_request_roundtrips_and_accepts_only_model_context_response() {
    let request = SessionStorageRequest::ReadWriterModelContextBeforeTurn {
        lease: StorageWriterLease {
            session: session(),
            token: Uuid::new_v4(),
            generation: Uuid::new_v4(),
        },
        turn_id: crate::domain::new_turn_id(),
    };
    request.validate().unwrap();
    let encoded = serde_json::to_value(&request).unwrap();
    assert_eq!(
        encoded["operation"],
        "read_writer_model_context_before_turn"
    );
    assert_eq!(
        serde_json::from_value::<SessionStorageRequest>(encoded).unwrap(),
        request
    );
    request
        .validate_response(&SessionStorageResponse::ModelContext {
            observations: vec![],
        })
        .unwrap();
    assert!(
        request
            .validate_response(&SessionStorageResponse::Done)
            .is_err()
    );
}

#[test]
fn descriptor_catalogs_are_workspace_bound_and_cannot_substitute_verified_summaries() {
    let workspace = std::env::current_dir().unwrap().join("work");
    let descriptor = StorageSessionDescriptor {
        session: session(),
        parent_session_id: None,
        workspace_path: workspace.clone(),
        local_path: Some("/sessions/one".into()),
        record_location: None,
        created_at_ms: 1,
        updated_at_ms: 2,
    };
    let mut other = descriptor.clone();
    other.workspace_path = "/other".into();
    for request in [
        SessionStorageRequest::ListCandidates {
            config_root: "/config".into(),
            workspace_path: Some(workspace.clone()),
        },
        SessionStorageRequest::CheckWorkspace {
            config_root: "/config".into(),
            workspace_path: workspace,
        },
    ] {
        request.validate().unwrap();
        request
            .validate_response(&SessionStorageResponse::Candidates {
                sessions: vec![descriptor.clone()],
            })
            .unwrap();
        for response in [
            SessionStorageResponse::Candidates {
                sessions: vec![descriptor.clone(), descriptor.clone()],
            },
            SessionStorageResponse::Candidates {
                sessions: vec![other.clone()],
            },
            SessionStorageResponse::Sessions { sessions: vec![] },
        ] {
            assert!(request.validate_response(&response).is_err());
        }
    }
}

#[test]
fn workspace_health_requires_an_absolute_workspace_path() {
    let request = SessionStorageRequest::CheckWorkspace {
        config_root: "/config".into(),
        workspace_path: "workspace".into(),
    };
    assert!(request.validate().is_err());
}

#[test]
fn cache_write_ack_only_needs_the_digest_for_a_positive_write() {
    for response in [
        SessionStorageResponse::CacheWritten { etag: None },
        SessionStorageResponse::Done,
    ] {
        let expected_ok = matches!(response, SessionStorageResponse::CacheWritten { .. });
        let result = response.validate_cache_write_ack(|| panic!("no write to compare"));
        assert_eq!(result.is_ok(), expected_ok);
    }
    let written = SessionStorageResponse::CacheWritten {
        etag: Some("digest".into()),
    };
    assert!(
        written
            .validate_cache_write_ack(|| Ok("digest".into()))
            .is_ok()
    );
    assert!(
        written
            .validate_cache_write_ack(|| Ok("other".into()))
            .is_err()
    );
}

#[test]
fn usage_summary_checks_the_pin_query_coverage_and_bucket_totals() {
    use crate::contracts::ModelCallOrigin;
    use crate::domain::{ModelRef, ModelRequestUsage, ModelUsageStatus, new_exchange_id};
    use crate::model_standard::TokenUsage;
    use serde_json::json;

    let pin = snapshot();
    let query = UsageSummaryQuery {
        window: 1,
        split: 90,
        models: vec!["fixture".into()],
    };
    let mut row = ModelRequestUsage {
        exchange_id: new_exchange_id(),
        turn_id: None,
        model: ModelRef::new("provider", "fixture"),
        origin: ModelCallOrigin::Direct,
        started_at_ms: 0,
        finished_at_ms: Some(1),
        status: ModelUsageStatus::Completed,
        finish_reason: None,
        usage: Some(
            TokenUsage::new(100, 5)
                .with_cached_input_tokens(Some(60))
                .with_cache_creation_input_tokens(Some(10)),
        ),
        message_count: 1,
        tool_count: 0,
        reasoning_effort: None,
        max_output_tokens: None,
    };
    let first = row.clone();
    row.exchange_id = new_exchange_id();
    row.usage = None;
    row.finished_at_ms = None;
    row.status = ModelUsageStatus::Unfinished;
    let totals = query.summarize(&[first, row]);
    let wire = json!(UsageSummaryReply {
        snapshot: pin.clone(),
        query: query.clone(),
        totals
    });
    let check = |wire| {
        serde_json::from_value::<UsageSummaryReply>(wire)
            .unwrap()
            .checked(&pin, &query)
    };
    assert!(check(wire.clone()).is_ok());
    assert_eq!(wire["totals"]["cache_unmeasured"], 1);
    assert_eq!(wire["totals"]["recent"]["n"], 0);
    assert_eq!(wire["totals"]["groups"][0]["fresh"], 30);
    assert_eq!(wire["totals"]["groups"][0]["long"], true);
    for (path, value) in [
        ("/snapshot/snapshot_id", json!("another")),
        ("/query/window", json!(2)),
        ("/totals/requests", json!(3)),
        ("/totals/cache_hits", json!(101)),
        ("/totals/last", json!(0.5)),
        ("/totals/mean/sum", json!(1.2)),
        ("/totals/groups/0/model", json!("unrequested")),
        ("/totals/groups/0/fresh", json!(31)),
        ("/totals/groups/0/output", json!(6)),
    ] {
        let mut changed = wire.clone();
        *changed.pointer_mut(path).unwrap() = value;
        assert!(check(changed).is_err(), "{path}");
    }
}
