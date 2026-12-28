//! Shared catalogue preview policy for Core and storage implementations.

use std::io;

use proteus_contracts::{
    domain::{ToolContent, ToolResult},
    model_standard::{CanonicalMessage, ContentPart, MessageRole},
};

const PREVIEW_CHARS: usize = 160;

/// A catalogue excerpt from canonical conversation messages.
pub fn canonical(messages: &[CanonicalMessage]) -> Option<String> {
    let preview = |message: &CanonicalMessage| {
        message.parts.with_parts(|parts| {
            parts.iter().find_map(|part| match &part.payload {
                ContentPart::Text { text }
                | ContentPart::Reasoning { text, .. }
                | ContentPart::ReasoningSummary { text } => session_preview_text(text),
                ContentPart::ToolResult { result } => preview_tool_result(result),
                _ => None,
            })
        })
    };
    messages
        .iter()
        .filter(|message| message.role == MessageRole::User)
        .find_map(preview)
        // Every user message has already failed to produce an excerpt.
        .or_else(|| {
            messages
                .iter()
                .filter(|message| message.role != MessageRole::User)
                .find_map(preview)
        })
}

/// A catalogue excerpt from already-projected rows. The caller owns row extraction.
pub fn from_text_rows<T>(
    rows: &[T],
    is_user: impl Fn(&T) -> bool,
    text: impl Fn(&T) -> &str,
) -> Option<String> {
    from_text_row_iter(rows.iter(), is_user, text)
}

/// Prefer user text, then try non-user rows in their original order.
pub fn from_text_row_iter<'a, T: 'a>(
    rows: impl Iterator<Item = &'a T> + Clone,
    is_user: impl Fn(&T) -> bool,
    text: impl Fn(&T) -> &str,
) -> Option<String> {
    // Both drop before the text extractor, even if cloning fails.
    let (source, authored_by_user) = (rows, is_user);
    source
        .clone()
        .filter(|row| authored_by_user(row))
        // Every user row reaching this fallback already had no excerpt.
        .chain(source.filter(|row| !authored_by_user(row)))
        .find_map(|row| session_preview_text(text(row)))
}

/// Bounded excerpt state for display rows that arrive one page at a time.
#[derive(Default)]
pub struct TextPreview {
    choice: PreviewChoice,
}

#[derive(Default)]
enum PreviewChoice {
    #[default]
    Empty,
    Fallback(String),
    User(String),
}

impl TextPreview {
    pub fn observe(&mut self, is_user: bool, text: &str) {
        match (&self.choice, is_user) {
            (PreviewChoice::User(_), _) | (PreviewChoice::Fallback(_), false) => return,
            _ => {}
        }
        if let Some(text) = session_preview_text(text) {
            self.choice = if is_user {
                PreviewChoice::User(text)
            } else {
                PreviewChoice::Fallback(text)
            };
        }
    }

    /// Already validated rows need not be visited after finding user text.
    /// Use `observe` with external readers that must still validate the suffix.
    pub fn observe_rows<'a>(&mut self, rows: impl IntoIterator<Item = (bool, &'a str)>) {
        if matches!(self.choice, PreviewChoice::User(_)) {
            return;
        }
        for (is_user, text) in rows {
            self.observe(is_user, text);
            if matches!(self.choice, PreviewChoice::User(_)) {
                break;
            }
        }
    }

    /// Merge an excerpt from a later consecutive segment in row order.
    pub fn append(&mut self, later: Self) {
        if matches!(
            (&self.choice, &later.choice),
            (PreviewChoice::Empty, _) | (PreviewChoice::Fallback(_), PreviewChoice::User(_))
        ) {
            self.choice = later.choice;
        }
    }

    pub fn finish(self) -> Option<String> {
        match self.choice {
            PreviewChoice::Empty => None,
            PreviewChoice::Fallback(text) | PreviewChoice::User(text) => Some(text),
        }
    }
}

