//! Stable message comparison without allocating a serialized message on the heap.
use crate::model_standard::CanonicalMessage;
use anyhow::{Context, Result};
use ring::digest::SHA256;

// Never key by UUID alone: a clone can change its envelope without detaching
// the payload. On disk-backed rows also cover arbitrary envelopes without
// retaining a second copy of metadata or relying on JSON equality (-0.0).
#[derive(Clone)]
pub(super) struct Memo {
    key: Key,
    digest: [u8; 32],
}

#[derive(Clone)]
enum Key {
    Plain(Header),
    Extended {
        hash: [u8; 32],
        // Keep ordinary rows compact. Only the extended case needs a name
        // and a weak identity for the independently mutable JSON envelope.
        shared: Option<Box<SharedEnvelope>>,
    },
}

#[derive(Clone)]
struct Header {
    id: crate::domain::MessageId,
    role: super::MessageRole,
    phase: Option<super::MessagePhase>,
    tool_call_id: Option<Box<str>>,
    // A size hint, not part of the key. Fits in Header's padding on 64-bit
    // hosts. A row larger than u32 or without a saved header gets no hint.
    json_bytes: Option<std::num::NonZeroU32>,
}

impl Header {
    fn new(row: &CanonicalMessage, bytes: u64) -> Self {
        Self {
            json_bytes: u32::try_from(bytes)
                .ok()
                .and_then(std::num::NonZeroU32::new),
            id: row.id,
            role: row.role.clone(),
            phase: row.phase,
            tool_call_id: row.tool_call_id.as_deref().map(Into::into),
        }
    }

    fn matches(&self, row: &CanonicalMessage) -> bool {
        self.id == row.id
            && self.role == row.role
            && self.phase == row.phase
            && self.tool_call_id.as_deref() == row.tool_call_id.as_deref()
    }
}

#[derive(Clone)]
struct SharedEnvelope {
    header: Header,
    name: Option<Box<str>>,
    metadata: super::metadata::Identity,
}

impl SharedEnvelope {
    fn matches(&self, row: &CanonicalMessage) -> bool {
        self.header.matches(row)
            && self.name.as_deref() == row.name.as_deref()
            && self.metadata.matches(&row.metadata)
    }
}

const MAX_LABEL_BYTES: usize = 256;

fn plain(row: &CanonicalMessage) -> bool {
    row.name.is_none()
        && row.metadata.is_null()
        && row
            .tool_call_id
            .as_ref()
            .is_none_or(|s| s.len() <= MAX_LABEL_BYTES)
}

fn envelope(message: &CanonicalMessage) -> Result<[u8; 32]> {
    // Exhaustive to force reviewing the key whenever the wire row changes.
    let CanonicalMessage {
        id,
        role,
        phase,
        parts: _,
        name,
        tool_call_id,
        metadata,
    } = message;
    hash_json(&(id, role, phase, name, tool_call_id, metadata))
}

impl Memo {
    pub(super) fn matches(&self, row: &CanonicalMessage) -> Result<bool> {
        Ok(match &self.key {
            Key::Plain(header) => plain(row) && header.matches(row),
            Key::Extended { hash, shared } => {
                // An independently rebuilt but byte-identical envelope can
                // still reuse a cold page without reading its body.
                shared.as_ref().is_some_and(|saved| saved.matches(row))
                    || (!plain(row) && *hash == envelope(row)?)
            }
        })
    }

    pub(super) fn for_page(row: &CanonicalMessage) -> Result<Self> {
        if let Some(saved) = row.parts.memo()
            && saved.matches(row)?
        {
            return Ok(saved.clone());
        }
        let (digest, bytes) = compute(row)?;
        Self::with_digest(row, digest, bytes)
    }

    fn with_digest(row: &CanonicalMessage, digest: [u8; 32], bytes: u64) -> Result<Self> {
        let key = if plain(row) {
            Key::Plain(Header::new(row, bytes))
        } else {
            let labels = row.name.as_ref().map_or(0, String::len)
                + row.tool_call_id.as_ref().map_or(0, String::len);
            Key::Extended {
                hash: envelope(row)?,
                shared: (labels <= MAX_LABEL_BYTES).then(|| {
                    Box::new(SharedEnvelope {
                        header: Header::new(row, bytes),
                        name: row.name.as_deref().map(Into::into),
                        metadata: row.metadata.identity(),
                    })
                }),
            }
        };
        Ok(Self { key, digest })
    }

