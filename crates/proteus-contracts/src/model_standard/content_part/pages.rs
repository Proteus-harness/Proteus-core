//! Session-local backing for immutable message parts. The file is a sequence
//! of raw UTF-8 bodies or compact JSON records, without delimiters. Only the
//! in-memory descriptor supplies the format, offset, byte count and SHA-256.
//! No paths, lengths or offsets are ever accepted from a wire message.
use super::{
    CanonicalMessage, CanonicalPart, ContentPart, MessageParts, PartProvenance, PartScope,
    message_hash,
};
use crate::domain::{HostedToolActivity, PartId, ToolContent, ToolResult};
use ring::digest::{SHA256, digest};
#[cfg(not(unix))]
use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::FileExt;
use std::{
    fs::File,
    io::{self, Seek, SeekFrom, Write},
    sync::{Arc, Mutex},
};

const HOT_BYTES: usize = 2 * 1024 * 1024;
// A long session can consist entirely of 1–4 KiB command results. Charge
// those to the same hot tail as larger bodies. Tiny messages stay inline:
// their record, bindings and memo would cost nearly as much as the payload.
const MIN_PAGE_BYTES: usize = 1024;

/// A session's append-only, anonymous scratch file. Clones share the file,
/// and outstanding messages keep it open even after the session is dropped.
#[derive(Clone, Debug, Default)]
pub struct HistoryPages {
    file: Arc<Mutex<Option<Arc<File>>>>,
}

impl HistoryPages {
    /// Keep up to 2 MiB of recent large bodies and release older ones. Returns
    /// the payload bytes released by this slice (snapshots may still own their
    /// own references). A failed append leaves that row in memory and earlier
    /// pages readable. The caller can continue using the entire history.
    pub fn evict(&self, messages: &mut [CanonicalMessage]) -> io::Result<usize> {
        let mut budget = HOT_BYTES;
        let mut released = 0;
        for row in messages.iter_mut().rev() {
            if row.parts.is_cold() {
                continue;
            }
            let (record, override_memo) = if let Some(record) = row.parts.record() {
                // A Deref pinned a copy. Drop only this owner's reference,
                // without touching the old record or borrowing other readers.
                let changed = !record.memo.matches(row).map_err(io::Error::other)?;
                let other = changed
                    .then(|| message_hash::Memo::for_page(row))
                    .transpose()
                    .map_err(io::Error::other)?
                    .map(Box::new);
                (Arc::clone(record), other)
            } else {
                let bytes = payload_bytes(&row.parts);
                if bytes < MIN_PAGE_BYTES {
                    continue;
                }
                if let Some(left) = budget.checked_sub(bytes) {
                    budget = left;
                    continue;
                }
                let memo = message_hash::Memo::for_page(row).map_err(io::Error::other)?;
                (Arc::new(self.append(&row.parts, bytes, memo)?), None)
            };
            released += record.payload_bytes;
            row.parts = MessageParts::stored(record, override_memo);
        }
        Ok(released)
    }

