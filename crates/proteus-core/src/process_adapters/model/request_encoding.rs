//! Materialize the ordinary model worker input without retaining all the
//! owned canonical message bodies until the JSON array is complete.
use proteus_contracts::{
    contracts::{ModelInputEstimateRequest, ProcessModelInput},
    model_standard::{CanonicalPart, ContentPart, InstructionBlock},
};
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
    // Don't transfer large spare buffers from a truncated top-level value.
    let move_metadata = match &input.request.metadata {
        Value::String(s) => s.len() == s.capacity(),
        Value::Array(items) => items.len() == items.capacity(),
        Value::Object(_) => true,
        _ => false,
    };
    if !move_instructions && !move_messages && !move_metadata {
        return to_value(input);
    }

    let instructions = move_instructions.then(|| std::mem::take(&mut input.request.instructions));
    let messages = move_messages.then(|| std::mem::take(&mut input.request.messages));
    let metadata = move_metadata.then(|| std::mem::take(&mut input.request.metadata));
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
            && (metadata.is_none() || value.get("metadata").is_some_and(Value::is_null))
    }) else {
        // The typed request remains authoritative if a wire slot changes.
        if let Some(instructions) = instructions {
            input.request.instructions = instructions;
        }
        if let Some(messages) = messages {
            input.request.messages = messages;
        }
        if let Some(metadata) = metadata {
            input.request.metadata = metadata;
        }
        drop(wire);
        return to_value(input);
    };
    drop(input);

    if let Some(metadata) = metadata {
        request["metadata"] = metadata;
    }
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

// Context estimation forwards opaque material without interpreting it. A
// tight owned JSON leaf can supply the identical wire string directly.
const ESTIMATE_TEXT_BYTES: usize = 128 * 1024;

fn estimate_string(data: &Value) -> Option<Option<&str>> {
    fn fits(value: &Value) -> bool {
        matches!(value, Value::String(text) if
            text.len() >= ESTIMATE_TEXT_BYTES && text.len() == text.capacity())
    }
    if let Value::Object(fields) = data {
        if fields.len() > 8 {
            return None;
        }
        fields.iter().find_map(|(key, value)| {
            (key.len() <= 128 && fits(value)).then_some(Some(key.as_str()))
        })
    } else {
        fits(data).then_some(None)
    }
}

fn estimate_slot<'a>(data: &'a mut Value, field: Option<&str>) -> Option<&'a mut Value> {
    match field {
        Some(field) => data.get_mut(field),
        None => Some(data),
    }
}

pub(super) fn encode_input_estimate(mut request: ModelInputEstimateRequest) -> Result<Value> {
    if !request.parts.iter().any(|part| {
        matches!(&part.payload, ContentPart::Opaque { data, .. } if estimate_string(data).is_some())
    }) {
        return to_value(request);
    }
    let parts = std::mem::take(&mut request.parts);
    let mut wire = to_value(&request)?;
    let Some(slot) = wire
        .get_mut("parts")
        .and_then(Value::as_array_mut)
        .filter(|parts| parts.is_empty())
    else {
        request.parts = parts;
        return to_value(request);
    };
    slot.reserve_exact(parts.len());
    for part in parts {
        slot.push(encode_estimate_part(part)?);
    }
    Ok(wire)
}

fn encode_estimate_part(mut part: CanonicalPart) -> Result<Value> {
    let ContentPart::Opaque { data, .. } = &mut part.payload else {
        return to_value(part);
    };
    let Some(field) = estimate_string(data) else {
        return to_value(part);
    };
    let field = field.map(str::to_owned);
    let Some(Value::String(text)) = estimate_slot(data, field.as_deref()) else {
        return to_value(part);
    };
    let text = std::mem::take(text);
    let mut wire = to_value(&part)?;
    if let Some(slot) = wire
        .pointer_mut("/payload/Opaque/data")
        .and_then(|data| estimate_slot(data, field.as_deref()))
        .filter(|slot| slot.as_str() == Some(""))
    {
        *slot = Value::String(text);
        return Ok(wire);
    }
    // A change in the canonical shape must not change the old serialization.
    let ContentPart::Opaque { data, .. } = &mut part.payload else {
        unreachable!("estimate body retains its part variant");
    };
    *estimate_slot(data, field.as_deref()).expect("body put back in its own slot") =
        Value::String(text);
    drop(wire);
    to_value(part)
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
    fn owned_context_estimates_keep_wire_order_and_bounded_owners() {
        use proteus_contracts::model_standard::{PartProvenance, PartScope};
        use serde_json::json;
        let format = "fixture.context";
        for (width, slack, mode, expect_move) in [
            (ESTIMATE_TEXT_BYTES - 1, false, 0, false),
            (ESTIMATE_TEXT_BYTES, false, 0, true),
            (ESTIMATE_TEXT_BYTES + 1, false, 1, true),
            (3 * ESTIMATE_TEXT_BYTES, true, 1, false),
            (2 * ESTIMATE_TEXT_BYTES, false, 2, false),
        ] {
            let mut text = "\n🦀 \\".repeat(width / 8);
            text.truncate(text.floor_char_boundary(width));
            text.extend(std::iter::repeat_n('x', width - text.len()));
            text.shrink_to_fit();
            if slack {
                text.reserve_exact(width);
            }
            let owner = text.as_ptr();
            let data = if mode == 0 {
                Value::String(text)
            } else if mode == 1 {
                Value::Object(serde_json::Map::from_iter([
                    ("z".into(), json!({"control": [-0.0, true]})),
                    ("text".into(), Value::String(text)),
                    ("a".into(), Value::Null),
                ]))
            } else {
                json!({"z": [text], "a": true})
            };
            let part = CanonicalPart::new(
                PartProvenance::Model,
                PartScope::Conversation,
                ContentPart::Opaque {
                    format: format.into(),
                    data,
                },
            );
            let request = ModelInputEstimateRequest {
                model: ModelRef::new("fixture", "selected"),
                parts: vec![part],
            };
            let expected = serde_json::to_vec(&request).unwrap();
            let wire = encode_input_estimate(request).unwrap();
            assert_eq!(serde_json::to_vec(&wire).unwrap(), expected);
            let data = &wire["parts"][0]["payload"]["Opaque"]["data"];
            if mode < 2 {
                let value = if mode == 0 { data } else { &data["text"] };
                assert_eq!(value.as_str().unwrap().as_ptr() == owner, expect_move);
            }
        }
    }

    #[test]
    fn model_metadata_transfers_tight_text_but_not_spare_capacity() {
        for spare in [0, 256 * 1024] {
            let mut text = String::with_capacity(1 + spare);
            text.push('x');
            let ptr = text.as_ptr();
            let request = CanonicalModelRequest::new(ModelRef::new("fixture", "model"), vec![])
                .with_metadata(Value::String(text));
            let input = ProcessModelInput {
                request,
                stream: false,
            };
            let expected = to_value(&input).unwrap();
            let wire = encode(input).unwrap();
            assert_eq!(wire, expected);
            let Value::String(text) = &wire["request"]["metadata"] else {
                panic!()
            };
            assert_eq!(text.capacity(), text.len());
            if spare == 0 {
                assert_eq!(text.as_ptr(), ptr);
            }
        }
    }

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
