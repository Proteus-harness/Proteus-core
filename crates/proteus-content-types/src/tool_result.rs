use std::{
    borrow::Cow,
    fmt,
    io::{self, Write},
};

use proteus_kernel_contracts::ids::CallId;
use serde::{Deserialize, Serialize};

#[cfg(test)]
mod trailing_string_tests;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ToolResult {
    pub call_id: CallId,
    pub ok: bool,
    pub output: String,
    pub content: Vec<ToolContent>,
    pub error: Option<String>,
    pub metadata: serde_json::Value,
}

impl PartialEq for ToolResult {
    fn eq(&self, other: &Self) -> bool {
        fn same_value<T: Eq>(left: &T, right: &T) -> bool {
            std::ptr::eq(left, right) || left == right
        }

        let Self {
            call_id,
            ok,
            output,
            content,
            error,
            metadata,
        } = self;
        // A borrowed comparison of an unchanged captured result should not
        // reread large identical strings. Nested content still uses PartialEq.
        call_id == &other.call_id
            && ok == &other.ok
            && same_value(output, &other.output)
            && content == &other.content
            && same_value(error, &other.error)
            && same_value(metadata, &other.metadata)
    }
}

impl ToolResult {
    /// Compare a joined result with its accepted outcome, excluding only
    /// the host-added timing field in object metadata. Does not allocate.
    pub fn same_outcome_ignoring_duration(&self, other: &Self) -> bool {
        let ToolResult {
            call_id,
            ok,
            output,
            content,
            error,
            metadata,
        } = self;
        call_id == &other.call_id
            && ok == &other.ok
            && output == &other.output
            && content == &other.content
            && error == &other.error
            && match (metadata.as_object(), other.metadata.as_object()) {
                (Some(a), Some(b)) => {
                    // Match object equality with only the top-level timing removed.
                    const TIMING: &str = "duration_ms";
                    a.len() - usize::from(a.contains_key(TIMING))
                        == b.len() - usize::from(b.contains_key(TIMING))
                        && a.iter()
                            .all(|(key, value)| key == TIMING || b.get(key) == Some(value))
                }
                _ => metadata == &other.metadata,
            }
    }

    /// Успешный результат с текстовым выводом.
    pub fn ok(call_id: CallId, output: impl Into<String>) -> Self {
        Self {
            call_id,
            ok: true,
            output: output.into(),
            content: Vec::new(),
            error: None,
            metadata: serde_json::Value::Null,
        }
    }

    /// Результат-ошибка.
    pub fn error(call_id: CallId, error: impl Into<String>) -> Self {
        Self {
            call_id,
            ok: false,
            output: String::new(),
            content: Vec::new(),
            error: Some(error.into()),
            metadata: serde_json::Value::Null,
        }
    }

    /// Полный конструктор со всеми полями.
    pub fn new(
        call_id: CallId,
        ok: bool,
        output: String,
        content: Vec<ToolContent>,
        error: Option<String>,
        metadata: serde_json::Value,
    ) -> Self {
        Self {
            call_id,
            ok,
            output,
            content,
            error,
            metadata,
        }
    }

    pub fn with_metadata(mut self, metadata: serde_json::Value) -> Self {
        self.metadata = metadata;
        self
    }

    pub fn with_content(mut self, content: Vec<ToolContent>) -> Self {
        self.content = content;
        self
    }

