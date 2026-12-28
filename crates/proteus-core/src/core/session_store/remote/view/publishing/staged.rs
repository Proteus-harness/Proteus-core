//! Rewindable rows for an immutable display revision, independent of the
//! disposable cache. The offset table and digests never leave this process.
use super::super::{
    AppTranscriptMessage, AppTranscriptPage, CachedTranscriptPage, DisplayRows, PrefixIdentities,
    TranscriptRowRef, cache,
};
use crate::core::session_read_cache::TranscriptWindow;
use ring::digest::{Context, Digest, SHA256, digest};
#[cfg(unix)]
use std::os::unix::fs::FileExt;
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, BufWriter, Write},
    ops::Range,
};
#[cfg(not(unix))]
use std::{
    io::{Read, Seek, SeekFrom},
    sync::Mutex,
};

// A writer advancing the journal can veto startup publication before it
// reaches the prefix. Keep just its bounded certificate beside the old cursor,
// not a second resident history. A short or altered file is a cache miss.
pub(super) struct StagedPrefix {
    file: File,
    bytes: usize,
    digest: Digest,
}

impl StagedPrefix {
    pub(super) fn write(prefix: PrefixIdentities) -> Option<Self> {
        let mut file = tempfile::tempfile().ok()?;
        let encoded = prefix.into_encoded_cache()?;
        let (bytes, digest) = write_large_row(
            &mut file,
            &encoded,
            proteus_contracts::contracts::SESSION_STORAGE_MAX_CACHE_BYTES,
        )?;
        Some(Self {
            file,
            bytes,
            digest,
        })
    }

    pub(super) fn read(mut self) -> Option<PrefixIdentities> {
        use std::io::{Read, Seek};
        if self.file.metadata().ok()?.len() != self.bytes as u64 {
            return None;
        }
        self.file.rewind().ok()?;
        let mut data = vec![0; self.bytes];
        self.file.read_exact(&mut data).ok()?;
        if digest(&SHA256, &data).as_ref() != self.digest.as_ref() {
            return None;
        }
        let value = serde_json::from_slice(&data).ok()?;
        drop(data);
        PrefixIdentities::decode_cache(value)
    }
}

pub(super) type ResultPages =
    std::collections::HashMap<usize, (crate::model_standard::StoredToolOutput, usize)>;

const READ_WINDOW_BYTES: usize = 64 * 1024;

// The serializer caps the whole staged file at MAX_STAGE_BYTES. Keep
// just the on-disk coordinates narrow; the independent digest is unchanged.
#[derive(Clone, Copy)]
struct RowLocation(u32, u32);

impl RowLocation {
    fn within_stage_budget(start: usize, bytes: usize) -> Self {
        const _: () = assert!(MAX_STAGE_BYTES <= u32::MAX as usize);
        debug_assert!(start <= MAX_STAGE_BYTES && bytes <= MAX_STAGE_BYTES - start);
        Self(start as u32, bytes as u32)
    }

    fn coordinates(self) -> (usize, usize) {
        (self.0 as usize, self.1 as usize)
    }
}

pub(crate) struct Staged {
    // The shell file stores null for these results. Keep the verified output
    // and its extra serialized length together for reads and window sizing.
    results: ResultPages,
    #[cfg(unix)]
    file: File,
    #[cfg(not(unix))]
    file: Mutex<File>,
    offsets: Vec<(RowLocation, Digest)>,
    pub(super) users: Vec<usize>,
    pub(in super::super) tools: BTreeMap<String, usize>,
    compact_text: bool,
}

const MAX_STAGE_BYTES: usize = 512 * 1024 * 1024;
const STREAM_TEXT_BYTES: usize = 512 * 1024;

#[cfg(test)]
mod write_tests;

