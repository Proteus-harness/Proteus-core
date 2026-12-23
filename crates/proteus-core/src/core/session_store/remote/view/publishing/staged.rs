//! Rewindable rows for an immutable display revision, independent of the
//! disposable cache. The offset table and digests never leave this process.
use super::super::{
    AppTranscriptMessage, AppTranscriptPage, CachedTranscriptPage, DisplayRows, TranscriptRowRef,
    cache,
};
use crate::core::session_read_cache::TranscriptWindow;
use ring::digest::{Digest, SHA256, digest};
#[cfg(unix)]
use std::os::unix::fs::FileExt;
use std::{
    collections::BTreeMap,
    fs::File,
    io::{BufWriter, Write},
    ops::Range,
};
#[cfg(not(unix))]
use std::{
    io::{Read, Seek, SeekFrom},
    sync::Mutex,
};

pub(in super::super) struct Staged {
    #[cfg(unix)]
    file: File,
    #[cfg(not(unix))]
    file: Mutex<File>,
    offsets: Vec<(usize, usize, Digest)>,
    pub(super) users: Vec<usize>,
    pub(in super::super) tools: BTreeMap<String, usize>,
}

impl Staged {
    pub(super) fn exceeds_budget(rows: &DisplayRows) -> bool {
        const HOT: usize = 8 * 1024 * 1024;
        let small = match rows {
            DisplayRows::Full(rows) => crate::json_size::encoded_len(rows, HOT),
            DisplayRows::Text(rows) => crate::json_size::encoded_len(rows, HOT),
        };
        small.is_none()
    }

    pub(super) fn write(rows: &DisplayRows) -> Option<Self> {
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
            bytes.clear();
            serde_json::to_writer(&mut bytes, &row).ok()?;
            let end = start.checked_add(bytes.len())?;
            if end > 512 * 1024 * 1024 {
                return None;
            }
            if let TranscriptRowRef::Full(row) = &row
                && let Some(tool) = &row.tool
                && cache::accepted(&tool.name, &tool.status)
            {
                tools.insert(tool.name.clone(), index);
            }
            if row.preview_input().0 {
                users.push(index);
            }
            offsets.push((start, bytes.len(), digest(&SHA256, &bytes)));
            file.write_all(&bytes).ok()?;
            start = end;
        }
        let file = file.into_inner().ok()?;
        #[cfg(not(unix))]
        let file = Mutex::new(file);
        Some(Self {
            file,
            offsets,
            users,
            tools,
        })
    }

    pub(in super::super) fn len(&self) -> usize {
        self.offsets.len()
    }

    pub(in super::super) fn read(&self, index: usize) -> Option<AppTranscriptMessage> {
        self.read_with_scratch(index, &mut Vec::new())
    }

    fn read_with_scratch(
        &self,
        index: usize,
        scratch: &mut Vec<u8>,
    ) -> Option<AppTranscriptMessage> {
        let &(start, bytes, expected) = self.offsets.get(index)?;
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
        // A streaming cache writer and foreground pages share this immutable
        // handle. Positional reads avoid serializing unrelated rows through a
        // cursor lock and save a separate seek per row.
        #[cfg(unix)]
        self.file.read_exact_at(data, start as u64).ok()?;
        #[cfg(not(unix))]
        {
            let mut file = self.file.lock().ok()?;
            file.seek(SeekFrom::Start(start as u64)).ok()?;
            file.read_exact(data).ok()?;
        }
        if digest(&SHA256, data).as_ref() != expected.as_ref() {
            return None;
        }
        serde_json::from_slice(data).ok()
    }

    pub(in super::super) fn iter_range(
        &self,
        range: Range<usize>,
    ) -> impl Iterator<Item = Option<AppTranscriptMessage>> + '_ {
        let mut scratch = Vec::new();
        range.map(move |index| self.read_with_scratch(index, &mut scratch))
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

    pub(super) fn page(&self, window: TranscriptWindow, revision: &str) -> CachedTranscriptPage {
        let mut range = window.range(self.len())?;
        if window.has_byte_limit() {
            let mut budget = 4 * 1024 * 1024usize;
            for index in range.clone().rev() {
                let Some(left) = budget.checked_sub(self.offsets[index].1) else {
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

    #[test]
    fn staged_ranges_leave_the_shared_file_cursor_untouched() {
        let mut file = tempfile::tempfile().unwrap();
        let mut cursor = file.try_clone().unwrap();
        let rows = ["first row", "middle row", "last row"];
        let offsets = rows
            .iter()
            .map(|text| {
                let row = AppTranscriptMessage {
                    message_id: None,
                    timestamp_ms: None,
                    phase: None,
                    role: "user".into(),
                    text: (*text).into(),
                    images: vec![],
                    tool: None,
                    subagent: None,
                    streaming: false,
                    turn_metrics: None,
                };
                let bytes = serde_json::to_vec(&row).unwrap();
                let start = file.stream_position().unwrap() as usize;
                file.write_all(&bytes).unwrap();
                (start, bytes.len(), digest(&SHA256, &bytes))
            })
            .collect();
        cursor.seek(SeekFrom::Start(7)).unwrap();
        let archive = Staged {
            file,
            offsets,
            users: Vec::new(),
            tools: BTreeMap::new(),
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
}