    fn append(
        &self,
        parts: &MessageParts,
        payload_bytes: usize,
        memo: message_hash::Memo,
    ) -> io::Result<Record> {
        // Avoid allocating an escaped copy of the largest, most common rows.
        let encoded;
        let (format, bytes) = if let [part] = parts.as_slice()
            && let Some(text) = raw_body(part)
        {
            (Format::Utf8(part.provenance, part.scope), text.as_bytes())
        } else {
            encoded = serde_json::to_vec(parts)?;
            (Format::Json(exceptional_scores(parts)), encoded.as_slice())
        };
        let checksum = digest(&SHA256, bytes);
        if matches!(format, Format::Json(_)) {
            // Deep user JSON and serde's reserved map keys need not round-trip.
            // Prove the decoder accepts these bytes before releasing originals.
            let roundtrip = if parts.len() > 1 {
                message_hash::hash_roundtrip_parts(bytes)?
            } else {
                let decoded: Vec<CanonicalPart> = serde_json::from_slice(bytes)?;
                message_hash::hash_json(&decoded).map_err(io::Error::other)?
            };
            if roundtrip != checksum.as_ref() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "lossy history page",
                ));
            }
        }
        self.store(
            parts,
            payload_bytes,
            format,
            bytes,
            checksum.as_ref().try_into().unwrap(),
            memo,
        )
    }

    // A restart prefix already contains exact canonical JSON. The compact
    // binding index lets callers use cold parts without decoding them again.
    // Never back a live row with a mutable, named file from the session.
    #[cfg(unix)]
    pub(crate) fn read_prefix_row(
        &self,
        bytes: &[u8],
    ) -> anyhow::Result<(CanonicalMessage, [u8; 32])> {
        let mut row: CanonicalMessage = serde_json::from_slice(bytes)?;
        let (memo, checksum) = message_hash::Memo::verified(&row, bytes)?;
        let size = payload_bytes(&row.parts);
        if size >= MIN_PAGE_BYTES {
            let plain = match row.parts.as_slice() {
                [part] => raw_body(part).map(str::len),
                _ => None,
            };
            let record = self.store(
                &row.parts,
                size,
                Format::Canonical(plain),
                bytes,
                checksum,
                memo,
            )?;
            row.parts = MessageParts::stored(Arc::new(record), None);
        } else {
            row.parts.remember_memo(memo);
        }
        Ok((row, checksum))
    }

    fn store(
        &self,
        parts: &MessageParts,
        payload_bytes: usize,
        format: Format,
        bytes: &[u8],
        checksum: [u8; 32],
        memo: message_hash::Memo,
    ) -> io::Result<Record> {
        let bindings = Bindings::new(parts);
        let mut slot = self.file.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Some(Arc::new(open_file()?));
        }
        let file = slot.as_ref().expect("opened history file");
        let mut cursor = file.as_ref();
        let offset = cursor.seek(SeekFrom::End(0))?;
        cursor.write_all(bytes)?;
        #[cfg(unix)]
        let file = Arc::clone(file);
        drop(slot);
        Ok(Record {
            #[cfg(unix)]
            file,
            #[cfg(not(unix))]
            owner: self.clone(),
            offset,
            len: bytes.len(),
            payload_bytes,
            checksum,
            bindings,
            // Derive these while the verified parts are still in memory. A
            // detached or modified page cannot inherit the old record.
            redaction_safe: super::history::redaction_safe(parts),
            context_bytes: super::history::context_size(parts).0,
            memo,
            reflexive: !matches!(&format, Format::Json(scores) if scores.iter().any(Score::is_nan)),
            format,
        })
    }
}

fn open_file() -> io::Result<File> {
    // Prefer disk to a tmpfs /tmp, respecting custom sandbox directories.
    #[cfg(target_os = "linux")]
    let file = if std::env::temp_dir() == std::path::Path::new("/tmp") {
        tempfile::tempfile_in("/var/tmp").or_else(|_| tempfile::tempfile())?
    } else {
        tempfile::tempfile()?
    };
    #[cfg(not(target_os = "linux"))]
    let file = tempfile::tempfile()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        // Check the unlink fallback and narrow O_TMPFILE's default mode before
        // writing any session data, independently of the process umask.
        if file.metadata()?.nlink() != 0 {
            return Err(io::Error::other("history file is not anonymous"));
        }
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

pub(super) struct Binding {
    pub id: PartId,
    pub call: Option<Box<str>>,
    pub result: Option<Box<str>>,
}

// Nearly all cold rows have just one part. Keep that binding in the
// record, without a separate allocation or a self-referential slice.
enum Bindings {
    One(Binding),
    Many(Box<[Binding]>),
}

impl Bindings {
    fn new(parts: &MessageParts) -> Self {
        let mut one = None;
        let mut many = Vec::new();
        if parts.len() > 1 {
            many.reserve_exact(parts.len());
        }
        parts.for_each_binding(|id, call, result| {
            let binding = Binding {
                id,
                call: call.map(Into::into),
                result: result.map(Into::into),
            };
            if parts.len() == 1 {
                one = Some(binding);
            } else {
                many.push(binding);
            }
        });
        one.map_or_else(|| Self::Many(many.into_boxed_slice()), Self::One)
    }
}

enum Format {
    // Exactly one part. A result binding distinguishes a simple successful
    // tool output from a text part; neither has other payload fields to store.
    Utf8(PartProvenance, PartScope),
    Json(Box<[Score]>),
    #[cfg(unix)]
    Canonical(Option<usize>),
}

fn raw_body(part: &CanonicalPart) -> Option<&str> {
    match &part.payload {
        ContentPart::Text { text } => Some(text),
        ContentPart::ToolResult { result }
            if result.ok
                && result.error.is_none()
                && result.content.is_empty()
                && result.metadata.is_null() =>
        {
            Some(&result.output)
        }
        _ => None,
    }
}

pub(super) struct Record {
    // Appends serialize on the generation's cursor. A completed range needs
    // only its immutable descriptor and a positional read on the same file.
    #[cfg(unix)]
    file: Arc<File>,
    #[cfg(not(unix))]
    owner: HistoryPages,
    offset: u64,
    len: usize,
    payload_bytes: usize,
    checksum: [u8; 32],
    bindings: Bindings,
    pub memo: message_hash::Memo,
    pub reflexive: bool,
    pub redaction_safe: bool,
    pub context_bytes: usize,
    format: Format,
}

/// Reusable reference to a single immutable result body. Does not keep a
/// decoded copy alive or expose file handles, offsets or a wire identifier.
pub struct StoredToolOutput(Arc<Record>);

impl StoredToolOutput {
    /// Recheck both the binding and the page integrity before returning text.
    pub fn read(&self, call_id: &str) -> io::Result<String> {
        if self.0.bindings()[0].result.as_deref() == Some(call_id)
            && let Some(part) = self.0.read()?.pop()
            && let ContentPart::ToolResult { result } = part.payload
            && result.call_id == call_id
        {
            return Ok(result.output);
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "mismatched stored tool result",
        ))
    }
}