fn preview_tool_result(result: &ToolResult) -> Option<String> {
    // text_or_status chooses nonempty fields before formatting compound content.
    // Borrow the direct value until trimming and truncation.
    if let Some(error) = result.error.as_deref().filter(|error| !error.is_empty()) {
        return session_preview_text(error);
    }
    if !result.output.is_empty() {
        return session_preview_text(&result.output);
    }
    // One nonempty structured text part formats verbatim. Empty text
    // still needs the formatter's no-output status.
    if let [ToolContent::Text { text }] = result.content.as_slice()
        && !text.is_empty()
    {
        return session_preview_text(text);
    }
    let mut preview = PreviewPrefix::new();
    // A confirmed ellipsis intentionally stops the formatter. Only a write
    // error before that point needs the full-text fallback.
    if result.write_text_or_status(&mut preview).is_err() && !preview.truncated {
        // The display writer sends UTF-8 fragments. Preserve the regular
        // formatter if a future producer sends a byte-fragmented string.
        return session_preview_text(&result.text_or_status());
    }
    preview.finish()
}

/// Keep just the first scalars, but only truncate once the trimmed result is
/// known to be longer. Trailing whitespace alone must not add an ellipsis.
struct PreviewPrefix {
    bytes: [u8; PREVIEW_CHARS * 4],
    len: usize,
    chars: usize,
    nonspace_end: usize,
    truncated: bool,
}

impl PreviewPrefix {
    fn new() -> Self {
        Self {
            bytes: [0; PREVIEW_CHARS * 4],
            len: 0,
            chars: 0,
            nonspace_end: 0,
            truncated: false,
        }
    }

    fn finish(&self) -> Option<String> {
        let (end, suffix) = if self.truncated {
            (self.len, "...")
        } else {
            (self.nonspace_end, "")
        };
        if end == 0 {
            return None;
        }
        let prefix = std::str::from_utf8(&self.bytes[..end]).expect("complete preview scalars");
        let mut text = String::with_capacity(end + suffix.len());
        text.push_str(prefix);
        text.push_str(suffix);
        Some(text)
    }
}

