use serde_json::Value;

const REDACTED: &str = "[REDACTED]";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathSegment<'a> {
    Key(&'a str),
    ArrayItem,
}

pub fn redact_sensitive_values(value: &mut Value) -> bool {
    redact_at_path(value, &mut Vec::new())
}

pub fn redacted_history(
    messages: &[crate::model_standard::CanonicalMessage],
) -> anyhow::Result<Vec<crate::model_standard::CanonicalMessage>> {
    let mut redacted = Vec::with_capacity(messages.len());
    for message in messages {
        // Preserve the immutable page (including its identity) when serialization
        // cannot hide a value. Unknown payloads still take the full serde path.
        if !has_sensitive_key(&message.metadata)
            && (message.parts.stored_plain_body_bytes().is_some()
                || message
                    .parts
                    .with_parts(|parts| parts.iter().all(|part| shareable(&part.payload))))
        {
            redacted.push(message.clone());
            continue;
        }
        // This row still occupies messages[] in the journal document.
        let mut row = serde_json::to_value(message)?;
        let mut path = Vec::with_capacity(8);
        path.extend([PathSegment::Key("messages"), PathSegment::ArrayItem]);
        redact_at_path(&mut row, &mut path);
        redacted.push(serde_json::from_value(row)?);
    }
    Ok(redacted)
}

fn has_sensitive_key(value: &Value) -> bool {
    match value {
        Value::Object(map) => map
            .iter()
            .any(|(key, item)| is_sensitive_key(key) || has_sensitive_key(item)),
        Value::Array(items) => items.iter().any(has_sensitive_key),
        _ => false,
    }
}

fn shareable(payload: &crate::model_standard::ContentPart) -> bool {
    use crate::{domain::ToolContent, model_standard::ContentPart};
    match payload {
        ContentPart::Text { .. }
        | ContentPart::Reasoning { .. }
        | ContentPart::ReasoningSummary { .. } => true,
        ContentPart::ToolResult { result } => {
            !has_sensitive_key(&result.metadata)
                && result.content.iter().all(|item| match item {
                    ToolContent::Text { .. }
                    | ToolContent::Image { .. }
                    | ToolContent::Binary { .. } => true,
                    ToolContent::Json { value } => !has_sensitive_key(value),
                    _ => false,
                })
        }
        _ => false,
    }
}

fn redact_at_path<'a>(value: &'a mut Value, path: &mut Vec<PathSegment<'a>>) -> bool {
    let mut changed = false;
    match value {
        Value::Object(map) => {
            for (key, nested) in map {
                if is_schema_definition(path, key) {
                    continue;
                }
                if is_sensitive_key(key) {
                    *nested = Value::String(REDACTED.to_owned());
                    changed = true;
                    continue;
                }
                path.push(PathSegment::Key(key));
                changed |= redact_at_path(nested, path);
                path.pop();
            }
        }
        Value::Array(values) => {
            path.push(PathSegment::ArrayItem);
            for nested in values {
                changed |= redact_at_path(nested, path);
            }
            path.pop();
        }
        _ => {}
    }
    changed
}

fn is_schema_definition(path: &[PathSegment<'_>], key: &str) -> bool {
    use PathSegment::{ArrayItem, Key};

    match (key, path) {
        ("input_schema", [Key("request"), Key("tools"), ArrayItem])
        | ("input_schema", [Key("config_snapshot"), Key("tools"), ArrayItem, Key("spec")])
        | ("output_schema", [Key("request"), Key("tools"), ArrayItem, Key("surface")])
        | (
            "output_schema",
            [
                Key("config_snapshot"),
                Key("tools"),
                ArrayItem,
                Key("spec"),
                Key("surface"),
            ],
        )
        | ("schema", [Key("request"), Key("response_format"), Key("JsonSchema")]) => true,
        (
            "input_schema" | "output_schema" | "schema",
            [Key("output"), suffix @ ..] | [Key("input"), Key("event"), suffix @ ..],
        ) => {
            matches!(
                (key, suffix),
                (
                    "input_schema",
                    [Key("spec")] | [Key("request"), Key("tools"), ArrayItem]
                ) | (
                    "output_schema",
                    [Key("spec"), Key("surface")]
                        | [Key("request"), Key("tools"), ArrayItem, Key("surface")]
                ) | (
                    "schema",
                    [Key("request"), Key("response_format"), Key("JsonSchema")]
                )
            )
        }
        _ => false,
    }
}

/// Only argument values at canonical sensitive keys lose their schema semantics.
/// A marker in schema/spec metadata is not evidence of redacted arguments.
pub fn contains_redacted_sensitive_value(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.iter().any(|(key, nested)| {
            (is_sensitive_key(key) && nested.as_str() == Some(REDACTED))
                || contains_redacted_sensitive_value(nested)
        }),
        Value::Array(values) => values.iter().any(contains_redacted_sensitive_value),
        _ => false,
    }
}

const SENSITIVE_KEYS: &[&str] = &[
    "authorization",
    "api_key",
    "access_token",
    "refresh_token",
    "session_token",
    "password",
    "secret",
    "cookie",
    "set_cookie",
];