impl MessageParts {
    /// Share a page only when its output matches an independently observed
    /// string. A successful match says nothing about status or metadata.
    pub fn stored_tool_output(&self, call_id: &str, output: &str) -> Option<StoredToolOutput> {
        let record = self.record()?;
        let [binding] = record.bindings() else {
            return None;
        };
        if binding.result.as_deref() != Some(call_id) {
            return None;
        }
        let page = StoredToolOutput(Arc::clone(record));
        let matches = match record.format {
            // The recorded digest covers exactly the UTF-8 output in this
            // format. Structured rows need an actual decoded comparison.
            Format::Utf8(..) => {
                record.len == output.len()
                    && digest(&SHA256, output.as_bytes()).as_ref() == record.checksum
            }
            _ => page.read(call_id).ok()? == output,
        };
        matches.then_some(page)
    }
}

impl Record {
    pub(super) fn bindings(&self) -> &[Binding] {
        match &self.bindings {
            Bindings::One(binding) => std::slice::from_ref(binding),
            Bindings::Many(bindings) => bindings,
        }
    }

    pub(super) fn plain_body_bytes(&self) -> Option<usize> {
        match self.format {
            Format::Utf8(..) => Some(self.len),
            #[cfg(unix)]
            Format::Canonical(plain) => plain,
            Format::Json(_) => None,
        }
    }

    pub(super) fn read(&self) -> io::Result<Vec<CanonicalPart>> {
        let mut bytes = vec![0; self.len];
        #[cfg(unix)]
        self.file.read_exact_at(&mut bytes, self.offset)?;
        #[cfg(not(unix))]
        {
            let slot = self.owner.file.lock().unwrap_or_else(|e| e.into_inner());
            let mut file = slot.as_deref().expect("committed history file");
            file.seek(SeekFrom::Start(self.offset))?;
            file.read_exact(&mut bytes)?;
        }
        if digest(&SHA256, &bytes).as_ref() != self.checksum {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "history page checksum mismatch",
            ));
        }
        match &self.format {
            Format::Utf8(provenance, scope) => {
                let text = String::from_utf8(bytes)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                let binding = &self.bindings()[0];
                let payload = match &binding.result {
                    Some(id) => ContentPart::ToolResult {
                        result: ToolResult::ok(id.to_string(), text),
                    },
                    None => ContentPart::Text { text },
                };
                Ok(vec![CanonicalPart {
                    part_id: binding.id,
                    provenance: *provenance,
                    scope: *scope,
                    payload,
                }])
            }
            #[cfg(unix)]
            Format::Canonical(_) => Ok(serde_json::from_slice::<CanonicalMessage>(&bytes)?
                .parts
                .into()),
            Format::Json(scores) => {
                let mut parts: Vec<CanonicalPart> = serde_json::from_slice(&bytes)?;
                for score in scores {
                    score.restore(&mut parts);
                }
                Ok(parts)
            }
        }
    }

    pub(super) fn load(&self) -> Vec<CanonicalPart> {
        self.read().expect("cannot read immutable history page")
    }
}

