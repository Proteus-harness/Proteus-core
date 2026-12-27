//! Content-addressed pages have both row and byte budgets.
use proteus_contracts::contracts::SESSION_STORAGE_MAX_CACHE_BYTES;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{PAGE_ROWS, RemoteCacheSource, RemoteSessionStore, read_content};
use crate::json_size::encoded_len;

mod packs;
pub(super) use packs::decode_singleton;
use packs::{LeafScratch, PackRef, PendingPack};

const NORMAL_PAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_PAGES: usize = 65_536;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::core::session_store::remote::view) struct PageRef {
    pub(in crate::core::session_store::remote::view) hash: String,
    pub(in crate::core::session_store::remote::view) rows: usize,
    bytes: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::core::session_store::remote::view) struct Section {
    pub(in crate::core::session_store::remote::view) rows: usize,
    pub(in crate::core::session_store::remote::view) pages: Vec<PageRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    packs: Vec<PackRef>,
}

impl Section {
    /// The live tail stays resident between turns. Fifty rows can span fifty
    /// multi-MiB leaves; start at a leaf boundary before decoding the tail.
    /// Explicit browse/seek windows keep their exact requested coordinates.
    pub(super) fn bounded_range(&self, range: std::ops::Range<usize>) -> std::ops::Range<usize> {
        let mut start = self.rows;
        let mut left = NORMAL_PAGE_BYTES;
        for page in self.pages.iter().rev() {
            if start <= range.start || (page.bytes > left && start < range.end) {
                break;
            }
            start = start.saturating_sub(page.rows);
            if start < range.end {
                left = left.saturating_sub(page.bytes);
            }
        }
        start.max(range.start)..range.end
    }

    /// Select the first storage object that might contain `start`. Call
    /// only after validating rows and pack spans, and only for a nonempty range.
    fn read_start(&self, start: usize) -> Option<(usize, usize, &[PackRef])> {
        let in_unpacked_tail = start >= self.rows.saturating_sub(PAGE_ROWS);
        if !in_unpacked_tail && start < self.rows / 2 {
            return Some((0, 0, &self.packs));
        }

        // Scrollback usually starts just below the live window. Cap the
        // reverse seek: a dense prefix can precede many singleton leaves, so
        // a near-tail row coordinate need not imply a near-tail leaf.
        const REVERSE_PROBE_LEAVES: usize = 64;
        let mut offset = self.rows;
        let Some(distance) = self
            .pages
            .iter()
            .rev()
            .take(REVERSE_PROBE_LEAVES)
            .position(|page| {
                offset -= page.rows;
                offset <= start
            })
        else {
            return Some((0, 0, &self.packs));
        };
        let mut index = self.pages.len() - 1 - distance;
        if in_unpacked_tail {
            return Some((index, offset, &[]));
        }

        // A leaf in the middle of a pack still needs its whole physical
        // object. Realign the cursor, then decode only overlapping leaves.
        let first = self
            .packs
            .partition_point(|pack| pack.first + pack.count <= index);
        let spans = &self.packs[first..];
        if let Some(pack) = spans.first()
            && pack.first < index
        {
            offset -= self.pages[pack.first..index]
                .iter()
                .map(|page| page.rows)
                .sum::<usize>();
            index = pack.first;
        }
        Some((index, offset, spans))
    }

    /// A page sealed by either budget must keep its original reference.
    fn take_partial_tail(&mut self) -> Option<PageRef> {
        self.pages
            .last()
            .filter(|page| page.rows < PAGE_ROWS && page.bytes < NORMAL_PAGE_BYTES)?;
        let page = self.pages.pop()?;
        self.rows -= page.rows;
        Some(page)
    }
}

fn write_pages<T: Serialize>(
    store: &RemoteSessionStore,
    source: &RemoteCacheSource,
    rows: impl Iterator<Item = T>,
    section: &mut Section,
    pack_before: usize,
) -> Option<()> {
    write_measured_pages(
        store,
        source,
        rows.map(measure),
        section,
        pack_before,
        |row| serde_json::to_value(row).ok(),
    )
}

