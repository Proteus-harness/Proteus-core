//! Several sealed logical leaves can share one content-addressed storage value.
//! Singletons retain their original logical key. A large leaf can independently
//! compress its payload without changing the manifest or requiring a second copy.
use super::super::{
    hash, read_content_value_with_hint, read_value, write_content_value, write_value,
};
use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use miniz_oxide::{
    deflate::core::{
        CompressorOxide, TDEFLFlush, TDEFLStatus, compress, create_comp_flags_from_zip_params,
    },
    inflate::{
        TINFLStatus,
        core::{
            DecompressorOxide, decompress, inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF,
        },
        decompress_to_vec_with_limit,
    },
};
use proteus_contracts::contracts::storage_value_etag_with_len;
use serde_json::{Map, Value};

// Compact JSON of {"deflate_v1":[]} plus quoted base64 strings and commas.
const FRAME_OVERHEAD: usize = br#"{"deflate_v1":[]}"#.len();

const MAX_LEAVES: usize = 8;
const MAX_BYTES: usize = 256 * 1024;

/// A compressed singleton is addressed by the digest of the *decoded* array.
/// Never decompress a user-defined object that happens to have a similar key.
pub(in super::super) fn decode_singleton(
    value: Value,
    raw_len_hint: Option<usize>,
) -> Option<Value> {
    let Some(frame) = value.get("display_leaf_deflate_v1") else {
        return Some(value);
    };
    if value.as_object()?.len() != 1 || frame.as_str()?.len() > NORMAL_PAGE_BYTES / 2 {
        return None;
    }
    let compressed = STANDARD.decode(frame.as_str()?).ok()?;
    drop(value);
    let raw = inflate_singleton(&compressed, raw_len_hint)?;
    // Parsing the expanded JSON no longer needs the deflate input.
    drop(compressed);
    let decoded: Value = serde_json::from_slice(&raw).ok()?;
    decoded.is_array().then_some(decoded)
}

fn inflate_singleton(compressed: &[u8], raw_len_hint: Option<usize>) -> Option<Vec<u8>> {
    // A cache leaf published with this length uses the same exact compact
    // encoding. Treat the manifest length only as a capacity hint: a stale
    // or different length must use the original bounded inflater.
    if let Some(len) = raw_len_hint.filter(|&len| {
        (MAX_BYTES..=NORMAL_PAGE_BYTES).contains(&len)
            && !compressed.is_empty()
            && compressed.len() <= len / 4
    }) {
        let mut raw = vec![0; len];
        let mut inflater = Box::<DecompressorOxide>::default();
        let (status, _, written) = decompress(
            &mut inflater,
            compressed,
            &mut raw,
            0,
            TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF,
        );
        if status == TINFLStatus::Done && written == len {
            return Some(raw);
        }
    }
    decompress_to_vec_with_limit(compressed, NORMAL_PAGE_BYTES).ok()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PackRef {
    pub(super) first: usize,
    pub(super) count: usize,
    pub(super) hash: String,
}

/// Only inflate overlapping leaves. Check the bounded logical length, then
/// verify the decoded leaf independently of the physical pack hash.
pub(super) fn decode_leaf(body: Value, page: &PageRef) -> Option<Value> {
    if page.bytes > MAX_BYTES {
        return None;
    }
    let body = {
        // Packed leaves have an exact bounded logical length. Size the
        // destination once instead of growing from the compressed length.
        let raw = {
            let data = STANDARD.decode(body.as_str()?).ok()?;
            drop(body);
            let mut raw = vec![0; page.bytes];
            let mut inflater = Box::<DecompressorOxide>::default();
            let (status, _, written) = decompress(
                &mut inflater,
                &data,
                &mut raw,
                0,
                TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF,
            );
            if status != TINFLStatus::Done || written != raw.len() {
                return None;
            }
            raw
        };
        serde_json::from_slice(&raw).ok()?
    };
    (hash(&body).as_deref() == Some(&page.hash)).then_some(body)
}

impl PackRef {
    pub(super) fn read(&self, store: &RemoteSessionStore, pages: &[PageRef]) -> Option<Vec<Value>> {
        let mut value = read_value(store, &format!("display-data-{}", self.hash))?;
        let object = value.as_object()?;
        if object.len() != 1 {
            return None;
        }
        let leaves = object.get("deflate_v1")?.as_array()?;
        if leaves.len() != self.count || !leaves.iter().all(Value::is_string) {
            return None;
        }
        // This shape cannot require sorting a large object before writing
        // any bytes. Count the actual physical value as its canonical hash
        // is computed, independently of the header's claimed sizes.
        let (digest, size) = storage_value_etag_with_len(&value, MAX_BYTES).ok()?;
        let smallest = pages.iter().map(|page| page.bytes).min()?;
        if digest != self.hash || size > 2 * smallest {
            return None;
        }
        let Value::Array(leaves) = value.as_object_mut()?.remove("deflate_v1")? else {
            return None;
        };
        Some(leaves)
    }
}

pub(super) fn valid_spans(section: &Section) -> bool {
    if section.packs.is_empty() {
        return true;
    }
    // Never cover the latest PAGE_ROWS, even if they span many byte-split leaves.
    let mut tail = section.pages.len();
    let mut tail_rows = 0;
    while tail > 0 && tail_rows < PAGE_ROWS {
        tail -= 1;
        tail_rows += section.pages[tail].rows;
    }
    let mut after = 0;
    section.packs.iter().all(|pack| {
        if !(2..=MAX_LEAVES).contains(&pack.count)
            || pack.first < after
            || pack.hash.len() != 64
            || !pack.hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return false;
        }
        let Some(end) = pack
            .first
            .checked_add(pack.count)
            .filter(|&end| end <= tail)
        else {
            return false;
        };
        after = end;
        section.pages[pack.first..end]
            .iter()
            .try_fold(1usize, |n, p| n.checked_add(1)?.checked_add(p.bytes))
            .is_some_and(|n| n <= MAX_BYTES)
    })
}

