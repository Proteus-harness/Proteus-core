use std::io::{self, Write};

use anyhow::Result;
use serde_json::Value;

/// Exact compact JSON body length for the transport queue budgets.
/// The raw wire length and frame terminators belong to the framing layer.
pub(crate) fn compact_json_len(value: &Value) -> Result<usize> {
    // The frame is already a Value. Walk its punctuation and string bytes
    // directly, without rendering the whole value to a counting sink.
    if !value.is_number()
        && !value
            .as_array()
            .is_some_and(|rows| starts_with_numbers(rows))
        && let Some(bytes) = add_value_len(value, 0, 32)
    {
        return Ok(bytes);
    }
    // Preserve the original serializer's error on any unmeasurable value.
    serialized_len(value)
}

#[inline(never)]
fn serialized_len(value: &Value) -> Result<usize> {
    let mut counter = ByteCounter::default();
    serde_json::to_writer(&mut counter, value)?;
    Ok(counter.bytes)
}

fn add_value_len(value: &Value, bytes: usize, depth: usize) -> Option<usize> {
    match value {
        Value::Null | Value::Bool(true) => bytes.checked_add(4),
        Value::Bool(false) => bytes.checked_add(5),
        Value::String(text) => add_string_len(text, bytes),
        Value::Array(rows) if depth != 0 && !starts_with_numbers(rows) => {
            let bytes = bytes
                .checked_add(2)?
                .checked_add(rows.len().saturating_sub(1))?;
            rows.iter()
                .try_fold(bytes, |bytes, row| add_value_len(row, bytes, depth - 1))
        }
        Value::Object(fields) if depth != 0 => {
            let bytes = bytes
                .checked_add(2)?
                .checked_add(fields.len())?
                .checked_add(fields.len().saturating_sub(1))?;
            fields.iter().try_fold(bytes, |bytes, (key, row)| {
                add_value_len(row, add_key_len(key, bytes)?, depth - 1)
            })
        }
        // Serde owns float spellings and arbitrary_precision number text.
        // Do not enter the direct loop for predominantly numeric data, or
        // accumulate direct recursion on an unusually deep subtree.
        _ => {
            let mut counter = ByteCounter { bytes };
            serde_json::to_writer(&mut counter, value).ok()?;
            Some(counter.bytes)
        }
    }
}

fn starts_with_numbers(rows: &[Value]) -> bool {
    rows.get(..4)
        .is_some_and(|head| head.iter().all(Value::is_number))
}

fn add_key_len(text: &str, bytes: usize) -> Option<usize> {
    // Plain short field names need neither escape counting nor 4 KiB chunks.
    if text.len() <= 24 {
        let (words, tail) = text.as_bytes().as_chunks::<8>();
        if !words.iter().any(needs_escape)
            && !tail
                .iter()
                .any(|byte| matches!(byte, 0..=31 | b'"' | b'\\'))
        {
            return bytes.checked_add(2 + text.len());
        }
    }
    add_string_len(text, bytes)
}

fn add_string_len(text: &str, bytes: usize) -> Option<usize> {
    let count = bytes.checked_add(2)?.checked_add(text.len())?;
    text.as_bytes()
        .chunks(4_096)
        .try_fold(count, |count, chunk| {
            let (words, _) = chunk.as_chunks::<8>();
            let plain = words
                .iter()
                .position(needs_escape_wide)
                .unwrap_or(words.len())
                * 8;
            // A JSON escape adds at most five bytes per input byte.
            let extras = chunk[plain..]
                .iter()
                .map(|&byte| {
                    let short_control = matches!(byte, b'\x08'..=b'\x0a' | b'\x0c'..=b'\x0d');
                    let short = short_control || matches!(byte, b'"' | b'\\');
                    u16::from(short) + 5 * u16::from(byte < b' ' && !short_control)
                })
                .sum::<u16>();
            count.checked_add(usize::from(extras))
        })
}

// This is only an any-byte test; inter-lane borrow cannot make an
// all-nonzero word match or hide an actual zero byte.
fn needs_escape(bytes: &[u8; 8]) -> bool {
    fn any_zero(w: u64) -> bool {
        w.wrapping_sub(u64::from_ne_bytes([1; 8])) & !w & u64::from_ne_bytes([0x80; 8]) != 0
    }
    let w = u64::from_ne_bytes(*bytes);
    any_zero(w & u64::from_ne_bytes([0xe0; 8]))
        || any_zero(w ^ u64::from_ne_bytes([b'"'; 8]))
        || any_zero(w ^ u64::from_ne_bytes([b'\\'; 8]))
}

fn needs_escape_wide(bytes: &[u8; 8]) -> bool {
    fn zero_lanes(w: u64) -> u64 {
        w.wrapping_sub(u64::from_ne_bytes([1; 8])) & !w
    }
    let w = u64::from_ne_bytes(*bytes);
    // The long text scan folds all three tests before branching. Only their high bits can
    // indicate an escaping byte; lower lane bits are discarded below.
    let hits = zero_lanes(w & u64::from_ne_bytes([0xe0; 8]))
        | zero_lanes(w ^ u64::from_ne_bytes([b'"'; 8]))
        | zero_lanes(w ^ u64::from_ne_bytes([b'\\'; 8]));
    hits & u64::from_ne_bytes([0x80; 8]) != 0
}

#[derive(Default)]
struct ByteCounter {
    bytes: usize,
}

impl Write for ByteCounter {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.bytes = self.bytes.checked_add(buffer.len()).ok_or_else(|| {
            io::Error::new(io::ErrorKind::FileTooLarge, "JSON frame length overflow")
        })?;
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests;