    /// Text representation for model/UI boundaries where an empty result would
    /// otherwise disappear.
    pub fn text_or_status(&self) -> String {
        if let Some(text) = self.direct_text() {
            return text.to_owned();
        }
        use fmt::Write as _;
        let mut items = self.display_items();
        // Keep exact sizing for short structured results without a sizing pass.
        let head = match (items.next(), items.next(), items.next()) {
            (None, _, _) => return self.empty_status().to_owned(),
            (Some(ToolDisplayItem::Json(value @ serde_json::Value::String(text))), None, _)
                if text.len() >= 64 * 1024 =>
            {
                // Compact Value display uses this same Serde serializer.
                // Skip forwarding every escaped fragment through fmt into
                // another string when this value is the entire display.
                return serde_json::to_string(value)
                    .expect("serialize a tool JSON display string")
                    .into_boxed_str()
                    .into_string();
            }
            (Some(only), None, _) => {
                return only.render().into_owned().into_boxed_str().into_string();
            }
            (Some(first), Some(second), None) => {
                // An ordinary two-piece join is cheap, except when rendering
                // a large JSON string already allocates the entire escaped
                // body. Write it into the final row rather than retaining
                // that temporary alongside the join. Arbitrary JSON still
                // follows the exact-size join below.
                if let Some(capacity) = first.streamed_pair_capacity(&second) {
                    let mut text = String::with_capacity(capacity);
                    write!(text, "{first}\n{second}").expect("write to String");
                    text.shrink_to_fit();
                    return text;
                }
                return [first.render(), second.render()].join("\n");
            }
            (Some(first), Some(second), Some(third)) => [first, second, third],
        };
        let known = self
            .display_items()
            .map(|item| 1 + item.minimum_display_bytes().unwrap_or_default())
            .sum::<usize>()
            - 1;
        let mut text;
        if head
            .iter()
            .all(|item| item.minimum_display_bytes().is_some())
        {
            // With a useful lower bound, format straight into the result. In
            // particular, long JSON strings don't need independent head buffers.
            text = String::with_capacity(known);
            for (index, item) in head.iter().enumerate() {
                if index != 0 {
                    text.push('\n');
                }
                write!(text, "{item}").expect("write to String");
            }
        } else {
            // Keep exact head sizing for arbitrary JSON with unknown length.
            let head = head.map(ToolDisplayItem::render);
            text =
                String::with_capacity(known.max(head.iter().map(|s| s.len()).sum::<usize>() + 2));
            for part in head {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&part);
            }
        }
        // String tails already contributed their body length to the reserve.
        // Keep the separate buffer for arbitrary JSON with no size estimate:
        // emitting it whole avoids repeatedly growing the result.
        let mut scratch = String::new();
        for item in items {
            text.push('\n');
            match item {
                ToolDisplayItem::Text(part) => text.push_str(part),
                item @ ToolDisplayItem::Json(value) if !value.is_string() => {
                    scratch.clear();
                    write!(scratch, "{item}").expect("write to String");
                    text.push_str(&scratch);
                }
                item => write!(text, "{item}").expect("write to String"),
            }
        }
        drop(scratch);
        text.shrink_to_fit();
        text
    }

    /// Stream the same text to a writer, propagating a byte limit or other
    /// write error before formatting any remaining content.
    pub fn write_text_or_status(&self, mut writer: impl Write) -> io::Result<()> {
        if let Some(text) = self.direct_text() {
            return writer.write_all(text.as_bytes());
        }
        let mut items = self.display_items();
        let Some(first) = items.next() else {
            return writer.write_all(self.empty_status().as_bytes());
        };
        write!(writer, "{first}")?;
        for item in items {
            write!(writer, "\n{item}")?;
        }
        Ok(())
    }

    fn direct_text(&self) -> Option<&str> {
        self.error
            .as_deref()
            .filter(|text| !text.is_empty())
            .or_else(|| (!self.output.is_empty()).then_some(self.output.as_str()))
    }

    fn display_items(&self) -> impl Iterator<Item = ToolDisplayItem<'_>> {
        self.content.iter().filter_map(|content| match content {
            ToolContent::Text { text } if !text.is_empty() => Some(ToolDisplayItem::Text(text)),
            ToolContent::Json { value } => Some(ToolDisplayItem::Json(value)),
            ToolContent::Image { mime_type, .. } => {
                Some(ToolDisplayItem::Media("image", mime_type))
            }
            ToolContent::Binary { mime_type, .. } => {
                Some(ToolDisplayItem::Media("binary", mime_type))
            }
            _ => None,
        })
    }

    fn empty_status(&self) -> &'static str {
        if self.ok {
            "(no output)"
        } else {
            "(tool failed without an error message)"
        }
    }
}

enum ToolDisplayItem<'a> {
    Text(&'a str),
    Json(&'a serde_json::Value),
    Media(&'static str, &'a str),
}

impl<'a> ToolDisplayItem<'a> {
    fn render(self) -> Cow<'a, str> {
        match self {
            Self::Text(text) => Cow::Borrowed(text),
            item => Cow::Owned(item.to_string()),
        }
    }

    fn streamed_pair_capacity(&self, other: &Self) -> Option<usize> {
        const LARGE_JSON_BYTES: usize = 64 * 1024;
        const MAX_PLAIN_SIBLING_BYTES: usize = 4 * 1024;
        let left_json = self.json_string_len();
        let right_json = other.json_string_len();
        if left_json.unwrap_or(0).max(right_json.unwrap_or(0)) < LARGE_JSON_BYTES {
            return None;
        }
        let left = self.minimum_display_bytes()?;
        let right = other.minimum_display_bytes()?;
        // Escaping can grow the destination past its lower bound. Do not
        // double a large borrowed text sibling that the old join only copies
        // once. A JSON sibling already needs its own formatted buffer.
        if (left_json.is_none() && left > MAX_PLAIN_SIBLING_BYTES)
            || (right_json.is_none() && right > MAX_PLAIN_SIBLING_BYTES)
        {
            return None;
        }
        left.checked_add(right)?.checked_add(1)
    }

    fn json_string_len(&self) -> Option<usize> {
        match self {
            Self::Json(serde_json::Value::String(text)) => Some(text.len()),
            _ => None,
        }
    }

    fn minimum_display_bytes(&self) -> Option<usize> {
        match self {
            Self::Text(text) => Some(text.len()),
            Self::Json(serde_json::Value::String(text)) => Some(text.len() + 2),
            Self::Media(kind, mime) => Some("[ tool content: ]".len() + kind.len() + mime.len()),
            Self::Json(_) => None,
        }
    }
}

