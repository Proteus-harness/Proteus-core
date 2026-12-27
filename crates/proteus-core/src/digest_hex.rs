//! Lowercase digest text for metadata, storage identifiers and cache filenames.
use ring::digest::{Context as Digest, SHA256, digest};
use std::io::{self, Write};

const HEX: &[u8; 16] = b"0123456789abcdef";

pub(crate) fn sha256(bytes: &[u8]) -> String {
    encode(digest(&SHA256, bytes).as_ref())
}

// Feed long string fragments directly to SHA-256 and coalesce small JSON
// tokens. Ordinary short documents use the same small initial buffer as to_vec.
pub(crate) fn json_digest(value: &impl serde::Serialize) -> anyhow::Result<[u8; 32]> {
    const CHUNK: usize = 4096;
    struct Writer {
        context: Digest,
        pending: Vec<u8>,
    }
    impl Write for Writer {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes.len() > CHUNK - self.pending.len() {
                self.flush()?;
            }
            if bytes.len() >= CHUNK {
                self.context.update(bytes);
            } else {
                self.pending.extend_from_slice(bytes);
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            self.context.update(&self.pending);
            self.pending.clear();
            Ok(())
        }
    }
    let mut writer = Writer {
        context: Digest::new(&SHA256),
        pending: Vec::with_capacity(128),
    };
    serde_json::to_writer(&mut writer, value)?;
    writer.flush()?;
    Ok(writer
        .context
        .finish()
        .as_ref()
        .try_into()
        .expect("SHA-256 length"))
}

pub(crate) fn json_sha256_hex(value: &impl serde::Serialize) -> anyhow::Result<String> {
    Ok(encode(&json_digest(value)?))
}

pub(crate) fn encode(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        output.push(char::from(HEX[usize::from(byte >> 4)]));
        output.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    output
}

pub(crate) fn matches(bytes: &[u8], text: &str) -> bool {
    text.len() == bytes.len().saturating_mul(2)
        && bytes
            .iter()
            .zip(text.as_bytes().chunks_exact(2))
            .all(|(&byte, pair)| {
                pair[0] == HEX[usize::from(byte >> 4)] && pair[1] == HEX[usize::from(byte & 0x0f)]
            })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_digest_text_is_preserved() {
        let bytes: Vec<_> = (0..=u8::MAX).collect();
        let legacy: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(encode(&bytes), legacy);
        assert!(matches(&bytes, &legacy));
        assert!(!matches(&bytes, &legacy.to_uppercase()));
        assert!(!matches(&bytes, &legacy[..legacy.len() - 1]));
        assert!(!matches(&[0xab], "é"));
        assert_eq!(
            sha256(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