fn measure<T: Serialize>(row: T) -> Option<(T, usize)> {
    let bytes = encoded_len(&row, SESSION_STORAGE_MAX_CACHE_BYTES)?;
    Some((row, bytes))
}

fn write_measured_pages<T>(
    store: &RemoteSessionStore,
    source: &RemoteCacheSource,
    rows: impl Iterator<Item = Option<(T, usize)>>,
    section: &mut Section,
    pack_before: usize,
    to_cache_value: impl Fn(T) -> Option<serde_json::Value>,
) -> Option<()> {
    let mut pending = PendingPack::default();
    let mut scratch = LeafScratch::default();
    let mut page = Vec::with_capacity(PAGE_ROWS);
    let mut bytes = 2usize;
    let mut submit = |page: &mut Vec<T>, bytes: usize| {
        if section.pages.len() >= MAX_PAGES {
            return None;
        }
        let rows = page.len();
        section.rows = section.rows.checked_add(rows)?;
        // Consume owned rows as their cache values are built; keep only the page's
        // reusable slots, not its source payloads, through hashing and storage.
        let mut values = Vec::with_capacity(rows);
        for row in page.drain(..) {
            values.push(to_cache_value(row)?);
        }
        let value = serde_json::Value::Array(values);
        let hash = super::hash(&value)?;
        section.pages.push(PageRef { hash, rows, bytes });
        pending.push(
            store,
            source,
            section,
            value,
            section.rows <= pack_before,
            &mut scratch,
        )
    };
    for row in rows {
        let (row, row_bytes) = row?;
        if !page.is_empty()
            && (page.len() == PAGE_ROWS
                || bytes.saturating_add(row_bytes).saturating_add(1) > NORMAL_PAGE_BYTES)
        {
            submit(&mut page, bytes)?;
            bytes = 2;
        }
        bytes = bytes
            .checked_add(row_bytes)?
            .checked_add(usize::from(!page.is_empty()))?;
        if bytes > SESSION_STORAGE_MAX_CACHE_BYTES {
            return None;
        }
        page.push(row);
    }
    if !page.is_empty() {
        submit(&mut page, bytes)?;
    }
    drop(scratch);
    pending.flush(store, source, section)
}

pub(in crate::core::session_store::remote::view) fn write_section<T: Serialize>(
    store: &RemoteSessionStore,
    source: &RemoteCacheSource,
    rows: &[T],
) -> Option<Section> {
    let mut section = Section::default();
    write_pages(store, source, rows.iter(), &mut section, 0)?;
    Some(section)
}

pub(in crate::core::session_store::remote::view) fn write_transcript<T: Serialize>(
    store: &RemoteSessionStore,
    source: &RemoteCacheSource,
    rows: &[T],
) -> Option<Section> {
    write_transcript_iter(store, source, rows.iter())
}

pub(super) fn write_transcript_iter<T: Serialize>(
    store: &RemoteSessionStore,
    source: &RemoteCacheSource,
    rows: impl ExactSizeIterator<Item = T>,
) -> Option<Section> {
    let mut section = Section::default();
    let pack_before = rows.len().saturating_sub(PAGE_ROWS);
    write_pages(store, source, rows, &mut section, pack_before)?;
    Some(section)
}

pub(super) fn write_staged(
    store: &RemoteSessionStore,
    source: &RemoteCacheSource,
    rows: &super::Staged,
) -> Option<Section> {
    let mut section = Section::default();
    let pack_before = rows.len().saturating_sub(PAGE_ROWS);
    let iter = rows
        .iter_range(0..rows.len())
        .map_while(std::convert::identity)
        .enumerate()
        .map(|(index, row)| match rows.compact_row_bytes(index) {
            Some(bytes) => (bytes <= SESSION_STORAGE_MAX_CACHE_BYTES).then_some((row, bytes)),
            None => measure(row),
        });
    write_measured_pages(
        store,
        source,
        iter,
        &mut section,
        pack_before,
        staged_row_value,
    )?;
    // A failed read can leave orphaned leaves, never a partial manifest.
    (section.rows == rows.len()).then_some(section)
}

