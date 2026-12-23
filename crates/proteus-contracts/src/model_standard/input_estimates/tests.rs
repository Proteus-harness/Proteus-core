use super::*;
use crate::{
    domain::ModelRef,
    model_standard::{CanonicalMessage, MessageRole},
};
use serde_json::json;

fn request() -> ModelInputEstimateRequest {
    let message = CanonicalMessage::new(
        MessageRole::Assistant,
        vec![ContentPart::Opaque {
            format: "provider/checkpoint".into(),
            data: json!({"encrypted": "secret"}),
        }],
    );
    ModelInputEstimateRequest {
        model: ModelRef::new("selected", "model"),
        parts: message.parts.into(),
    }
}

#[test]
fn estimates_accept_zero_partial_results_and_reject_unknown_or_duplicate_identity() {
    let request = request();
    let row = ModelPartTokenEstimate {
        part_id: request.parts[0].part_id,
        tokens: 0,
    };
    let estimate = ModelInputEstimate {
        parts: vec![row.clone()],
    };
    assert!(estimate.validate(&request).is_ok());
    assert_eq!(estimate.tokens_for(&request.parts[0]), Some(0));
    assert!(ModelInputEstimate::default().validate(&request).is_ok());
    assert!(
        ModelInputEstimate {
            parts: vec![row.clone(), row.clone()]
        }
        .validate(&request)
        .is_err()
    );
    let mut other = row;
    other.part_id = crate::domain::new_part_id();
    assert!(
        ModelInputEstimate { parts: vec![other] }
            .validate(&request)
            .is_err()
    );
    let mut request = request;
    request.parts.push(request.parts[0].clone());
    assert!(request.validate().is_err());
    request.parts = CanonicalMessage::text(MessageRole::User, "text")
        .parts
        .into();
    assert!(request.validate().is_err());
}

#[test]
fn estimate_metadata_preserves_other_fields_and_does_not_modify_opaque_material() {
    let request = request();
    let estimate = ModelInputEstimate {
        parts: vec![ModelPartTokenEstimate {
            part_id: request.parts[0].part_id,
            tokens: 433,
        }],
    };
    let original = request.parts.clone();
    let mut metadata = json!({"owner": "unchanged"});
    assert!(estimate.write_metadata(&mut metadata));
    assert_eq!(ModelInputEstimate::from_metadata(&metadata), Some(estimate));
    assert_eq!(metadata["owner"], "unchanged");
    assert_eq!(request.parts, original);
    assert!(ContextTokenEstimateSource::Observed.write_metadata(&mut metadata));
    assert_eq!(
        ContextTokenEstimateSource::from_metadata(&metadata),
        Some(ContextTokenEstimateSource::Observed)
    );
    let mut scalar = json!(42);
    assert!(!ModelInputEstimate::default().write_metadata(&mut scalar));
    assert!(!ContextTokenEstimateSource::Estimated.write_metadata(&mut scalar));
    assert_eq!(scalar, json!(42));
}

#[test]
fn malformed_estimate_metadata_is_not_a_zero_estimate() {
    let id = crate::domain::new_part_id();
    for value in [
        json!({"parts":[{"part_id":id,"tokens":-1}]}),
        json!({"parts":[{"part_id":id,"tokens":4294967296u64}]}),
        json!({"parts":[{"part_id":id,"tokens":1},{"part_id":id,"tokens":2}]}),
    ] {
        assert!(
            ModelInputEstimate::from_metadata(&json!({INPUT_TOKEN_ESTIMATES_METADATA_KEY:value}))
                .is_none()
        );
    }
}

#[test]
fn metadata_hints_only_apply_to_matching_opaque_parts() {
    let request = request();
    let mut text = CanonicalMessage::text(MessageRole::User, "text");
    text.parts[0].part_id = request.parts[0].part_id;
    let mut estimate = ModelInputEstimate {
        parts: vec![ModelPartTokenEstimate {
            part_id: request.parts[0].part_id,
            tokens: 7,
        }],
    };
    assert_eq!(estimate.tokens_for(&text.parts[0]), None);
    estimate.retain_for(&[text]);
    assert!(estimate.parts.is_empty());
    let row = ModelPartTokenEstimate {
        part_id: request.parts[0].part_id,
        tokens: 7,
    };
    let duplicate = ModelInputEstimate {
        parts: vec![row.clone(), row],
    };
    let mut metadata = json!({"other":1});
    assert!(!duplicate.write_metadata(&mut metadata));
    assert_eq!(metadata, json!({"other":1}));
}

