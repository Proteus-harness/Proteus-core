//! Rewindable, snapshot-local render input. No replay-only payloads cross this
//! buffer. Failure to stage the records leaves the original streaming reader.
use super::super::view::PrefixIdentities;
use super::{JournalKind, JournalRecord};
use crate::{
    core::{HistoryMutated, HistoryMutationKind, JournalEntry, ModelResponseOutcome},
    domain::{PartId, ThreadId, TurnId},
    model_standard::ContentPart,
};
use anyhow::Result;
use std::{
    collections::HashMap,
    fs::File,
    io::{self, BufRead, BufReader, BufWriter, Read, Seek, Write},
};

mod text_append;
use text_append::{MAX_ROWS, MIN_ROWS};
pub(crate) use text_append::{StagedTextAppend, StagedTextRow};

pub(crate) enum StagedRenderRecord {
    Journal(JournalRecord),
    Text(StagedTextAppend),
}

const MAX_STAGING_BYTES: u64 = 512 * 1024 * 1024;
const MAX_EARLY_RELEASE_TAIL_BYTES: usize = 8 * 1024;
const MAX_RETAINED_FINAL_SCAN_BYTES: usize = 4 * 1024 * 1024;
// Bound speculative reserves and prefix witnesses to typical large stages.
// Higher outliers retain incremental growth and the existing staging limit.
const MAX_LARGE_STAGE_HINT_BYTES: u64 = 64 * 1024 * 1024;
const PREFIX_WITNESS_CHUNK_BYTES: usize = 8 * 1024;

fn large_line_reserve(written: u64) -> usize {
    if written > MAX_RETAINED_FINAL_SCAN_BYTES as u64 && written <= MAX_LARGE_STAGE_HINT_BYTES {
        written as usize
    } else {
        0
    }
}
fn single_record_reserve(count: usize, written: u64) -> usize {
    if count == 1 {
        large_line_reserve(written)
    } else {
        0
    }
}
// Outliers use the ordinary renderer. The optional staging metadata must not
// grow in proportion to an arbitrarily long journal.
const MAX_STAGED_ROOTS: usize = 4096;
const MAX_CAUSAL_PROSE_PARTS: usize = 8;
const MIN_TOOL_RESULT_WITNESS_BYTES: usize = 64 * 1024;
const MAX_TOOL_RESULT_WITNESSES: usize = 256;

type RootBindings = HashMap<TurnId, ThreadId>;

struct CausalStage {
    roots: RootBindings,
    pending_text: Option<PartId>,
    saw_response: bool,
    plain_history: bool,
    prose_history: bool,
    text_append_rows: Option<usize>,
}

impl CausalStage {
    fn new() -> Self {
        Self {
            roots: RootBindings::new(),
            pending_text: None,
            saw_response: false,
            plain_history: true,
            prose_history: true,
            text_append_rows: Some(0),
        }
    }

    fn note<const CHECK_COMPACT: bool>(&mut self, record: &JournalRecord) -> Option<bool> {
        // A size hint for the startup renderer. Only count consecutive simple
        // appends. The typed reader verifies the shape again on the actual bytes.
        if let Some(rows) = self.text_append_rows {
            self.text_append_rows = match &record.entry {
                JournalEntry::HistoryMutated(mutation)
                    if mutation.mutation == HistoryMutationKind::Append
                        && mutation.compaction.is_none()
                        && mutation.tool_results.is_empty() =>
                {
                    rows.checked_add(mutation.messages.len())
                        .filter(|&n| n <= MAX_ROWS)
                }
                _ => None,
            };
        }
        match &record.entry {
            JournalEntry::HistoryMutated(mutation) => {
                if mutation.mutation == HistoryMutationKind::Replace
                    && mutation.compaction.is_none()
                {
                    return None;
                }
                let mut compact = CHECK_COMPACT && staged_text_shape(mutation);
                // Check candidate metadata during the causal walk already required.
                // The stock plain-history bit establishes that every part is text.
                for message in &mutation.messages {
                    if message.parts.len() != 1 {
                        self.text_append_rows = None;
                    }
                    if compact {
                        compact = message.parts.len() == 1
                            && message.metadata.is_null()
                            && message.name.is_none()
                            && message.tool_call_id.is_none();
                    }
                    for part in &message.parts {
                        if matches!(part.payload, ContentPart::HostedToolActivity { .. }) {
                            return None;
                        }
                        let text = matches!(part.payload, ContentPart::Text { .. });
                        self.plain_history &= text;
                        self.prose_history &= text || reasoning(&part.payload);
                        compact &= text;
                        if Some(part.part_id) == self.pending_text {
                            self.pending_text = None;
                        }
                    }
                }
                (!self.saw_response || self.prose_history).then_some(compact && self.plain_history)
            }
            JournalEntry::ModelMessageRecorded(item) => {
                // Completed prose items only contribute an earlier timestamp.
                // They never certify visibility of a terminal model response.
                (item.message.parts.len() <= MAX_CAUSAL_PROSE_PARTS
                    && item.message.parts.iter().all(|part| {
                        matches!(part.payload, ContentPart::Text { .. }) || reasoning(&part.payload)
                    }))
                .then_some(false)
            }
            JournalEntry::ModelResponseRecorded(record) => {
                if !self.prose_history || self.pending_text.is_some() {
                    return None;
                }
                let ModelResponseOutcome::Response { response } = &record.outcome else {
                    return None;
                };
                if !response.tool_calls.is_empty()
                    || response.messages.len() > MAX_CAUSAL_PROSE_PARTS
                {
                    return None;
                }
                // One later committed text ID proves the ordinary response
                // visibility rule. Reasoning can accompany it: like text it
                // needs no future tool timestamp or supersession lookup.
                let mut witness = None;
                for (index, part) in response
                    .messages
                    .iter()
                    .flat_map(|message| &message.parts)
                    .enumerate()
                {
                    if index == MAX_CAUSAL_PROSE_PARTS {
                        return None;
                    }
                    if matches!(part.payload, ContentPart::Text { .. }) {
                        witness.get_or_insert(part.part_id);
                    } else if !reasoning(&part.payload) {
                        return None;
                    }
                }
                self.pending_text = Some(witness?);
                self.saw_response = true;
                Some(false)
            }
            JournalEntry::TurnOpened(_) => {
                if let (Some(turn), Some(thread)) = (record.turn_id, record.thread_id) {
                    if self.roots.len() == MAX_STAGED_ROOTS && !self.roots.contains_key(&turn) {
                        return None;
                    }
                    // Match full discovery, which uses the final binding in journal order.
                    self.roots.insert(turn, thread);
                }
                Some(false)
            }
            JournalEntry::TurnSettled(_) => Some(false),
            _ => None,
        }
    }

