//! Materialize the ordinary model worker input without retaining all the
//! owned canonical message bodies until the JSON array is complete.
use proteus_contracts::{contracts::ProcessModelInput, model_standard::InstructionBlock};
use serde_json::{Result, Value, to_value};

const WIDE_INSTRUCTIONS_BYTES: usize = 64 * 1024;

fn transferable_instruction(block: &InstructionBlock) -> bool {
    // Move several medium blocks too, but do not retain an oversized donor.
    block.text.len() >= 8 * 1024 && block.text.len() == block.text.capacity()
}

pub(super) fn encode(mut input: ProcessModelInput) -> Result<Value> {
    const WIDE_HISTORY_ROWS: usize = 8;
    let mut instruction_bytes = 0usize;
    let move_instructions = input.request.instructions.iter().any(|block| {
        if transferable_instruction(block) {
            instruction_bytes = instruction_bytes.saturating_add(block.text.len());
        }
        instruction_bytes >= WIDE_INSTRUCTIONS_BYTES
    });
    let move_messages = input.request.messages.len() >= WIDE_HISTORY_ROWS;
    if !move_instructions && !move_messages {
        return to_value(input);
    }

    let instructions = move_instructions.then(|| std::mem::take(&mut input.request.instructions));
    let messages = move_messages.then(|| std::mem::take(&mut input.request.messages));
    let mut wire = to_value(&input)?;
    let Some(request) = wire.get_mut("request").filter(|value| {
        let vacant = |key| {
            value
                .get(key)
                .and_then(Value::as_array)
                .is_some_and(Vec::is_empty)
        };
        (instructions.is_none() || vacant("instructions"))
            && (messages.is_none() || vacant("messages"))
    }) else {
        // The typed request remains authoritative if either wire slot changes.
        if let Some(instructions) = instructions {
            input.request.instructions = instructions;
        }
        if let Some(messages) = messages {
            input.request.messages = messages;
        }
        drop(wire);
        return to_value(input);
    };
    drop(input);

    if let Some(instructions) = instructions {
        let mut encoded = Vec::with_capacity(instructions.len());
        for instruction in instructions {
            encoded.push(encode_instruction(instruction)?);
        }
        request["instructions"] = Value::Array(encoded);
    }
    if let Some(messages) = messages {
        let mut encoded = Vec::with_capacity(messages.len());
        for message in messages {
            // The normal serializer still validates and reads each cold row.
            // Release its source owner immediately after encoding.
            encoded.push(to_value(message)?);
        }
        request["messages"] = Value::Array(encoded);
    }
    Ok(wire)
}

fn encode_instruction(mut block: InstructionBlock) -> Result<Value> {
    if !transferable_instruction(&block) {
        return to_value(block);
    }
    let text = std::mem::take(&mut block.text);
    let mut wire = to_value(&block)?;
    if let Some(slot) = wire
        .get_mut("text")
        .filter(|slot| slot.as_str() == Some(""))
    {
        *slot = Value::String(text);
        return Ok(wire);
    }
    block.text = text;
    drop(wire);
    to_value(block)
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
    fn model_request_moves_tight_instruction_packs_without_changing_the_wire() {
        for (size, count, slack, moved) in [
            (65_535, 1, 0, false),
            (65_536, 1, 0, true),
            (8_192, 8, 0, true),
            (8_192, 7, 0, false),
            (130_000, 1, 270_000, false),
        ] {
            for history_size in [0, 7, 8, 18] {
                let mut blocks = (0..count)
                    .map(|i| {
                        let prefix = "🦀\t\0\\\"\né";
                        let mut text = String::with_capacity(size + slack);
                        for _ in 0..size / prefix.len() {
                            text.push_str(prefix);
                        }
                        text.extend(std::iter::repeat_n('x', size % prefix.len()));
                        let kind = if i % 2 == 0 {
                            InstructionKind::Project
                        } else {
                            InstructionKind::Developer
                        };
                        InstructionBlock::new(kind, text, i as u8)
                    })
                    .collect::<Vec<_>>();
                blocks.push(InstructionBlock::new(InstructionKind::System, "short", 62));
                let request = CanonicalModelRequest::new(
                    ModelRef::new("fixture", "model"),
                    (0..history_size)
                        .map(|i| CanonicalMessage::text(MessageRole::User, format!("row {i}")))
                        .collect(),
                )
                .with_instructions(blocks)
                .with_metadata(serde_json::json!({"value":"still separate", "count": 42}));
                let input = ProcessModelInput {
                    request,
                    stream: history_size != 7,
                };
                let expected = to_value(&input).unwrap();
                let ptr = input.request.instructions[0].text.as_ptr();
                let actual = encode(input).unwrap();
                assert_eq!(
                    serde_json::to_vec(&actual).unwrap(),
                    serde_json::to_vec(&expected).unwrap()
                );
                let body = actual["request"]["instructions"][0]["text"]
                    .as_str()
                    .unwrap();
                assert_eq!(body.as_ptr() == ptr, moved);
                if moved {
                    let Value::String(text) = &actual["request"]["instructions"][0]["text"] else {
                        unreachable!();
                    };
                    assert_eq!(text.capacity(), text.len());
                }
            }
        }
    }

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
        for (history_len, wide_instruction) in [(8, false), (3, true), (8, true)] {
            let mut rows = (0..history_len)
                .map(|_| CanonicalMessage::text(MessageRole::User, "я🦀".repeat(1024)))
                .collect::<Vec<_>>();
            rows.push(CanonicalMessage::new(
                MessageRole::User,
                vec![ContentPart::FileRef {
                    path: OsString::from_vec(vec![0xff]).into(),
                    content: None,
                }],
            ));
            let mut request =
                CanonicalModelRequest::new(ModelRef::new("fixture", "selected"), rows);
            if wide_instruction {
                request.instructions.push(InstructionBlock::new(
                    InstructionKind::Project,
                    "x".repeat(WIDE_INSTRUCTIONS_BYTES),
                    3,
                ));
            }
            let input = ProcessModelInput {
                request,
                stream: true,
            };
            let expected = to_value(&input).unwrap_err();
            let error = encode(input).unwrap_err();
            assert_eq!(expected.to_string(), error.to_string());
        }
    }
}
