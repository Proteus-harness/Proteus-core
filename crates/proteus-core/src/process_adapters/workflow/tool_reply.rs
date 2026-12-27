//! The single-tool relay receives an owned result after recording and presentation.
use proteus_module_protocol::ProcessModuleRpcError;
use serde_json::Value;

use crate::domain::{ToolContent, ToolResult};

use super::super::host_rpc::encode;

const LARGE_BODY_BYTES: usize = 64 * 1024;

fn transferable(body: &String) -> bool {
    // Keep the JSON owner's retained size equal to a freshly encoded string.
    body.len() >= LARGE_BODY_BYTES && body.len() == body.capacity()
}

fn content_body(part: &mut ToolContent) -> Option<(&'static str, &mut String)> {
    match part {
        ToolContent::Text { text } => Some(("text", text)),
        ToolContent::Image { data, .. } | ToolContent::Binary { data, .. } => Some(("data", data)),
        _ => None,
    }
}

pub(super) fn encode_tool_reply(
    mut result: ToolResult,
    method: &str,
) -> Result<Value, ProcessModuleRpcError> {
    let output = transferable(&result.output).then(|| std::mem::take(&mut result.output));
    let error = result
        .error
        .as_mut()
        .filter(|body| transferable(body))
        .map(std::mem::take);
    let content = result
        .content
        .iter_mut()
        .any(|part| content_body(part).is_some_and(|(_, body)| transferable(body)))
        .then(|| std::mem::take(&mut result.content));
    if output.is_none() && error.is_none() && content.is_none() {
        return encode(result, method);
    }

    let mut reply = encode(&result, method)?;
    let blank = |key| reply.get(key).and_then(Value::as_str) == Some("");
    if (output.is_none() || blank("output"))
        && (error.is_none() || blank("error"))
        && (content.is_none()
            || reply
                .get("content")
                .and_then(Value::as_array)
                .is_some_and(Vec::is_empty))
    {
        if let Some(output) = output {
            reply["output"] = Value::String(output);
        }
        if let Some(error) = error {
            reply["error"] = Value::String(error);
        }
        if let Some(content) = content {
            let parts = content
                .into_iter()
                .map(|part| encode_content(part, method))
                .collect::<Result<_, _>>()?;
            reply["content"] = Value::Array(parts);
        }
        return Ok(reply);
    }

    // Keep the typed serializer authoritative for any future wire shape.
    if let Some(output) = output {
        result.output = output;
    }
    if let Some(error) = error {
        result.error = Some(error);
    }
    if let Some(content) = content {
        result.content = content;
    }
    drop(reply);
    encode(result, method)
}

fn encode_content(mut part: ToolContent, method: &str) -> Result<Value, ProcessModuleRpcError> {
    let Some((key, body)) = content_body(&mut part).filter(|(_, body)| transferable(body)) else {
        return encode(part, method);
    };
    let body = std::mem::take(body);
    let mut reply = encode(&part, method)?;
    if let Some(slot) = reply.get_mut(key).filter(|slot| slot.as_str() == Some("")) {
        *slot = Value::String(body);
        return Ok(reply);
    }
    *content_body(&mut part).expect("same content variant").1 = body;
    encode(part, method)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::WORKFLOW_HOST_EXECUTE_TOOL_METHOD as METHOD;

    #[test]
    fn owned_tool_relay_reuses_only_tight_large_bodies_and_preserves_exact_json() {
        let mut clipped = String::with_capacity(2 * LARGE_BODY_BYTES);
        clipped.push_str(&"z".repeat(LARGE_BODY_BYTES));
        let mut result = ToolResult::new(
            "tool-fixture".into(),
            false,
            "a🦀\n\"".repeat(LARGE_BODY_BYTES / 7),
            vec![
                ToolContent::Text {
                    text: "y".repeat(LARGE_BODY_BYTES),
                },
                ToolContent::Text { text: clipped },
                ToolContent::Image {
                    mime_type: "image/png".into(),
                    data: "YQ==".repeat(LARGE_BODY_BYTES / 4),
                },
                ToolContent::Json {
                    value: serde_json::json!({"z":[-0.0, null, 42], "a":"строка"}),
                },
                ToolContent::Binary {
                    mime_type: "application/octet-stream".into(),
                    data: "QUJD".repeat(LARGE_BODY_BYTES / 4),
                },
            ],
            Some("err\r\n".repeat(LARGE_BODY_BYTES / 5 + 1)),
            serde_json::json!({"time": 33, "details": [{"x": true}]}),
        );
        result.output.push_str("0123456");
        result.output.shrink_to_fit();
        assert!(transferable(&result.output));
        let expected = encode(&result, METHOD).unwrap();
        let output = result.output.as_ptr();
        let error = result.error.as_ref().unwrap().as_ptr();
        let pointers: Vec<_> = result
            .content
            .iter_mut()
            .filter_map(|item| content_body(item).map(|(key, text)| (key, text.as_ptr())))
            .collect();
        let value = encode_tool_reply(result, METHOD).unwrap();
        assert_eq!(
            serde_json::to_vec(&value).unwrap(),
            serde_json::to_vec(&expected).unwrap()
        );
        assert_eq!(value["output"].as_str().unwrap().as_ptr(), output);
        assert_eq!(value["error"].as_str().unwrap().as_ptr(), error);
        for (index, (key, pointer)) in [0, 1, 2, 4].into_iter().zip(pointers) {
            let Value::String(ref text) = value["content"][index][key] else {
                panic!("expected string")
            };
            if index == 1 {
                assert_ne!(text.as_ptr(), pointer);
                assert_eq!(text.len(), text.capacity());
            } else {
                assert_eq!(text.as_ptr(), pointer);
            }
        }
    }

    #[test]
    fn ordinary_tool_replies_match_canonical_wire_including_threshold_edges() {
        for bytes in [
            0,
            17,
            LARGE_BODY_BYTES - 1,
            LARGE_BODY_BYTES,
            LARGE_BODY_BYTES + 1,
        ] {
            let result = ToolResult::ok("a".into(), "s".repeat(bytes)).with_content(vec![
                ToolContent::Text { text: "".into() },
                ToolContent::Json { value: Value::Null },
            ]);
            let value = encode(&result, METHOD).unwrap();
            let roundtrip = encode_tool_reply(result.clone(), METHOD).unwrap();
            assert_eq!(
                serde_json::to_vec(&roundtrip).unwrap(),
                serde_json::to_vec(&value).unwrap()
            );
            assert_eq!(
                serde_json::from_value::<ToolResult>(roundtrip).unwrap(),
                result
            );
        }
    }
}
