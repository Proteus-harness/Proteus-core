use std::io::{BufRead, Write};

use anyhow::{Result, anyhow, bail};
use serde_json::Value;

/// Default per-frame safety limit for stdout parsing.
pub const DEFAULT_MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
const MAX_HEADER_BYTES: usize = 64 * 1024;

/// A synchronous byte-stream framing for JSON messages.
pub trait Framing: Clone + Send + 'static {
    fn write_frame<W: Write>(&self, writer: &mut W, message: &Value) -> Result<()>;
    fn read_frame<R: BufRead>(&self, reader: &mut R) -> Result<Value>;

    /// Optional allocation hint from the queue's existing compact JSON budget.
    /// It must not define the wire length or change how the value is framed.
    #[doc(hidden)]
    fn write_frame_with_capacity_hint<W: Write>(
        &self,
        writer: &mut W,
        message: &Value,
        _bytes: usize,
    ) -> Result<()> {
        self.write_frame(writer, message)
    }
}

fn compact_body_with_capacity(message: &Value, bytes: usize) -> Vec<u8> {
    // Non-alternate Value Display uses the same compact serializer.
    // Keep its formatting-error mapping without routing bytes through fmt.
    let mut body = Vec::with_capacity(bytes);
    serde_json::to_writer(&mut body, message)
        .map_err(|_| std::fmt::Error)
        .expect("write JSON to String");
    body
}

#[cfg(test)]
mod write_capacity_tests {
    use super::*;

    #[test]
    fn hinted_compact_buffer_matches_display_for_nested_values() {
        let value = serde_json::json!({
            "z": [false, null, -0.0, 1.25, u64::MAX],
            "a": {"escaped\nkey": "🦀\t\\\0\r\""}
        });
        let expected = value.to_string();
        for bytes in [0, 1, expected.len(), expected.len() + 8] {
            assert_eq!(
                compact_body_with_capacity(&value, bytes),
                expected.as_bytes()
            );
        }
    }

    #[test]
    fn capacity_hint_never_defines_framed_bytes_or_content_length() {
        fn compare<F: Framing>(framing: F) {
            let value = serde_json::json!({"text": "Привет🦀\n\t\0\"", "values": [false, -0.0, null, 1.25]});
            let size = crate::compact_size::compact_json_len(&value).unwrap();
            let mut expected = Vec::new();
            framing.write_frame(&mut expected, &value).unwrap();
            for bytes in [0, 1, size, size + 8] {
                let mut output = Vec::new();
                framing
                    .write_frame_with_capacity_hint(&mut output, &value, bytes)
                    .unwrap();
                assert_eq!(output, expected);
                assert_eq!(framing.read_frame(&mut output.as_slice()).unwrap(), value);
            }
        }
        compare(NewlineJsonFraming::default());
        compare(ContentLengthFraming::default());
    }
}

/// One compact JSON value per `\n`-terminated line.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NewlineJsonFraming {
    max_frame_bytes: usize,
}

impl NewlineJsonFraming {
    pub fn new(max_frame_bytes: usize) -> Self {
        Self { max_frame_bytes }
    }

    pub fn max_frame_bytes(&self) -> usize {
        self.max_frame_bytes
    }
}

impl Default for NewlineJsonFraming {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_FRAME_BYTES)
    }
}

impl Framing for NewlineJsonFraming {
    fn write_frame_with_capacity_hint<W: Write>(
        &self,
        writer: &mut W,
        message: &Value,
        bytes: usize,
    ) -> Result<()> {
        const STREAM_THRESHOLD: usize = 64 * 1024;
        if bytes >= STREAM_THRESHOLD {
            // The existing hint only selects the write strategy. It does
            // not define admission or alter JSON/newline bytes.
            let mut buffered = std::io::BufWriter::with_capacity(16 * 1024, writer);
            let result = (|| {
                serde_json::to_writer(&mut buffered, message).map_err(std::io::Error::from)?;
                buffered.write_all(b"\n")?;
                buffered.flush()?;
                Ok(())
            })();
            // On an error do not retry delivery from BufWriter::drop.
            let _ = buffered.into_parts();
            return result;
        }
        let body = compact_body_with_capacity(message, bytes.min(self.max_frame_bytes));
        writer.write_all(&body)?;
        writer.write_all(b"\n")?;
        writer.flush()?;
        Ok(())
    }

