//! `history_ref_v1`: a connection-local content index. A wire revision binds
//! the exact ordered row hashes to the export, invocation and preparation step.
//! Files are immutable once published; a rolling revision pins only its rows.
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{self, BufReader, BufWriter, Seek, SeekFrom, Write},
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result, ensure};
use proteus_kernel_contracts::process_module::ProcessComponentExportRef;
use ring::{
    digest::{Context as Hash, SHA256},
    rand::{SecureRandom, SystemRandom},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{chunks::MAX_BATCH_BYTES, spool, weight};

pub const REF_FEATURE: &str = "proteus/history_ref_v1";
const INLINE_BYTES: usize = 512 * 1024;
// Bound index and span overhead independently of body size. Outliers use
// ordinary multipart delivery, without advancing the reference.
const MAX_ROWS: usize = 262_144;
const MAX_SEGMENTS: usize = 32;
type Digest = [u8; 32];

/// The host offers a fresh nonce in initialize. Only an exact echo enables
/// references. No lookup table is shared between connections or invocations.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Scope([u8; 16]);

impl Scope {
    pub fn new() -> Result<Self> {
        let mut bytes = [0; 16];
        SystemRandom::new()
            .fill(&mut bytes)
            .map_err(|_| anyhow::anyhow!("history scope unavailable"))?;
        Ok(Self(bytes))
    }

    pub fn offer(self) -> Value {
        json!(self.0)
    }

    pub fn from_offer(value: &Value) -> Option<Self> {
        let bytes = value.as_array()?;
        if bytes.len() != 16 {
            return None;
        }
        let mut scope = [0; 16];
        for (byte, value) in scope.iter_mut().zip(bytes) {
            *byte = value.as_u64()?.try_into().ok()?;
        }
        Some(Self(scope))
    }
}

fn sized(hash: &mut Hash, bytes: &[u8]) {
    hash.update(&(bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

// The two processes may use different serde_json map implementations. Hash
// length-delimited, type-tagged values in key order, without encoding strings.
fn digest(row: &Value) -> Digest {
    fn visit(hash: &mut Hash, value: &Value) {
        match value {
            Value::Null => hash.update(b"n"),
            Value::Bool(true) => hash.update(b"t"),
            Value::Bool(false) => hash.update(b"f"),
            Value::Number(n) => {
                hash.update(b"#");
                sized(hash, n.to_string().as_bytes());
            }
            Value::String(s) => {
                hash.update(b"s");
                sized(hash, s.as_bytes());
            }
            Value::Array(values) => {
                hash.update(b"[");
                hash.update(&(values.len() as u64).to_le_bytes());
                for v in values {
                    visit(hash, v);
                }
            }
            Value::Object(map) => {
                hash.update(b"{");
                hash.update(&(map.len() as u64).to_le_bytes());
                let mut entries: Vec<_> = map.iter().collect();
                entries.sort_unstable_by_key(|(key, _)| *key);
                for (key, v) in entries {
                    sized(hash, key.as_bytes());
                    visit(hash, v);
                }
            }
        }
    }
    let mut hash = Hash::new(&SHA256);
    visit(&mut hash, row);
    hash.finish().as_ref().try_into().unwrap()
}

fn revision(scope: Scope, export: &ProcessComponentExportRef, id: &str, rows: &[Row]) -> String {
    use std::fmt::Write;
    let mut hash = Hash::new(&SHA256);
    hash.update(REF_FEATURE.as_bytes());
    hash.update(&scope.0);
    sized(&mut hash, export.slot.as_bytes());
    sized(&mut hash, export.module_id.as_bytes());
    sized(&mut hash, id.as_bytes());
    hash.update(&(rows.len() as u64).to_le_bytes());
    for row in rows {
        hash.update(&row.digest);
    }
    let mut hex = String::with_capacity(64);
    for byte in hash.finish().as_ref() {
        write!(hex, "{byte:02x}").unwrap();
    }
    hex
}

struct Segment {
    reader: Mutex<Cursor>,
    bytes: usize,
}

struct Cursor {
    reader: BufReader<File>,
    position: Option<usize>,
}

// BufWriter::stream_position flushes on every row. Count the bytes as they
// enter the buffer so a long run of tiny messages still uses page-sized I/O.
struct SegmentWriter {
    file: BufWriter<File>,
    bytes: usize,
}

impl Write for SegmentWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() > MAX_BATCH_BYTES - self.bytes {
            return Err(io::Error::other("history spool exceeded budget"));
        }
        let n = self.file.write(data)?;
        self.bytes += n;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

#[derive(Clone)]
enum Body {
    IndexOnly,
    Inline(Arc<Value>),
    Disk(Arc<Segment>, usize, usize),
}

#[derive(Clone)]
struct Row {
    digest: Digest,
    weight: usize,
    body: Body,
}

impl Row {
    fn new(value: &Value) -> Self {
        Self {
            digest: digest(value),
            weight: weight(value),
            body: Body::IndexOnly,
        }
    }

    fn load(&self, scratch: &mut Vec<u8>) -> Result<Value> {
        match &self.body {
            Body::Inline(value) => Ok(value.as_ref().clone()),
            Body::Disk(segment, offset, len) => {
                let mut cursor = segment
                    .reader
                    .lock()
                    .map_err(|_| anyhow::anyhow!("history spool poisoned"))?;
                if cursor.position.take() != Some(*offset) {
                    cursor.reader.seek(SeekFrom::Start(*offset as u64))?;
                }
                let row = spool::read_json(&mut cursor.reader, *len, scratch)?;
                cursor.position = Some(*offset + *len);
                drop(cursor);
                ensure!(
                    digest(&row) == self.digest,
                    "history spool content mismatch"
                );
                Ok(row)
            }
            Body::IndexOnly => anyhow::bail!("missing history row body"),
        }
    }
}

/// Share unchanged segments across concurrent readers. Repack from the
/// caller's already materialized rows only to reclaim dead space or file slots.
fn retain(rows: &mut [Row], values: &[Value]) -> Result<()> {
    let mut files = HashSet::new();
    let (mut allocated, mut live, mut inline) = (0usize, 0usize, 0usize);
    for row in rows.iter() {
        match &row.body {
            Body::Disk(file, _, len) => {
                if files.insert(Arc::as_ptr(file)) {
                    allocated += file.bytes;
                }
                live += len;
            }
            Body::Inline(_) => inline += row.weight,
            Body::IndexOnly => {}
        }
    }
    if files.len() >= MAX_SEGMENTS || allocated > live * 2 + INLINE_BYTES {
        for row in rows.iter_mut() {
            row.body = Body::IndexOnly;
        }
        inline = 0;
    }
    let mut writer = None;
    let mut offsets = Vec::new();
    for (i, (row, value)) in rows.iter_mut().zip(values).enumerate() {
        if !matches!(row.body, Body::IndexOnly) {
            continue;
        }
        if inline + row.weight <= INLINE_BYTES {
            inline += row.weight;
            row.body = Body::Inline(Arc::new(value.clone()));
            continue;
        }
        if writer.is_none() {
            writer = Some(SegmentWriter {
                file: BufWriter::with_capacity(64 * 1024, spool::create()?),
                bytes: 0,
            });
        }
        let file = writer.as_mut().unwrap();
        let offset = file.bytes;
        serde_json::to_writer(&mut *file, value)?;
        offsets.push((i, offset, file.bytes - offset));
    }
    if let Some(mut writer) = writer {
        writer.flush()?;
        let segment = Arc::new(Segment {
            reader: Mutex::new(Cursor {
                reader: BufReader::new(writer.file.into_inner()?),
                position: None,
            }),
            bytes: writer.bytes,
        });
        for (i, offset, len) in offsets {
            rows[i].body = Body::Disk(segment.clone(), offset, len);
        }
    }
    Ok(())
}

#[derive(Clone)]
pub(super) struct HistoryRef {
    pub(super) scope: Scope,
    pub(super) revision: String,
    rows: Arc<[Row]>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    history_ref: String,
    base: Option<String>,
    spans: Vec<[usize; 3]>,
}

impl HistoryRef {
    #[cfg(test)]
    pub(super) fn retained_bytes(&self) -> (usize, usize) {
        self.rows
            .iter()
            .fold((0, 0), |(ram, disk), r| match r.body {
                Body::Inline(_) => (ram + r.weight, disk),
                Body::Disk(_, _, len) => (ram, disk + len),
                Body::IndexOnly => (ram, disk),
            })
    }

    pub(super) fn eligible(items: &[Value]) -> bool {
        items.len() <= MAX_ROWS
    }

    pub(super) fn identity(&self) -> Option<Value> {
        (!self.rows.is_empty()).then(|| {
            json!({
                "history_ref": self.revision, "base": self.revision,
                "spans": [[0, 0, self.rows.len()]], "added": []
            })
        })
    }

    fn matching(&self, rows: &mut [Row]) -> Vec<[usize; 3]> {
        // The first eligible match at each equal leading position is that
        // exact source row, even when its key is repeated later.
        let mut prefix = 0;
        for (old, row) in self.rows.iter().zip(rows.iter_mut()) {
            if old.digest != row.digest {
                break;
            }
            row.body = old.body.clone();
            prefix += 1;
        }
        let mut spans: Vec<[usize; 3]> = vec![];
        if prefix != 0 {
            spans.push([0, 0, prefix]);
        }
        let source = &self.rows[prefix..];
        let target = &mut rows[prefix..];
        if source.is_empty() || target.is_empty() {
            return spans;
        }

        // Chain only the remaining source positions. Absolute positions keep
        // the original cursor and wire span rules for duplicate rows.
        let mut index = HashMap::with_capacity(source.len());
        let mut next = vec![None; source.len()];
        for (i, row) in source.iter().enumerate().rev() {
            next[i] = index.insert(row.digest, prefix + i);
        }
        let mut cursor = prefix;
        for (offset, row) in target.iter_mut().enumerate() {
            let at = prefix + offset;
            let Some(start) = index.get_mut(&row.digest) else {
                continue;
            };
            while *start < cursor {
                let Some(i) = next[*start - prefix] else { break };
                *start = i;
            }
            if *start < cursor {
                continue;
            }
            row.body = self.rows[*start].body.clone();
            if let Some([dst, src, n]) = spans.last_mut()
                && *dst + *n == at
                && *src + *n == *start
            {
                *n += 1;
            } else {
                spans.push([at, *start, 1]);
            }
            cursor = *start + 1;
        }
        spans
    }

    pub(super) fn encode(
        scope: Scope,
        previous: Option<&Self>,
        export: &ProcessComponentExportRef,
        id: &str,
        value: &mut Value,
        keep_bodies: bool,
    ) -> Result<Self> {
        let items = value.as_array().context("missing history array")?;
        let mut rows: Vec<_> = items.iter().map(Row::new).collect();
        let spans = previous.map(|p| p.matching(&mut rows)).unwrap_or_default();
        let revision = revision(scope, export, id, &rows);
        if keep_bodies {
            retain(&mut rows, items)?;
        }
        let base = previous
            .filter(|_| !spans.is_empty())
            .map(|p| p.revision.as_str());
        let added = super::take_added(value, &spans);
        *value = json!({"history_ref":revision, "base":base, "spans":spans});
        value["added"] = added;
        Ok(Self {
            scope,
            revision,
            rows: rows.into(),
        })
    }

    pub(super) fn decode(
        scope: Scope,
        previous: Option<&Self>,
        export: &ProcessComponentExportRef,
        id: &str,
        value: &mut Value,
        keep_bodies: bool,
    ) -> Result<Self> {
        let Some(Value::Array(added)) = value.as_object_mut().and_then(|o| o.remove("added"))
        else {
            anyhow::bail!("invalid history additions");
        };
        ensure!(
            added.len() <= MAX_ROWS
                && value.get("base").is_some()
                && value["spans"]
                    .as_array()
                    .is_some_and(|s| s.len() <= MAX_ROWS),
            "history index exceeds budget"
        );
        let header: Header = serde_json::from_value(value.take())?;
        ensure!(
            header.spans.is_empty() == header.base.is_none(),
            "missing history ranges"
        );
        let source = if let Some(base) = header.base {
            &previous
                .filter(|p| p.scope == scope && p.revision == base)
                .context("wrong history revision")?
                .rows[..]
        } else {
            &[]
        };
        let mut rows = Vec::with_capacity(added.len());
        let mut additions = added.iter();
        let mut cursor = 0;
        for &[at, start, n] in &header.spans {
            ensure!(
                start >= cursor
                    && n > 0
                    && at >= rows.len()
                    && at - rows.len() <= additions.len()
                    && at <= MAX_ROWS
                    && n <= MAX_ROWS - at,
                "invalid history span"
            );
            let shared = source
                .get(start..)
                .and_then(|s| s.get(..n))
                .context("invalid history range")?;
            rows.extend(additions.by_ref().take(at - rows.len()).map(Row::new));
            rows.extend_from_slice(shared);
            cursor = start + n;
        }
        ensure!(
            rows.len() + additions.len() <= MAX_ROWS,
            "history index exceeds budget"
        );
        rows.extend(additions.map(Row::new));
        ensure!(
            rows.iter().map(|r| r.weight).sum::<usize>() <= 2 * MAX_BATCH_BYTES,
            "history exceeds expansion budget"
        );
        let revision = revision(scope, export, id, &rows);
        ensure!(revision == header.history_ref, "history revision mismatch");
        // Only after validating the complete order and target digest read any
        // referenced bodies. There is no second, retained full JSON array.
        let mut messages = Vec::with_capacity(rows.len());
        let mut added = added.into_iter();
        let mut scratch = Vec::new();
        for [at, _, n] in header.spans {
            messages.extend(added.by_ref().take(at - messages.len()));
            for row in &rows[at..at + n] {
                messages.push(row.load(&mut scratch)?);
            }
        }
        messages.extend(added);
        if keep_bodies {
            retain(&mut rows, &messages)?;
        }
        *value = Value::Array(messages);
        Ok(Self {
            scope,
            revision,
            rows: rows.into(),
        })
    }
}

#[cfg(test)]
mod matching_tests {
    use super::*;

    fn opaque_row(id: usize, body: Body) -> Row {
        let mut digest = [0; 32];
        digest[..std::mem::size_of::<usize>()].copy_from_slice(&id.to_le_bytes());
        Row { digest, weight: 1, body }
    }

    fn reference(rows: Vec<Row>) -> HistoryRef {
        HistoryRef { scope: Scope([0; 16]), revision: String::new(), rows: rows.into() }
    }

    fn tiny_histories() -> Vec<Vec<usize>> {
        (0..=4_u32)
            .flat_map(|len| {
                (0..3_usize.pow(len)).map(move |mut code| {
                    (0..len).map(|_| {
                        let id = code % 3;
                        code /= 3;
                        id
                    }).collect()
                })
            })
            .collect()
    }

    #[test]
    fn matching_reuses_the_same_first_eligible_occurrences_after_an_equal_prefix() {
        let histories = tiny_histories();
        for prior in &histories {
            let bodies = prior.iter().map(|id| Arc::new(json!(id)))
                .collect::<Vec<_>>();
            let base = reference(prior.iter().zip(&bodies).map(|(&id, body)| {
                opaque_row(id, Body::Inline(Arc::clone(body)))
            }).collect());
            for incoming in &histories {
                // Direct greedy interpretation independent of prefix or index.
                let mut reused = Vec::new();
                let mut cursor = 0;
                for (target, id) in incoming.iter().enumerate() {
                    if let Some(offset) = prior[cursor..].iter().position(|old| old == id) {
                        cursor += offset + 1;
                        reused.push((target, cursor - 1));
                    }
                }
                let mut rows = incoming.iter().map(|&id| opaque_row(id, Body::IndexOnly))
                    .collect::<Vec<_>>();
                let spans = base.matching(&mut rows);
                let expanded = spans.iter().flat_map(|&[target, source, count]| {
                    (0..count).map(move |offset| (target + offset, source + offset))
                }).collect::<Vec<_>>();
                assert_eq!(expanded, reused, "prior={prior:?}, incoming={incoming:?}");
                for (target, row) in rows.iter().enumerate() {
                    match (reused.iter().find(|(at, _)| *at == target), &row.body) {
                        (Some(&(_, source)), Body::Inline(body)) => {
                            assert!(Arc::ptr_eq(body, &bodies[source]));
                        }
                        (None, Body::IndexOnly) => {}
                        _ => panic!("unexpected retained body at {target}"),
                    }
                }
                assert!(!spans.windows(2).any(|pair| {
                    let [[at, from, n], [next_at, next_from, _]] = pair else { unreachable!() };
                    at + n == *next_at && from + n == *next_from
                }), "adjacent reusable rows must share one span");
            }
        }
    }
}
