use super::*;
use serde_json::json;

const BOUNDARY: StorageRevision = StorageRevision {
    session_seq: 2,
    history_revision: 6,
};

fn binding() -> Binding {
    Binding {
        scope: Uuid::from_u128(1),
        log_id: LogId::from_uuid(Uuid::from_u128(2)),
        session_id: Uuid::from_u128(3),
        incarnation: Uuid::from_u128(4),
    }
}

fn owner() -> AttemptOwner {
    AttemptOwner {
        opened_id: Uuid::from_u128(5),
        execution_id: ExecutionId::from_uuid(Uuid::from_u128(6)),
        terminal_operation_id: Uuid::from_u128(7),
    }
}

fn body(s: &str) -> BoundedBody {
    BoundedBody::new(s.to_owned()).unwrap()
}

fn launch(mode: LaunchMode) -> Launch {
    Launch {
        binding: binding(),
        base_history_revision: 4,
        base_seal_sha256: Sha256::of_bytes(b"external seal"),
        expected_head: ExpectedHead::SealedBase {},
        mode,
    }
}

fn request(operation: Operation) -> Request {
    Request {
        binding: binding(),
        request: operation,
    }
}

fn response(outcome: Outcome) -> Response {
    Response {
        binding: binding(),
        response: outcome,
    }
}

fn terminal(payload: BoundedBody) -> Terminal {
    Terminal {
        receipt: TerminalReceipt {
            owner: owner(),
            predecessor: BOUNDARY,
            current: StorageRevision {
                session_seq: 3,
                history_revision: 7,
            },
            record_sha256: Sha256::of_bytes(b"original carrier record"),
            body_sha256: Sha256::of_bytes(payload.as_bytes()),
        },
        body: payload,
    }
}