fn is_sensitive_key(key: &str) -> bool {
    SENSITIVE_KEYS.iter().any(|expected| {
        key.len() == expected.len()
            && key.bytes().zip(expected.bytes()).all(|(actual, expected)| {
                actual.eq_ignore_ascii_case(&expected) || (actual == b'-' && expected == b'_')
            })
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn share_only_clean_tool_rows_and_keep_nested_redaction() {
        use crate::{
            domain::{ToolContent, ToolResult},
            model_standard::{CanonicalMessage, ContentPart, MessageRole},
        };
        let output = "a".repeat(16_384);
        for (meta, nested, clean) in [
            (json!({"elapsed":3}), json!([{"ok":true}]), true),
            (json!({"elapsed":3}), json!([{"API-Key":"secret"}]), false),
            (
                json!({"data":[{"cookie":"test", "password":"hidden"}]}),
                json!(null),
                false,
            ),
        ] {
            let result = ToolResult::ok("call".into(), &output)
                .with_metadata(meta)
                .with_content(vec![ToolContent::Json { value: nested }]);
            let row =
                CanonicalMessage::new(MessageRole::Tool, vec![ContentPart::ToolResult { result }]);
            let mut expected = json!({"messages":[&row]});
            redact_sensitive_values(&mut expected);
            let rows = redacted_history(std::slice::from_ref(&row)).unwrap();
            assert_eq!(serde_json::to_value(&rows).unwrap(), expected["messages"]);
            assert_eq!(rows[0].parts.as_ptr() == row.parts.as_ptr(), clean);
        }
    }

    #[test]
    fn message_rows_keep_their_journal_path() {
        use crate::model_standard::{CanonicalMessage, MessageRole};
        let row = CanonicalMessage::text(MessageRole::User, "one").with_metadata(json!({
            "request": {"tools": [{"input_schema": {"password": "private"}}]},
            "keep": [1, 2]
        }));
        let mut expected = serde_json::json!({"messages": [&row, &row]});
        redact_sensitive_values(&mut expected);
        let rows = redacted_history(&[row.clone(), row]).unwrap();
        assert_eq!(serde_json::to_value(&rows).unwrap(), expected["messages"]);
        assert_eq!(
            rows[0].metadata["request"]["tools"][0]["input_schema"]["password"],
            "[REDACTED]"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unserializable_history_row_returns_an_error() {
        use crate::model_standard::{CanonicalMessage, ContentPart, MessageRole};
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};
        let rows = [
            CanonicalMessage::text(MessageRole::User, "one"),
            CanonicalMessage::new(
                MessageRole::User,
                vec![ContentPart::FileRef {
                    path: OsString::from_vec(vec![0xff]).into(),
                    content: None,
                }],
            ),
        ];
        assert!(redacted_history(&rows).is_err());
    }

    #[test]
    fn nested_case_and_separator_aliases_keep_the_same_boundary() {
        let mut value = json!({
            "request": {
                "tools": [{
                    "input_schema": {"API-Key": "property"},
                    "surface": {
                        "output_schema": {"Set-Cookie": "property"},
                        "metadata": {"sEt-CoOkIe": "synthetic"}
                    }
                }]
            },
            "items": [{"aCcEsS-tOkEn": 7, "access__token": "untouched"}],
            "Authorization": {"nested": true},
            "ѕecret": "untouched"
        });
        assert!(!contains_redacted_sensitive_value(&value));
        assert!(redact_sensitive_values(&mut value));
        assert!(contains_redacted_sensitive_value(&value));
        assert_eq!(
            value,
            json!({
                "request": {
                    "tools": [{
                        "input_schema": {"API-Key": "property"},
                        "surface": {
                            "output_schema": {"Set-Cookie": "property"},
                            "metadata": {"sEt-CoOkIe": REDACTED}
                        }
                    }]
                },
                "items": [{"aCcEsS-tOkEn": REDACTED, "access__token": "untouched"}],
                "Authorization": REDACTED,
                "ѕecret": "untouched"
            })
        );
    }

    #[test]
    fn arbitrary_schema_like_metadata_and_tool_args_are_still_redacted() {
        let mut value = json!({
            "metadata": {
                "input": {"event": {"spec": {"input_schema": {"password":"hook-like-secret"}}}},
                "request": {
                    "tools": [{
                        "input_schema": { "password": "actual-secret" }
                    }]
                }
            },
            "call": {
                "args": { "access_token": "tool-argument-secret" }
            }
        });

        redact_sensitive_values(&mut value);

        assert_eq!(
            value["metadata"]["request"]["tools"][0]["input_schema"]["password"],
            REDACTED
        );
        assert_eq!(value["call"]["args"]["access_token"], REDACTED);
        assert_eq!(
            value["metadata"]["input"]["event"]["spec"]["input_schema"]["password"],
            REDACTED
        );
    }

    #[test]
    fn config_snapshot_tool_schema_is_preserved_but_tool_metadata_is_redacted() {
        let schema = json!({
            "type": "object",
            "properties": { "password": { "type": "string" } }
        });
        let mut value = json!({
            "config_snapshot": {
                "tools": [{
                    "source": "test",
                    "spec": {
                        "input_schema": schema.clone(),
                        "metadata": { "password": "actual-secret" }
                    }
                }]
            }
        });

        redact_sensitive_values(&mut value);

        assert_eq!(
            value["config_snapshot"]["tools"][0]["spec"]["input_schema"],
            schema
        );
        assert_eq!(
            value["config_snapshot"]["tools"][0]["spec"]["metadata"]["password"],
            REDACTED
        );
    }
}