// Large strings don't need a second contiguous allocation just to write and
// authenticate the row. Buffer serde's short writes before hashing them.
fn write_large_row(
    file: &mut impl Write,
    row: &impl serde::Serialize,
    remaining: usize,
) -> Option<(usize, Digest)> {
    let mut writer = RowChunks {
        pending: Vec::with_capacity(CHUNK_BYTES),
        sink: MeasuredRow {
            file,
            remaining,
            written: 0,
            digest: Context::new(&SHA256),
        },
    };
    serde_json::to_writer(&mut writer, row).ok()?;
    writer.flush_pending().ok()?;
    Some((writer.sink.written, writer.sink.digest.finish()))
}

const CHUNK_BYTES: usize = 32 * 1024;

struct RowChunks<'a, W> {
    pending: Vec<u8>,
    sink: MeasuredRow<'a, W>,
}

impl<W: Write> RowChunks<'_, W> {
    fn flush_pending(&mut self) -> io::Result<()> {
        self.sink.write_all(&self.pending)?;
        self.pending.clear();
        Ok(())
    }
}

impl<W: Write> Write for RowChunks<'_, W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.write_all(data)?;
        Ok(data.len())
    }

    fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
        if data.len() > CHUNK_BYTES - self.pending.len() {
            self.flush_pending()?;
            // A contiguous long string already supplies its own buffer.
            if data.len() >= CHUNK_BYTES {
                return self.sink.write_all(data);
            }
        }
        self.pending.extend_from_slice(data);
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_pending()?;
        self.sink.flush()
    }
}

struct MeasuredRow<'a, W> {
    file: &'a mut W,
    remaining: usize,
    written: usize,
    digest: Context,
}

impl<W: Write> Write for MeasuredRow<'_, W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() > self.remaining {
            return Err(io::Error::other(
                "staged transcript exceeds its byte budget",
            ));
        }
        let written = self.file.write(data)?;
        self.digest.update(&data[..written]);
        self.remaining -= written;
        self.written += written;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn large_text(row: &TranscriptRowRef<'_>) -> bool {
    let bytes = match row {
        TranscriptRowRef::Full(row) => row.text.len().saturating_add(
            row.tool
                .as_ref()
                .and_then(|tool| tool.result.as_ref())
                .map_or(0, String::len),
        ),
        TranscriptRowRef::Text(row) => row.text.as_str().len(),
    };
    bytes >= STREAM_TEXT_BYTES
}

// The staged writer will still serialize and validate every row. This
// estimate is only used when it can prove the exact JSON exceeds the hot budget.
fn exceeds_body_lower_bound(rows: &DisplayRows, limit: usize) -> bool {
    use crate::core::session_read_cache::TranscriptRowSize;

    fn crosses<T: TranscriptRowSize>(
        rows: &[T],
        mut remaining: usize,
        shell: impl Fn(&T) -> usize,
    ) -> bool {
        let bound = |row: &T| row.raw_body_bytes().saturating_add(shell(row));
        let len = rows.len();
        if len >= 4_096 {
            // Small reads and short lists with one large result can use
            // the proof directly. On long lists, skip an unpromising pass.
            // The sample never decides whether a projection is too large.
            let sample = [0, len / 4, len / 2, len - 1]
                .into_iter()
                .fold(0_usize, |sum, i| sum.saturating_add(bound(&rows[i])));
            if sample.saturating_mul(len) <= remaining.saturating_mul(4) {
                return false;
            }
        }
        for row in rows {
            let lower_bound = bound(row);
            let Some(next) = remaining.checked_sub(lower_bound) else {
                return true;
            };
            remaining = next;
        }
        false
    }

    // No schema estimate is needed for a short list with one large tool
    // result. For thousands of rows, the mandatory object fields can alone
    // exhaust the budget even when every body is empty.
    let (without_id, with_id) = if rows.len() >= 4_096 {
        minimum_wire_shells()
    } else {
        (0, 0)
    };
    // Both row representations have the same object fields; keep the
    // existing exact serializer for all sizes that this floor cannot prove.
    // A modern Unix millisecond stamp has at least 13 digits instead of
    // the single digit in the measured shell. Older or absent times need
    // no estimate; the exact fallback still counts them.
    let time_floor = |timestamp_ms| usize::from(timestamp_ms >= 1_000_000_000_000) * 12;
    match rows {
        DisplayRows::Full(rows) => crosses(rows, limit, |row| {
            let shell = if row.message_id.is_some() {
                with_id
            } else {
                without_id
            };
            shell
                .saturating_add(row.role.len())
                .saturating_add(time_floor(row.timestamp_ms.unwrap_or(0)))
        }),
        DisplayRows::Text(rows) => {
            // Compact rows always have an ID and their shortest role is user.
            crosses(rows, limit, |row| {
                with_id
                    .saturating_add("user".len())
                    .saturating_add(time_floor(row.timestamp_ms))
            })
        }
    }
}