/// Bounded by one historical leaf; neither dictionary nor output carries over between leaves.
#[derive(Default)]
pub(super) struct LeafScratch {
    raw: Vec<u8>,
    compressed: Vec<u8>,
    // Keep the compressor’s 64 KiB inline LZ table off even an empty writer’s stack.
    compressor: Option<Box<CompressorOxide>>,
}

impl LeafScratch {
    fn encode<const SINGLETON: bool>(
        &mut self,
        value: &Value,
        bytes: usize,
    ) -> serde_json::Result<Option<String>> {
        if bytes <= MAX_BYTES - 2 && self.raw.capacity() > MAX_BYTES {
            // Back in historical packs after a large singleton: its raw
            // and deflate allocations need not live until the hot tail.
            // Keep the dictionary allocation and reuse runs of large leaves.
            self.raw = Vec::new();
            self.compressed = Vec::new();
        }
        self.raw.clear();
        self.raw.reserve_exact(bytes);
        serde_json::to_writer(&mut self.raw, value)?;
        // A custom Serialize impl need not emit identical bytes on both paths.
        if self.raw.len() != bytes {
            self.raw = Vec::new();
            return Ok(None);
        }
        let compressed = self.compress();
        Ok(encode_frame::<SINGLETON>(compressed, bytes))
    }

    fn compress(&mut self) -> &[u8] {
        // Match deflate_v1's raw level-1 encoding, with an empty dictionary for each leaf.
        let compressor = match &mut self.compressor {
            Some(compressor) => {
                compressor.reset();
                compressor
            }
            slot => slot.insert(Box::new(CompressorOxide::new(
                create_comp_flags_from_zip_params(1, 0, 0),
            ))),
        };
        // Keep miniz_oxide's compress_to_vec destination schedule. A callback
        // (or a different buffer length) can change the resulting deflate bytes;
        // those bytes are part of the content-addressed cache format.
        let mut input = self.raw.as_slice();
        let mut out_len = (input.len() / 2).max(2);
        let mut out_pos = 0;
        loop {
            // Only newly needed space must be initialized. Expose precisely
            // the previous destination schedule, and return only bytes written.
            if self.compressed.len() < out_len {
                self.compressed.resize(out_len, 0);
            }
            let (status, bytes_in, bytes_out) = compress(
                compressor,
                input,
                &mut self.compressed[out_pos..out_len],
                TDEFLFlush::Finish,
            );
            out_pos += bytes_out;
            match status {
                TDEFLStatus::Done => return &self.compressed[..out_pos],
                TDEFLStatus::Okay if bytes_in <= input.len() => {
                    input = &input[bytes_in..];
                    if out_len.saturating_sub(out_pos) < 30 {
                        out_len *= 2;
                    }
                }
                _ => panic!("Bug! Unexpectedly failed to compress!"),
            }
        }
    }
}