    fn finish(self) -> Option<RootBindings> {
        self.pending_text.is_none().then_some(self.roots)
    }
}

fn reasoning(payload: &ContentPart) -> bool {
    matches!(
        payload,
        ContentPart::Reasoning { .. } | ContentPart::ReasoningSummary { .. }
    )
}

pub(crate) fn is_display_kind(kind: JournalKind) -> bool {
    kind.is_display_record()
}

pub(in crate::core::session_store::remote) struct DisplayRecordWriter {
    writer: Option<BufWriter<File>>,
    remaining: u64,
    last_line_bytes: u64,
    count: usize,
    causal_stage: Option<CausalStage>,
    compact_text_records: u64,
    saw_large_line: bool,
}

// One content-free event for the failed stage; subsequent records use the ordinary reader.
fn stage_failure(phase: &'static str, error: &io::Error, complete_records: usize) {
    #[cfg(feature = "memory-diagnostics")]
    {
        let os_error = error
            .raw_os_error()
            .and_then(|code| usize::try_from(code).ok())
            .unwrap_or(0);
        crate::memory_diagnostics::point(
            phase,
            &[
                ("complete_records", complete_records),
                ("os_error", os_error),
            ],
        );
    }
    #[cfg(not(feature = "memory-diagnostics"))]
    let _ = (phase, error, complete_records);
}

impl DisplayRecordWriter {
    pub(in crate::core::session_store::remote) fn new() -> Option<Self> {
        let file = tempfile::tempfile()
            .inspect_err(|error| stage_failure("display.stage.create_failed", error, 0))
            .ok()?;
        Some(Self {
            writer: Some(BufWriter::new(file)),
            remaining: MAX_STAGING_BYTES,
            count: 0,
            causal_stage: None,
            compact_text_records: 0,
            saw_large_line: false,
            last_line_bytes: 0,
        })
    }

    pub(in crate::core::session_store::remote) fn new_for_replay() -> Option<Self> {
        let mut stage = Self::new()?;
        stage.causal_stage = Some(CausalStage::new());
        Some(stage)
    }

    pub(in crate::core::session_store::remote) fn discard(&mut self) {
        if let Some(writer) = self.writer.take() {
            // Unlike dropping BufWriter, into_parts does not flush discarded bytes.
            let _ = writer.into_parts();
        }
        self.causal_stage = None;
    }

    pub(super) fn written_bytes(&self) -> u64 {
        MAX_STAGING_BYTES - self.remaining
    }

    pub(in crate::core::session_store::remote) fn push(&mut self, record: &JournalRecord) {
        if self.writer.is_none() {
            return;
        }
        let before = self.remaining;
        let result = serde_json::to_writer(&mut *self, record)
            .map_err(io::Error::from)
            .and_then(|()| self.write_all(b"\n"));
        if let Err(error) = result {
            stage_failure("display.stage.write_failed", &error, self.count);
            self.writer = None;
            self.causal_stage = None;
        } else {
            self.count += 1;
            self.last_line_bytes = before - self.remaining;
            self.saw_large_line |= self.last_line_bytes > MAX_RETAINED_FINAL_SCAN_BYTES as u64;
            if let Some(stage) = &mut self.causal_stage {
                // Remember eligible physical slots during the causal walk,
                // never by probing unsupported lines during replay. This
                // fixed mask does not grow with the journal.
                let hint = if self.count <= u64::BITS as usize
                    && stage.text_append_rows.is_some()
                    && stage.plain_history
                    && MAX_STAGING_BYTES - self.remaining <= MAX_LARGE_STAGE_HINT_BYTES
                {
                    stage.note::<true>(record)
                } else {
                    stage.note::<false>(record)
                };
                if hint == Some(true) {
                    self.compact_text_records |= 1 << (self.count - 1);
                }
                if hint.is_none() {
                    self.causal_stage = None;
                }
            }
        }
    }

    pub(in crate::core::session_store::remote) fn finish(self) -> Option<DisplayRecords> {
        let written = MAX_STAGING_BYTES - self.remaining;
        let text_append_rows = self
            .causal_stage
            .as_ref()
            .filter(|stage| self.count > 1 && stage.plain_history)
            .and_then(|stage| stage.text_append_rows)
            .filter(|&n| n >= MIN_ROWS);
        let causal_roots = self.causal_stage.and_then(CausalStage::finish);
        Some(DisplayRecords {
            file: self
                .writer?
                .into_inner()
                .inspect_err(|error| {
                    stage_failure("display.stage.flush_failed", error.error(), self.count)
                })
                .ok()?,
            count: self.count,
            text_append_rows,
            multi_prefix_bytes: if self.count > 1
                && causal_roots.is_some()
                && self.saw_large_line
                && written <= MAX_LARGE_STAGE_HINT_BYTES
            {
                written as usize
            } else {
                0
            },
            // The bounded writer counts actual accepted bytes, including LF.
            // A failed write or flush does not produce a stage.
            single_record_reserve: single_record_reserve(self.count, written),
            final_multi_line_reserve: if self.count > 1 {
                large_line_reserve(self.last_line_bytes)
            } else {
                0
            },
            causal_roots,
            prefix_witness: None,
            tool_result_witnesses: Vec::new(),
            compact_text_bytes: if self.count == 1 && self.compact_text_records == 1 {
                written as usize
            } else {
                0
            },
            compact_text_records: self.compact_text_records,
        })
    }
}

impl Write for DisplayRecordWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.remaining {
            return Err(io::Error::other("transcript staging exceeds byte budget"));
        }
        let written = self.writer.as_mut().expect("active stage").write(bytes)?;
        self.remaining -= written as u64;
        Ok(written)
    }

    #[inline]
    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        // The serializer usually emits small fragments. A fragment already
        // fitting in the buffer cannot flush or make a partial disk write.
        if let Some(remaining) = self.remaining.checked_sub(bytes.len() as u64)
            && let Some(writer) = &mut self.writer
            && bytes.len() < writer.capacity() - writer.buffer().len()
        {
            writer.write_all(bytes)?;
            self.remaining = remaining;
            return Ok(());
        }
        write_stage_with_progress(self, bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.as_mut().expect("active stage").flush()
    }
}

