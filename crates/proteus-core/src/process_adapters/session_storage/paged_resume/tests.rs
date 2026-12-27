use super::*;
use proteus_contracts::{
    contracts::{SessionLocator, StorageConversation, StorageRevision},
    domain::{SessionUsageSnapshot, new_session_id, new_turn_id},
    model_standard::{CanonicalMessage, MessageRole},
};
use proteus_module_protocol::v1::ComponentFailure;

const REVISION: StorageRevision = StorageRevision {
    session_seq: 42,
    history_revision: 10,
};

fn request() -> Request {
    Request::Resume {
        lease: StorageWriterLease {
            session: SessionLocator {
                session_id: new_session_id(),
                key: "test".into(),
            },
            generation: uuid::Uuid::new_v4(),
            token: uuid::Uuid::new_v4(),
        },
    }
}

fn page(request: &Request, offset: usize, total: usize, messages: Vec<CanonicalMessage>) -> Value {
    let Request::Resume { lease } = request else {
        unreachable!()
    };
    let done = offset + messages.len() == total;
    let conversation = StorageConversation {
        messages,
        revision: REVISION,
        model_context: vec![],
    };
    let response = if offset == 0 {
        Response::Resumed {
            state: StorageResumeState {
                conversation,
                usage: SessionUsageSnapshot {
                    session_id: lease.session.session_id,
                    revision: 39,
                    latest_turn_id: None,
                    requests: vec![],
                },
                last_history_turn: Some(new_turn_id()),
                interrupted_turns: vec![],
            },
        }
    } else {
        Response::Conversation { conversation }
    };
    let mut reply = serde_json::to_value(response).unwrap();
    reply["resume_page"] = json!({"lease":lease,"offset":offset,"total":total,"done":done});
    reply
}

fn text(s: impl Into<String>) -> CanonicalMessage {
    CanonicalMessage::text(MessageRole::Assistant, s)
}

#[test]
fn only_the_final_page_publishes_history_and_all_pages_share_one_hot_budget() {
    let request = request();
    let mut read = Resume::new(&request, json!(request));
    let mut left = MAX_BYTES;
    let mut ids = Vec::new();
    let mut turn = Value::Null;
    for offset in 0..8 {
        let params = read.params();
        assert_eq!(params["resume_page"]["remaining_bytes"], left);
        assert_eq!(params["resume_page"]["offset"], offset);
        assert_eq!(
            params["resume_page"]["revision"],
            json!((offset > 0).then_some(REVISION))
        );
        let row = text(format!("{offset}:{}", "x".repeat(1024 * 1024)));
        ids.push(row.id);
        let reply = page(&request, offset, 8, vec![row]);
        if offset == 0 {
            turn = reply["state"]["last_history_turn"].clone();
        }
        left -= serde_json::to_vec(&reply).unwrap().len();
        let result = read.accept(Ok(reply)).unwrap();
        if offset < 7 {
            assert!(result.is_none());
            if offset == 3 {
                assert!(
                    read.state.as_ref().unwrap().conversation.messages[0]
                        .parts
                        .is_cold()
                );
            }
            continue;
        }
        let Some(Response::Resumed { state }) = result else {
            panic!()
        };
        drop(read);
        assert_eq!(turn, json!(state.last_history_turn));
        assert_eq!(state.usage.revision, 39);
        assert_eq!(state.conversation.revision, REVISION);
        let rows = state.conversation.messages;
        assert_eq!(rows.iter().map(|m| m.id).collect::<Vec<_>>(), ids);
        assert!(rows.iter().filter(|row| !row.parts.is_cold()).count() <= 1);
        for (index, row) in rows.iter().enumerate() {
            assert_eq!(
                json!(row)["parts"][0]["payload"]["Text"]["text"],
                format!("{index}:{}", "x".repeat(1024 * 1024))
            );
        }
        return;
    }
    panic!("missing final response");
}

#[test]
fn rejects_stale_skipped_empty_and_unfenced_pages() {
    let request = request();
    let first = page(&request, 0, 2, vec![text("a")]);
    let last = page(&request, 1, 2, vec![text("b")]);
    for (field, invalid) in [
        ("/resume_page/lease/token", json!(uuid::Uuid::new_v4())),
        ("/resume_page/lease/generation", json!(uuid::Uuid::new_v4())),
        ("/resume_page/lease/session/key", json!("other")),
        ("/resume_page/offset", json!(0)),
        ("/resume_page/offset", json!(usize::MAX)),
        ("/resume_page/total", json!(1)),
        ("/resume_page/done", json!(false)),
        ("/conversation/revision/session_seq", json!(43)),
        ("/conversation/revision/history_revision", json!(11)),
        ("/conversation/messages", json!([])),
        (
            "/conversation/messages",
            first["state"]["conversation"]["messages"].clone(),
        ),
        ("/resume_page", Value::Null),
    ] {
        let mut read = Resume::new(&request, json!(request));
        assert!(read.accept(Ok(first.clone())).unwrap().is_none());
        let mut bad = last.clone();
        *bad.pointer_mut(field).unwrap() = invalid;
        assert!(read.accept(Ok(bad)).is_err(), "accepted {field}");
    }
    let mut early = first.clone();
    early["resume_page"]["done"] = json!(true);
    for bad in [
        early,
        page(&request, 0, 1, vec![]),
        page(&request, 0, MAX_ROWS + 1, vec![text("a")]),
    ] {
        assert!(
            Resume::new(&request, json!(request))
                .accept(Ok(bad))
                .is_err()
        );
    }
    let empty = page(&request, 0, 0, vec![]);
    assert!(matches!(
        Resume::new(&request, json!(request)).accept(Ok(empty)),
        Ok(Some(Response::Resumed { .. }))
    ));
}