#[derive(Default)]
pub(super) struct PendingPack {
    first: usize,
    // Only the first logical body might be published as a singleton.
    first_body: Option<Value>,
    frames: Vec<String>,
    logical_bytes: usize,
    wire_bytes: usize,
    smallest: usize,
}

fn encode_frame<const SINGLETON: bool>(compressed: &[u8], raw_bytes: usize) -> Option<String> {
    // The singleton otherwise discards a frame above half its raw size.
    // STANDARD emits padded Base64, so this length is exact without encoding.
    if SINGLETON
        && base64::encoded_len(compressed.len(), true).is_some_and(|len| len > raw_bytes / 2)
    {
        return None;
    }
    Some(STANDARD.encode(compressed))
}

fn singleton_body(value: Value, bytes: usize, frame: Option<String>) -> Value {
    if let Some(data) = frame
        && data.len() <= bytes / 2
    {
        Value::Object(Map::from_iter([(
            "display_leaf_deflate_v1".into(),
            Value::String(data),
        )]))
    } else {
        value
    }
}

impl PendingPack {
    pub(super) fn push(
        &mut self,
        store: &RemoteSessionStore,
        source: &RemoteCacheSource,
        section: &mut Section,
        value: Value,
        historical: bool,
        scratch: &mut LeafScratch,
    ) -> Option<()> {
        let index = section.pages.len() - 1;
        let bytes = section.pages[index].bytes;
        if !historical {
            // No later page of this section is eligible for packing.
            *scratch = LeafScratch::default();
        }
        if !historical || bytes + 2 > MAX_BYTES {
            self.flush(store, source, section)?;
            // A few very large transcript rows can exhaust the entire disposable
            // cache and evict their own first pages. Keep the existing hash and
            // bounded fallback for incompressible or exceptionally large rows.
            let digest = &section.pages[index].hash;
            if !(MAX_BYTES..=NORMAL_PAGE_BYTES).contains(&bytes) {
                return write_content_value(store, source, digest, value);
            }
            // A hit verifies the existing decoded content; computing a new
            // frame first would serialize and deflate a leaf we won't write.
            if read_content_value_with_hint(store, digest, Some(bytes)).is_some() {
                return Some(());
            }
            let frame = scratch.encode::<true>(&value, bytes).ok()?;
            if !historical {
                // Every later hot leaf starts with empty compression scratch.
                // Do not pin this one's raw buffer and dictionary across storage I/O.
                *scratch = LeafScratch::default();
            }
            let value = singleton_body(value, bytes, frame);
            return write_value(store, source, &format!("display-data-{digest}"), value);
        }
        let Some(frame) = scratch.encode::<false>(&value, bytes).ok()? else {
            self.flush(store, source, section)?;
            return write_content_value(store, source, &section.pages[index].hash, value);
        };
        let cost = frame.len() + 2;
        let wire = self.wire_bytes + cost + 1;
        // Keep a full-pack read within twice the smallest included leaf. Poorly
        // compressible or mixed-size pages naturally form shorter packs.
        if !self.frames.is_empty()
            && (self.frames.len() == MAX_LEAVES
                || self.logical_bytes + bytes + 1 > MAX_BYTES
                || wire > MAX_BYTES
                || wire > 2 * self.smallest.min(bytes))
        {
            self.flush(store, source, section)?;
        }
        if self.frames.is_empty() {
            self.first = index;
            self.smallest = bytes;
            self.logical_bytes = 2 + bytes;
            self.wire_bytes = FRAME_OVERHEAD + cost;
            self.first_body = Some(value);
        } else {
            self.first_body = None;
            self.smallest = self.smallest.min(bytes);
            self.logical_bytes += 1 + bytes;
            self.wire_bytes += 1 + cost;
        }
        self.frames.push(frame);
        Some(())
    }