fn minimum_wire_shells() -> (usize, usize) {
    static SHELLS: std::sync::OnceLock<(usize, usize)> = std::sync::OnceLock::new();
    *SHELLS.get_or_init(|| {
        // Smallest unconditional JSON fields: a one-digit timestamp, true,
        // empty required strings/array and null optional fields. A present
        // phase, image, tool, subagent or metrics field can only add bytes.
        let mut row = AppTranscriptMessage {
            message_id: None,
            timestamp_ms: Some(0),
            phase: None,
            role: String::new(),
            text: String::new(),
            images: Vec::new(),
            tool: None,
            subagent: None,
            streaming: true,
            turn_metrics: None,
        };
        let size =
            |row: &AppTranscriptMessage| crate::json_size::exact_encoded_len(row).unwrap_or(0);
        let without_id = size(&row);
        row.message_id = Some(crate::domain::MessageId::nil());
        (without_id, size(&row))
    })
}

#[cfg(test)]
#[test]
fn staging_size_proof_preserves_exact_budget_and_richer_fallback() {
    use crate::core::CompactTextRow;
    use proteus_contracts::{
        app_protocol::AppTranscriptTool,
        domain::MessageId,
        model_standard::{MessagePhase, MessageRole},
    };
    const HOT: usize = 8 * 1024 * 1024;
    let row = AppTranscriptMessage {
        message_id: None,
        timestamp_ms: Some(0),
        phase: None,
        role: String::new(),
        text: String::new(),
        images: Vec::new(),
        tool: None,
        subagent: None,
        streaming: true,
        turn_metrics: None,
    };
    let exact = |rows: &DisplayRows| {
        let size = match rows {
            DisplayRows::Full(rows) => crate::json_size::exact_encoded_len(rows),
            DisplayRows::Text(rows) => crate::json_size::exact_encoded_len(rows),
        };
        let bytes = size.unwrap();
        assert!(!exceeds_body_lower_bound(rows, bytes));
        assert_eq!(Staged::exceeds_budget(rows), bytes > HOT);
        bytes
    };
    let single_empty = crate::json_size::exact_encoded_len(&[&row]).unwrap();
    for size in [HOT - 1, HOT, HOT + 1] {
        let single = AppTranscriptMessage {
            text: "z".repeat(size - single_empty),
            ..row.clone()
        };
        assert_eq!(exact(&DisplayRows::Full(vec![single])), size);
    }

    // An under-budget raw body can still exceed the limit after escaping.
    // Unmeasured metadata is left to the same exact serializer.
    for use_metadata in [false, true] {
        let mut rich = row.clone();
        if use_metadata {
            rich.tool = Some(AppTranscriptTool {
                parent_call_id: None,
                terminal: None,
                call_id: "call".into(),
                name: "fixture".into(),
                args: serde_json::Value::Null,
                effective_args: None,
                status: "done".into(),
                result: Some("short".into()),
                metadata: serde_json::json!({"notes": "x".repeat(HOT)}),
            });
        } else {
            rich.text = "\n".repeat(HOT / 2);
        }
        let rows = DisplayRows::Full(vec![rich]);
        assert!(!exceeds_body_lower_bound(&rows, HOT));
        assert!(exact(&rows) > HOT);
    }

    for count in [4_095, 4_096, 50_000] {
        let full = DisplayRows::Full(
            (0..count)
                .map(|i| AppTranscriptMessage {
                    message_id: (i % 7 != 0).then(|| MessageId::from_u128(i as u128)),
                    timestamp_ms: (i % 2 == 0).then_some(-91),
                    phase: (i % 3 == 0).then_some(MessagePhase::Commentary),
                    role: ["user", "assistant", ""][(i % 3) as usize].into(),
                    text: "🦀\0\"".into(),
                    streaming: i % 4 == 0,
                    ..row.clone()
                })
                .collect(),
        );
        let mut compact = DisplayRows::Text(
            (0..count)
                .map(|i| CompactTextRow {
                    message_id: MessageId::nil(),
                    timestamp_ms: if i % 2 == 0 { -12 } else { 0 },
                    phase: (i % 3 == 0).then_some(MessagePhase::FinalAnswer),
                    role: if i % 3 == 0 {
                        MessageRole::User
                    } else {
                        MessageRole::Assistant
                    },
                    text: String::new().into(),
                })
                .collect(),
        );
        for rows in [&full, &compact] {
            exact(rows);
        }
        if count == 50_000
            && let DisplayRows::Text(ref mut rows) = compact
        {
            for row in rows {
                row.timestamp_ms = 1_700_413_321_431;
            }
            assert!(exceeds_body_lower_bound(&compact, HOT));
            assert!(exact(&compact) > HOT);
        }
    }
}