    fn write_frame<W: Write>(&self, writer: &mut W, message: &Value) -> Result<()> {
        writer.write_all(message.to_string().as_bytes())?;
        writer.write_all(b"\n")?;
        writer.flush()?;
        Ok(())
    }

    fn read_frame<R: BufRead>(&self, reader: &mut R) -> Result<Value> {
        let mut line = Vec::new();
        loop {
            let buffer = reader.fill_buf()?;
            if buffer.is_empty() {
                if line.is_empty() {
                    bail!("child stdout closed before a frame was received");
                }
                break;
            }

            // Long continuations usually contain no newline. The byte-slice
            // predicate skips them without a scalar position search; only
            // a positive match still requires the exact delimiter position.
            let bytes_to_take =
                if !line.is_empty() && buffer.len() >= 1024 && !buffer.contains(&b'\n') {
                    buffer.len()
                } else {
                    newline_position(buffer).map_or(buffer.len(), |position| position + 1)
                };
            if line.len().saturating_add(bytes_to_take) > self.max_frame_bytes {
                bail!(
                    "newline JSON frame exceeded {} bytes before newline",
                    self.max_frame_bytes
                );
            }

            if line.is_empty() && buffer[bytes_to_take - 1] == b'\n' {
                // Value owns its strings: no borrow escapes reader.consume.
                // Consume malformed complete lines too, just as the buffered
                // path does before reporting its UTF-8 or JSON parse error.
                let value = parse_newline_json(&buffer[..bytes_to_take]);
                reader.consume(bytes_to_take);
                return value;
            }

            if line.is_empty() {
                line = Vec::with_capacity(self.max_frame_bytes.min(8192));
            }
            line.extend_from_slice(&buffer[..bytes_to_take]);
            reader.consume(bytes_to_take);

            if line.last() == Some(&b'\n') {
                break;
            }
        }

        parse_newline_json(&line)
    }
}

fn newline_position(buffer: &[u8]) -> Option<usize> {
    // A small complete frame may be followed by other frames in the same
    // reader buffer. Keep its first few bytes on the original short scan.
    if buffer.len() < 256 {
        return buffer.iter().position(|&byte| byte == b'\n');
    }
    let (prefix, rest) = buffer.split_at(32);
    if let Some(pos) = prefix.iter().position(|&byte| byte == b'\n') {
        return Some(pos);
    }

    const LOW: u64 = 0x7f7f_7f7f_7f7f_7f7f;
    const NEWLINE: u64 = u64::from_le_bytes([b'\n'; 8]);
    let (words, tail) = rest.as_chunks::<8>();
    for (i, word) in words.iter().enumerate() {
        let delta = u64::from_le_bytes(*word) ^ NEWLINE;
        // No lane can carry into the next: the largest sum is 0xfe.
        // The high bit of a lane is set precisely when that byte is '\n'.
        let hits = !(((delta & LOW) + LOW) | delta) & !LOW;
        if hits != 0 {
            return Some(32 + i * 8 + hits.trailing_zeros() as usize / 8);
        }
    }
    tail.iter()
        .position(|&byte| byte == b'\n')
        .map(|i| 32 + words.len() * 8 + i)
}

#[cfg(test)]
#[test]
fn newline_position_keeps_the_earliest_byte_in_every_group() {
    for len in [0, 1, 31, 32, 33, 127, 255, 256, 257, 265, 1024, 8192] {
        let mut bytes = vec![0u8; len];
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = [0, b'\t', b'\r', 0x8a, 0xff, b'a'][index % 6];
        }
        assert_eq!(newline_position(&bytes), None);
        for i in 0..len {
            let replaced = std::mem::replace(&mut bytes[i], b'\n');
            if i + 1 < len {
                let after = std::mem::replace(&mut bytes[i + 1], b'\n');
                assert_eq!(newline_position(&bytes), Some(i));
                bytes[i + 1] = after;
            }
            assert_eq!(newline_position(&bytes), Some(i));
            bytes[i] = replaced;
        }
    }
}

