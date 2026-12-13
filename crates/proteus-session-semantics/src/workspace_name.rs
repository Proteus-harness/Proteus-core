//! Canonical text shared by session readers and writers. No filesystem policy.
use std::borrow::Cow;

use anyhow::{Context, Result, bail};

const ROOT: &str = "%2F";
const SEPARATOR: char = '|';

/// Encode normal, non-empty components in order; no components denotes the root.
/// The source length only hints at allocation, never the validity of a name.
pub fn encode<'a>(
    components: impl IntoIterator<Item = Result<&'a str>>,
    source_len: usize,
) -> Result<String> {
    let mut encoded = String::new();
    for part in components {
        let part = part?;
        if encoded.is_empty() {
            // Repeated separators can make the original much longer than the name.
            encoded.reserve_exact(source_len.min(256));
        } else {
            encoded.push(SEPARATOR);
        }
        visit_encoded_chars(part, |ch| {
            encoded.push(ch);
            true
        });
    }
    if encoded.is_empty() {
        return Ok(ROOT.to_owned());
    }
    Ok(encoded)
}

/// Visit each (original spelling, decoded text) pair before reading the next.
/// The caller validates individual components against its own platform.
pub fn visit_components(
    encoded: &str,
    mut visit: impl FnMut(&str, &str) -> Result<()>,
) -> Result<()> {
    if encoded.is_empty() {
        bail!("encoded workspace directory name must not be empty");
    }
    if encoded != ROOT {
        for part in encoded.split(SEPARATOR) {
            visit(part, &decode_component(part)?)?;
        }
    }
    Ok(())
}

fn unescaped(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '-' | '_' | '.')
}

/// Emits the canonical spelling, or stops at the first consumer mismatch.
fn visit_encoded_chars(input: &str, mut emit: impl FnMut(char) -> bool) -> bool {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for ch in input.chars() {
        if unescaped(ch) {
            if !emit(ch) {
                return false;
            }
        } else {
            let mut bytes = [0_u8; 4];
            for byte in ch.encode_utf8(&mut bytes).as_bytes() {
                if !emit('%')
                    || !emit(HEX[(byte >> 4) as usize] as char)
                    || !emit(HEX[(byte & 0x0f) as usize] as char)
                {
                    return false;
                }
            }
        }
    }
    true
}

fn decode_component(encoded: &str) -> Result<Cow<'_, str>> {
    if encoded.is_empty() {
        bail!("encoded workspace path contains an empty component");
    }

    // With no escapes, the input is already UTF-8. Use the encoder's
    // predicate to validate canonical spelling without a temporary buffer.
    if encoded.chars().all(unescaped) {
        return Ok(Cow::Borrowed(encoded));
    }

    let mut decoded = Vec::with_capacity(encoded.len());
    let mut input = encoded.bytes();
    while let Some(byte) = input.next() {
        if byte == b'%' {
            let (Some(high), Some(low)) = (
                input.next().and_then(decode_hex),
                input.next().and_then(decode_hex),
            ) else {
                bail!("invalid percent escape in workspace component {encoded:?}");
            };
            decoded.push((high << 4) | low);
        } else {
            decoded.push(byte);
        }
    }

    let decoded = String::from_utf8(decoded)
        .with_context(|| format!("workspace component is not valid UTF-8: {encoded:?}"))?;
    let mut original = encoded.chars();
    if !visit_encoded_chars(&decoded, |ch| original.next() == Some(ch)) || original.next().is_some()
    {
        bail!("workspace component is not canonically encoded: {encoded:?}");
    }
    Ok(Cow::Owned(decoded))
}

fn decode_hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}