// serde_json represents nonfinite floats as null. Preserve those rare values
// out of band, including the NaN payload and the distinction from None.
enum Score {
    Context(usize, f32),
    File(usize, usize, f64),
}

impl Score {
    fn is_nan(&self) -> bool {
        match self {
            Self::Context(_, v) => v.is_nan(),
            Self::File(_, _, v) => v.is_nan(),
        }
    }

    fn restore(&self, parts: &mut [CanonicalPart]) {
        match *self {
            Self::Context(i, score) => {
                let ContentPart::Context { chunk } = &mut parts[i].payload else {
                    unreachable!()
                };
                chunk.score = Some(score);
            }
            Self::File(i, j, score) => {
                let ContentPart::HostedToolActivity {
                    activity: HostedToolActivity::FileSearch { results, .. },
                } = &mut parts[i].payload
                else {
                    unreachable!()
                };
                results[j].score = Some(score);
            }
        }
    }
}

fn exceptional_scores(parts: &[CanonicalPart]) -> Box<[Score]> {
    let mut scores = Vec::new();
    for (i, part) in parts.iter().enumerate() {
        match &part.payload {
            ContentPart::Context { chunk } => {
                if let Some(v) = chunk.score.filter(|v| !v.is_finite()) {
                    scores.push(Score::Context(i, v));
                }
            }
            ContentPart::HostedToolActivity {
                activity: HostedToolActivity::FileSearch { results, .. },
            } => {
                for (j, result) in results.iter().enumerate() {
                    if let Some(v) = result.score.filter(|v| !v.is_finite()) {
                        scores.push(Score::File(i, j, v));
                    }
                }
            }
            _ => {}
        }
    }
    scores.into_boxed_slice()
}

fn json_bytes(value: &serde_json::Value) -> usize {
    use serde_json::Value;
    match value {
        Value::String(s) => s.len(),
        Value::Array(items) => items
            .iter()
            .map(|v| size_of::<Value>() + json_bytes(v))
            .sum(),
        Value::Object(items) => items
            .iter()
            .map(|(k, v)| size_of::<Value>() + k.len() + json_bytes(v))
            .sum(),
        _ => 0,
    }
}

// Estimate the body, not its escaped JSON encoding. Ignore the small DTO
// envelopes: scanning a short conversation needs no allocation or hashing.
fn payload_bytes(parts: &[CanonicalPart]) -> usize {
    parts
        .iter()
        .map(|part| match &part.payload {
            ContentPart::Text { text } | ContentPart::ReasoningSummary { text } => text.len(),
            ContentPart::Reasoning { text, signature } => {
                text.len() + signature.as_ref().map_or(0, String::len)
            }
            ContentPart::Context { chunk } => chunk.content.len() + json_bytes(&chunk.metadata),
            ContentPart::FileRef { content, .. } => content.as_ref().map_or(0, String::len),
            ContentPart::Patch { patch } => patch.content.len(),
            ContentPart::ToolCall { call } => {
                json_bytes(&call.args) + call.raw_arguments.as_ref().map_or(0, String::len)
            }
            ContentPart::ToolResult { result } => {
                result.output.len()
                    + result.error.as_ref().map_or(0, String::len)
                    + json_bytes(&result.metadata)
                    + result
                        .content
                        .iter()
                        .map(|item| match item {
                            ToolContent::Text { text } => text.len(),
                            ToolContent::Json { value } => json_bytes(value),
                            ToolContent::Image { data, .. } | ToolContent::Binary { data, .. } => {
                                data.len()
                            }
                            _ => 0,
                        })
                        .sum::<usize>()
            }
            ContentPart::Opaque { data, .. } => json_bytes(data),
            ContentPart::HostedToolActivity {
                activity: HostedToolActivity::FileSearch { results, .. },
            } => results
                .iter()
                .map(|r| r.text.as_ref().map_or(0, String::len) + json_bytes(&r.attributes))
                .sum(),
            ContentPart::Image { .. }
            | ContentPart::Citation { .. }
            | ContentPart::HostedToolActivity { .. } => 0,
        })
        .sum()
}

#[cfg(test)]
mod tests;