fn staged_row_value(mut row: super::AppTranscriptMessage) -> Option<serde_json::Value> {
    // Give the page the decoded DTO's owned strings. Serialize the remaining
    // fields normally; text and result are unconditional fields in this DTO.
    use serde_json::Value;
    let text = std::mem::take(&mut row.text);
    let result = row.tool.as_mut().and_then(|tool| tool.result.take());
    let mut value = serde_json::to_value(row).ok()?;
    *value.get_mut("text")? = Value::String(text);
    if let Some(result) = result {
        *value.get_mut("tool")?.get_mut("result")? = Value::String(result);
    }
    Some(value)
}

/// Reuse the body allocations of large decoded rows only. Small and new
/// rows keep their ordinary serde conversion.
fn appended_transcript_value(row: super::AppTranscriptMessage) -> Option<serde_json::Value> {
    const MIN_MOVED_BYTES: usize = 128 * 1024;
    let result = row.tool.as_ref().and_then(|tool| tool.result.as_ref());
    if (row.text.len() >= MIN_MOVED_BYTES
        || result.is_some_and(|result| result.len() >= MIN_MOVED_BYTES))
        // As with an ordinary serde copy, do not hold an oversized donor
        // allocation in the encoded page while the storage write runs.
        && row.text.capacity() == row.text.len()
        && result.is_none_or(|result| result.capacity() == result.len())
    {
        staged_row_value(row)
    } else {
        serde_json::to_value(row).ok()
    }
}

pub(in crate::core::session_store::remote::view) fn append_transcript(
    store: &RemoteSessionStore,
    source: &RemoteCacheSource,
    section: Section,
    added: &[super::AppTranscriptMessage],
) -> Option<Section> {
    append_section(store, source, section, added, appended_transcript_value)
}

/// Existing complete pages are immutable; only a bounded partial tail is read.
pub(in crate::core::session_store::remote::view) fn append_section<
    T: Serialize + DeserializeOwned,
>(
    store: &RemoteSessionStore,
    source: &RemoteCacheSource,
    mut section: Section,
    added: &[T],
    old_value: impl Fn(T) -> Option<serde_json::Value>,
) -> Option<Section> {
    if !valid_section(&section) {
        return None;
    }
    if added.is_empty() {
        return Some(section);
    }
    let rows = section.rows.checked_add(added.len())?;
    let partial: Vec<T> = if let Some(page) = section.take_partial_tail() {
        let values: Vec<T> = read_content(store, &page.hash)?;
        if values.len() != page.rows {
            return None;
        }
        values
    } else {
        vec![]
    };
    // Move decoded old rows through the writer so each one can retire after
    // encoding. Borrow the caller's new rows without cloning their payloads.
    #[derive(Serialize)]
    #[serde(untagged)]
    enum AppendRow<'a, T> {
        Old(T),
        New(&'a T),
    }

    write_measured_pages(
        store,
        source,
        partial
            .into_iter()
            .map(AppendRow::Old)
            .chain(added.iter().map(AppendRow::New))
            .map(measure),
        &mut section,
        rows.saturating_sub(PAGE_ROWS),
        |row| match row {
            AppendRow::Old(row) => old_value(row),
            AppendRow::New(row) => serde_json::to_value(row).ok(),
        },
    )?;
    Some(section)
}

/// Canonical history is already available from strict validation. Its partial
/// tail can be encoded directly without reading any cached conversation body.
pub(in crate::core::session_store::remote::view) fn extend_known_section<T: Serialize>(
    store: &RemoteSessionStore,
    source: &RemoteCacheSource,
    mut section: Section,
    rows: &[T],
) -> Option<Section> {
    if !valid_section(&section) || rows.len() < section.rows {
        return None;
    }
    if rows.len() == section.rows {
        return Some(section);
    }
    let _ = section.take_partial_tail();
    write_pages(store, source, rows[section.rows..].iter(), &mut section, 0)?;
    Some(section)
}

