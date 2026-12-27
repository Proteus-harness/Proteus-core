//! Materialize the ordinary model worker input without retaining all the
//! owned canonical message bodies until the JSON array is complete.
use proteus_contracts::contracts::ProcessModelInput;
use serde_json::{Result, Value, to_value};

pub(super) fn encode(mut input: ProcessModelInput) -> Result<Value> {
    const WIDE_HISTORY_ROWS: usize = 8;
    if input.request.messages.len() < WIDE_HISTORY_ROWS {
        return to_value(input);
    }

    let messages = std::mem::take(&mut input.request.messages);
    let mut wire = to_value(&input)?;
    let Some(slot) = wire
        .get_mut("request")
        .and_then(|request| request.get_mut("messages"))
        .filter(|slot| slot.as_array().is_some_and(Vec::is_empty))
    else {
        // The typed request remains authoritative if the wire shape changes.
        input.request.messages = messages;
        drop(wire);
        return to_value(input);
    };
    drop(input);

    let mut encoded = Vec::with_capacity(messages.len());
    for message in messages {
        // Each row still uses the normal serializer, including cold pages.
        // Unlike serializing the borrowed input, this releases each source row
        // (and any uniquely owned body) immediately after encoding it.
        encoded.push(to_value(message)?);
    }
    *slot = Value::Array(encoded);
    Ok(wire)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proteus_contracts::{
        domain::{ContextChunk, ModelRef, ToolSafety, ToolSpec},
        model_standard::{
            CanonicalMessage, CanonicalModelRequest, ContentPart, HistoryPages, InstructionBlock,
            InstructionKind, MessageRole, ModelOperation,
        },
    };

    #[test]
    fn model_request_encoder_preserves_canonical_wire_across_threshold() {
        for n in [0, 1, 7, 8, 9, 64] {
            let messages = (0..n)
                .map(|i| {
                    CanonicalMessage::new(
                        if i % 2 == 0 {
                            MessageRole::User
                        } else {
                            MessageRole::Assistant
                        },
                        vec![
                            ContentPart::Text {
                                text: "строка \"🦀\t\n".repeat(i + 1),
                            },
                            ContentPart::Context {
                                chunk: ContextChunk::new("source", "context\u{2028}")
                                    .with_score(-0.0),
                            },
                        ],
                    )
                    .with_metadata(serde_json::json!({"z": [true, -0.0], "a": 31}))
                })
                .collect();
            let request =
                CanonicalModelRequest::new(ModelRef::new("fixture", "selected"), messages)
                    .with_operation(ModelOperation::Compact)
                    .with_instructions(vec![InstructionBlock::new(
                        InstructionKind::Developer,
                        "read fixture",
                        42,
                    )])
                    .with_tools(vec![ToolSpec::new(
                        "read_file",
                        "Read fixture note",
                        serde_json::json!({"type":"object"}),
                        ToolSafety::ReadOnly,
                    )])
                    .with_metadata(serde_json::json!({"test": {"z": "é", "a": false}}));
            for stream in [false, true] {
                let input = ProcessModelInput {
                    request: request.clone(),
                    stream,
                };
                let expected = to_value(&input).unwrap();
                let value = encode(input.clone()).unwrap();
                assert_eq!(
                    serde_json::to_vec(&value).unwrap(),
                    serde_json::to_vec(&expected).unwrap()
                );
                assert_eq!(
                    serde_json::from_value::<ProcessModelInput>(value).unwrap(),
                    input
                );
            }
        }
    }

    #[test]
    fn model_request_encoder_preserves_cold_rows_without_pinning_shared_body() {
        let mut request = CanonicalModelRequest::new(
            ModelRef::new("fixture", "selected"),
            (0..8)
                .map(|i| {
                    CanonicalMessage::text(
                        MessageRole::Assistant,
                        if i == 0 {
                            "a".repeat(2 * 1024 * 1024 + 1)
                        } else {
                            "line\n".into()
                        },
                    )
                })
                .collect(),
        );
        let pages = HistoryPages::default();
        pages.evict(&mut request.messages).unwrap();
        assert!(request.messages[0].parts.is_cold());
        let input = ProcessModelInput {
            request,
            stream: true,
        };
        let expected = to_value(&input).unwrap();
        let actual = encode(input.clone()).unwrap();
        assert!(expected == actual, "model request JSON changed");
        assert!(input.request.messages[0].parts.is_cold());
        drop(pages);
    }

    #[cfg(unix)]
    #[test]
    fn model_request_encoder_preserves_late_serialization_error() {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};
        let mut rows = (0..8)
            .map(|_| CanonicalMessage::text(MessageRole::User, "я🦀".repeat(1024)))
            .collect::<Vec<_>>();
        rows.push(CanonicalMessage::new(
            MessageRole::User,
            vec![ContentPart::FileRef {
                path: OsString::from_vec(vec![0xff]).into(),
                content: None,
            }],
        ));
        let input = ProcessModelInput {
            request: CanonicalModelRequest::new(ModelRef::new("fixture", "selected"), rows),
            stream: true,
        };
        let expected = to_value(&input).unwrap_err();
        let error = encode(input).unwrap_err();
        assert_eq!(expected.to_string(), error.to_string());
    }
}
