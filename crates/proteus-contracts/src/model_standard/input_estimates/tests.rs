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
        parts: message.parts,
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
    request.parts = CanonicalMessage::text(MessageRole::User, "text").parts;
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