#[test]
fn empty_and_single_hint_retention_do_not_allocate_a_history_index() {
    let mut history = CanonicalMessage::new(
        MessageRole::Assistant,
        (0..10_000)
            .map(|_| ContentPart::Opaque {
                format: "fixture/checkpoint".into(),
                data: Value::Null,
            })
            .collect(),
    );
    let first = history.parts.first().unwrap().part_id;
    let last = history.parts.last().unwrap().part_id;
    let mut text = CanonicalMessage::text(MessageRole::User, "not an opaque checkpoint");
    let text_part = text.parts.pop().unwrap();
    let text_only = text_part.part_id;
    history.parts.insert(0, text_part);
    let messages = [history];

    let row = |part_id| ModelPartTokenEstimate { part_id, tokens: 0 };
    let measurements = [
        ("empty", None, false),
        ("first", Some(first), true),
        ("last", Some(last), true),
        ("non_opaque", Some(text_only), false),
        ("missing", Some(crate::domain::new_part_id()), false),
    ]
    .map(|(name, id, keeps_hint)| {
        let mut estimate = ModelInputEstimate {
            parts: id.map(row).into_iter().collect(),
        };
        let ((), allocation) = crate::test_alloc::measure(|| estimate.retain_for(&messages));
        assert_eq!(estimate.parts.len(), usize::from(keeps_hint));
        if let Some(saved) = estimate.parts.first() {
            assert_eq!(Some(saved.part_id), id);
            assert_eq!(saved.tokens, 0);
        }
        println!(
            "{name}: calls={} bytes={}",
            allocation.calls, allocation.bytes
        );
        allocation
    });
    let mut many = ModelInputEstimate {
        parts: vec![row(last), row(text_only), row(first), row(last)],
    };
    many.retain_for(&messages);
    assert_eq!(many.parts, [row(last), row(first), row(last)]);
    assert!(measurements.iter().all(|result| result.calls == 0));
}

#[test]
fn borrowed_input_estimate_uses_the_owned_wire_and_an_independent_identity_check() {
    let mut owned = request();
    let mut second = owned.parts[0].clone();
    second.part_id = crate::domain::new_part_id();
    if let ContentPart::Opaque { data, .. } = &mut second.payload {
        *data = json!({"line": "行\n🦀", "items": [null, 0, true]});
    }
    let last = second.part_id;
    owned.parts.push(second);

    let validation = {
        let selected = [&owned.parts[1], &owned.parts[0]];
        let (view, validation) =
            ModelInputEstimateRequest::validated_borrowed(&owned.model, &selected).unwrap();
        let expected = ModelInputEstimateRequest {
            model: owned.model.clone(),
            parts: selected.into_iter().cloned().collect(),
        };
        let bytes = serde_json::to_vec(&view).unwrap();
        assert_eq!(bytes, serde_json::to_vec(&expected).unwrap());
        assert_eq!(
            serde_json::from_slice::<ModelInputEstimateRequest>(&bytes).unwrap(),
            expected
        );
        validation
    };
    drop(owned);
    // Subsets, new order and zero-valued hints remain valid after releasing the view.
    assert!(
        validation
            .validate_response(&ModelInputEstimate {
                parts: vec![ModelPartTokenEstimate {
                    part_id: last,
                    tokens: 0
                }],
            })
            .is_ok()
    );
}