pub(in crate::core::session_store::remote::view) fn read_section<T: DeserializeOwned>(
    store: &RemoteSessionStore,
    section: &Section,
    start: usize,
    end: usize,
) -> Option<Vec<T>> {
    collect_section(store, section, start, end, false)
}

impl super::CheckedSection<'_> {
    pub(super) fn read_page(
        self,
        store: &RemoteSessionStore,
        range: std::ops::Range<usize>,
        base: Option<super::AppTranscriptBase>,
        source: &RemoteCacheSource,
        verified_revision: Option<String>,
    ) -> Option<super::AppTranscriptPage> {
        let messages = collect_section(store, self.0, range.start, range.end, true)?;
        Some(super::AppTranscriptPage {
            revision: verified_revision.or_else(|| source.revision())?,
            start: range.start,
            total: self.0.rows,
            messages,
            base,
        })
    }

    pub(super) fn read_full<T: DeserializeOwned>(
        self,
        store: &RemoteSessionStore,
    ) -> Option<Vec<T>> {
        collect_section(store, self.0, 0, self.0.rows, true)
    }

    pub(super) fn visit_from<T: DeserializeOwned>(
        self,
        store: &RemoteSessionStore,
        start: usize,
        visit: impl FnMut(T) -> Option<()>,
    ) -> Option<()> {
        visit_section_impl(store, self.0, start, self.0.rows, true, visit)
    }

    /// Check every complete typed page and tally its decoded rows without
    /// consuming them one by one when the caller needs no projection.
    pub(super) fn validate_full<T: DeserializeOwned>(
        self,
        store: &RemoteSessionStore,
    ) -> Option<usize> {
        let mut total = 0usize;
        visit_section_pages(
            store,
            self.0,
            0,
            self.0.rows,
            true,
            |_: Vec<T>, selected| {
                total = total.checked_add(selected.len())?;
                Some(())
            },
        )?;
        Some(total)
    }
}

fn collect_section<T: DeserializeOwned>(
    store: &RemoteSessionStore,
    section: &Section,
    start: usize,
    end: usize,
    checked: bool,
) -> Option<Vec<T>> {
    let mut result = None;
    visit_section_pages(
        store,
        section,
        start,
        end,
        checked,
        |mut rows: Vec<T>, selected| {
            let whole_page = selected == (0..rows.len());
            if result.is_none()
                && whole_page
                && rows.len() == end - start
                && rows.capacity() == rows.len()
            {
                // Return the exact decoded allocation without retaining spare rows.
                result = Some(rows);
            } else {
                let result = result.get_or_insert_with(|| Vec::with_capacity(end - start));
                if whole_page {
                    result.append(&mut rows);
                } else {
                    result.extend(rows.into_iter().skip(selected.start).take(selected.len()));
                }
            }
            Some(())
        },
    )?;
    Some(result.unwrap_or_default())
}

/// Only overlapping logical leaves are decoded. Each overlapping physical object is read
/// once, including when repairing the compact tool index over an entire archive.
pub(in crate::core::session_store::remote::view) fn visit_section<T: DeserializeOwned>(
    store: &RemoteSessionStore,
    section: &Section,
    start: usize,
    end: usize,
    visit: impl FnMut(T) -> Option<()>,
) -> Option<()> {
    visit_section_impl(store, section, start, end, false, visit)
}

fn visit_section_impl<T: DeserializeOwned>(
    store: &RemoteSessionStore,
    section: &Section,
    start: usize,
    end: usize,
    checked: bool,
    mut visit: impl FnMut(T) -> Option<()>,
) -> Option<()> {
    visit_section_pages(
        store,
        section,
        start,
        end,
        checked,
        |rows: Vec<T>, selected| {
            for row in rows.into_iter().skip(selected.start).take(selected.len()) {
                visit(row)?;
            }
            Some(())
        },
    )
}