#[cold]
#[inline(never)]
fn write_stage_with_progress(stage: &mut DisplayRecordWriter, bytes: &[u8]) -> io::Result<()> {
    // A flush or partial write must retain the original per-write accounting,
    // including however far it got before an error. Use the standard loop.
    struct Progress<'a>(&'a mut DisplayRecordWriter);
    impl Write for Progress<'_> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.0.flush()
        }
    }
    Progress(stage).write_all(bytes)
}

pub(crate) struct DisplayRecords {
    file: File,
    count: usize,
    pub(super) text_append_rows: Option<usize>,
    multi_prefix_bytes: usize,
    single_record_reserve: usize,
    final_multi_line_reserve: usize,
    causal_roots: Option<RootBindings>,
    prefix_witness: Option<PrefixWitness>,
    tool_result_witnesses: Vec<ToolResultWitness>,
    compact_text_bytes: usize,
    compact_text_records: u64,
}

// Private to this staged file, and consumed by its next prefix scan.
// A successfully rendered record isn't a certificate for a later read.
struct PrefixWitness {
    sha256: ring::digest::Digest,
    prefix: PrefixIdentities,
}

// Trusted only for the next selection pass on this staged file. Matching
// complete bytes have already passed the ordinary strict JournalRecord decoder.
struct ToolResultWitness {
    index: usize,
    bytes: usize,
    sha256: ring::digest::Digest,
}

impl DisplayRecords {
    #[cfg(test)]
    pub(crate) fn stage_for_test(records: &[JournalRecord]) -> (Self, Option<RootBindings>) {
        let mut stage = DisplayRecordWriter::new_for_replay().unwrap();
        for record in records {
            stage.push(record);
        }
        let mut staged = stage.finish().unwrap();
        let roots = staged.take_causal_roots();
        (staged, roots)
    }

    pub(super) fn text_append_counts(&self) -> Option<(usize, usize)> {
        Some((self.text_append_rows?, self.count))
    }

    pub(super) fn is_single_record(&self) -> bool {
        self.count == 1
    }

    pub(super) fn take_causal_roots(&mut self) -> Option<RootBindings> {
        self.causal_roots.take()
    }

    pub(crate) fn scan(
        &mut self,
        mut consume: impl FnMut(JournalRecord) -> Result<()>,
    ) -> Result<()> {
        self.scan_lines(|line, release, _| {
            let record = serde_json::from_slice(line)?;
            release_scan_line(line, release);
            consume(record)
        })
    }

    pub(super) fn scan_witnessing_large_tool_results(
        &mut self,
        mut consume: impl FnMut(JournalRecord) -> Result<()>,
    ) -> Result<()> {
        self.tool_result_witnesses.clear();
        let mut witnesses = Vec::new();
        self.scan_lines(|line, release, index| {
            let record: JournalRecord = serde_json::from_slice(line)?;
            if line.len() >= MIN_TOOL_RESULT_WITNESS_BYTES
                && witnesses.len() < MAX_TOOL_RESULT_WITNESSES
                && matches!(
                    record.entry,
                    JournalEntry::ToolResultRecorded(_) | JournalEntry::ToolEffectRecorded(_)
                )
            {
                witnesses.push(ToolResultWitness {
                    index,
                    bytes: line.len(),
                    sha256: ring::digest::digest(&ring::digest::SHA256, line),
                });
            }
            release_scan_line(line, release);
            consume(record)
        })?;
        self.tool_result_witnesses = witnesses;
        Ok(())
    }

    pub(super) fn scan_skipping_witnessed_tool_results(
        &mut self,
        mut consume: impl FnMut(JournalRecord) -> Result<()>,
    ) -> Result<()> {
        let mut witnesses = std::mem::take(&mut self.tool_result_witnesses)
            .into_iter()
            .peekable();
        if witnesses.peek().is_none() {
            return self.scan(consume);
        }
        self.scan_lines(|line, release, index| {
            if witnesses
                .peek()
                .is_some_and(|witness| witness.index == index)
            {
                let witness = witnesses.next().expect("witness present at this index");
                if line.len() == witness.bytes
                    && ring::digest::digest(&ring::digest::SHA256, line).as_ref()
                        == witness.sha256.as_ref()
                {
                    release_scan_line(line, release);
                    return Ok(());
                }
            }
            let record = serde_json::from_slice(line)?;
            release_scan_line(line, release);
            consume(record)
        })
    }

    pub(super) fn scan_capturing_prefix(
        &mut self,
        text_appends: bool,
        mut consume: impl FnMut(StagedRenderRecord) -> Result<()>,
    ) -> Result<()> {
        self.prefix_witness = None;
        let compact = if text_appends && self.text_append_rows.is_some() {
            self.compact_text_records
        } else {
            0
        };
        if self.multi_prefix_bytes != 0 {
            let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
            let mut prefix = PrefixIdentities::default();
            self.scan_lines(|line, release, index| {
                let decoded = decode_staged_render_record(line, compact, index)?;
                digest.update(line);
                release_scan_line(line, release);
                // Capture the typed identities before the renderer moves or
                // filters payloads. Presentation is not an identity index.
                match &decoded {
                    StagedRenderRecord::Journal(record) => {
                        prefix.visit(record, false);
                    }
                    StagedRenderRecord::Text(append) => {
                        prefix.visit_staged_text(append.turn_id, append.identities());
                    }
                }
                consume(decoded)
            })?;
            self.prefix_witness = Some(PrefixWitness {
                sha256: digest.finish(),
                prefix,
            });
            return Ok(());
        }
        if compact != 0 {
            // Smaller frames don't publish a prefix witness. Only change
            // rendering, leaving the independent prefix reread intact.
            return self.scan_lines(|line, release, index| {
                let decoded = decode_staged_render_record(line, compact, index)?;
                release_scan_line(line, release);
                consume(decoded)
            });
        }
        let expected_bytes = self.single_record_reserve;
        let compact_text_bytes = self.compact_text_bytes;
        if self.count != 1 || (expected_bytes == 0 && compact_text_bytes == 0) {
            return self.scan(|record| consume(StagedRenderRecord::Journal(record)));
        }

        let mut witness = None;
        self.scan_lines(|line, release, index| {
            if compact_text_bytes != 0
                && index == 0
                && line.len() == compact_text_bytes
                && let Some(append) = StagedTextAppend::decode(line)
            {
                if expected_bytes == 0 {
                    // Change only the renderer's owner below the large-line
                    // threshold. Its independent prefix scan stays unchanged.
                    release_scan_line(line, release);
                    return consume(StagedRenderRecord::Text(append));
                }
                let sha256 = ring::digest::digest(&ring::digest::SHA256, line);
                release_scan_line(line, release);
                let prefix =
                    PrefixIdentities::from_staged_text(append.turn_id, append.identities());
                consume(StagedRenderRecord::Text(append))?;
                witness = Some(PrefixWitness { sha256, prefix });
                return Ok(());
            }
            // The original complete slice is still intact. Propagate only the
            // original decoder's result/error on any miss.
            let record: JournalRecord = serde_json::from_slice(line)?;
            let sha256 = (index == 0 && line.len() == expected_bytes && prefix_candidate(&record))
                .then(|| ring::digest::digest(&ring::digest::SHA256, line));
            release_scan_line(line, release);
            if let Some(sha256) = sha256 {
                let mut prefix = PrefixIdentities::default();
                prefix.visit(&record, false);
                witness = Some(PrefixWitness { sha256, prefix });
            }
            consume(StagedRenderRecord::Journal(record))
        })?;
        // Only commit after the renderer and physical EOF/count checks succeed.
        self.prefix_witness = witness;
        Ok(())
    }