impl fmt::Display for ToolDisplayItem<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text(text) => formatter.write_str(text),
            Self::Json(value) => fmt::Display::fmt(value, formatter),
            Self::Media(kind, mime_type) => write!(formatter, "[{kind} tool content: {mime_type}]"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ToolContent {
    Text { text: String },
    Json { value: serde_json::Value },
    Image { mime_type: String, data: String },
    Binary { mime_type: String, data: String },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn result_equality_checks_every_field_of_detached_results() {
        let result = ToolResult::ok("original".into(), "large result".repeat(4096))
            .with_metadata(json!({"version":1,"values":[2,3]}))
            .with_content(vec![ToolContent::Text {
                text: "extra".into(),
            }]);
        assert_eq!(&result, &result);
        let edits: [fn(&mut ToolResult); 6] = [
            |next| next.call_id.push('x'),
            |next| next.ok = false,
            |next| next.output.push('!'),
            |next| next.content.push(ToolContent::Json { value: json!(2) }),
            |next| next.error = Some("edited".into()),
            |next| next.metadata["version"] = json!(2),
        ];
        for edit in edits {
            let mut detached = result.clone();
            assert_eq!(result, detached);
            edit(&mut detached);
            assert_ne!(result, detached);
            assert_ne!(detached, result);
        }
    }

    #[test]
    fn large_single_json_string_keeps_the_compact_display_and_capacity() {
        for atom in [
            "plain text ",
            "line \n\0\t\\\"\r",
            "строка 🧪\u{2028}\u{2029}",
            "source line (quoted) \n    return 1;\n",
        ] {
            for size in [3, 65_535, 65_536, 65_537, 163_840] {
                let mut text = atom.repeat(size / atom.len());
                text.extend(std::iter::repeat_n('x', size - text.len()));
                let value = json!(text);
                let result = ToolResult::ok("single-json".into(), "").with_content(vec![
                    ToolContent::Json {
                        value: value.clone(),
                    },
                ]);
                let displayed = result.text_or_status();
                assert_eq!(displayed, format!("{value}"));
                assert_eq!(displayed.as_bytes(), content_text_from_stream(&result));
                assert_eq!(displayed.capacity(), displayed.len());
            }
        }
    }

    #[test]
    fn two_piece_large_json_display_matches_streamed_text_and_keeps_no_slack() {
        let atom = "\u{0}\t\r\n\"\\é𐐀";
        for bytes in [65_535, 65_536, 65_537, 150_000] {
            let mut text = atom.repeat(bytes / atom.len());
            text.extend(std::iter::repeat_n('x', bytes - text.len()));
            let large = ToolContent::Json { value: json!(text) };
            for other in [
                ToolContent::Text {
                    text: "title".into(),
                },
                ToolContent::Image {
                    mime_type: "image/png".into(),
                    data: "blob".into(),
                },
                ToolContent::Json {
                    value: json!("more\nquoted text"),
                },
                ToolContent::Json {
                    value: json!({"fallback":[13, true]}),
                },
                ToolContent::Text {
                    text: "wide plain sibling".repeat(8192),
                },
            ] {
                for content in [
                    vec![large.clone(), other.clone()],
                    vec![other, large.clone()],
                ] {
                    let result = ToolResult::ok("pair".into(), "").with_content(content);
                    let expected = content_text_from_stream(&result);
                    let actual = result.text_or_status();
                    assert_eq!(actual.as_bytes(), expected);
                    assert_eq!(actual.capacity(), actual.len());
                }
            }
        }
    }

    fn content_text_from_stream(result: &ToolResult) -> Vec<u8> {
        let mut expected = Vec::new();
        result.write_text_or_status(&mut expected).unwrap();
        expected
    }

    #[test]
    fn full_output_preserves_mixed_structured_text_and_streamed_bytes() {
        let result = ToolResult::ok("calls".into(), "").with_content(vec![
            ToolContent::Text { text: "".into() },
            ToolContent::Json {
                value: json!("a\n🦀\"b"),
            },
            ToolContent::Text {
                text: "plain\ttext".into(),
            },
            ToolContent::Image {
                mime_type: "image/png".into(),
                data: "not display text".into(),
            },
            ToolContent::Json {
                value: json!({"result": ["я", true, null]}),
            },
            ToolContent::Json {
                value: json!("ended"),
            },
        ]);
        let expected = concat!(
            "\"a\\n🦀\\\"b\"\nplain\ttext\n[image tool content: image/png]\n",
            "{\"result\":[\"я\",true,null]}\n\"ended\""
        );
        assert_eq!(result.text_or_status(), expected);
        let mut streamed = Vec::new();
        result.write_text_or_status(&mut streamed).unwrap();
        assert_eq!(streamed, expected.as_bytes());
    }
}