impl Staged {
    pub(super) fn exceeds_budget(rows: &DisplayRows) -> bool {
        const HOT: usize = 8 * 1024 * 1024;
        if exceeds_body_lower_bound(rows, HOT) {
            return true;
        }
        let small = match rows {
            DisplayRows::Full(rows) => crate::json_size::encoded_len(rows, HOT),
            DisplayRows::Text(rows) => crate::json_size::encoded_len(rows, HOT),
        };
        small.is_none()
    }

    pub(super) fn write(rows: &DisplayRows) -> Option<Self> {
        Self::write_shells(rows, &mut ResultPages::new())
    }

    pub(super) fn write_shells(rows: &DisplayRows, results: &mut ResultPages) -> Option<Self> {
        // Keep the pre-existing logical limit even when a second physical
        // copy of some bodies is unnecessary. Do not consume them on failure.
        let limit = results
            .values()
            .try_fold(MAX_STAGE_BYTES, |left, (_, extra)| left.checked_sub(*extra))?;
        #[cfg(target_os = "linux")]
        let file = if std::env::var_os("TMPDIR").is_none() {
            tempfile::tempfile_in("/var/tmp").or_else(|_| tempfile::tempfile())
        } else {
            tempfile::tempfile()
        };
        #[cfg(not(target_os = "linux"))]
        let file = tempfile::tempfile();
        let mut file = BufWriter::new(file.ok()?);
        let mut offsets = Vec::with_capacity(rows.len());
        let mut users = Vec::new();
        let mut tools = BTreeMap::new();
        let mut start = 0usize;
        let mut bytes = Vec::new();
        for (index, row) in rows.rows().enumerate() {
            let remaining = limit.checked_sub(start)?;
            let (len, checksum) = if large_text(&row) {
                write_large_row(&mut file, &row, remaining)?
            } else {
                // Keep the small-row path and its reusable buffer. The writer
                // never publishes a partial row or an incomplete archive.
                bytes.clear();
                serde_json::to_writer(&mut bytes, &row).ok()?;
                if bytes.len() > remaining {
                    return None;
                }
                file.write_all(&bytes).ok()?;
                (bytes.len(), digest(&SHA256, &bytes))
            };
            if let TranscriptRowRef::Full(row) = &row
                && let Some(tool) = &row.tool
                && cache::accepted(&tool.name, &tool.status)
            {
                tools.insert(tool.name.clone(), index);
            }
            if row.preview_input().0 {
                users.push(index);
            }
            offsets.push((RowLocation::within_stage_budget(start, len), checksum));
            start += len;
        }
        let file = file.into_inner().ok()?;
        #[cfg(not(unix))]
        let file = Mutex::new(file);
        Some(Self {
            file,
            offsets,
            users,
            tools,
            compact_text: matches!(rows, DisplayRows::Text(_)),
            results: std::mem::take(results),
        })
    }