    /// Check the entire typed round trip, including escaped data and metadata,
    /// before using one digest for both the canonical row and its backing.
    #[cfg(unix)]
    pub(super) fn verified(row: &CanonicalMessage, bytes: &[u8]) -> Result<(Self, [u8; 32])> {
        struct Compare<'a>(&'a [u8]);
        impl std::io::Write for Compare<'_> {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                self.0 = self
                    .0
                    .strip_prefix(data)
                    .ok_or_else(|| std::io::Error::other("noncanonical resume row"))?;
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut check = Compare(bytes);
        serde_json::to_writer(&mut check, row)?;
        anyhow::ensure!(check.0.is_empty(), "trailing resume row bytes");
        let digest = ring::digest::digest(&SHA256, bytes)
            .as_ref()
            .try_into()
            .unwrap();
        Ok((Self::with_digest(row, digest, bytes.len() as u64)?, digest))
    }
}

impl CanonicalMessage {
    /// Exact compact JSON size captured with a previous digest. Match only
    /// inexpensive, immutable identities: a miss must not read the backing
    /// file or serialize metadata just to decide whether to use the hint.
    pub fn cached_history_json_len(&self) -> Option<usize> {
        let header = match &self.parts.memo()?.key {
            Key::Plain(header) if plain(self) && header.matches(self) => header,
            Key::Extended {
                shared: Some(saved),
                ..
            } if saved.matches(self) => &saved.header,
            _ => return None,
        };
        Some(header.json_bytes?.get() as usize)
    }
}

pub fn history_message_sha256(message: &CanonicalMessage) -> Result<[u8; 32]> {
    if let Some(saved) = message.parts.memo() {
        if saved.matches(message)? {
            return Ok(saved.digest);
        }
        return Ok(compute(message)?.0);
    }
    // Body-free history references should remain compact: there is no
    // payload to avoid hashing, and many can share the same empty page.
    if message.parts.is_empty() && message.metadata.is_history_ref() {
        return Ok(compute(message)?.0);
    }
    let memo = Memo::for_page(message)?;
    let digest = memo.digest;
    // Concurrent readers may see different envelopes on the same page. Only
    // return this caller's result when another reader wins initialization.
    message.parts.remember_memo(memo);
    Ok(digest)
}

fn compute(message: &CanonicalMessage) -> Result<([u8; 32], u64)> {
    const STACK_BYTES: usize = 1024;
    // Reserve half for the canonical envelope. A raw text byte can expand
    // into six JSON bytes, so even an all-control string need not be pre-scanned.
    const MAX_TEXT_BYTES: usize = STACK_BYTES / 2 / 6;
    // Plain singleton rows dominate many stored conversations. Serialize just
    // these small rows in a fixed stack slice and hash their bytes once. The
    // normal streaming path remains the authority for long or complex rows.
    if !message.parts.is_cold()
        && let [part] = message.parts.as_slice()
        && let crate::model_standard::ContentPart::Text { text } = &part.payload
        && text.len() <= MAX_TEXT_BYTES
        && message.metadata.is_null()
        && message.name.is_none()
        && message.tool_call_id.is_none()
    {
        let mut bytes = [0; STACK_BYTES];
        let mut tail = &mut bytes[..];
        if serde_json::to_writer(&mut tail, message).is_ok() {
            let used = STACK_BYTES - tail.len();
            let digest = ring::digest::digest(&SHA256, &bytes[..used]);
            return Ok((
                digest.as_ref().try_into().expect("SHA256 digest length"),
                used as u64,
            ));
        }
        // If the canonical envelope grows, discard the partial encoding.
    }
    hash_and_size(message).context("failed to hash canonical history message")
}

pub(super) fn hash_json(value: &(impl serde::Serialize + ?Sized)) -> Result<[u8; 32]> {
    Ok(hash_and_size(value)?.0)
}

fn hash_and_size(value: &(impl serde::Serialize + ?Sized)) -> Result<([u8; 32], u64)> {
    let mut writer = HashWriter::new();
    serde_json::to_writer(&mut writer, value)?;
    let len = writer.sent + writer.used as u64;
    let digest = writer.finish();
    Ok((
        digest.as_ref().try_into().expect("SHA256 digest length"),
        len,
    ))
}