#[test]
fn body_preserves_opaque_bytes_under_utf8_and_json_frame_budget() {
    let exactly = "😺".repeat(MAX_BODY_BYTES / 4);
    assert_eq!(exactly.len(), MAX_BODY_BYTES);
    let exact = body(&exactly);
    let serialized = serde_json::to_string(&exact).unwrap();
    let parsed: BoundedBody = serde_json::from_str(&serialized).unwrap();
    assert_eq!(parsed.as_bytes(), exactly.as_bytes());
    assert!(BoundedBody::new(exactly + "a").is_err());
    let encoded = serde_json::to_string(&"a".repeat(MAX_BODY_BYTES + 1)).unwrap();
    assert!(serde_json::from_str::<BoundedBody>(&encoded).is_err());
    assert!(BoundedBody::from_bytes(vec![0x80]).is_err());
    assert!(serde_json::from_str::<BoundedBody>(r#"""#).is_err());
    assert!(serde_json::from_str::<BoundedBody>(r#""""#).is_err());
    assert!(serde_json::from_str::<BoundedBody>("[1,2]").is_err());
    assert!(serde_json::from_str::<BoundedBody>(r#"{"object":true}"#).is_err());

    // Whitespace, controls and arbitrary non-JSON are preserved; leaf decides
    // meaning, and this proves maximum escaped body still fits a default frame.
    let opaque = body("  not JSON 😀\n\u{0000}");
    let encoded = serde_json::to_vec(&opaque).unwrap();
    assert_eq!(
        serde_json::from_slice::<BoundedBody>(&encoded).unwrap(),
        opaque
    );
    assert!(!format!("{opaque:?}").contains("not JSON"));
    let maximally_escaped = body(&"\u{0000}".repeat(MAX_BODY_BYTES));
    let envelope = request(Operation::Open {
        owner: owner(),
        predecessor: BOUNDARY,
        body: maximally_escaped,
    });
    assert!(serde_json::to_vec(&envelope).unwrap().len() < 8 << 20);
}

#[test]
fn serde_disallows_unknown_fields_and_new_operations_at_all_envelopes() {
    let request = request(Operation::Open {
        owner: owner(),
        predecessor: BOUNDARY,
        body: body("{}"),
    });
    let pristine = serde_json::to_value(&request).unwrap();
    assert_eq!(pristine["request"]["op"], "open");
    assert_eq!(pristine["binding"]["session_id"], json!(Uuid::from_u128(3)));
    let test_unknown = |container: &[&str]| {
        let mut polluted = pristine.clone();
        let mut map = &mut polluted;
        for key in container {
            map = &mut map[*key];
        }
        map["path"] = json!("not authority");
        assert!(
            serde_json::from_value::<Request>(polluted).is_err(),
            "{container:?}"
        );
    };
    for path in [
        &[][..],
        &["binding"][..],
        &["request"][..],
        &["request", "owner"][..],
        &["request", "predecessor"][..],
    ] {
        test_unknown(path);
    }
    let mut bad = pristine;
    bad["request"]["op"] = json!("read_head");
    assert!(serde_json::from_value::<Request>(bad).is_err());

    let mut bad = serde_json::to_value(launch(LaunchMode::ObserveExisting)).unwrap();
    bad["expected_head"]["unexpected"] = json!(0);
    assert!(serde_json::from_value::<Launch>(bad).is_err());
    let mut bad = serde_json::to_value(response(Outcome::Absent { owner: owner() })).unwrap();
    bad["response"]["internal_error"] = json!("must not become absence");
    assert!(serde_json::from_value::<Response>(bad).is_err());
    let bad = serde_json::to_value("A".repeat(64)).unwrap();
    assert!(serde_json::from_value::<Sha256>(bad).is_err());
    let doubly_tagged = serde_json::to_string(&request).unwrap().replacen(
        r#""op":"open""#,
        r#""op":"open","op":"terminal_status""#,
        1,
    );
    assert!(serde_json::from_str::<Request>(&doubly_tagged).is_err());
}

#[test]
fn launch_distinguishes_sealed_base_from_exact_tip_and_observer_cannot_mutate() {
    let mut launch = launch(LaunchMode::ObserveExisting);
    assert_eq!(
        launch.expected_revision(),
        StorageRevision {
            session_seq: 0,
            history_revision: 4
        }
    );
    launch.validate().unwrap();
    let status = request(Operation::TerminalStatus { owner: owner() });
    launch.validate_request(&status).unwrap();
    let mut foreign = status;
    foreign.binding.incarnation = Uuid::from_u128(40);
    assert!(launch.validate_request(&foreign).is_err());
    let open = request(Operation::Open {
        owner: owner(),
        predecessor: BOUNDARY,
        body: body("{}"),
    });
    assert!(launch.validate_request(&open).is_err());

    let receipt = terminal(body("{}")).receipt;
    launch.expected_head = ExpectedHead::Terminal { receipt };
    launch.validate().unwrap();
    assert_eq!(launch.expected_revision().session_seq, 3);
    let same = serde_json::from_value::<Launch>(serde_json::to_value(&launch).unwrap()).unwrap();
    assert_eq!(same, launch);
    for base in [3, 7, u64::MAX] {
        launch.base_history_revision = base;
        assert!(launch.validate().is_err());
    }
}

#[test]
fn request_limits_and_non_nil_independent_owners_match_selected_carrier() {
    let mut malformed = owner();
    malformed.execution_id = ExecutionId::from_uuid(malformed.opened_id);
    let mut r = request(Operation::TerminalStatus { owner: malformed });
    assert!(r.validate().is_err());
    r.request = Operation::TerminalStatus { owner: owner() };
    r.binding.session_id = Uuid::nil();
    assert!(r.validate().is_err());
    for (prior_count, valid) in [(0, true), (MAX_FACTS - 1, true), (MAX_FACTS, false)] {
        let r = request(Operation::Fact {
            owner: owner(),
            fact_id: Uuid::from_u128(9),
            prior_count,
            body: body("{}"),
        });
        assert_eq!(r.validate().is_ok(), valid);
    }
    for (r, count, next, valid) in [
        (BOUNDARY, MAX_FACTS, 6, true),
        (BOUNDARY, MAX_FACTS, 7, true),
        (BOUNDARY, MAX_FACTS + 1, 7, false),
        (BOUNDARY, 0, 8, false),
        (BOUNDARY, 0, 5, false),
        (
            StorageRevision {
                session_seq: i64::MAX as u64,
                history_revision: 6,
            },
            0,
            6,
            false,
        ),
    ] {
        let r = request(Operation::Finish {
            owner: owner(),
            predecessor: r,
            fact_count: count,
            next_history_revision: next,
            body: body("{}"),
        });
        assert_eq!(r.validate().is_ok(), valid);
    }
}

#[test]
fn response_checks_binding_owner_operation_ordinal_and_exact_terminal_bytes() {
    let open = request(Operation::Open {
        owner: owner(),
        predecessor: BOUNDARY,
        body: body("{}"),
    });
    response(Outcome::Opened {
        owner: owner(),
        predecessor: BOUNDARY,
    })
    .validate_for(&open)
    .unwrap();
    response(Outcome::Existing {
        owner: owner(),
        predecessor: BOUNDARY,
    })
    .validate_for(&open)
    .unwrap();
    assert!(
        response(Outcome::Absent { owner: owner() })
            .validate_for(&open)
            .is_err()
    );
    let mut foreign = response(Outcome::Opened {
        owner: owner(),
        predecessor: BOUNDARY,
    });
    foreign.binding.log_id = LogId::from_uuid(Uuid::from_u128(20));
    assert!(foreign.validate_for(&open).is_err());
    let fact_id = Uuid::from_u128(9);
    let fact = request(Operation::Fact {
        owner: owner(),
        fact_id,
        prior_count: 2,
        body: body("{}"),
    });
    for count in [2, 3, 4] {
        let ack = response(Outcome::FactStored {
            owner: owner(),
            fact_id,
            fact_count: count,
            record_sha256: Sha256::of_bytes(b"fact"),
        });
        assert_eq!(ack.validate_for(&fact).is_ok(), count == 3);
    }

    let payload = body(r#"{"A":1}"#);
    let finish = request(Operation::Finish {
        owner: owner(),
        predecessor: BOUNDARY,
        fact_count: 0,
        next_history_revision: 7,
        body: payload.clone(),
    });
    let status = request(Operation::TerminalStatus { owner: owner() });
    let original = terminal(payload);
    let exact = response(Outcome::Finished {
        terminal: original.clone(),
    });
    exact.validate_for(&finish).unwrap();
    assert!(exact.validate_for(&status).is_err());
    response(Outcome::Committed {
        terminal: original.clone(),
    })
    .validate_for(&status)
    .unwrap();
    response(Outcome::Unconfirmed {
        owner: owner(),
        predecessor: BOUNDARY,
        fact_count: 19,
    })
    .validate_for(&status)
    .unwrap();
    response(Outcome::Absent { owner: owner() })
        .validate_for(&status)
        .unwrap();

    let mut tampered = original.clone();
    tampered.body = body(r#"{ "A":1}"#);
    assert!(
        response(Outcome::Committed {
            terminal: tampered.clone()
        })
        .validate_for(&status)
        .is_err()
    );
    tampered.receipt.body_sha256 = Sha256::of_bytes(tampered.body.as_bytes());
    assert!(
        response(Outcome::Finished { terminal: tampered })
            .validate_for(&finish)
            .is_err()
    );
    let mut bad =
        serde_json::to_value(response(Outcome::Committed { terminal: original })).unwrap();
    bad["response"]["terminal"]["receipt"]["current"]["session_seq"] = json!(4);
    let bad = serde_json::from_value::<Response>(bad).unwrap();
    assert!(bad.validate_for(&status).is_err());
}