fn visit_section_pages<T: DeserializeOwned>(
    store: &RemoteSessionStore,
    section: &Section,
    start: usize,
    end: usize,
    checked: bool,
    mut visit: impl FnMut(Vec<T>, std::ops::Range<usize>) -> Option<()>,
) -> Option<()> {
    if start > end || end > section.rows || (!checked && !valid_section(section)) {
        return None;
    }
    if start == end {
        return Some(());
    }
    let (mut index, mut offset, spans) = section.read_start(start)?;
    let mut packs = spans.iter().peekable();
    while offset < end {
        let pack = packs.next_if(|pack| pack.first == index);
        let count = pack.map_or(1, |p| p.count);
        let pages = &section.pages[index..index + count];
        index += count;
        let upper = offset + pages.iter().map(|p| p.rows).sum::<usize>();
        if upper > start {
            let (leaf, bodies) = match pack {
                Some(pack) => (None, pack.read(store, pages)?),
                None => (
                    Some(super::read_content_value(store, &pages[0].hash)?),
                    Vec::new(),
                ),
            };
            for (page, body) in pages.iter().zip(leaf.into_iter().chain(bodies)) {
                let next = offset + page.rows;
                if next > start && offset < end {
                    let body = if pack.is_some() {
                        packs::decode_leaf(body, page)?
                    } else {
                        body
                    };
                    let rows: Vec<T> = serde_json::from_value(body).ok()?;
                    if rows.len() != page.rows {
                        return None;
                    }
                    let first = start.saturating_sub(offset);
                    let last = (end - offset).min(page.rows);
                    visit(rows, first..last)?;
                }
                offset = next;
            }
        }
        offset = upper;
    }
    Some(())
}

pub(super) fn valid_section(section: &Section) -> bool {
    section.pages.len() <= MAX_PAGES
        && section.pages.iter().try_fold(0usize, |rows, page| {
            if !(1..=PAGE_ROWS).contains(&page.rows)
                || page.bytes > SESSION_STORAGE_MAX_CACHE_BYTES
                || (page.bytes > NORMAL_PAGE_BYTES && page.rows != 1)
                || page.hash.len() != 64
                || !page.hash.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                return None;
            }
            rows.checked_add(page.rows)
        }) == Some(section.rows)
        && packs::valid_spans(section)
}

#[cfg(test)]
mod read_start_tests {
    use super::*;

    #[test]
    fn staged_page_value_takes_the_decoded_text_without_changing_its_wire() {
        let row: super::super::AppTranscriptMessage = serde_json::from_value(serde_json::json!({
            "message_id": null,
            "timestamp_ms": -17,
            "phase": "final_answer",
            "role": "assistant",
            "text": "escaped\n\t\0🦀".repeat(120_000),
            "images": [],
            "tool": {
                "call_id": "call-1",
                "name": "read_file",
                "args": {"path": "fixture.txt"},
                "effective_args": null,
                "status": "done",
                "result": "output\n\0🦀".repeat(120_000),
                "metadata": {"parts": [true, 7, "東"]}
            },
            "subagent": null,
            "streaming": false,
            "turn_metrics": {"models": [], "output_tokens": 9, "elapsed_ms": 7}
        }))
        .unwrap();
        let expected = serde_json::to_vec(&serde_json::to_value(&row).unwrap()).unwrap();
        let owner = row.text.as_ptr();
        let result = row.tool.as_ref().unwrap().result.as_ref().unwrap().as_ptr();
        let value = staged_row_value(row).unwrap();
        assert_eq!(value["text"].as_str().unwrap().as_ptr(), owner);
        assert_eq!(value["tool"]["result"].as_str().unwrap().as_ptr(), result);
        assert_eq!(serde_json::to_vec(&value).unwrap(), expected);
    }

