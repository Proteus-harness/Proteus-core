//! Content-addressed pages have both row and byte budgets.
use proteus_contracts::contracts::SESSION_STORAGE_MAX_CACHE_BYTES;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{PAGE_ROWS, RemoteCacheSource, RemoteSessionStore};
use crate::{
    core::session_store::remote::plain_history::PlainHistoryMessage, json_size::encoded_len,
};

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
            return self.read_unpacked_forward(start);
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
            return self.read_unpacked_forward(start);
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

    fn read_unpacked_forward(&self, start: usize) -> Option<(usize, usize, &[PackRef])> {
        if start < 128 * PAGE_ROWS || !self.packs.is_empty() {
            return Some((0, 0, &self.packs));
        }
        // No physical object preceding this seek may overlap its requested
        // rows. Find the first leaf directly without per-object dispatch.
        let mut offset = 0;
        let index = self.pages.iter().position(|page| {
            let end = offset + page.rows;
            if end > start {
                true
            } else {
                offset = end;
                false
            }
        })?;
        Some((index, offset, &[]))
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
    cancelled: &dyn Fn() -> bool,
) -> Option<()> {
    write_measured_pages(
        store,
        source,
        rows.map(measure),
        section,
        pack_before,
        cancelled,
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
    cancelled: &dyn Fn() -> bool,
    to_cache_value: impl Fn(T) -> Option<serde_json::Value>,
) -> Option<()> {
    let mut pending = PendingPack::default();
    let mut scratch = LeafScratch::default();
    let mut page = Vec::with_capacity(PAGE_ROWS);
    let mut bytes = 2usize;
    let mut submit = |page: &mut Vec<T>, bytes: usize| {
        if section.pages.len() >= MAX_PAGES || cancelled() {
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
    write_pages(store, source, rows.iter(), &mut section, 0, &|| false)?;
    Some(section)
}

pub(in crate::core::session_store::remote::view) fn write_transcript<T: Serialize>(
    store: &RemoteSessionStore,
    source: &RemoteCacheSource,
    rows: &[T],
) -> Option<Section> {
    write_transcript_iter(store, source, rows.iter(), &|| false)
}

pub(super) fn write_transcript_iter<T: Serialize>(
    store: &RemoteSessionStore,
    source: &RemoteCacheSource,
    rows: impl ExactSizeIterator<Item = T>,
    cancelled: &dyn Fn() -> bool,
) -> Option<Section> {
    let mut section = Section::default();
    let pack_before = rows.len().saturating_sub(PAGE_ROWS);
    write_pages(store, source, rows, &mut section, pack_before, cancelled)?;
    Some(section)
}

pub(super) fn write_plain_history(
    store: &RemoteSessionStore,
    source: &RemoteCacheSource,
    rows: Vec<PlainHistoryMessage>,
    cancelled: &dyn Fn() -> bool,
) -> Option<Section> {
    let pack_before = rows.len().saturating_sub(PAGE_ROWS);
    let mut section = Section::default();
    write_measured_pages(
        store,
        source,
        rows.into_iter().map(measure),
        &mut section,
        pack_before,
        cancelled,
        PlainHistoryMessage::into_cache_value,
    )?;
    Some(section)
}

pub(super) fn write_staged(
    store: &RemoteSessionStore,
    source: &RemoteCacheSource,
    rows: &super::Staged,
    cancelled: &dyn Fn() -> bool,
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
        cancelled,
        staged_row_value,
    )?;
    // A failed read can leave orphaned leaves, never a partial manifest.
    (section.rows == rows.len()).then_some(section)
}

const TOOL_TEXT_MOVE_BYTES: usize = 128 * 1024;

enum LargeJsonText {
    Whole(String),
    Field { name: String, text: String },
}

impl LargeJsonText {
    fn take(value: &mut serde_json::Value) -> Option<Self> {
        use serde_json::Value;

        fn fit(value: &mut Value) -> Option<&mut String> {
            let Value::String(text) = value else {
                return None;
            };
            (text.len() >= TOOL_TEXT_MOVE_BYTES && text.len() == text.capacity()).then_some(text)
        }

        match value {
            // A module can return arbitrary nested JSON. Check only a bounded
            // object shell and transfer at most one tight string per field.
            // Preserve the canonical serializer's fresh maps and arrays.
            Value::Object(fields) if fields.len() <= 16 => {
                fields.iter_mut().find_map(|(name, value)| {
                    if name.len() > 128 {
                        return None;
                    }
                    Some(Self::Field {
                        text: std::mem::take(fit(value)?),
                        name: name.clone(),
                    })
                })
            }
            value => Some(Self::Whole(std::mem::take(fit(value)?))),
        }
    }

    fn install(self, value: &mut serde_json::Value) -> Option<()> {
        let (target, text) = match self {
            Self::Whole(text) => (value, text),
            Self::Field { name, text } => (value.get_mut(&name)?, text),
        };
        *target = serde_json::Value::String(text);
        Some(())
    }
}

// Give the cache value existing owned strings, but serialize the containing
// DTO and the rest of its arbitrary JSON in exactly the ordinary field order.
fn transcript_row_value(
    mut row: super::AppTranscriptMessage,
    move_body: bool,
) -> Option<serde_json::Value> {
    use serde_json::Value;

    let text = move_body.then(|| std::mem::take(&mut row.text));
    let mut result = None;
    let mut leaves = [None, None, None];
    if let Some(tool) = &mut row.tool {
        if move_body {
            result = tool.result.take();
        }
        leaves = [
            LargeJsonText::take(&mut tool.args),
            tool.effective_args.as_mut().and_then(LargeJsonText::take),
            LargeJsonText::take(&mut tool.metadata),
        ];
    }
    let mut value = serde_json::to_value(row).ok()?;
    if let Some(text) = text {
        *value.get_mut("text")? = Value::String(text);
    }
    if result.is_some() || leaves.iter().any(Option::is_some) {
        let tool = value.get_mut("tool")?;
        if let Some(result) = result {
            *tool.get_mut("result")? = Value::String(result);
        }
        for (name, leaf) in ["args", "effective_args", "metadata"]
            .into_iter()
            .zip(leaves)
        {
            if let Some(leaf) = leaf {
                leaf.install(tool.get_mut(name)?)?;
            }
        }
    }
    Some(value)
}

fn staged_row_value(row: super::AppTranscriptMessage) -> Option<serde_json::Value> {
    transcript_row_value(row, true)
}

/// Reuse large decoded owners only, never ordinary body slack.
fn appended_transcript_value(row: super::AppTranscriptMessage) -> Option<serde_json::Value> {
    let result = row.tool.as_ref().and_then(|tool| tool.result.as_ref());
    let move_body = (row.text.len() >= TOOL_TEXT_MOVE_BYTES
        || result.is_some_and(|result| result.len() >= TOOL_TEXT_MOVE_BYTES))
        // As with an ordinary serde copy, do not hold an oversized donor
        // allocation in the encoded page while the storage write runs.
        && row.text.capacity() == row.text.len()
        && result.is_none_or(|result| result.capacity() == result.len());
    if move_body || row.tool.is_some() {
        transcript_row_value(row, move_body)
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
    append_section_with_size(
        store,
        source,
        section,
        added,
        |row| transcript_append_bytes(row, SESSION_STORAGE_MAX_CACHE_BYTES),
        appended_transcript_value,
    )
}

fn transcript_append_bytes(row: &super::AppTranscriptMessage, budget: usize) -> Option<usize> {
    // The same exact count used for the transcript window can measure the
    // already typed rows here. This does not read a claimed leaf length:
    // the selected page is still decoded, measured, encoded and written.
    super::super::full_transcript_row_bytes(row, budget)
}

#[cfg(test)]
pub(in crate::core::session_store::remote::view) fn append_section<
    T: Serialize + DeserializeOwned,
>(
    store: &RemoteSessionStore,
    source: &RemoteCacheSource,
    section: Section,
    added: &[T],
    old_value: impl Fn(T) -> Option<serde_json::Value>,
) -> Option<Section> {
    append_section_with_size(
        store,
        source,
        section,
        added,
        |row| encoded_len(row, SESSION_STORAGE_MAX_CACHE_BYTES),
        old_value,
    )
}

/// Existing complete pages are immutable; only a bounded partial tail is read.
fn append_section_with_size<T: Serialize + DeserializeOwned>(
    store: &RemoteSessionStore,
    source: &RemoteCacheSource,
    mut section: Section,
    added: &[T],
    measure_row: impl Fn(&T) -> Option<usize>,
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
        let body = super::read_content_value_with_hint(store, &page.hash, Some(page.bytes))?;
        let values: Vec<T> = serde_json::from_value(body).ok()?;
        if values.len() != page.rows {
            return None;
        }
        values
    } else {
        vec![]
    };
    // Move decoded old rows through the writer so each one can retire after
    // encoding. Borrow the caller's new rows without cloning their payloads.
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
            .map(|row| {
                let bytes = match &row {
                    AppendRow::Old(old) => measure_row(old),
                    AppendRow::New(new) => measure_row(new),
                }?;
                Some((row, bytes))
            }),
        &mut section,
        rows.saturating_sub(PAGE_ROWS),
        &|| false,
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
    write_pages(
        store,
        source,
        rows[section.rows..].iter(),
        &mut section,
        0,
        &|| false,
    )?;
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
                    Some(super::read_content_value_with_hint(
                        store,
                        &pages[0].hash,
                        Some(pages[0].bytes),
                    )?),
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
    fn appended_transcript_sizes_match_the_serializer_and_budget() {
        use serde_json::json;
        let explicit = [
            "plain α".repeat(17_000),
            "\n".repeat(24_000),
            "\0\\\"🦀".repeat(17_000),
        ]
        .concat();
        for (text, result) in [
            ("ordinary".to_owned(), None),
            ("x".repeat(64 * 1024 - 1), Some(String::new())),
            (explicit.clone(), None),
            ("\t".repeat(14), Some(explicit.clone())),
            (explicit.clone(), Some(explicit.clone())),
        ] {
            let row: super::super::AppTranscriptMessage = serde_json::from_value(json!({
                "message_id": null, "timestamp_ms": i64::MIN, "phase": "final_answer",
                "role": "assistant", "text": text, "images": [], "streaming": false,
                "tool": {"name":"read_file", "call_id":"k", "args":{"a":[null, -0.0, "🦀"]},
                    "effective_args": null, "status": "done", "result": result,
                    "metadata":{"λ":[u64::MAX, "result\n"]}},
                "subagent": null, "turn_metrics":{"models":[],"output_tokens":null,"elapsed_ms":null}
            })).unwrap();
            let exact = serde_json::to_vec(&row).unwrap().len();
            for limit in [
                0,
                128,
                exact - 1,
                exact,
                exact + 1,
                SESSION_STORAGE_MAX_CACHE_BYTES,
            ] {
                assert_eq!(
                    transcript_append_bytes(&row, limit),
                    encoded_len(&row, limit)
                );
            }
            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStringExt;
                let mut row = row;
                row.images.push(proteus_contracts::domain::ImageRef {
                    id: "broken".into(),
                    name: "broken".into(),
                    mime_type: "image/png".into(),
                    path: std::ffi::OsString::from_vec(vec![0xff]).into(),
                });
                assert!(encoded_len(&row, SESSION_STORAGE_MAX_CACHE_BYTES).is_none());
                assert!(transcript_append_bytes(&row, SESSION_STORAGE_MAX_CACHE_BYTES).is_none());
            }
        }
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
    fn decoded_tool_strings_move_without_rebuilding_any_json_wire_fields() {
        for encode in [staged_row_value, appended_transcript_value] {
            let payload = "long tool content 🦀\t\n".repeat(8_192);
            let mut row: super::super::AppTranscriptMessage =
                serde_json::from_value(serde_json::json!({
                    "message_id":null,"timestamp_ms":-7,"phase":null,"role":"assistant",
                    "text":"short","images":[],"subagent":null,"streaming":false,
                    "tool":{"name":"write_file","call_id":"one","status":"done","result":"done",
                        "args":{"z":-0.0,"content":payload,"a":null},
                        "effective_args":payload,
                        "metadata":{"short":[false, null],"output":payload,"a":[]}}
                }))
                .unwrap();
            let tool = row.tool.as_mut().unwrap();
            let receivers = [
                &mut tool.args["content"],
                tool.effective_args.as_mut().unwrap(),
                &mut tool.metadata["output"],
            ];
            let owners = receivers.map(|value| {
                let serde_json::Value::String(text) = value else {
                    panic!("expected string");
                };
                text.shrink_to_fit();
                text.as_ptr()
            });
            let expected = serde_json::to_vec(&serde_json::to_value(&row).unwrap()).unwrap();
            let value = encode(row).unwrap();
            assert_eq!(serde_json::to_vec(&value).unwrap(), expected);
            let tool = &value["tool"];
            let values = [
                &tool["args"]["content"],
                &tool["effective_args"],
                &tool["metadata"]["output"],
            ];
            assert_eq!(values.map(|v| v.as_str().unwrap().as_ptr()), owners);
        }
    }

    #[test]
    fn tool_json_falls_back_for_nested_short_and_spare_values() {
        use serde_json::Value;
        for size in [
            0,
            TOOL_TEXT_MOVE_BYTES - 1,
            TOOL_TEXT_MOVE_BYTES,
            TOOL_TEXT_MOVE_BYTES + 1,
        ] {
            let mut value = Value::String("a".repeat(size));
            let moved = LargeJsonText::take(&mut value);
            assert_eq!(moved.is_some(), size >= TOOL_TEXT_MOVE_BYTES);
            if let Some(moved) = moved {
                moved.install(&mut value).unwrap();
            }
            assert_eq!(value.as_str().unwrap().len(), size);
        }
        let mut large = "t".repeat(TOOL_TEXT_MOVE_BYTES);
        let mut nested = serde_json::json!({"nested":[{"output":large}]});
        assert!(LargeJsonText::take(&mut nested).is_none());
        large.reserve_exact(2 * TOOL_TEXT_MOVE_BYTES);
        let mut spare = Value::String(large);
        assert!(LargeJsonText::take(&mut spare).is_none());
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
    fn deep_forward_seek_keeps_the_packed_plan_and_skips_unpacked_prefix() {
        let pages = (0..1_400)
            .map(|_| PageRef {
                hash: "a".repeat(64),
                rows: PAGE_ROWS,
                bytes: 256,
            })
            .collect();
        let mut section = Section {
            rows: 1_400 * PAGE_ROWS,
            pages,
            packs: vec![PackRef {
                first: 220,
                count: 4,
                hash: "b".repeat(64),
            }],
        };
        assert!(valid_section(&section));
        for (row, expected) in [
            (0, (0, 0, 1)),
            (11_111, (0, 0, 1)),
            (45_005, (0, 0, 1)),
            (69_999, (1_399, 69_950, 0)),
        ] {
            let (index, offset, spans) = section.read_start(row).unwrap();
            assert_eq!((index, offset, spans.len()), expected);
        }
        section.packs.clear();
        for (row, expected) in [
            (11_111, (222, 11_100)),
            (45_005, (900, 45_000)),
            (69_999, (1_399, 69_950)),
        ] {
            let (index, offset, spans) = section.read_start(row).unwrap();
            assert!(spans.is_empty());
            assert_eq!((index, offset), expected);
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
