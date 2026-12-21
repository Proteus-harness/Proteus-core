use super::*;
use serde_json::{Value, json};

#[test]
fn large_escaped_string_tail_matches_streaming_display_with_later_object() {
    let tail = "quoted \"\n\t🦀Я".repeat(8_192);
    let json_tail = serde_json::to_string(&tail).unwrap();
    let result = ToolResult::ok("call".into(), "").with_content(vec![
        ToolContent::Text { text: "one".into() },
        ToolContent::Text { text: "two".into() },
        ToolContent::Text {
            text: "three".into(),
        },
        ToolContent::Json {
            value: Value::String(tail),
        },
        ToolContent::Json {
            value: json!({"nested": ["last", true, null]}),
        },
    ]);
    let expected = format!("one\ntwo\nthree\n{json_tail}\n{{\"nested\":[\"last\",true,null]}}");
    let actual = result.text_or_status();
    assert!(
        actual == expected,
        "escaped structured tail or following JSON differed"
    );
    let mut streamed = Vec::new();
    result.write_text_or_status(&mut streamed).unwrap();
    assert!(
        streamed == expected.as_bytes(),
        "owned and streamed results differed"
    );
}