    pub(super) fn scan_prefix(&mut self) -> Result<PrefixIdentities> {
        let Some(witness) = self.prefix_witness.take() else {
            return self.scan_owned_prefix();
        };
        let single = self.is_single_record();
        let expected_bytes = if single {
            self.single_record_reserve
        } else {
            self.multi_prefix_bytes
        };
        if expected_bytes != 0
            && self
                .file
                .rewind()
                .and_then(|()| {
                    matches_prefix_bytes(&mut self.file, expected_bytes, &witness.sha256, single)
                })
                .unwrap_or(false)
        {
            return Ok(witness.prefix);
        }
        if !single {
            // Do not retain a rejected witness while re-materializing records.
            drop(witness);
            return self.scan_owned_prefix();
        }
        // A declined probe is not an error or a new read authority. Rewind
        // through the original scan with the witness and its decode order.
        let mut prefix = PrefixIdentities::default();
        let mut first = Some(witness);
        self.scan_lines(|line, release, _| {
            if let Some(witness) = first.take()
                && line.len() == expected_bytes
                && ring::digest::digest(&ring::digest::SHA256, line).as_ref()
                    == witness.sha256.as_ref()
            {
                release_scan_line(line, release);
                prefix = witness.prefix;
                return Ok(());
            }
            // A different complete line still follows exactly the original
            // typed decode. Never turn a serde error into an EOF/count error.
            let record = serde_json::from_slice(line)?;
            release_scan_line(line, release);
            prefix.visit_owned_prefix(record);
            Ok(())
        })?;
        Ok(prefix)
    }

    fn scan_owned_prefix(&mut self) -> Result<PrefixIdentities> {
        let mut prefix = PrefixIdentities::default();
        self.scan(|record| {
            prefix.visit_owned_prefix(record);
            Ok(())
        })?;
        Ok(prefix)
    }

    fn scan_lines(
        &mut self,
        mut consume: impl FnMut(&mut Vec<u8>, bool, usize) -> Result<()>,
    ) -> Result<()> {
        self.file.rewind()?;
        let mut reader = BufReader::new(&mut self.file);
        let mut count = 0usize;
        // Eligible multi-record stages already know their exact accepted byte count.
        // This is a scratch-lifetime hint only, never a read limit or EOF witness.
        let mut stage_remaining = (self.multi_prefix_bytes != 0).then_some(self.multi_prefix_bytes);
        let mut line = Vec::new();
        if self.single_record_reserve != 0 {
            // A hint only: reserve failure keeps the ordinary incremental path.
            let _ = line.try_reserve_exact(self.single_record_reserve);
        }
        while reader.read_until(b'\n', &mut line)? > 0 {
            anyhow::ensure!(
                line.ends_with(b"\n"),
                "incomplete transcript staging record"
            );
            stage_remaining =
                stage_remaining.and_then(|remaining| remaining.checked_sub(line.len()));
            let release = count.checked_add(1) == Some(self.count)
                || stage_remaining.is_some_and(|tail| tail <= MAX_EARLY_RELEASE_TAIL_BYTES);
            consume(&mut line, release, count)?;
            count += 1;
            line.clear();
            // A large last Replace commonly follows much smaller Appends. Wait
            // until their consumers finish. This hint is never a read limit.
            if self.final_multi_line_reserve != 0
                && count == self.count - 1
                && !reader.buffer().is_empty()
            {
                let _ = line.try_reserve_exact(self.final_multi_line_reserve);
            }
        }
        anyhow::ensure!(
            count == self.count,
            "transcript staging record count changed"
        );
        Ok(())
    }
}

fn decode_staged_render_record(
    line: &[u8],
    compact: u64,
    index: usize,
) -> Result<StagedRenderRecord> {
    if index < u64::BITS as usize
        && (compact >> index) & 1 != 0
        && let Some(append) = StagedTextAppend::decode(line)
    {
        return Ok(StagedRenderRecord::Text(append));
    }
    // The complete original line is still available on a miss.
    Ok(StagedRenderRecord::Journal(serde_json::from_slice(line)?))
}

fn matches_prefix_bytes(
    input: &mut impl Read,
    mut remaining: usize,
    expected_digest: &ring::digest::Digest,
    single_line: bool,
) -> io::Result<bool> {
    let mut scratch = [0; PREFIX_WITNESS_CHUNK_BYTES];
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    loop {
        let len = remaining.min(scratch.len());
        let chunk = &mut scratch[..len];
        input.read_exact(chunk)?;
        remaining -= len;
        let body = if remaining == 0 {
            let Some(body) = chunk.strip_suffix(b"\n") else {
                return Ok(false);
            };
            body
        } else {
            &*chunk
        };
        if single_line && body.contains(&b'\n') {
            return Ok(false);
        }
        digest.update(chunk);
        if remaining == 0 {
            break;
        }
    }
    if digest.finish().as_ref() != expected_digest.as_ref() {
        return Ok(false);
    }
    // A matching digest isn't enough: there must be physical EOF.
    loop {
        match input.read(&mut scratch[..1]) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => return result.map(|read| read == 0),
        }
    }
}