impl io::Write for PreviewPrefix {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.truncated {
            return Err(io::ErrorKind::WriteZero.into());
        }
        let text = std::str::from_utf8(bytes).map_err(|_| io::ErrorKind::InvalidData)?;
        let text = if self.chars == 0 {
            trim_preview_start(text)
        } else {
            text
        };
        let mut chars = text.char_indices();
        let mut end = 0;
        while self.chars < PREVIEW_CHARS {
            let Some((i, ch)) = chars.next() else { break };
            self.chars += 1;
            end = i + ch.len_utf8();
            if !ch.is_whitespace() {
                self.nonspace_end = self.len + end;
            }
        }
        self.bytes[self.len..self.len + end].copy_from_slice(&text.as_bytes()[..end]);
        self.len += end;
        if !chars.as_str().trim_start().is_empty() {
            self.truncated = true;
            return Err(io::ErrorKind::WriteZero.into());
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn session_preview_text(text: &str) -> Option<String> {
    let text = trim_preview_start(text);
    if text.is_empty() {
        return None;
    }
    // The public preview limit counts Unicode scalar values, not bytes.
    if text.len() > PREVIEW_CHARS
        && let Some((end, next)) = preview_limit(text)
    {
        // A visible scalar past the limit already proves truncation. Only
        // inspect the suffix when that first extra scalar is whitespace.
        // Scan forward so the first visible scalar short-circuits even when
        // followed by a long tail of indentation or command-output padding.
        if next.is_whitespace() && trim_preview_start(&text[end..]).is_empty() {
            return Some(text[..end].trim_end().to_owned());
        }
        let mut preview = String::with_capacity(end + 3);
        preview.push_str(&text[..end]);
        preview.push_str("...");
        return Some(preview);
    }
    Some(text.trim_end().to_owned())
}

fn trim_preview_start(text: &str) -> &str {
    // The default path is usually one or no leading scalars.
    if text.len() >= 256 && matches!(text.as_bytes()[0], b' ' | b'\t'..=b'\r') {
        return trim_ascii_padding_blocks(text).trim_start();
    }
    text.trim_start()
}

#[inline(never)]
fn trim_ascii_padding_blocks(text: &str) -> &str {
    const HIGH: u64 = u64::from_ne_bytes([0x80; 8]);
    const LOW: u64 = !HIGH;
    const FIRST_CONTROL: u64 = u64::from_ne_bytes([b'\t'; 8]);
    const END_CONTROL: u64 = u64::from_ne_bytes([b'\r' + 1; 8]);
    const SPACES: u64 = u64::from_ne_bytes([b' '; 8]);

    let mut offset = 0;
    for &block in text.as_bytes().as_chunks::<8>().0 {
        let word = u64::from_ne_bytes(block);
        let marked = word | HIGH;
        // Each lane is at least 0x80, so these subtractions do not borrow
        // between bytes. Include vertical tab as char::is_whitespace does.
        let controls = (marked - FIRST_CONTROL) & !(marked - END_CONTROL);
        let delta = word ^ SPACES;
        // A low seven-bit value plus 0x7f cannot carry to the next byte.
        let spaces = !(((delta & LOW) + LOW) | delta);
        if (controls | spaces) & !word & HIGH != HIGH {
            break;
        }
        offset += 8;
    }
    // Skipped groups contain only complete ASCII scalars. Unicode trimming
    // still handles the first mixed group and any remainder.
    &text[offset..]
}

fn preview_limit(text: &str) -> Option<(usize, char)> {
    let end = text.floor_char_boundary(PREVIEW_CHARS);
    let (prefix, rest) = text.split_at(end);
    // Count the bounded prefix in bulk, then decode only the remaining scalars.
    let remaining = PREVIEW_CHARS - prefix.chars().count();
    rest.char_indices()
        .nth(remaining)
        .map(|(i, ch)| (end + i, ch))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_ascii_padding_keeps_full_unicode_whitespace_semantics() {
        fn expected(text: &str) -> Option<String> {
            let text = text.trim();
            if text.is_empty() {
                None
            } else if let Some((end, _)) = text.char_indices().nth(PREVIEW_CHARS) {
                Some(format!("{}...", &text[..end]))
            } else {
                Some(text.to_owned())
            }
        }

        let padding = " \t\n\x0b\x0c\r".repeat(96);
        for ch in (0..=127).map(|code| char::from_u32(code).unwrap()).chain([
            '\u{85}', '\u{a0}', '\u{1680}', '\u{2003}', '\u{200b}', '\u{2028}', '\u{3000}', '界',
            '🦀',
        ]) {
            for offset in 0..8 {
                let pre = &padding[..padding.len() - offset];
                for value in [
                    format!("{pre}{ch}{padding}"),
                    format!("{pre}{ch}{padding}more"),
                    format!("{}{pre}{ch}{padding}", "é".repeat(PREVIEW_CHARS)),
                ] {
                    assert_eq!(trim_preview_start(&value), value.trim_start());
                    assert_eq!(session_preview_text(&value), expected(&value));
                }
            }
        }
    }

    #[test]
    fn the_preview_boundary_preserves_scalars_and_trimming() {
        // Put one-, two-, three- and four-byte scalars around the byte and
        // scalar boundaries, with and without visible content after them.
        for fill in ['x', 'é', '界', '🦀'] {
            for prefix in 148..=164 {
                for middle in ["", "é", "界", "🦀", "🦀test", "  \u{2003}", "\u{85}"] {
                    for suffix in ["", " \n\t\r ", "visible", "   \u{a0}visible "] {
                        let text = format!(
                            " \u{2003}{}{middle}{suffix}",
                            fill.to_string().repeat(prefix)
                        );
                        let trimmed = text.trim();
                        let expected = trimmed.char_indices().nth(PREVIEW_CHARS).map_or_else(
                            || trimmed.to_owned(),
                            |(end, _)| format!("{}...", &trimmed[..end]),
                        );
                        assert_eq!(session_preview_text(&text), Some(expected), "{text:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn streaming_preview_matches_borrowed_rows_across_page_boundaries() {
        let unicode = "界".repeat(161);
        let rows = [
            (false, " old fallback "),
            (true, "  "),
            (false, "new fallback"),
            (true, &unicode),
            (true, "later user"),
        ];
        for end in 0..=rows.len() {
            for split in 0..=end {
                let mut preview = TextPreview::default();
                for &(user, text) in &rows[..split] {
                    preview.observe(user, text);
                }
                for &(user, text) in &rows[split..end] {
                    preview.observe(user, text);
                }
                assert_eq!(
                    preview.finish(),
                    from_text_rows(&rows[..end], |row| row.0, |row| row.1)
                );
            }
        }
    }

    #[test]
    fn fallback_does_not_read_blank_user_rows_a_second_time() {
        let texts = [" \u{2003}", "", " first fallback ", "later fallback"];
        let reads = std::cell::Cell::new([0; 4]);
        let rows = [0, 1, 2, 3];
        let preview = from_text_rows(
            &rows,
            |&row| row < 2,
            |&row| {
                let mut counts = reads.get();
                counts[row] += 1;
                reads.set(counts);
                texts[row]
            },
        );
        assert_eq!(preview.as_deref(), Some("first fallback"));
        assert_eq!(reads.get(), [1, 1, 1, 0]);
    }

    #[test]
    fn merged_excerpts_match_the_title_from_consecutive_rows() {
        let rows = [
            (false, "first fallback"),
            (true, " "),
            (false, "second fallback"),
            (true, "first user"),
            (true, "second user"),
        ];
        for end in 0..=rows.len() {
            for split in 0..=end {
                let mut early = TextPreview::default();
                early.observe_rows(rows[..split].iter().copied());
                let mut later = TextPreview::default();
                later.observe_rows(rows[split..end].iter().copied());
                early.append(later);
                assert_eq!(
                    early.finish(),
                    from_text_rows(&rows[..end], |row| row.0, |row| row.1)
                );
            }
        }
    }

    #[test]
    fn ready_rows_stop_before_the_suffix_but_keep_first_user_priority() {
        let mut preview = TextPreview::default();
        let visited = std::cell::Cell::new(0);
        let rows = [
            (false, " fallback "),
            (true, "\u{2003}"),
            (false, "later fallback"),
            (true, " выбранный "),
            (true, "ignore suffix"),
        ];
        let counted = || {
            rows.iter()
                .copied()
                .inspect(|_| visited.set(visited.get() + 1))
        };
        preview.observe_rows(counted());
        assert_eq!(visited.get(), 4);
        preview.observe_rows(counted());
        assert_eq!(visited.get(), 4);
        assert_eq!(preview.finish().as_deref(), Some("выбранный"));

        let mut no_user = TextPreview::default();
        no_user.observe_rows(rows[..3].iter().copied());
        assert_eq!(no_user.finish().as_deref(), Some("fallback"));
    }

    #[test]
    fn preview_trims_before_testing_the_unicode_limit() {
        let exact = "a界🙂е\u{301}".repeat(32);
        assert_eq!(
            session_preview_text(&format!("\u{2003}{exact}\n")),
            Some(exact.clone())
        );
        assert_eq!(
            session_preview_text(&format!(" {exact}Ж ")),
            Some(format!("{exact}..."))
        );
        let ends_in_space = format!("{} ", "Ж".repeat(159));
        assert_eq!(
            session_preview_text(&format!("{ends_in_space}字")),
            Some(format!("{ends_in_space}..."))
        );
        assert_eq!(session_preview_text("\t\u{a0}\n"), None);
    }

    #[test]
    fn preview_prefers_nonblank_user_parts_then_falls_back_in_history_order() {
        let assistant = CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::ReasoningSummary {
                text: " fallback ".into(),
            }],
        );
        let blank = CanonicalMessage::text(MessageRole::User, " \n ");
        let visible = CanonicalMessage::text(MessageRole::User, " preferred ");
        assert_eq!(
            canonical(&[assistant.clone(), blank.clone()]).as_deref(),
            Some("fallback")
        );
        assert_eq!(
            canonical(&[assistant, blank, visible]).as_deref(),
            Some("preferred")
        );
        assert_eq!(canonical(&[]), None);
    }
    #[test]
    fn a_raw_error_wins_before_trim_even_if_the_result_has_output() {
        let make_message = |raw_error: &str| {
            let mut result =
                ToolResult::ok("fixture".into(), "output must not replace a raw error");
            result.error = Some(raw_error.into());
            CanonicalMessage::new(
                MessageRole::Tool,
                vec![
                    ContentPart::ToolResult { result },
                    ContentPart::Text {
                        text: " next part ".into(),
                    },
                ],
            )
        };
        assert_eq!(
            canonical(&[make_message(" \t ")]).as_deref(),
            Some("next part")
        );
        assert_eq!(
            canonical(&[make_message(" actual error ")]).as_deref(),
            Some("actual error")
        );
    }

    #[test]
    fn preview_caps_unicode_scalars_before_the_tail() {
        let prefix = "éЖ界🦀".repeat(40);
        for text in ["simple".to_owned(), "x".repeat(160), prefix.clone()] {
            assert_eq!(session_preview_text(&text), Some(text));
        }
        let expected = format!("{prefix}...");
        assert_eq!(
            session_preview_text(&format!("{prefix}x")),
            Some(expected.clone())
        );
        assert_eq!(
            session_preview_text(&format!("{prefix}{}", "🦀".repeat(65_536))),
            Some(expected),
        );
    }

    #[test]
    fn structured_preview_only_ellipsizes_after_nonblank_suffix() {
        let head = "界".repeat(159);
        for (tail, expected) in [(" \u{2003}\t", head.clone()), ("x", format!("{head}\n..."))] {
            let result = ToolResult::ok("structured".into(), "").with_content(vec![
                ToolContent::Text { text: head.clone() },
                ToolContent::Text { text: tail.into() },
            ]);
            assert_eq!(preview_tool_result(&result), Some(expected));
        }
    }

    #[test]
    fn structured_preview_stops_formatting_after_a_visible_suffix() {
        let head = "é界🦀Ж".repeat(40);
        let result = ToolResult::ok("structured".into(), "").with_content(vec![
            ToolContent::Text {
                text: format!(" {head}visible tail"),
            },
            ToolContent::Json {
                value: serde_json::json!({
                    "items": (0..128).map(|index| format!("note {index}")).collect::<Vec<_>>()
                }),
            },
            ToolContent::Text {
                text: "final item".into(),
            },
        ]);

        struct CountWrites {
            preview: PreviewPrefix,
            writes: usize,
        }
        impl io::Write for CountWrites {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.writes += 1;
                self.preview.write(bytes)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut writer = CountWrites {
            preview: PreviewPrefix::new(),
            writes: 0,
        };
        let status = result.write_text_or_status(&mut writer);
        let expected = session_preview_text(&result.text_or_status());
        assert_eq!(expected, Some(format!("{head}...")));
        assert_eq!(writer.preview.finish(), expected);
        assert_eq!(preview_tool_result(&result), expected);
        assert!(writer.preview.truncated);
        println!("structured preview formatter writes: {}", writer.writes);
        assert_eq!(
            writer.writes, 1,
            "suffix was formatted after the excerpt was known"
        );
        assert_eq!(status.unwrap_err().kind(), io::ErrorKind::WriteZero);
    }

    #[test]
    fn combining_mark_at_the_scalar_limit_is_not_retained() {
        let inputs = ["界".repeat(159), format!("{}e", "界".repeat(159))];
        for text in &inputs {
            assert_eq!(session_preview_text(text).as_ref(), Some(text));
        }
        let at_limit = &inputs[1];
        let longer = format!("{at_limit}\u{301}");
        assert_eq!(
            session_preview_text(&longer),
            Some(format!("{at_limit}..."))
        );
        assert_eq!(
            from_text_rows(
                &[(false, " fallback "), (true, " "), (true, longer.as_str())],
                |row| row.0,
                |row| row.1
            ),
            canonical(&[CanonicalMessage::text(MessageRole::User, longer)]),
        );
    }
}