#[test]
fn borrowed_input_estimate_preserves_empty_and_invalid_requests() {
    let owned = request();
    let (wire, validation) =
        ModelInputEstimateRequest::validated_borrowed(&owned.model, &[]).unwrap();
    assert_eq!(
        serde_json::to_value(wire).unwrap(),
        json!({"model": owned.model, "parts":[]})
    );
    assert!(
        validation
            .validate_response(&ModelInputEstimate::default())
            .is_ok()
    );
    let text = CanonicalMessage::text(MessageRole::User, "not opaque");
    for selected in [vec![&owned.parts[0], &owned.parts[0]], vec![&text.parts[0]]] {
        let expected = ModelInputEstimateRequest {
            model: owned.model.clone(),
            parts: selected.iter().map(|&p| p.clone()).collect(),
        };
        // Serialize for the owned DTO remains independent of validation, as before.
        assert!(serde_json::to_value(&expected).is_ok());
        let borrow_error = ModelInputEstimateRequest::validated_borrowed(&owned.model, &selected)
            .err()
            .unwrap();
        assert_eq!(borrow_error, expected.validate().unwrap_err());
    }
}

#[test]
fn sparse_hint_retention_only_indexes_requested_checkpoints() {
    let history = CanonicalMessage::new(
        MessageRole::Assistant,
        (0..24_000)
            .map(|_| ContentPart::Opaque {
                format: "fixture/checkpoint".into(),
                data: Value::Null,
            })
            .collect(),
    );
    let first = history.parts[0].part_id;
    let early = history.parts[1].part_id;
    let last = history.parts.last().unwrap().part_id;
    let missing = crate::domain::new_part_id();
    let mut text = CanonicalMessage::text(MessageRole::User, "not a checkpoint");
    // Also mention a valid checkpoint identity in a plaintext row.
    text.parts[0].part_id = first;
    let other_text = CanonicalMessage::text(MessageRole::User, "also not opaque");
    let text_only = other_text.parts[0].part_id;
    let messages = [text, other_text, history];
    let hint = |part_id, tokens| ModelPartTokenEstimate { part_id, tokens };
    let applicable = [hint(last, 31), hint(first, 0), hint(last, 97)];
    let measurements = [
        (
            "partial",
            vec![
                applicable[0].clone(),
                hint(missing, 1),
                applicable[1].clone(),
                hint(text_only, 10),
                applicable[2].clone(),
            ],
            applicable.to_vec(),
        ),
        (
            "all early",
            vec![hint(early, 45), hint(first, 0)],
            vec![hint(early, 45), hint(first, 0)],
        ),
    ]
    .map(|(name, parts, expected)| {
        let mut estimates = ModelInputEstimate { parts };
        let ((), allocation) = crate::test_alloc::measure(|| estimates.retain_for(&messages));
        assert_eq!(estimates.parts, expected);
        eprintln!(
            "{name}: {} requested bytes in {} calls",
            allocation.bytes, allocation.calls
        );
        allocation.bytes
    });
    assert!(measurements.iter().all(|&bytes| bytes < 4096));
}

#[test]
fn retention_matches_membership_for_short_and_long_histories() {
    let opaque = [
        request().parts.remove(0),
        request().parts.remove(0),
        request().parts.remove(0),
    ];
    let mut plain = CanonicalMessage::text(MessageRole::User, "not a checkpoint");
    plain.parts[0].part_id = opaque[0].part_id;
    let members = [
        opaque[0].clone(),
        opaque[1].clone(),
        opaque[2].clone(),
        plain.parts[0].clone(),
    ];

    for length in 0..=4 {
        for mut combination in 0..members.len().pow(length) {
            let mut history = CanonicalMessage::text(MessageRole::Assistant, "checkpoint");
            history.parts = (0..length)
                .map(|_| {
                    let part = members[combination % members.len()].clone();
                    combination /= members.len();
                    part
                })
                .collect();
            let mut estimates = ModelInputEstimate {
                parts: vec![
                    ModelPartTokenEstimate {
                        part_id: opaque[1].part_id,
                        tokens: 31,
                    },
                    ModelPartTokenEstimate {
                        part_id: opaque[0].part_id,
                        tokens: 0,
                    },
                ],
            };
            let expected: Vec<_> = estimates
                .parts
                .iter()
                .filter(|hint| {
                    history.parts.iter().any(|part| {
                        part.part_id == hint.part_id
                            && matches!(part.payload, ContentPart::Opaque { .. })
                    })
                })
                .cloned()
                .collect();
            estimates.retain_for(&[history]);
            assert_eq!(estimates.parts, expected);
        }
    }
}
