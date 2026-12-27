use std::borrow::Cow;

use crate::model_standard::{CanonicalMessage, is_sensitive_history_key as is_sensitive_key};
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

/// A row projected at its journal path, borrowing the immutable value only
/// when the normal redaction classifier allows it.
pub fn redacted_history_row(
    message: &CanonicalMessage,
) -> anyhow::Result<Cow<'_, CanonicalMessage>> {
    // Preserve the immutable page (including its identity) when serialization
    // cannot hide a value. Unknown payloads still take the full serde path.
    if message.can_share_for_redaction() {
        return Ok(Cow::Borrowed(message));
    }
    // This row still occupies messages[] in the journal document.
    let mut row = serde_json::to_value(message)?;
    let mut path = Vec::with_capacity(8);
    path.extend([PathSegment::Key("messages"), PathSegment::ArrayItem]);
    redact_at_path(&mut row, &mut path);
    Ok(Cow::Owned(serde_json::from_value(row)?))
}

pub fn redacted_history(messages: &[CanonicalMessage]) -> anyhow::Result<Vec<CanonicalMessage>> {
    let mut redacted = Vec::with_capacity(messages.len());
    for message in messages {
        redacted.push(redacted_history_row(message)?.into_owned());
    }
    Ok(redacted)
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
            let projected = redacted_history_row(&row).unwrap();
            assert_eq!(
                matches!(projected, Cow::Borrowed(value) if std::ptr::eq(value, &row)),
                clean
            );
            assert_eq!(
                serde_json::to_value(projected).unwrap(),
                expected["messages"][0]
            );
            let rows = redacted_history(std::slice::from_ref(&row)).unwrap();
            assert_eq!(serde_json::to_value(&rows).unwrap(), expected["messages"]);
            assert_eq!(rows[0].parts.as_ptr() == row.parts.as_ptr(), clean);
        }
    }

    #[test]
    fn paged_calls_and_results_match_full_journal_redaction_even_after_envelope_changes() {
        use crate::{
            domain::{ToolCall, ToolContent, ToolResult},
            model_standard::{CanonicalMessage, ContentPart, HistoryPages, MessageRole},
        };
        let mut rows = Vec::new();
        for nested in [json!({"elapsed":11}), json!([{"aPi-KeY":"synthetic"}])] {
            rows.push(CanonicalMessage::new(
                MessageRole::Assistant,
                vec![ContentPart::ToolCall {
                    call: ToolCall::new(
                        "c",
                        "example",
                        json!({"arg":nested,"text":"x".repeat(4096)}),
                    )
                    .with_raw_arguments("verbatim"),
                }],
            ));
            rows.push(CanonicalMessage::new(
                MessageRole::Tool,
                vec![ContentPart::ToolResult {
                    result: ToolResult::ok("c".into(), "r".repeat(4096))
                        .with_content(vec![ToolContent::Json { value: nested }]),
                }],
            ));
        }
        rows.push(CanonicalMessage::text(
            MessageRole::User,
            "t".repeat(2 << 20),
        ));
        HistoryPages::default().evict(&mut rows).unwrap();
        rows.pop();
        assert!(rows.iter().all(|r| r.parts.is_cold()));
        rows.push(
            rows[0]
                .clone()
                .with_metadata(json!({"data":[{"sEt-CoOkIe":"synthetic"}]})),
        );
        let mut expected = json!({"messages":rows});
        assert!(redact_sensitive_values(&mut expected));
        for _ in 0..2 {
            let actual = redacted_history(&rows).unwrap();
            assert_eq!(serde_json::to_value(&actual).unwrap(), expected["messages"]);
            assert!(actual[..2].iter().all(|r| r.parts.is_cold()));
            assert!(actual[2..].iter().all(|r| !r.parts.is_cold()));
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