fn parse_newline_json(mut line: &[u8]) -> Result<Value> {
    if let Some(body) = line.strip_suffix(b"\n") {
        line = body;
    }
    if let Some(body) = line.strip_suffix(b"\r") {
        line = body;
    }
    let line = std::str::from_utf8(line)?;
    serde_json::from_str(line).map_err(Into::into)
}

/// LSP-style `Content-Length: N\r\n\r\n` framing with a JSON body.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ContentLengthFraming {
    max_frame_bytes: usize,
}

impl ContentLengthFraming {
    pub fn new(max_frame_bytes: usize) -> Self {
        Self { max_frame_bytes }
    }

    pub fn max_frame_bytes(&self) -> usize {
        self.max_frame_bytes
    }
}

impl Default for ContentLengthFraming {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_FRAME_BYTES)
    }
}

impl Framing for ContentLengthFraming {
    fn write_frame_with_capacity_hint<W: Write>(
        &self,
        writer: &mut W,
        message: &Value,
        bytes: usize,
    ) -> Result<()> {
        let body = compact_body_with_capacity(message, bytes.min(self.max_frame_bytes));
        write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
        writer.write_all(&body)?;
        writer.flush()?;
        Ok(())
    }

    fn write_frame<W: Write>(&self, writer: &mut W, message: &Value) -> Result<()> {
        let body = message.to_string();
        write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
        writer.write_all(body.as_bytes())?;
        writer.flush()?;
        Ok(())
    }

    fn read_frame<R: BufRead>(&self, reader: &mut R) -> Result<Value> {
        read_content_length_frame(reader, self.max_frame_bytes)
    }
}

fn validate_content_length(length: Option<usize>, max_frame_bytes: usize) -> Result<usize> {
    let Some(length) = length else {
        bail!("content-length frame missing Content-Length header");
    };
    if length > max_frame_bytes {
        bail!("content-length frame exceeded {max_frame_bytes} bytes");
    }
    Ok(length)
}

fn read_content_length_body<R: BufRead>(reader: &mut R, length: usize) -> Result<Value> {
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    serde_json::from_slice(&body).map_err(Into::into)
}

fn trim_header_line(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

fn read_header_field(line: &[u8], content_length: &mut Option<usize>) -> Result<()> {
    let line = std::str::from_utf8(line)?;
    if let Some((name, value)) = line.split_once(':')
        && name.trim().eq_ignore_ascii_case("Content-Length")
    {
        let length = value
            .trim()
            .parse::<usize>()
            .map_err(|error| anyhow!("invalid Content-Length header: {error}"))?;
        *content_length = Some(length);
    }
    Ok(())
}

fn read_content_length_frame<R: BufRead>(reader: &mut R, max_frame_bytes: usize) -> Result<Value> {
    let mut content_length = None;
    let mut header_bytes = 0usize;
    let mut line = Vec::new();

    'headers: loop {
        line.clear();
        loop {
            let buffer = reader.fill_buf()?;
            if buffer.is_empty() {
                if line.is_empty() {
                    bail!("child stdout closed before content-length headers were received");
                }
                break;
            }
            let bytes_to_take = buffer
                .iter()
                .position(|byte| *byte == b'\n')
                .map_or(buffer.len(), |position| position + 1);
            if bytes_to_take > MAX_HEADER_BYTES - header_bytes {
                bail!("content-length headers exceeded 65536 bytes");
            }
            let part = &buffer[..bytes_to_take];
            if part.ends_with(b"\n") {
                // Complete lines need no temporary Vec. Spill only when a
                // previous fill delivered the beginning of this header.
                let header = if line.is_empty() {
                    part
                } else {
                    line.extend_from_slice(part);
                    &line
                };
                let header = trim_header_line(header);
                if header.is_empty() {
                    // The blank delimiter and body can share one read buffer.
                    let length = validate_content_length(content_length, max_frame_bytes);
                    if let Ok(length) = length
                        && length <= buffer.len() - bytes_to_take
                    {
                        let end = bytes_to_take + length;
                        let value = serde_json::from_slice(&buffer[bytes_to_take..end]);
                        reader.consume(end);
                        return value.map_err(Into::into);
                    }
                    reader.consume(bytes_to_take);
                    return read_content_length_body(reader, length?);
                }
                let field = read_header_field(header, &mut content_length);
                reader.consume(bytes_to_take);
                header_bytes += bytes_to_take;
                field?;
                continue 'headers;
            }
            line.extend_from_slice(part);
            reader.consume(bytes_to_take);
            header_bytes += bytes_to_take;
        }

        let header = trim_header_line(&line);
        if header.is_empty() {
            // An EOF-terminated blank CR is accepted as before.
            let length = validate_content_length(content_length, max_frame_bytes)?;
            return read_content_length_body(reader, length);
        }
        read_header_field(header, &mut content_length)?;
    }
}