#[test]
fn byte_limits_include_escapes_envelopes_and_prior_pages() {
    let request = request();
    let first = page(&request, 0, 2, vec![text("one")]);
    let last = page(&request, 1, 2, vec![text("\n\0🙂")]);
    let total =
        serde_json::to_vec(&first).unwrap().len() + serde_json::to_vec(&last).unwrap().len();
    for budget in [total - 1, total] {
        let mut read = Resume::new(&request, json!(request));
        read.remaining = budget;
        assert!(read.accept(Ok(first.clone())).unwrap().is_none());
        assert_eq!(read.accept(Ok(last.clone())).is_ok(), budget == total);
    }
    let big = text("\\".repeat(SESSION_STORAGE_PAGE_BYTE_BUDGET / 2));
    let multi = page(&request, 0, 2, vec![big.clone(), text("b")]);
    assert!(
        Resume::new(&request, json!(request))
            .accept(Ok(multi))
            .is_err()
    );
    let single = page(&request, 0, 1, vec![big]);
    assert!(
        Resume::new(&request, json!(request))
            .accept(Ok(single))
            .unwrap()
            .is_some()
    );
    // Escaping exceeds the exceptional cap without allocating a 65 MiB string.
    let huge = page(
        &request,
        0,
        1,
        vec![text("\0".repeat(SESSION_STORAGE_MAX_RECORD_BYTES / 6 + 1))],
    );
    assert!(
        Resume::new(&request, json!(request))
            .accept(Ok(huge))
            .is_err()
    );
}

#[test]
fn lost_lease_after_the_first_page_cannot_trigger_a_remote_writer_retry() {
    let request = request();
    let mut read = Resume::new(&request, json!(request));
    let lost = || {
        ProcessInvocationError::new(
            "storage",
            "execute",
            ProcessInvocationFailure::ComponentLost(ComponentFailure::ProcessExit),
        )
    };
    assert!(
        read.accept(Err(lost().into()))
            .unwrap_err()
            .is::<ProcessInvocationError>()
    );
    let first = page(&request, 0, 2, vec![text("a")]);
    assert!(read.accept(Ok(first)).unwrap().is_none());
    assert!(
        !read
            .accept(Err(lost().into()))
            .unwrap_err()
            .is::<ProcessInvocationError>()
    );
    let error = read
        .accept(Err(SessionStorageFailure::InvalidWriterLease.into()))
        .unwrap_err();
    assert!(!error.is::<SessionStorageFailure>());
    let cancel =
        ProcessInvocationError::new("storage", "execute", ProcessInvocationFailure::Canceled);
    assert_eq!(
        read.accept(Err(cancel.clone().into()))
            .unwrap_err()
            .downcast_ref::<ProcessInvocationError>(),
        Some(&cancel)
    );
}

#[test]
fn paged_resume_does_not_double_the_array_past_the_verified_total() {
    let request = request();
    let mut read = Resume::new(&request, json!(request));
    let total = 2_049;
    let page_rows = (SESSION_STORAGE_MAX_PAGE_RECORDS as usize).min(128);
    let mut offset = 0;
    let mut expected_ids = Vec::new();
    while offset < total {
        let count = (total - offset).min(page_rows);
        let rows: Vec<_> = (offset..offset + count)
            .map(|row| text(format!("row {row}")))
            .collect();
        expected_ids.extend(rows.iter().map(|row| row.id));
        let result = read
            .accept(Ok(page(&request, offset, total, rows)))
            .unwrap();
        offset += count;
        if offset < total {
            assert!(result.is_none());
        } else {
            let Some(Response::Resumed { state }) = result else {
                panic!("missing assembled resume")
            };
            let rows = state.conversation.messages;
            assert_eq!(
                rows.iter().map(|row| row.id).collect::<Vec<_>>(),
                expected_ids
            );
            assert_eq!(rows.capacity(), total + 32);
        }
    }
}