    pub(in super::super) fn len(&self) -> usize {
        self.offsets.len()
    }

    /// CompactTextRow's wire is identical to its expanded DTO. The offset
    /// length comes from our own serializer, not from persisted cache metadata.
    /// Use it only after the corresponding checked row has been decoded.
    pub(in super::super) fn compact_row_bytes(&self, index: usize) -> Option<usize> {
        self.offsets
            .get(index)
            .filter(|_| self.compact_text)
            .map(|(location, _)| location.coordinates().1)
    }

    pub(in super::super) fn read(&self, index: usize) -> Option<AppTranscriptMessage> {
        self.read_with_scratch(index, &mut Vec::new())
    }

    fn read_with_scratch(
        &self,
        index: usize,
        scratch: &mut Vec<u8>,
    ) -> Option<AppTranscriptMessage> {
        let (location, expected) = self.offsets.get(index)?;
        let (start, bytes) = location.coordinates();
        // Reuse normal row storage, but do not carry a huge exceptional row
        // through the rest of a page or a background publication.
        let mut oversized = Vec::new();
        let data = if bytes <= 256 * 1024 {
            scratch
        } else {
            &mut oversized
        };
        if data.len() < bytes {
            data.resize(bytes, 0);
        }
        let data = &mut data[..bytes];
        self.read_at(start, data)?;
        self.decode_row(index, data, expected)
    }

    fn decode_row(
        &self,
        index: usize,
        data: &[u8],
        expected: &Digest,
    ) -> Option<AppTranscriptMessage> {
        if digest(&SHA256, data).as_ref() != expected.as_ref() {
            return None;
        }
        let mut row: AppTranscriptMessage = serde_json::from_slice(data).ok()?;
        if let Some((page, _)) = self.results.get(&index) {
            let tool = row.tool.as_mut()?;
            tool.result = Some(page.read(&tool.call_id).ok()?);
        }
        Some(row)
    }

    fn read_at(&self, start: usize, data: &mut [u8]) -> Option<()> {
        // Streaming publication and foreground pages share an immutable
        // handle. Positional reads leave other consumers' positions untouched.
        #[cfg(unix)]
        self.file.read_exact_at(data, start as u64).ok()?;
        #[cfg(not(unix))]
        {
            let mut file = self.file.lock().ok()?;
            file.seek(SeekFrom::Start(start as u64)).ok()?;
            file.read_exact(data).ok()?;
        }
        Some(())
    }

    fn read_window_bounds(&self, start: usize, end: usize) -> Option<(usize, Range<usize>)> {
        let (location, _) = self.offsets.get(start)?;
        let (offset, bytes) = location.coordinates();
        let mut stop = offset.checked_add(bytes)?;
        if bytes > READ_WINDOW_BYTES {
            return None;
        }
        let mut next = start + 1;
        for (location, _) in self.offsets.get(next..end.min(self.len()))? {
            let (row_offset, bytes) = location.coordinates();
            let row_end = row_offset.checked_add(bytes)?;
            if row_offset != stop || row_end - offset > READ_WINDOW_BYTES {
                break;
            }
            stop = row_end;
            next += 1;
        }
        (next > start + 1).then_some((next, offset..stop))
    }

