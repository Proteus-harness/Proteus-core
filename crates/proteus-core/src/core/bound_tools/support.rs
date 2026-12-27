use serde_json::Value;

use crate::domain::{PolicyDecision, ToolSpec, ToolSurface};

pub(super) fn visibility_decision_allows(
    spec: &ToolSpec,
    decision: PolicyDecision,
    can_request_approval: bool,
) -> bool {
    match decision {
        PolicyDecision::Allow => true,
        PolicyDecision::Ask { .. }
            if matches!(spec.surface, ToolSurface::ProviderHosted { .. }) =>
        {
            false
        }
        PolicyDecision::Ask { .. } => can_request_approval,
        PolicyDecision::Deny { .. } => false,
        _ => false,
    }
}

pub(super) fn truncate_utf8(
    mut value: String,
    max_bytes: usize,
    kind: &str,
) -> (String, bool, usize) {
    let original_bytes = value.len();
    if original_bytes <= max_bytes {
        // Native tools can clip a large scratch buffer in place before
        // returning. Do not retain that slack in recorded results while
        // treating the already accepted UTF-8 bytes as ordinary output.
        const MIN_SPARE_BYTES: usize = 256 * 1024;
        let spare = value.capacity() - original_bytes;
        if spare >= MIN_SPARE_BYTES && spare >= original_bytes.saturating_mul(3) {
            value.shrink_to_fit();
        }
        return (value, false, original_bytes);
    }

    let mut content_limit = max_bytes;
    loop {
        let head_limit = content_limit / 2;
        let head_end = value.floor_char_boundary(head_limit);
        let tail_start =
            value.ceil_char_boundary(original_bytes.saturating_sub(content_limit - head_limit));
        let shown_bytes = head_end + (original_bytes - tail_start);
        let notice = truncation_notice(kind, shown_bytes, original_bytes);
        let combined_len = shown_bytes + notice.len();
        if combined_len <= max_bytes {
            // Keep the original head and move only the retained tail. Don't
            // hold a second result buffer or keep the oversized capacity.
            value.replace_range(head_end..tail_start, &notice);
            value.shrink_to_fit();
            return (value, true, original_bytes);
        }
        if content_limit == 0 {
            return (
                notice[..notice.floor_char_boundary(max_bytes)].to_owned(),
                true,
                original_bytes,
            );
        }
        let overflow = combined_len - max_bytes;
        content_limit = content_limit.saturating_sub(overflow.max(1));
    }
}

fn truncation_notice(kind: &str, shown_bytes: usize, original_bytes: usize) -> String {
    format!(
        "\n[tool {kind} truncated: omitted {} of {original_bytes} bytes]\n",
        original_bytes - shown_bytes
    )
}

pub(super) fn metadata_with(metadata: Value, key: &str, value: Value) -> Value {
    let mut object = match metadata {
        Value::Object(object) => object,
        _ => serde_json::Map::new(),
    };
    object.insert(key.to_owned(), value);
    Value::Object(object)
}

#[cfg(test)]
mod payload_capacity_tests {
    use super::super::BoundTools;
    use crate::domain::ToolResult;
    use serde_json::json;

    #[test]
    fn accepted_tool_payload_keeps_bytes_not_large_native_scratch_capacity() {
        let clipped = |text: &str| {
            let mut buffer = String::with_capacity(4 * 1024 * 1024);
            buffer.push_str(text);
            buffer
        };
        let mut result = ToolResult::error("scope".into(), clipped("не готово"));
        result.output = clipped("result 🦀");
        result.metadata = json!({"source": "local test"});
        let expected = serde_json::to_vec(&result).unwrap();
        let result = BoundTools::truncate_result(result);
        assert_eq!(serde_json::to_vec(&result).unwrap(), expected);
        let retained = result.output.capacity() + result.error.as_ref().unwrap().capacity();
        println!("normalized tool text retained: {retained} bytes");
        assert!(retained < 1024, "short result kept native scratch capacity");

        let mut small = String::with_capacity(4096);
        small.push_str("small ordinary result");
        let owner = small.as_ptr();
        let capacity = small.capacity();
        let normal = BoundTools::truncate_result(ToolResult::ok("scope".into(), small));
        assert_eq!(normal.output.as_ptr(), owner);
        assert_eq!(normal.output.capacity(), capacity);
        assert_eq!(normal.metadata, serde_json::Value::Null);

        let long = BoundTools::truncate_result(ToolResult::ok("scope".into(), "я".repeat(110_000)));
        assert!(long.output.len() <= 200_000);
        assert!(long.output.contains("[tool output truncated:"));
        assert_eq!(long.metadata["output_original_bytes"], 220_000);
        assert_eq!(long.metadata["output_truncated"], true);
    }
}