/// The compact encoding of a decoded array, keeping only one owned part at
/// a time. Parse all parts and trailing input even if re-encoding fails.
pub(super) fn hash_roundtrip_parts(bytes: &[u8]) -> std::io::Result<[u8; 32]> {
    use serde::{
        Deserializer as _, Serializer as _,
        de::{SeqAccess, Visitor},
        ser::SerializeSeq,
    };

    struct Parts<'a, S: SerializeSeq> {
        output: &'a mut S,
        encoding_error: &'a mut Option<S::Error>,
    }

    impl<'de, S: SerializeSeq> Visitor<'de> for Parts<'_, S> {
        type Value = ();

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a sequence")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut input: A) -> Result<(), A::Error> {
            while let Some(part) = input.next_element::<super::CanonicalPart>()? {
                if self.encoding_error.is_none() {
                    *self.encoding_error = self.output.serialize_element(&part).err();
                }
            }
            Ok(())
        }
    }

    let mut writer = HashWriter::new();
    let mut serializer = serde_json::Serializer::new(&mut writer);
    let mut output = serializer
        .serialize_seq(None)
        .map_err(std::io::Error::other)?;
    let mut encoding_error = None;
    let mut input = serde_json::Deserializer::from_slice(bytes);
    input.deserialize_seq(Parts {
        output: &mut output,
        encoding_error: &mut encoding_error,
    })?;
    input.end()?;
    if let Some(error) = encoding_error {
        return Err(std::io::Error::other(error));
    }
    output.end().map_err(std::io::Error::other)?;
    Ok(writer
        .finish()
        .as_ref()
        .try_into()
        .expect("SHA256 digest length"))
}

const HASH_BUFFER_BYTES: usize = 1024;

struct HashWriter {
    digest: ring::digest::Context,
    sent: u64,
    pending: [u8; HASH_BUFFER_BYTES],
    used: usize,
}

impl HashWriter {
    fn new() -> Self {
        Self {
            digest: ring::digest::Context::new(&SHA256),
            sent: 0,
            pending: [0; HASH_BUFFER_BYTES],
            used: 0,
        }
    }

    fn flush_pending(&mut self) {
        if self.used != 0 {
            self.digest.update(&self.pending[..self.used]);
            self.sent += self.used as u64;
            self.used = 0;
        }
    }

    fn finish(mut self) -> ring::digest::Digest {
        self.flush_pending();
        self.digest.finish()
    }
}

