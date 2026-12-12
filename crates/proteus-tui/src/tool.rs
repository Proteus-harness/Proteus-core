//! Presentation of the public transcript only. In particular this is never
//! used to abbreviate the approval form or to construct an actual tool call.
use proteus_contracts::app_protocol::AppTranscriptTool as Tool;
use serde_json::Value;

use crate::text::clip;

pub(crate) fn status(status: &str) -> &str {
    match status {
        "done" | "completed" => "готово",
        "running" => "в работе",
        "failed" | "error" => "ошибка",
        "denied" | "rejected" => "отклонено",
        "interrupted" | "canceled" | "cancelled" => "остановлено",
        other => other,
    }
}

pub(crate) fn label(tool: &Tool) -> &str {
    match tool.name.as_str() {
        "request_user_input" => "Вопрос",
        _ => &tool.name,
    }
}

/// Show what was actually attempted. Keep unknown tools useful without
/// printing arbitrary fields or their entire (possibly large) result.
pub(crate) fn preview(tool: &Tool, width: usize) -> String {
    let args = tool.effective_args.as_ref().unwrap_or(&tool.args);
    let summary = args
        .pointer("/questions/0/question")
        .and_then(Value::as_str)
        .or_else(|| {
            [
                "command",
                "cmd",
                "path",
                "file_path",
                "url",
                "query",
                "pattern",
                "description",
                "title",
            ]
            .iter()
            .find_map(|key| args.get(*key)?.as_str())
        });
    if let Some(text) = summary {
        return clip(text, width);
    }
    if let Some(argv) = args.get("command").and_then(Value::as_array) {
        let mut text = String::new();
        for part in argv.iter().filter_map(Value::as_str) {
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(part);
            if text.len() >= width.saturating_mul(4) {
                break;
            }
        }
        return clip(&text, width);
    }
    clip(status(&tool.status), width)
}

pub(crate) fn details(tool: &Tool) -> String {
    let pretty = |value: &Value| serde_json::to_string_pretty(value).unwrap_or_default();
    let mut text = format!(
        "{} · {}\n\nЗапрос\n{}",
        tool.name,
        status(&tool.status),
        pretty(&tool.args)
    );
    if let Some(effective) = &tool.effective_args
        && effective != &tool.args
    {
        text.push_str("\n\nПосле обработки Core\n");
        text.push_str(&pretty(effective));
    }
    if let Some(output) = &tool.result {
        text.push_str("\n\nРезультат\n");
        text.push_str(output);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn summary_uses_the_resolved_target_but_details_keep_both_requests() {
        let mut call: Tool = serde_json::from_value(json!({
            "call_id":"one","name":"test","status":"done","args":{"path":"first"},
            "effective_args":{"path":"second"},"metadata":null,"result":"out"
        }))
        .unwrap();
        assert_eq!(preview(&call, 12), "second");
        let document = details(&call);
        for part in ["first", "second", "out"] {
            assert!(document.contains(part));
        }
        call.effective_args = Some(json!({"command":["echo", "a\u{1b}[2J"]}));
        assert_eq!(preview(&call, 40), "echo a�[2J");
    }
}
