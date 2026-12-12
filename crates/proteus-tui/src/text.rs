//! Byte offsets for the wire and editor, graphemes for movement, terminal
//! cells for layout. Never pass a terminal escape sequence through to stdout.
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub(crate) fn printable(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\n' => out.push('\n'),
            '\t' => out.push_str("    "),
            '\r' => {}
            '\u{061c}'
            | '\u{200e}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}' => out.push('�'),
            _ if ch.is_control() => out.push('�'),
            _ => out.push(ch),
        }
    }
    out
}

pub(crate) fn clip(raw: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let raw = printable(raw);
    let mut line = String::new();
    let mut cells = 0;
    for g in raw.graphemes(true) {
        let g = if g == "\n" || g == "\r\n" { " " } else { g };
        let n = g.width();
        if cells + n > width {
            if cells == width {
                let end = line
                    .grapheme_indices(true)
                    .next_back()
                    .map_or(0, |(i, _)| i);
                line.truncate(end);
            }
            line.push('…');
            break;
        }
        cells += n;
        line.push_str(g);
    }
    line
}

/// Break paragraphs at whitespace if possible. Long paths and code wrap on
/// complete graphemes. Preserve explicit empty lines and indentation.
pub(crate) fn wrap(text: &str, width: usize) -> Vec<&str> {
    let width = width.max(1);
    let mut rows = Vec::new();
    for mut line in text.split('\n') {
        loop {
            let mut boundary = None;
            let mut cells = 0;
            let mut end = line.len();
            for (byte, g) in line.grapheme_indices(true) {
                cells += g.width();
                if cells > width && byte > 0 {
                    end = boundary.unwrap_or(byte);
                    break;
                }
                if g == " " && cells > width / 3 {
                    boundary = Some(byte + 1);
                }
            }
            rows.push(&line[..end]);
            if end == line.len() {
                break;
            }
            line = &line[end..];
        }
    }
    rows
}

#[derive(Default)]
pub(crate) struct Editor {
    pub text: String,
    cursor: usize,
}

pub(crate) struct Layout<'a> {
    pub rows: Vec<&'a str>,
    starts: Vec<usize>,
    pub row: usize,
    pub column: usize,
}

impl Editor {
    pub fn replace(&mut self, text: String) {
        self.cursor = text.len();
        self.text = text;
    }

    pub fn take(&mut self) -> String {
        self.cursor = 0;
        std::mem::take(&mut self.text)
    }

    pub fn insert(&mut self, text: &str) {
        self.text.insert_str(self.cursor, text);
        self.cursor += text.len();
        // Inserting a base before a combining mark or a ZWJ between emoji can
        // join two former graphemes. Keep the cursor on a legal boundary.
        if self.cursor < self.text.len() {
            self.cursor = self
                .text
                .grapheme_indices(true)
                .map(|(i, _)| i)
                .find(|&i| i >= self.cursor)
                .unwrap_or(self.text.len());
        }
    }

    pub fn paste(&mut self, text: &str) {
        self.insert(&printable(&text.replace("\r\n", "\n").replace('\r', "\n")));
    }

    fn previous(&self) -> usize {
        self.text[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(i, _)| i)
    }

    fn next(&self) -> usize {
        self.cursor
            + self.text[self.cursor..]
                .graphemes(true)
                .next()
                .map_or(0, str::len)
    }