    pub(super) fn flush(
        &mut self,
        store: &RemoteSessionStore,
        source: &RemoteCacheSource,
        section: &mut Section,
    ) -> Option<()> {
        let mut frames = std::mem::take(&mut self.frames);
        let count = frames.len();
        match count {
            0 => Some(()),
            1 => {
                let page = &section.pages[self.first];
                let body = self.first_body.take()?;
                // A historical page over half the pack budget often ends up
                // alone. Keep its already encoded frame when profitable instead
                // of sending the same large raw leaf again on each cache hit.
                let frame = frames.pop().filter(|_| page.bytes > MAX_BYTES / 2);
                write_content_value(
                    store,
                    source,
                    &page.hash,
                    singleton_body(body, page.bytes, frame),
                )
            }
            _ => {
                let leaves = Value::Array(frames.into_iter().map(Value::String).collect());
                let value = Value::Object(Map::from_iter([("deflate_v1".into(), leaves)]));
                let digest = hash(&value)?;
                write_content_value(store, source, &digest, value)?;
                section.packs.push(PackRef {
                    first: self.first,
                    count,
                    hash: digest,
                });
                Some(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use miniz_oxide::deflate::compress_to_vec;

    #[test]
    fn singleton_length_is_only_a_hint_and_never_changes_decoded_content() {
        let frame = |raw: &[u8]| {
            serde_json::json!({
                "display_leaf_deflate_v1": STANDARD.encode(compress_to_vec(raw, 1))
            })
        };
        let leaf = serde_json::json!([{"text": "ordinary prose ".repeat(MAX_BYTES / 8)}]);
        let raw = serde_json::to_vec(&leaf).unwrap();
        let packed = frame(&raw);
        for hint in [
            None,
            Some(raw.len()),
            Some(raw.len() - 1),
            Some(raw.len() + 1),
            Some(NORMAL_PAGE_BYTES + 1),
        ] {
            assert_eq!(decode_singleton(packed.clone(), hint), Some(leaf.clone()));
            assert_eq!(decode_singleton(leaf.clone(), hint), Some(leaf.clone()));
        }

        let mut short = compress_to_vec(&raw, 1);
        short.truncate(short.len() / 2);
        let truncated = serde_json::json!({"display_leaf_deflate_v1": STANDARD.encode(short)});
        assert_eq!(decode_singleton(truncated.clone(), None), None);
        assert_eq!(decode_singleton(truncated, Some(raw.len())), None);
        let other_shape = frame(br#"{"not":"a leaf array"}"#);
        assert_eq!(decode_singleton(other_shape.clone(), None), None);
        assert_eq!(decode_singleton(other_shape, Some(raw.len())), None);

        let oversized =
            serde_json::to_vec(&serde_json::json!(["x".repeat(NORMAL_PAGE_BYTES)])).unwrap();
        let invalid = frame(&oversized);
        assert_eq!(decode_singleton(invalid.clone(), None), None);
        assert_eq!(decode_singleton(invalid, Some(NORMAL_PAGE_BYTES)), None);
    }

    #[test]
    fn singleton_frame_rejection_matches_the_padded_wire_cutoff() {
        for compressed in [b"".as_slice(), b"a", b"ab", b"abc", b"abcd", b"abcde"] {
            let frame = STANDARD.encode(compressed);
            let boundary = 2 * frame.len();
            for raw_bytes in [boundary.saturating_sub(1), boundary, boundary + 1] {
                let raw = Value::Array(vec![Value::Null]);
                assert_eq!(
                    singleton_body(
                        raw.clone(),
                        raw_bytes,
                        encode_frame::<true>(compressed, raw_bytes),
                    ),
                    singleton_body(raw, raw_bytes, Some(frame.clone()))
                );
                assert_eq!(
                    encode_frame::<false>(compressed, raw_bytes),
                    Some(frame.clone())
                );
            }
        }
    }

    #[test]
    fn small_archive_pack_releases_large_singleton_scratch() {
        let mut scratch = LeafScratch::default();
        let large = serde_json::json!(["x".repeat(3 * 1024 * 1024)]);
        let bytes = serde_json::to_vec(&large).unwrap();
        let compressed = scratch
            .encode::<false>(&large, bytes.len())
            .unwrap()
            .unwrap();
        assert_eq!(compressed, STANDARD.encode(compress_to_vec(&bytes, 1)));
        let large_capacity = scratch.raw.capacity() + scratch.compressed.capacity();
        assert!(large_capacity > 3 * 1024 * 1024);
        let compressor = scratch.compressor.as_deref().unwrap() as *const CompressorOxide;

        let small = serde_json::json!(["старый ответ 🦀".repeat(128)]);
        let bytes = serde_json::to_vec(&small).unwrap();
        let compressed = scratch
            .encode::<false>(&small, bytes.len())
            .unwrap()
            .unwrap();
        assert_eq!(compressed, STANDARD.encode(compress_to_vec(&bytes, 1)));
        assert!(scratch.raw.capacity() + scratch.compressed.capacity() <= MAX_BYTES);
        assert_eq!(
            scratch.compressor.as_deref().unwrap() as *const CompressorOxide,
            compressor
        );
    }

    #[test]
    fn packed_history_leaf_requires_exact_decoded_length_and_content() {
        let value = serde_json::json!([{
            "message_id": null,
            "timestamp_ms": -17,
            "phase": null,
            "role": "assistant",
            "text": "older row 🦀".repeat(8192),
            "images": [],
            "tool": null,
            "subagent": null,
            "streaming": false
        }]);
        let raw = serde_json::to_vec(&value).unwrap();
        let encoded = || Value::String(STANDARD.encode(compress_to_vec(&raw, 1)));
        let mut page = PageRef {
            hash: hash(&value).unwrap(),
            rows: 1,
            bytes: raw.len(),
        };
        assert_eq!(decode_leaf(encoded(), &page), Some(value));
        page.bytes -= 1;
        assert!(decode_leaf(encoded(), &page).is_none());
        page.bytes += 2;
        assert!(decode_leaf(encoded(), &page).is_none());
        page.bytes -= 1;
        page.hash = "00".repeat(32);
        assert!(decode_leaf(encoded(), &page).is_none());
    }

    #[test]
    fn reused_workspace_matches_raw_level_one_bitstream() {
        let mut scratch = LeafScratch::default();
        let mut prng = 0x1d5d_38c1u32;
        // Alternating sizes/payloads cover stale dictionary references, empty output
        // buffers, and multiple deflate blocks in both compressibility regimes.
        for size in [
            0,
            1,
            2,
            3,
            32767,
            32768,
            32769,
            65535,
            65536,
            MAX_BYTES - 2,
            256,
            7,
            0,
        ] {
            for random in [false, true] {
                scratch.raw = (0..size)
                    .map(|i| {
                        if random {
                            prng ^= prng << 13;
                            prng ^= prng >> 17;
                            prng ^= prng << 5;
                            prng as u8
                        } else {
                            (i % 37) as u8
                        }
                    })
                    .collect();
                let want = compress_to_vec(&scratch.raw, 1);
                assert_eq!(scratch.compress(), want.as_slice());
            }
        }
    }

    #[test]
    fn size_mismatch_retains_unpacked_encoding_then_accepts_next_leaf() {
        let mut scratch = LeafScratch::default();
        let value = serde_json::json!([{"z": "é\t\u{0}", "a": ["🦀", true]}]);
        let raw = serde_json::to_vec(&value).unwrap();
        let frame = STANDARD.encode(compress_to_vec(&raw, 1));
        assert_eq!(
            scratch.encode::<false>(&value, raw.len()).unwrap(),
            Some(frame.clone())
        );
        let actual = serde_json::json!(["x".repeat(MAX_BYTES)]);
        assert_eq!(scratch.encode::<false>(&actual, raw.len()).unwrap(), None);
        assert_eq!(scratch.raw.capacity(), 0);
        assert_eq!(
            scratch.encode::<false>(&value, raw.len()).unwrap(),
            Some(frame)
        );
    }
}
