use std::{
    borrow::Cow,
    fmt,
    io::{self, Write},
};

use proteus_kernel_contracts::ids::CallId;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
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
        // Keep exact sizing for short structured results.
        let mut prefix = items.by_ref().map(|item| match item {
            ToolDisplayItem::Text(text) => Cow::Borrowed(text),
            item => Cow::Owned(item.to_string()),
        });
        let head = match (prefix.next(), prefix.next(), prefix.next()) {
            (None, _, _) => return self.empty_status().to_owned(),
            (Some(only), None, _) => return only.into_owned().into_boxed_str().into_string(),
            (Some(first), Some(second), None) => return [first, second].join("\n"),
            (Some(first), Some(second), Some(third)) => [first, second, third],
        };
        let known = self
            .display_items()
            .map(|item| {
                1 + match item {
                    ToolDisplayItem::Text(text) => text.len(),
                    ToolDisplayItem::Json(serde_json::Value::String(text)) => text.len() + 2,
                    ToolDisplayItem::Media(kind, mime) => {
                        "[ tool content: ]".len() + kind.len() + mime.len()
                    }
                    ToolDisplayItem::Json(_) => 0,
                }
            })
            .sum::<usize>()
            - 1;
        let mut text =
            String::with_capacity(known.max(head.iter().map(|s| s.len()).sum::<usize>() + 2));
        for part in head {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&part);
        }
        // Append each JSON value as one piece, reusing the same buffer.
        // Streaming unknown-size JSON directly can repeatedly grow the result.
        let mut scratch = String::new();
        for item in items {
            text.push('\n');
            match item {
                ToolDisplayItem::Text(part) => text.push_str(part),
                item @ ToolDisplayItem::Json(_) => {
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