    #[test]
    fn appended_old_row_moves_only_large_bodies_and_keeps_the_same_bytes() {
        let row = |size: usize, tool_size: Option<usize>| -> super::super::AppTranscriptMessage {
            let tool = tool_size.map(|size| {
                serde_json::json!({
                    "call_id":"read","name":"read_file","args":{"query":[-0.0,true]},
                    "effective_args":null,"status":"done","result":"z".repeat(size),
                    "metadata":{"nested":["x",7,null]}
                })
            });
            serde_json::from_value(serde_json::json!({
                "message_id":null,"timestamp_ms":-5,"phase":"commentary","role":"assistant",
                "text":"x".repeat(size),"images":[],"tool":tool,"subagent":null,"streaming":false
            }))
            .unwrap()
        };
        for (text, result, should_move) in [
            (64, None, false),
            (128 * 1024 - 1, Some(64), false),
            (128 * 1024, Some(0), true),
            (7, Some(128 * 1024), true),
            (128 * 1024 + 1, None, true),
        ] {
            let row = row(text, result);
            let expected = serde_json::to_vec(&serde_json::to_value(&row).unwrap()).unwrap();
            let owner = row.text.as_ptr();
            let tool_owner = row
                .tool
                .as_ref()
                .and_then(|tool| tool.result.as_ref())
                .map(|s| s.as_ptr());
            let value = appended_transcript_value(row).unwrap();
            assert_eq!(
                value["text"].as_str().unwrap().as_ptr() == owner,
                should_move
            );
            if should_move && let Some(owner) = tool_owner {
                assert_eq!(value["tool"]["result"].as_str().unwrap().as_ptr(), owner);
            }
            assert_eq!(serde_json::to_vec(&value).unwrap(), expected);
        }
    }

    #[test]
    fn appended_old_row_does_not_transfer_spare_capacity() {
        let mut row: super::super::AppTranscriptMessage = serde_json::from_value(serde_json::json!({
            "message_id":null,"timestamp_ms":3,"phase":null,"role":"assistant",
            "text":"x".repeat(128 * 1024),"images":[],"tool":null,"subagent":null,"streaming":false
        })).unwrap();
        row.text.reserve_exact(3 * 1024 * 1024);
        let oversized = row.text.as_ptr();
        let expected = serde_json::to_vec(&serde_json::to_value(&row).unwrap()).unwrap();
        let value = appended_transcript_value(row).unwrap();
        assert_ne!(value["text"].as_str().unwrap().as_ptr(), oversized);
        assert_eq!(serde_json::to_vec(&value).unwrap(), expected);
    }

    #[test]
    fn older_seek_rewinds_only_to_the_pack_that_contains_the_first_leaf() {
        let leaf = |rows| PageRef {
            hash: "a".repeat(64),
            rows,
            bytes: 256,
        };
        let pack = |first, count| PackRef {
            first,
            count,
            hash: "b".repeat(64),
        };
        let section = Section {
            rows: 340,
            pages: vec![
                leaf(50),
                leaf(50),
                leaf(50),
                leaf(50),
                leaf(30),
                leaf(20),
                leaf(50),
                leaf(40),
            ],
            packs: vec![pack(0, 2), pack(4, 2)],
        };
        assert!(valid_section(&section));
        for (row, expected) in [
            (100, (0, 0, 2)),
            (194, (3, 150, 1)),
            (235, (4, 200, 1)),
            (260, (6, 250, 0)),
            (335, (7, 300, 0)),
        ] {
            let (index, offset, packs) = section.read_start(row).unwrap();
            assert_eq!((index, offset, packs.len()), expected);
        }
    }

    #[test]
    fn many_singleton_leaves_fall_back_to_the_forward_plan() {
        let section = Section {
            rows: 200,
            pages: vec![
                PageRef {
                    hash: "a".repeat(64),
                    rows: 1,
                    bytes: 256
                };
                200
            ],
            packs: vec![],
        };
        assert!(valid_section(&section));
        let (index, offset, _) = section.read_start(120).unwrap();
        assert_eq!((index, offset), (0, 0));
        let (index, offset, _) = section.read_start(147).unwrap();
        assert_eq!((index, offset), (147, 147));
    }
}