    pub(in super::super) fn iter_range(
        &self,
        range: Range<usize>,
    ) -> impl Iterator<Item = Option<AppTranscriptMessage>> + '_ {
        let end = range.end;
        let mut scratch = Vec::new();
        let mut rows_in_window = 0..0;
        let mut buffered_from = 0;
        let mut next_window = 0;
        range.map(move |index| {
            if !rows_in_window.contains(&index) {
                rows_in_window = 0..0;
                if index >= next_window
                    && let Some((next, bytes)) = self.read_window_bounds(index, end)
                {
                    // A failed bulk read could end after a valid early row.
                    // Fall back to individual reads for this window instead
                    // of shifting the error or retrying the same read repeatedly.
                    next_window = next;
                    if scratch.capacity() < bytes.len() {
                        let capacity = scratch
                            .capacity()
                            .saturating_mul(2)
                            .clamp(bytes.len(), READ_WINDOW_BYTES);
                        scratch.reserve_exact(capacity - scratch.len());
                    }
                    scratch.resize(bytes.len(), 0);
                    if self.read_at(bytes.start, &mut scratch).is_some() {
                        buffered_from = bytes.start;
                        rows_in_window = index..next;
                    }
                }
            }
            if rows_in_window.contains(&index) {
                let (location, expected) = self.offsets.get(index)?;
                let (offset, bytes) = location.coordinates();
                let start = offset - buffered_from;
                self.decode_row(index, scratch.get(start..start + bytes)?, expected)
            } else {
                self.read_with_scratch(index, &mut scratch)
            }
        })
    }

    pub(in super::super) fn range(&self, range: Range<usize>) -> Option<Vec<AppTranscriptMessage>> {
        self.iter_range(range).collect()
    }

    /// Visit every checked row, while keeping one bounded read scratch.
    pub(in super::super) fn visit(
        &self,
        mut consume: impl FnMut(&AppTranscriptMessage),
    ) -> Option<()> {
        for row in self.iter_range(0..self.len()) {
            consume(&row?);
        }
        Some(())
    }

    pub(in super::super) fn page(
        &self,
        window: TranscriptWindow,
        revision: &str,
    ) -> CachedTranscriptPage {
        let mut range = window.range(self.len())?;
        if window.has_byte_limit() {
            let mut budget = 4 * 1024 * 1024usize;
            for index in range.clone().rev() {
                let extra = self.results.get(&index).map_or(0, |(_, bytes)| *bytes);
                let Some(left) =
                    budget.checked_sub(self.offsets[index].0.coordinates().1.saturating_add(extra))
                else {
                    range.start = (index + 1).min(range.end - 1);
                    break;
                };
                budget = left;
            }
        }
        Ok(AppTranscriptPage {
            revision: revision.to_owned(),
            total: self.len(),
            start: range.start,
            messages: self
                .range(range)
                .ok_or("cannot read staged transcript page")?,
            base: None,
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom};

    fn sample_row(text: String) -> AppTranscriptMessage {
        AppTranscriptMessage {
            message_id: None,
            timestamp_ms: None,
            phase: None,
            role: "user".into(),
            text,
            images: vec![],
            tool: None,
            subagent: None,
            streaming: false,
            turn_metrics: None,
        }
    }

    #[test]
    fn staged_windows_bound_adjacent_reads_without_changing_page_bytes() {
        let rows = (0..257)
            .map(|n| {
                let text = if n == 78 || n == 207 {
                    "oversized text with escapes 🦀\n".repeat(4096)
                } else {
                    format!("row {n}\t{}", "short text é ".repeat(43))
                };
                sample_row(text)
            })
            .collect::<Vec<_>>();
        let archive = Staged::write(&DisplayRows::Full(rows.clone())).unwrap();
        assert!(archive.offsets[78].0.coordinates().1 > READ_WINDOW_BYTES);
        assert!(archive.read_window_bounds(0, 78).unwrap().1.len() <= READ_WINDOW_BYTES);
        assert!(archive.read_window_bounds(78, 100).is_none());

        for range in [0..0, 55..119, 77..80, 187..257, 0..257] {
            let read = archive.range(range.clone()).unwrap();
            assert_eq!(
                serde_json::to_vec(&read).unwrap(),
                serde_json::to_vec(&rows[range]).unwrap()
            );
        }
        let page = archive
            .page(
                TranscriptWindow::new(Some(120), 50).unwrap().bounded(),
                "verified",
            )
            .unwrap();
        assert_eq!(
            serde_json::to_vec(&page.messages).unwrap(),
            serde_json::to_vec(&rows[70..120]).unwrap()
        );
        assert_eq!((page.start, page.total), (70, rows.len()));
    }

    #[test]
    fn failed_batch_reads_and_a_bad_middle_digest_preserve_individual_results() {
        let rows = (0..5).map(|n| sample_row(format!("row {n}"))).collect();
        let archive = Staged::write(&DisplayRows::Full(rows)).unwrap();
        let bad_start = archive.offsets[1].0.coordinates().0 as u64;
        assert_eq!(archive.file.write_at(b"[", bad_start).unwrap(), 1);
        let expected = vec![
            Some("row 0".into()),
            None,
            Some("row 2".into()),
            Some("row 3".into()),
            Some("row 4".into()),
        ];
        let collect = || {
            archive
                .iter_range(0..5)
                .map(|row| row.map(|row| row.text))
                .collect::<Vec<_>>()
        };
        assert_eq!(collect(), expected);

        // read_exact_at on the full window must fail. The good rows before
        // the truncation still succeed just as on a direct row read.
        archive
            .file
            .set_len(archive.offsets[4].0.coordinates().0 as u64 + 1)
            .unwrap();
        let mut expected = expected;
        expected[4] = None;
        assert_eq!(collect(), expected);
        assert!(archive.range(0..5).is_none());
    }

    #[test]
    fn staged_ranges_leave_the_shared_file_cursor_untouched() {
        let mut file = tempfile::tempfile().unwrap();
        let mut cursor = file.try_clone().unwrap();
        let rows = ["first row", "middle row", "last row"];
        let offsets = rows
            .iter()
            .map(|text| {
                let row = sample_row((*text).into());
                let bytes = serde_json::to_vec(&row).unwrap();
                let start = file.stream_position().unwrap() as usize;
                file.write_all(&bytes).unwrap();
                (
                    RowLocation::within_stage_budget(start, bytes.len()),
                    digest(&SHA256, &bytes),
                )
            })
            .collect();
        cursor.seek(SeekFrom::Start(7)).unwrap();
        let archive = Staged {
            results: ResultPages::new(),
            file,
            offsets,
            users: Vec::new(),
            tools: BTreeMap::new(),
            compact_text: false,
        };
        std::thread::scope(|scope| {
            let tail = scope.spawn(|| archive.range(1..3).unwrap());
            assert_eq!(archive.read(0).unwrap().text, rows[0]);
            let tail = tail.join().unwrap();
            assert_eq!(tail[0].text, rows[1]);
            assert_eq!(tail[1].text, rows[2]);
        });
        assert_eq!(cursor.stream_position().unwrap(), 7);
    }

    #[test]
    fn staged_compact_text_has_the_same_size_after_checked_decode() {
        use super::super::super::text_rows::CompactTextRow;
        use proteus_contracts::{
            domain::MessageId,
            model_standard::{MessagePhase, MessageRole},
        };

        let rows = DisplayRows::Text(vec![
            CompactTextRow {
                message_id: MessageId::nil(),
                timestamp_ms: i64::MIN,
                phase: None,
                role: MessageRole::User,
                text: "short".to_owned().into(),
            },
            CompactTextRow {
                message_id: MessageId::nil(),
                timestamp_ms: i64::MAX,
                phase: Some(MessagePhase::FinalAnswer),
                role: MessageRole::Assistant,
                text: "ключ\n\t\0\"🦀".repeat(60_000).into(),
            },
            CompactTextRow {
                message_id: MessageId::nil(),
                timestamp_ms: 0,
                phase: Some(MessagePhase::Commentary),
                role: MessageRole::Developer,
                text: String::new().into(),
            },
        ]);
        let stage = Staged::write(&rows).unwrap();
        let full = Staged::write(&DisplayRows::Full(rows.into_full())).unwrap();
        for index in 0..stage.len() {
            let row = stage.read(index).unwrap();
            let size = serde_json::to_vec(&row).unwrap().len();
            assert_eq!(stage.compact_row_bytes(index), Some(size));
            assert_eq!(full.compact_row_bytes(index), None);
        }
        assert_eq!(stage.compact_row_bytes(stage.len()), None);

        // A certified length is not a substitute for reading and checking the row.
        let start = stage.offsets[1].0.coordinates().0 as u64;
        stage.file.write_all_at(b"[", start).unwrap();
        assert!(stage.read(1).is_none());
    }
}