#[cfg(test)]
mod content_length_header_borrow_tests {
    use super::*;
    use std::io::{BufReader, Cursor};

    #[test]
    fn buffered_and_fragmented_header_lines_keep_the_same_next_frame() {
        use serde_json::json;
        let payload = json!({"text": "строка 🦀\n with escaped content"});
        let body = payload.to_string();
        let input = format!(
            "Content-Type: application/vscode-jsonrpc; charset=utf-8\r\n  content-length  : {}\r\nX-Trace: example\n\r\n{body}Content-Length: 2\n\n17",
            body.len(),
        );
        let framing = ContentLengthFraming::default();
        for capacity in 1..=128 {
            let mut reader = BufReader::with_capacity(capacity, Cursor::new(input.as_bytes()));
            assert_eq!(framing.read_frame(&mut reader).unwrap(), payload);
            assert_eq!(framing.read_frame(&mut reader).unwrap(), json!(17));
            assert!(reader.fill_buf().unwrap().is_empty());
        }
    }
}

#[cfg(test)]
mod newline_tests;

#[cfg(test)]
mod tests {
    use std::io::BufReader;

    use super::*;

    /// Строка длиннее лимита без завершающего `\n` отклоняется до конца
    /// чтения — защита от неограниченного буфера.
    #[test]
    fn newline_framing_rejects_oversized_frame_without_newline() {
        let framing = NewlineJsonFraming::new(20_000);
        let payload = vec![b' '; 20_001];
        let mut reader = BufReader::new(&payload[..]);

        let error = framing
            .read_frame(&mut reader)
            .expect_err("oversized frame should fail");

        assert!(
            error
                .to_string()
                .contains("newline JSON frame exceeded 20000 bytes before newline"),
            "{error}"
        );
    }

    /// Увеличенный per-host лимит принимает кадр, который дефолтный
    /// лимит всё ещё отклоняет.
    #[test]
    fn newline_framing_honors_custom_limit() {
        let payload = "x".repeat(20_001);
        let frame = format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":\"{payload}\"}}\n");

        let generous = NewlineJsonFraming::new(100_000);
        let mut reader = BufReader::new(frame.as_bytes());
        let value = generous
            .read_frame(&mut reader)
            .expect("custom limit should accept larger frame");
        assert_eq!(value["id"], 1);

        let strict = NewlineJsonFraming::new(20_000);
        let mut reader = BufReader::new(frame.as_bytes());
        strict
            .read_frame(&mut reader)
            .expect_err("strict limit should reject the same frame");
    }

    #[test]
    fn content_length_headers_are_bounded_before_accumulation() {
        struct CountingReader {
            consumed: usize,
            chunk: [u8; 1024],
        }
        impl std::io::Read for CountingReader {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                panic!("headers must use the bounded BufRead path")
            }
        }
        impl BufRead for CountingReader {
            fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
                Ok(&self.chunk)
            }
            fn consume(&mut self, bytes: usize) {
                self.consumed += bytes;
                assert!(self.consumed <= MAX_HEADER_BYTES, "read past the budget");
            }
        }
        let mut reader = CountingReader {
            consumed: 0,
            chunk: [b'x'; 1024],
        };
        let error = ContentLengthFraming::default()
            .read_frame(&mut reader)
            .expect_err("endless header without newline must fail at the header limit");
        assert!(error.to_string().contains("headers exceeded 65536 bytes"));
        assert_eq!(reader.consumed, MAX_HEADER_BYTES);
    }

    #[test]
    fn content_length_header_budget_includes_all_lines_and_accepts_exact_limit() {
        let prefix = "Content-Type: application/json\r\nContent-Length: 2\r\nX: ";
        let padding = "x".repeat(MAX_HEADER_BYTES - prefix.len() - 4);
        let input = format!("{prefix}{padding}\r\n\r\n{{}}");
        let mut reader = BufReader::new(input.as_bytes());
        assert_eq!(
            ContentLengthFraming::default()
                .read_frame(&mut reader)
                .unwrap(),
            serde_json::json!({})
        );

        let input = format!("{prefix}{padding}x\r\n\r\n{{}}");
        let mut reader = BufReader::new(input.as_bytes());
        assert!(
            ContentLengthFraming::default()
                .read_frame(&mut reader)
                .unwrap_err()
                .to_string()
                .contains("headers exceeded 65536 bytes")
        );
    }
}