impl std::io::Write for HashWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        // Coalesce small serde fragments. Feed large text as-is after older
        // fragments, without a full copy or any heap allocation.
        if bytes.len() >= HASH_BUFFER_BYTES {
            self.flush_pending();
            self.digest.update(bytes);
            self.sent += bytes.len() as u64;
        } else {
            if bytes.len() > HASH_BUFFER_BYTES - self.used {
                self.flush_pending();
            }
            let end = self.used + bytes.len();
            self.pending[self.used..end].copy_from_slice(bytes);
            self.used = end;
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.flush_pending();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_standard::MessageRole;

    #[test]
    fn streamed_roundtrip_has_the_same_digest_and_full_input_errors() {
        use super::super::{CanonicalPart, ContentPart, MessageRole};
        use std::io;
        let check = |bytes: &[u8]| {
            let whole = || -> io::Result<[u8; 32]> {
                let parts: Vec<CanonicalPart> = serde_json::from_slice(bytes)?;
                hash_json(&parts).map_err(io::Error::other)
            };
            let error = |error: io::Error| (error.kind(), error.to_string());
            assert_eq!(
                hash_roundtrip_parts(bytes).map_err(error),
                whole().map_err(error)
            );
        };
        check(b"[]");
        check(b"{}");
        check(b"[");
        check(b"[null]");
        let row = CanonicalMessage::new(
            MessageRole::Assistant,
            vec![
                ContentPart::Text {
                    text: "line\n\0🦀".repeat(4096),
                },
                ContentPart::Opaque {
                    format: "fixture".into(),
                    data: serde_json::json!({"z": [-0.0, u64::MAX], "a": "έ\t"}),
                },
            ],
        );
        let encoded = serde_json::to_vec(&row.parts).unwrap();
        check(&encoded);
        check(&encoded[..encoded.len() - 1]);
        let mut with_trailing = encoded.clone();
        with_trailing.extend_from_slice(b" []");
        check(&with_trailing);
        let mut with_bad_part = encoded;
        with_bad_part.pop();
        with_bad_part.extend_from_slice(b",null]");
        check(&with_bad_part);
    }

    #[test]
    fn immutable_memo_checks_envelope_and_detaches_before_mutation() {
        use super::super::{ContentPart, MessagePhase};
        let check = |row: &CanonicalMessage| {
            let bytes = serde_json::to_vec(row).unwrap();
            assert_eq!(
                history_message_sha256(row).unwrap().as_slice(),
                ring::digest::digest(&SHA256, &bytes).as_ref()
            );
        };
        let mut row = CanonicalMessage::text(MessageRole::User, "x".repeat(8192));
        check(&row);
        let original = row.clone();
        assert!(row.parts.memo().is_some());
        check(&row.clone().with_phase(MessagePhase::Commentary));
        check(&row.clone().with_name("other"));
        check(&row.clone().with_id(crate::domain::new_message_id()));
        check(
            &row.clone()
                .with_metadata(serde_json::json!({"value": -0.0})),
        );
        let mut envelope = row.clone();
        envelope.tool_call_id = Some("changed".into());
        check(&envelope);
        envelope = row.clone();
        envelope.role = MessageRole::Assistant;
        check(&envelope);
        row.parts[0].payload = ContentPart::Text {
            text: "changed".into(),
        };
        assert!(row.parts.memo().is_none());
        check(&row);
        check(&original);
        row.parts.clear();
        assert!(row.parts.memo().is_none());
        check(&row);
    }

    #[test]
    fn extended_memo_tracks_the_exact_envelope_even_with_a_single_metadata_owner() {
        use super::super::{ContentPart, MessagePhase};
        use serde_json::json;
        let check = |row: &CanonicalMessage| {
            let expected = ring::digest::digest(&SHA256, &serde_json::to_vec(row).unwrap());
            let actual = history_message_sha256(row).unwrap();
            assert_eq!(actual.as_slice(), expected.as_ref());
            actual
        };
        let mut row = CanonicalMessage::text(MessageRole::Tool, "x".repeat(8192))
            .with_name("example")
            .with_tool_call_id("abc".to_owned())
            .with_metadata(json!({"nested":[-0.0, "m".repeat(8192)]}));
        let first = check(&row);
        let Key::Extended {
            shared: Some(saved),
            ..
        } = &row.parts.memo().unwrap().key
        else {
            panic!()
        };
        assert!(saved.matches(&row.clone()));
        let (again, allocations) =
            crate::test_alloc::measure(|| history_message_sha256(&row).unwrap());
        assert_eq!(again, first);
        assert_eq!(allocations.calls, 0);
        for edited in [
            row.clone().with_name("other"),
            row.clone().with_tool_call_id("def".to_owned()),
            row.clone().with_phase(MessagePhase::FinalAnswer),
            row.clone().with_id(crate::domain::new_message_id()),
            {
                let mut other = row.clone();
                other.role = MessageRole::User;
                other
            },
        ] {
            assert_ne!(check(&edited), first);
        }
        // Drop every strong clone before mutating: even this edit must
        // invalidate the weak identity, though JSON equality reports true.
        row.metadata["nested"][0] = json!(0.0);
        assert!(!saved.matches(&row));
        assert_ne!(check(&row), first);
        row.metadata["nested"][0] = json!(-0.0);
        assert!(row.parts.memo().unwrap().matches(&row).unwrap());
        assert_eq!(check(&row), first);
        let original = row.clone();
        row.parts[0].payload = ContentPart::Text {
            text: "other".into(),
        };
        assert!(row.parts.memo().is_none());
        assert_ne!(check(&row), first);
        assert_eq!(check(&original), first);
    }

    #[test]
    fn large_labels_use_bounded_keys_and_body_free_references_stay_compact() {
        let mut row = CanonicalMessage::text(MessageRole::Assistant, "a")
            .with_name("n".repeat(MAX_LABEL_BYTES))
            .with_tool_call_id("c".to_owned());
        let first = history_message_sha256(&row).unwrap();
        assert!(matches!(
            &row.parts.memo().unwrap().key,
            Key::Extended { shared: None, .. }
        ));
        row.name.as_mut().unwrap().push('!');
        assert_ne!(history_message_sha256(&row).unwrap(), first);
        row.parts.clear();
        row.metadata =
            serde_json::json!({(crate::contracts::HISTORY_REF_KEY):"ab".repeat(32)}).into();
        assert_eq!(
            history_message_sha256(&row).unwrap(),
            compute(&row).unwrap().0
        );
        assert!(row.parts.memo().is_none());
    }

    #[test]
    fn buffer_matches_canonical_fixture_rows_and_coalesces_serde_fragments() {
        use std::io::Write;

        struct Fragments {
            inner: HashWriter,
            writes: usize,
        }

        impl Write for Fragments {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.writes += usize::from(!bytes.is_empty());
                self.inner.write(bytes)
            }

            fn flush(&mut self) -> std::io::Result<()> {
                self.inner.flush()
            }
        }

        // The endpoints of the checked 50k history-scale input (four repeats).
        for i in [0, 49_999] {
            let role = if i % 2 == 0 {
                MessageRole::User
            } else {
                MessageRole::Assistant
            };
            let text = format!(
                "Fixture row {i}\n{}",
                "Синтетический текст для замера памяти и прокрутки. ".repeat(4)
            );
            assert!(text.len() > 85);
            let message = CanonicalMessage::text(role, text);
            let expected = serde_json::to_vec(&message).unwrap();
            assert!(expected.len() < HASH_BUFFER_BYTES);
            let mut writer = Fragments {
                inner: HashWriter::new(),
                writes: 0,
            };
            serde_json::to_writer(&mut writer, &message).unwrap();
            // The old digest path fed each of these separately. The exact same
            // complete output now fits in one pending digest update.
            assert!(writer.writes > 4);
            assert_eq!(writer.inner.used, expected.len());
            let digest = ring::digest::digest(&SHA256, &expected);
            assert_eq!(writer.inner.finish().as_ref(), digest.as_ref());
            assert_eq!(&history_message_sha256(&message).unwrap(), digest.as_ref());
        }
    }

    #[test]
    fn digest_writer_preserves_split_order_and_flush_at_buffer_boundaries() {
        use std::io::Write;

        let first = [b'a'; HASH_BUFFER_BYTES - 1];
        let direct_equal = [b'd'; HASH_BUFFER_BYTES];
        let direct_larger = [b'e'; HASH_BUFFER_BYTES + 11];
        let mut writer = HashWriter::new();
        let mut expected = Vec::new();
        for (chunk, pending) in [
            (&first[..], HASH_BUFFER_BYTES - 1),
            (&b"b"[..], HASH_BUFFER_BYTES),
            (&b""[..], HASH_BUFFER_BYTES),
            (&b"c"[..], 1),
            (&direct_equal[..], 0),
            (&direct_larger[..], 0),
            (&b"tail"[..], 4),
        ] {
            assert_eq!(writer.write(chunk).unwrap(), chunk.len());
            assert_eq!(writer.used, pending);
            expected.extend_from_slice(chunk);
        }
        writer.flush().unwrap();
        writer.flush().unwrap();
        assert_eq!(writer.used, 0);
        writer.write_all(b"after flush").unwrap();
        expected.extend_from_slice(b"after flush");
        assert_eq!(
            writer.finish().as_ref(),
            ring::digest::digest(&SHA256, &expected).as_ref()
        );
    }

    #[test]
    fn json_length_is_local_to_the_exact_envelope_and_immutable_parts() {
        use super::super::{ContentPart, MessagePhase};
        for mut row in [
            CanonicalMessage::text(MessageRole::Assistant, "small"),
            CanonicalMessage::text(MessageRole::Tool, "\t\"\n🦀".repeat(1000))
                .with_name("тест")
                .with_tool_call_id("abc".into())
                .with_metadata(serde_json::json!({"x": -0.0})),
        ] {
            assert_eq!(row.cached_history_json_len(), None);
            history_message_sha256(&row).unwrap();
            let original = row.clone();
            let bytes = serde_json::to_vec(&row).unwrap().len();
            assert_eq!(original.cached_history_json_len(), Some(bytes));
            for changed in [
                row.clone().with_id(crate::domain::new_message_id()),
                row.clone().with_phase(MessagePhase::Commentary),
                row.clone().with_name("new"),
                row.clone().with_tool_call_id("different".into()),
            ] {
                assert_eq!(changed.cached_history_json_len(), None);
            }
            row.metadata["x"] = serde_json::json!(0.0);
            assert_eq!(row.cached_history_json_len(), None);
            let mut edited = original.clone();
            edited.parts[0].payload = ContentPart::Text {
                text: "changed".into(),
            };
            assert_eq!(edited.cached_history_json_len(), None);
            assert_eq!(original.cached_history_json_len(), Some(bytes));
        }
    }

    #[test]
    fn short_and_fallback_rows_match_the_exact_serialized_bytes() {
        for size in [0, 1, 63, 64, 65, 85, 86, 255, 256, 257, 511, 512, 513, 8192] {
            for unit in ["x", "\u{0}", "🚀", "\\", "\""] {
                let mut message = CanonicalMessage::text(MessageRole::User, unit.repeat(size));
                for add_metadata in [false, true] {
                    if add_metadata {
                        message.metadata = serde_json::json!({"z": ["\u{0}", 3], "a": -0.0}).into();
                    }
                    let serialized = serde_json::to_vec(&message).unwrap();
                    assert_eq!(
                        &history_message_sha256(&message).unwrap(),
                        ring::digest::digest(&SHA256, &serialized).as_ref()
                    );
                }
            }
        }
    }
}