fn release_scan_line(line: &mut Vec<u8>, release: bool) {
    // Reuse consecutive large records, but don't pin a large outlier through
    // the remaining short records. This only runs after decoding the line.
    // The scan still checks physical EOF and the same record count.
    let capacity = line.capacity();
    if capacity > MAX_RETAINED_FINAL_SCAN_BYTES && (release || line.len() < capacity / 4) {
        *line = Vec::new();
    }
}

fn staged_text_shape(h: &HistoryMutated) -> bool {
    h.mutation == HistoryMutationKind::Append
        && h.compaction.is_none()
        && h.tool_results.is_empty()
        && (MIN_ROWS..=MAX_ROWS).contains(&h.messages.len())
}

fn prefix_candidate(record: &JournalRecord) -> bool {
    matches!(
        &record.entry,
        JournalEntry::HistoryMutated(h)
            if staged_text_shape(h) && h.messages.iter().all(|message|
                matches!(message.parts.as_slice(),
                    [part] if matches!(part.payload, ContentPart::Text { .. })
                )
            )
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        core::JOURNAL_SCHEMA_VERSION,
        domain::{new_record_id, new_session_id},
        model_standard::{CanonicalMessage, MessageRole},
    };

    #[test]
    fn reasoning_replay_requires_a_later_text_witness_and_never_uses_compact_rows() {
        use crate::{
            core::{ModelMessageRecorded, ModelResponseRecorded},
            domain::new_exchange_id,
            model_standard::{
                CanonicalModelResponse, CanonicalPart, FinishReason, PartProvenance, PartScope,
            },
        };

        let mut assistant = CanonicalMessage::text(MessageRole::Assistant, "answer");
        let mut parts: Vec<CanonicalPart> = assistant.parts.into();
        let reasoning = CanonicalPart::new(
            PartProvenance::Model,
            PartScope::Conversation,
            ContentPart::ReasoningSummary {
                text: "outline".into(),
            },
        );
        parts.insert(0, reasoning.clone());
        assistant.parts = parts.into();

        let response = JournalRecord {
            schema_version: JOURNAL_SCHEMA_VERSION,
            record_id: new_record_id(),
            session_seq: 1,
            timestamp_ms: 12,
            session_id: new_session_id(),
            execution_id: None,
            thread_id: None,
            turn_id: None,
            entry: JournalEntry::ModelResponseRecorded(ModelResponseRecorded {
                exchange_id: new_exchange_id(),
                outcome: ModelResponseOutcome::Response {
                    response: CanonicalModelResponse::new(
                        assistant.clone(),
                        vec![],
                        FinishReason::Stop,
                    ),
                },
            }),
        };

        let JournalEntry::ModelResponseRecorded(model) = &response.entry else {
            unreachable!();
        };
        let completed = JournalRecord {
            record_id: new_record_id(),
            session_seq: 1,
            timestamp_ms: 10,
            entry: JournalEntry::ModelMessageRecorded(ModelMessageRecorded {
                exchange_id: model.exchange_id,
                message: assistant.clone(),
            }),
            ..response.clone()
        };
        let mut response = response;
        response.session_seq = 2;
        for witnessed in [true, false] {
            let mut stage = CausalStage::new();
            assert_eq!(stage.note::<false>(&completed), Some(false));
            assert!(stage.pending_text.is_none());
            assert_eq!(stage.note::<false>(&response), Some(false));
            let mut committed = assistant.clone();
            if !witnessed {
                committed.parts = vec![reasoning.clone()].into();
            }
            let commit = JournalRecord {
                record_id: new_record_id(),
                session_seq: 3,
                entry: JournalEntry::HistoryMutated(HistoryMutated {
                    previous_revision: 0,
                    new_revision: 1,
                    mutation: HistoryMutationKind::Append,
                    messages: vec![committed],
                    compaction: None,
                    tool_results: vec![],
                }),
                ..response.clone()
            };
            assert_eq!(stage.note::<false>(&commit), Some(false));
            assert!(!stage.plain_history);
            assert_eq!(stage.text_append_rows, None);
            assert_eq!(stage.finish().is_some(), witnessed);
        }
    }

    #[test]
    fn only_large_bounded_single_records_get_a_reserve_hint() {
        let floor = MAX_RETAINED_FINAL_SCAN_BYTES as u64;
        for count in [0, 2, usize::MAX] {
            assert_eq!(single_record_reserve(count, floor + 1), 0);
        }
        for bytes in [0, floor, MAX_LARGE_STAGE_HINT_BYTES + 1, MAX_STAGING_BYTES] {
            assert_eq!(single_record_reserve(1, bytes), 0);
        }
        for bytes in [floor + 1, MAX_LARGE_STAGE_HINT_BYTES] {
            assert_eq!(single_record_reserve(1, bytes), bytes as usize);
        }
    }

    #[test]
    fn prefix_probe_bounds_reads_and_retries_short_or_interrupted_reads() {
        struct ShortReads<'a> {
            input: &'a [u8],
            interrupt: bool,
        }
        impl Read for ShortReads<'_> {
            fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
                assert!(bytes.len() <= PREFIX_WITNESS_CHUNK_BYTES);
                self.interrupt = !self.interrupt;
                if self.interrupt {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                let count = bytes.len().min(61);
                self.input.read(&mut bytes[..count])
            }
        }
        for size in [PREFIX_WITNESS_CHUNK_BYTES, PREFIX_WITNESS_CHUNK_BYTES + 1] {
            let mut line = vec![b'X'; size];
            line[size - 1] = b'\n';
            let sha = ring::digest::digest(&ring::digest::SHA256, &line);
            let mut reader = ShortReads {
                input: &line,
                interrupt: false,
            };
            assert!(matches_prefix_bytes(&mut reader, size, &sha, true).unwrap());
            // Even a digest of the exact bytes cannot witness a second line.
            line[PREFIX_WITNESS_CHUNK_BYTES - 2] = b'\n';
            let sha = ring::digest::digest(&ring::digest::SHA256, &line);
            assert!(!matches_prefix_bytes(&mut line.as_slice(), size, &sha, true).unwrap());
            assert!(matches_prefix_bytes(&mut line.as_slice(), size, &sha, false).unwrap());
        }
    }

    #[test]
    fn medium_plain_append_uses_narrow_renderer_and_keeps_independent_prefix_scan() {
        let mut record = large_text_append();
        let JournalEntry::HistoryMutated(mutation) = &mut record.entry else {
            unreachable!()
        };
        for row in &mut mutation.messages {
            let ContentPart::Text { text } = &mut row.parts[0].payload else {
                unreachable!()
            };
            *text = "cold line with é🦀\n".into();
        }
        let expected = mutation.messages.len();
        let first = mutation.messages[0].parts[0].part_id;
        let last = mutation.messages.last().unwrap().parts[0].part_id;

        for rich in [false, true] {
            if rich {
                let JournalEntry::HistoryMutated(mutation) = &mut record.entry else {
                    unreachable!()
                };
                mutation.messages.last_mut().unwrap().name = Some("named".into());
            }
            let (mut staged, roots) = DisplayRecords::stage_for_test(std::slice::from_ref(&record));
            assert!(roots.is_some());
            assert_eq!(staged.single_record_reserve, 0);
            staged
                .scan_capturing_prefix(false, |projected| {
                    match projected {
                        StagedRenderRecord::Text(append) => {
                            assert!(!rich);
                            assert_eq!(append.into_rows().len(), expected);
                        }
                        StagedRenderRecord::Journal(decoded) => {
                            assert!(rich);
                            assert_eq!(
                                serde_json::to_vec(&decoded).unwrap(),
                                serde_json::to_vec(&record).unwrap(),
                            );
                        }
                    }
                    Ok(())
                })
                .unwrap();
            assert!(staged.prefix_witness.is_none());
            let prefix = staged.scan_prefix().unwrap();
            assert!(prefix.has_explicit_part(&first));
            assert!(prefix.has_explicit_part(&last));
        }
    }

    fn large_text_append() -> JournalRecord {
        let text = format!("{}é🦀\\\n", "x".repeat(980));
        JournalRecord {
            schema_version: JOURNAL_SCHEMA_VERSION,
            record_id: new_record_id(),
            session_seq: 1,
            timestamp_ms: 42,
            session_id: new_session_id(),
            execution_id: None,
            thread_id: None,
            turn_id: None,
            entry: JournalEntry::HistoryMutated(HistoryMutated {
                previous_revision: 0,
                new_revision: 1,
                mutation: HistoryMutationKind::Append,
                messages: (0..MIN_ROWS)
                    .map(|_| CanonicalMessage::text(MessageRole::User, text.as_str()))
                    .collect(),
                compaction: None,
                tool_results: vec![],
            }),
        }
    }

    #[test]
    fn batch_decoder_is_opt_in_and_keeps_all_mixed_prefix_identities() {
        use crate::{domain::new_turn_id, model_standard::PartScope};
        let mut first = large_text_append();
        first.turn_id = Some(new_turn_id());
        let JournalEntry::HistoryMutated(plain) = &mut first.entry else {
            unreachable!()
        };
        let hidden = &mut plain.messages[0].parts[0];
        hidden.scope = PartScope::Trace;
        let hidden_id = hidden.part_id;

        let mut rich = large_text_append();
        rich.session_seq = 2;
        rich.timestamp_ms = -100;
        rich.turn_id = Some(new_turn_id());
        let JournalEntry::HistoryMutated(m) = &mut rich.entry else {
            unreachable!()
        };
        m.messages.last_mut().unwrap().name = Some("named".into());
        let last_part = m.messages.last().unwrap().parts[0].part_id;

        let (mut staged, roots) = DisplayRecords::stage_for_test(&[first, rich]);
        assert!(roots.is_some());
        assert_eq!(staged.text_append_rows, Some(2 * MIN_ROWS));
        assert_ne!(staged.multi_prefix_bytes, 0);
        for allow in [false, true] {
            let mut narrowed = 0;
            staged
                .scan_capturing_prefix(allow, |row| {
                    if let StagedRenderRecord::Text(append) = row {
                        narrowed += 1;
                        assert_eq!(append.session_seq.get(), 1);
                        assert_eq!(append.timestamp_ms, 42);
                        assert_eq!(append.into_rows().len(), MIN_ROWS);
                    }
                    Ok(())
                })
                .unwrap();
            assert_eq!(narrowed, usize::from(allow));
            let witnessed = staged.scan_prefix().unwrap();
            assert!(witnessed.has_explicit_part(&hidden_id));
            assert!(witnessed.has_explicit_part(&last_part));
        }
    }

    #[test]
    fn medium_batches_narrow_display_without_publishing_a_prefix_witness() {
        let mut first = large_text_append();
        let JournalEntry::HistoryMutated(first_rows) = &mut first.entry else {
            unreachable!()
        };
        for row in &mut first_rows.messages {
            let ContentPart::Text { text } = &mut row.parts[0].payload else {
                unreachable!()
            };
            *text = "short 🦀 line".into();
        }
        let first_id = first_rows.messages[0].parts[0].part_id;
        let mut next = first.clone();
        next.session_seq = 2;
        next.record_id = new_record_id();
        let (mut staged, roots) = DisplayRecords::stage_for_test(&[first, next]);
        assert!(roots.is_some());
        assert_eq!(staged.multi_prefix_bytes, 0);
        let mut seen = 0;
        staged
            .scan_capturing_prefix(true, |record| {
                let StagedRenderRecord::Text(append) = record else {
                    panic!("medium fallback")
                };
                seen += 1;
                assert_eq!(append.session_seq.get(), seen);
                Ok(())
            })
            .unwrap();
        assert_eq!(seen, 2);
        assert!(staged.prefix_witness.is_none());
        assert!(staged.scan_prefix().unwrap().has_explicit_part(&first_id));
    }

    #[test]
    fn invalid_batch_has_the_same_error_and_no_committed_prefix_witness() {
        let first = large_text_append();
        let mut next = first.clone();
        next.session_seq = 2;
        next.record_id = new_record_id();

        let (mut staged, _) = DisplayRecords::stage_for_test(&[first, next]);
        staged.file.rewind().unwrap();
        let mut bytes = Vec::new();
        staged.file.read_to_end(&mut bytes).unwrap();
        let last = bytes.iter().position(|x| *x == b'\n').unwrap() + 1;
        let key = b"\"history_mutated\"";
        let index = bytes[last..]
            .windows(key.len())
            .position(|window| window == key)
            .unwrap();
        bytes[last + index + 1] = b'X';
        staged.file.rewind().unwrap();
        staged.file.write_all(&bytes).unwrap();
        let canonical = staged.scan_capturing_prefix(false, |_| Ok(())).unwrap_err();
        let mixed = staged.scan_capturing_prefix(true, |_| Ok(())).unwrap_err();
        assert_eq!(canonical.to_string(), mixed.to_string());
        assert!(staged.prefix_witness.is_none());
    }

    #[test]
    fn staged_read_retires_a_large_middle_buffer_after_short_records_resume() {
        let mut wide = large_text_append();
        let JournalEntry::HistoryMutated(mutation) = &mut wide.entry else {
            unreachable!()
        };
        mutation.messages = vec![CanonicalMessage::text(
            MessageRole::Assistant,
            "x".repeat(6 * 1024 * 1024),
        )];
        let mut narrow = wide.clone();
        narrow.session_seq = 2;
        narrow.record_id = new_record_id();
        let JournalEntry::HistoryMutated(mutation) = &mut narrow.entry else {
            unreachable!()
        };
        mutation.messages = vec![CanonicalMessage::text(MessageRole::Assistant, "short")];
        let mut last = narrow.clone();
        last.session_seq = 3;
        last.record_id = new_record_id();
        let JournalEntry::HistoryMutated(mutation) = &mut last.entry else {
            unreachable!()
        };
        mutation.messages = vec![CanonicalMessage::text(
            MessageRole::Assistant,
            "x".repeat(16384),
        )];
        let expected = [wide, narrow, last];
        let (mut staged, _) = DisplayRecords::stage_for_test(&expected);
        let mut after_short = None;
        staged
            .scan_lines(|line, release, index| {
                let decoded: JournalRecord = serde_json::from_slice(line)?;
                assert_eq!(decoded.record_id, expected[index].record_id);
                release_scan_line(line, release);
                if index == 1 {
                    after_short = Some(line.capacity());
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(after_short, Some(0));
    }

    #[test]
    fn many_smaller_appends_bound_text_rows_and_keep_ordinary_prefix_checks() {
        let mut first = large_text_append();
        let JournalEntry::HistoryMutated(mutation) = &mut first.entry else {
            unreachable!()
        };
        let tail = mutation.messages.split_off(MIN_ROWS / 2);
        let mut second = first.clone();
        second.session_seq = 2;
        second.record_id = new_record_id();
        let JournalEntry::HistoryMutated(mutation) = &mut second.entry else {
            unreachable!()
        };
        mutation.messages = tail;
        let last = mutation.messages.last().unwrap().parts[0].part_id;
        let mut writer = DisplayRecordWriter::new_for_replay().unwrap();
        writer.push(&first);
        writer.push(&second);
        assert!(!writer.saw_large_line);
        let mut staged = writer.finish().unwrap();
        assert_eq!(staged.text_append_rows, Some(MIN_ROWS));
        assert_eq!(staged.multi_prefix_bytes, 0);
        staged.scan_capturing_prefix(false, |_| Ok(())).unwrap();
        assert!(staged.prefix_witness.is_none());
        assert!(staged.scan_prefix().unwrap().has_explicit_part(&last));
        staged.scan_capturing_prefix(false, |_| Ok(())).unwrap();
        staged
            .file
            .set_len(staged.file.metadata().unwrap().len() - 1)
            .unwrap();
        assert_eq!(
            staged.scan_prefix().unwrap_err().to_string(),
            "incomplete transcript staging record"
        );
        let JournalEntry::HistoryMutated(mutation) = &mut second.entry else {
            unreachable!()
        };
        mutation.messages.last_mut().unwrap().parts.clear();
        let (mixed, _) = DisplayRecords::stage_for_test(&[first, second]);
        assert_eq!(mixed.text_append_rows, None);
        assert_eq!(mixed.multi_prefix_bytes, 0);
    }

    #[test]
    fn witnessed_large_stage_keeps_prefix_identities_and_fallback_errors() {
        let mut record = large_text_append();
        let first = PartId::from_u128(1);
        let replacement = PartId::from_u128(2);
        let JournalEntry::HistoryMutated(mutation) = &mut record.entry else {
            unreachable!();
        };
        mutation.messages[0].parts[0].part_id = first;

        let mut writer = DisplayRecordWriter::new_for_replay().unwrap();
        writer.push(&record);
        let mut staged = writer.finish().unwrap();
        assert!(staged.single_record_reserve > MAX_RETAINED_FINAL_SCAN_BYTES);
        let size = staged.single_record_reserve;
        let mut exact = vec![0; size];
        staged.file.rewind().unwrap();
        staged.file.read_exact(&mut exact).unwrap();
        staged.scan_capturing_prefix(false, |_| Ok(())).unwrap();
        assert!(staged.prefix_witness.is_some());
        assert!(staged.scan_prefix().unwrap().has_explicit_part(&first));
        assert!(staged.prefix_witness.is_none());

        // Rearm from the original complete stage before doing any test writes.
        staged.scan_capturing_prefix(false, |_| Ok(())).unwrap();
        let JournalEntry::HistoryMutated(mutation) = &mut record.entry else {
            unreachable!();
        };
        mutation.messages[0].parts[0].part_id = replacement;
        let mut changed = serde_json::to_vec(&record).unwrap();
        changed.push(b'\n');
        assert_eq!(changed.len(), size);
        staged.file.rewind().unwrap();
        staged.file.write_all(&changed).unwrap();
        let prefix = staged.scan_prefix().unwrap();
        assert!(!prefix.has_explicit_part(&first));
        assert!(prefix.has_explicit_part(&replacement));
        drop(changed);

        // The stock decoder diagnoses the extra line before checking count.
        let bad = b"{not json}\n";
        let serde_error = serde_json::from_slice::<JournalRecord>(bad)
            .unwrap_err()
            .to_string();
        let JournalEntry::HistoryMutated(mutation) = &mut record.entry else {
            unreachable!();
        };
        mutation.messages.truncate(1);
        let mut valid_tail = serde_json::to_vec(&record).unwrap();
        valid_tail.push(b'\n');
        for (tail, truncated, error) in [
            (bad.as_slice(), false, serde_error.as_str()),
            (
                valid_tail.as_slice(),
                false,
                "transcript staging record count changed",
            ),
            (
                b"{}".as_slice(),
                false,
                "incomplete transcript staging record",
            ),
            (b"".as_slice(), true, "incomplete transcript staging record"),
        ] {
            staged.file.set_len(size as u64).unwrap();
            staged.file.rewind().unwrap();
            staged.file.write_all(&exact).unwrap();
            staged.scan_capturing_prefix(false, |_| Ok(())).unwrap();
            assert!(staged.prefix_witness.is_some());
            if truncated {
                staged.file.set_len(size as u64 - 1).unwrap();
            } else {
                staged.file.seek(io::SeekFrom::End(0)).unwrap();
                staged.file.write_all(tail).unwrap();
            }
            assert_eq!(staged.scan_prefix().unwrap_err().to_string(), error);
            assert!(staged.prefix_witness.is_none());
        }
    }

    #[test]
    fn witnessed_compacted_multi_append_stage_checks_all_lines_and_physical_eof() {
        let mut record = large_text_append();
        let first = PartId::from_u128(1);
        let tail = PartId::from_u128(2);
        let changed = PartId::from_u128(3);
        let second = PartId::from_u128(4);
        let JournalEntry::HistoryMutated(mutation) = &mut record.entry else {
            unreachable!();
        };
        mutation.messages[0].parts[0].part_id = first;
        let mut writer = DisplayRecordWriter::new_for_replay().unwrap();
        writer.push(&record);

        record.session_seq = 2;
        record.record_id = new_record_id();
        let JournalEntry::HistoryMutated(mutation) = &mut record.entry else {
            unreachable!();
        };
        mutation.messages = vec![CanonicalMessage::text(
            MessageRole::Assistant,
            "second chunk",
        )];
        mutation.messages[0].parts[0].part_id = second;
        mutation.previous_revision = 1;
        mutation.new_revision = 2;
        writer.push(&record);
        let tail_offset = MAX_STAGING_BYTES - writer.remaining;

        record.session_seq = 3;
        record.record_id = new_record_id();
        let JournalEntry::HistoryMutated(mutation) = &mut record.entry else {
            unreachable!();
        };
        mutation.messages = vec![CanonicalMessage::text(MessageRole::Assistant, "compacted")];
        mutation.messages[0].parts[0].part_id = tail;
        mutation.previous_revision = 2;
        mutation.new_revision = 3;
        mutation.mutation = HistoryMutationKind::Replace;
        let mut compaction = crate::domain::HistoryCompactionReport::unchanged(MIN_ROWS + 1, None);
        compaction.changed = true;
        compaction.output_messages = 1;
        mutation.compaction = Some(compaction);
        writer.push(&record);
        let mut staged = writer.finish().unwrap();
        assert_eq!(staged.count, 3);
        assert_eq!(staged.text_append_rows, None);
        assert!(staged.take_causal_roots().is_some());

        let mut seqs = Vec::new();
        staged
            .scan_capturing_prefix(false, |input| {
                let StagedRenderRecord::Journal(record) = input else {
                    unreachable!("multi-record stages must use the typed renderer");
                };
                seqs.push(record.session_seq);
                Ok(())
            })
            .unwrap();
        assert_eq!(seqs, [1, 2, 3]);
        let witness = staged.prefix_witness.as_ref().unwrap();
        assert!(witness.prefix.has_explicit_part(&first));
        assert!(witness.prefix.has_explicit_part(&second));
        assert!(witness.prefix.has_explicit_part(&tail));
        let verified = staged.scan_prefix().unwrap();
        assert!(verified.has_explicit_part(&first));
        assert!(verified.has_explicit_part(&second));
        assert!(verified.has_explicit_part(&tail));

        staged.scan_capturing_prefix(false, |_| Ok(())).unwrap();
        let JournalEntry::HistoryMutated(mutation) = &mut record.entry else {
            unreachable!();
        };
        mutation.messages[0].parts[0].part_id = changed;
        let mut changed_tail = serde_json::to_vec(&record).unwrap();
        changed_tail.push(b'\n');
        assert_eq!(
            tail_offset as usize + changed_tail.len(),
            staged.multi_prefix_bytes
        );
        staged.file.seek(io::SeekFrom::Start(tail_offset)).unwrap();
        staged.file.write_all(&changed_tail).unwrap();
        let prefix = staged.scan_prefix().unwrap();
        assert!(prefix.has_explicit_part(&first));
        assert!(prefix.has_explicit_part(&second));
        assert!(!prefix.has_explicit_part(&tail));
        assert!(prefix.has_explicit_part(&changed));

        staged.scan_capturing_prefix(false, |_| Ok(())).unwrap();
        staged.file.seek(io::SeekFrom::End(0)).unwrap();
        let bad = b"{not json}\n";
        staged.file.write_all(bad).unwrap();
        let expected = serde_json::from_slice::<JournalRecord>(bad)
            .unwrap_err()
            .to_string();
        assert_eq!(staged.scan_prefix().unwrap_err().to_string(), expected);
    }
}

#[cfg(test)]
mod buffered_fragment_tests {
    use super::*;

    #[test]
    fn buffered_fragments_keep_the_exact_budget_and_inert_empty_writes() {
        let mut stage = DisplayRecordWriter::new().unwrap();
        stage.remaining = 5;
        stage.write_all(b"abc").unwrap();
        assert_eq!(stage.remaining, 2);
        assert_eq!(stage.writer.as_ref().unwrap().buffer(), b"abc");
        assert_eq!(
            stage.write_all(b"def").unwrap_err().to_string(),
            "transcript staging exceeds byte budget",
        );
        assert_eq!(stage.remaining, 2);
        assert_eq!(stage.writer.as_ref().unwrap().buffer(), b"abc");
        stage.write_all(b"de").unwrap();
        assert_eq!(stage.remaining, 0);
        let mut file = stage.writer.take().unwrap().into_inner().unwrap();
        file.rewind().unwrap();
        let mut received = Vec::new();
        file.read_to_end(&mut received).unwrap();
        assert_eq!(received, b"abcde");
        assert!(stage.write_all(b"").is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn failed_boundary_flush_preserves_the_original_byte_progress() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut stage = DisplayRecordWriter::new().unwrap();
        stage.writer = Some(BufWriter::with_capacity(
            4,
            File::open(file.path()).unwrap(),
        ));
        stage.remaining = 12;
        stage.write_all(b"abc").unwrap();
        assert_eq!(stage.remaining, 9);
        assert!(stage.write_all(b"de").is_err());
        assert_eq!(stage.remaining, 9);
        assert_eq!(stage.writer.as_ref().unwrap().buffer(), b"abc");
        stage.discard();
    }
}