    fn home(&self) -> usize {
        self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1)
    }

    fn end(&self) -> usize {
        self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |i| self.cursor + i)
    }

    fn word_left(&self) -> usize {
        let prefix = &self.text[..self.cursor];
        prefix
            .trim_end()
            .rfind(char::is_whitespace)
            .map_or(0, |i| i + prefix[i..].chars().next().unwrap().len_utf8())
    }

    fn delete_before(&mut self, from: usize) {
        self.text.drain(from..self.cursor);
        self.cursor = from;
    }

    pub fn key(&mut self, key: KeyEvent) -> bool {
        use KeyCode::*;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            Char('a') if ctrl => self.cursor = self.home(),
            Char('e') if ctrl => self.cursor = self.end(),
            Char('b') if ctrl => self.cursor = self.previous(),
            Char('f') if ctrl => self.cursor = self.next(),
            Char('u') if ctrl => self.delete_before(self.home()),
            Char('k') if ctrl => {
                self.text.drain(self.cursor..self.end());
            }
            Char('w') if ctrl => self.delete_before(self.word_left()),
            Char('d') if ctrl => {
                self.text.drain(self.cursor..self.next());
            }
            Char('j') if ctrl => self.insert("\n"),
            Enter if alt || key.modifiers.contains(KeyModifiers::SHIFT) => self.insert("\n"),
            Char(ch) if !ctrl && !alt && !ch.is_control() => {
                self.insert(ch.encode_utf8(&mut [0; 4]))
            }
            Backspace if ctrl || alt => self.delete_before(self.word_left()),
            Backspace => self.delete_before(self.previous()),
            Delete => {
                self.text.drain(self.cursor..self.next());
            }
            Left if ctrl || alt => self.cursor = self.word_left(),
            Right if ctrl || alt => {
                let suffix = &self.text[self.cursor..];
                let word = suffix.trim_start();
                self.cursor += suffix.len() - word.len()
                    + word.find(char::is_whitespace).unwrap_or(word.len());
            }
            Left => self.cursor = self.previous(),
            Right => self.cursor = self.next(),
            Home => self.cursor = if ctrl { 0 } else { self.home() },
            End => self.cursor = if ctrl { self.text.len() } else { self.end() },
            _ => return false,
        }
        true
    }

    pub fn layout(&self, width: usize) -> Layout<'_> {
        let width = width.max(1);
        let mut starts = vec![0];
        let mut cells = 0;
        for (i, g) in self.text.grapheme_indices(true) {
            if g == "\n" {
                starts.push(i + 1);
                cells = 0;
                continue;
            }
            let n = g.width();
            if cells > 0 && cells + n > width {
                starts.push(i);
                cells = 0;
            }
            cells += n;
        }
        if cells >= width {
            starts.push(self.text.len());
        }
        let row = starts.partition_point(|&start| start <= self.cursor) - 1;
        let column = self.text[starts[row]..self.cursor].width().min(width - 1);
        starts.push(self.text.len());
        let rows = starts
            .windows(2)
            .map(|s| self.text[s[0]..s[1]].trim_end_matches('\n'))
            .collect();
        Layout {
            rows,
            starts,
            row,
            column,
        }
    }

    pub fn vertical(&mut self, up: bool, width: usize) -> bool {
        let layout = self.layout(width);
        let target = if up {
            let Some(prev) = layout.row.checked_sub(1) else {
                return false;
            };
            prev
        } else {
            layout.row + 1
        };
        let Some(line) = layout.rows.get(target) else {
            return false;
        };
        let mut offset = layout.starts[target];
        let mut cells = 0;
        for g in line.graphemes(true) {
            cells += g.width();
            if cells > layout.column {
                break;
            }
            offset += g.len();
        }
        self.cursor = offset;
        true
    }

    pub fn masked(&self) -> Self {
        let text = "•".repeat(self.text.graphemes(true).count());
        let cursor = self.text[..self.cursor].graphemes(true).count() * '•'.len_utf8();
        Self { text, cursor }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn graphemes_are_atomic_in_both_directions() {
        let mut editor = Editor::default();
        editor.insert("ёe\u{301}👩‍💻中");
        assert_eq!(editor.layout(10).column, 6);
        editor.key(key(KeyCode::Left));
        editor.key(key(KeyCode::Backspace));
        assert_eq!(editor.text, "ёe\u{301}中");
        editor.key(key(KeyCode::Left));
        editor.key(key(KeyCode::Delete));
        assert_eq!(editor.text, "ё中");
        assert_eq!(editor.masked().text, "••");
        assert_eq!(editor.masked().layout(4).column, 1);
    }

    #[test]
    fn wrapping_moves_the_cursor_and_normalizes_clipboard_lines() {
        let mut editor = Editor::default();
        editor.paste("abc中\r\n🙂d\rxy");
        let layout = editor.layout(4);
        assert_eq!(layout.rows, ["abc", "中", "🙂d", "xy"]);
        assert_eq!((layout.row, layout.column), (3, 2));
        assert!(editor.vertical(true, 4));
        editor.insert("!");
        assert_eq!(editor.text, "abc中\n🙂!d\nxy");
        editor.replace("абвг".into());
        assert_eq!(editor.layout(4).rows, ["абвг", ""]);
        assert_eq!(editor.layout(4).column, 0);
    }

    #[test]
    fn wrapping_and_clipping_never_split_utf8_or_emit_control_codes() {
        assert_eq!(clip("猫猫猫", 5), "猫猫…");
        assert_eq!(clip("猫猫猫", 4), "猫…");
        assert_eq!(wrap("one two\n\n中中", 5), ["one ", "two", "", "中中"]);
        let display = printable("\x1b[2J\u{202e}\nX\x07");
        assert_eq!(display, "�[2J�\nX�");
    }
}