#[cfg(test)]
mod content_length_body_tests {
    use super::*;
    use std::io::{self, BufReader, Cursor, Read};

    struct Measured<R> {
        input: R,
        body_copied: usize,
        fill_calls: usize,
    }

    impl<R: Read> Read for Measured<R> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let n = self.input.read(out)?;
            self.body_copied += n;
            Ok(n)
        }
    }

    impl<R: BufRead> BufRead for Measured<R> {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            self.fill_calls += 1;
            self.input.fill_buf()
        }

        fn consume(&mut self, amount: usize) {
            self.input.consume(amount);
        }
    }

    fn packet(body: &[u8]) -> Vec<u8> {
        let mut wire = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
        wire.extend_from_slice(body);
        wire
    }

    #[test]
    fn complete_lsp_body_is_decoded_without_reading_it_into_a_second_buffer() {
        let frame = serde_json::json!({
            "jsonrpc": "2.0", "id": 91,
            "result": {"contents": {"kind": "markdown", "value": "Описание 🦀\n".repeat(256)}}
        });
        let body = serde_json::to_vec(&frame).unwrap();
        let mut wire = packet(&body);
        wire.extend(packet(b"42"));
        let framing = ContentLengthFraming::new(body.len());
        let mut copied = Vec::new();

        for capacity in [7, 8192] {
            let mut input = Measured {
                input: BufReader::with_capacity(capacity, Cursor::new(wire.as_slice())),
                body_copied: 0,
                fill_calls: 0,
            };
            assert_eq!(framing.read_frame(&mut input).unwrap(), frame);
            if capacity == 8192 {
                assert_eq!(input.fill_calls, 2, "one fill per header line");
            }
            copied.push(input.body_copied);
            assert_eq!(
                framing.read_frame(&mut input).unwrap(),
                serde_json::json!(42)
            );
        }
        eprintln!("fragmented/buffered copied body bytes: {copied:?}");
        assert_eq!(copied, [body.len(), 0]);
    }

    #[test]
    fn malformed_and_empty_bodies_preserve_the_next_frame_and_error() {
        for body in [b"".as_slice(), b"[true", b"\"unfinished"] {
            let mut wire = packet(body);
            wire.extend(packet(b"42"));
            let first_end = wire.len() - packet(b"42").len();
            let framing = ContentLengthFraming::default();
            for capacity in [1, 8, 8192] {
                let mut input = BufReader::with_capacity(capacity, Cursor::new(wire.as_slice()));
                let old_error = serde_json::from_slice::<Value>(body)
                    .unwrap_err()
                    .to_string();
                assert_eq!(
                    framing.read_frame(&mut input).unwrap_err().to_string(),
                    old_error
                );
                assert_eq!(
                    input.get_ref().position() as usize - input.buffer().len(),
                    first_end
                );
                assert_eq!(
                    framing.read_frame(&mut input).unwrap(),
                    serde_json::json!(42)
                );
            }
        }

        let mut wire = packet(b"{}");
        let mut oversized = Cursor::new(wire.as_slice());
        assert_eq!(
            ContentLengthFraming::new(1)
                .read_frame(&mut oversized)
                .unwrap_err()
                .to_string(),
            "content-length frame exceeded 1 bytes"
        );
        assert_eq!(oversized.position() as usize, wire.len() - 2);

        wire.pop();
        let error = ContentLengthFraming::default()
            .read_frame(&mut Cursor::new(wire))
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }
}

#[cfg(test)]
mod large_outbound_tests;
