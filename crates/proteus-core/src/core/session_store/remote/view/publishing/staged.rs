//! Rewindable rows for an immutable display revision, independent of the
//! disposable cache. The offset table and digests never leave this process.
use super::super::{
    AppTranscriptMessage, AppTranscriptPage, CachedTranscriptPage, DisplayRows, TranscriptRowRef,
    cache,
};
use crate::core::session_read_cache::TranscriptWindow;
use ring::digest::{Digest, SHA256, digest};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{BufWriter, Read, Seek, SeekFrom, Write},
    ops::Range,
    sync::Mutex,
};

pub(in super::super) struct Staged {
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
        Some(Self {
            file: Mutex::new(file.into_inner().ok()?),
            offsets,
            users,
            tools,
        })
    }

    pub(in super::super) fn len(&self) -> usize {
        self.offsets.len()
    }

    pub(in super::super) fn read(&self, index: usize) -> Option<AppTranscriptMessage> {
        let &(start, bytes, expected) = self.offsets.get(index)?;
        let mut data = vec![0; bytes];
        {
            let mut file = self.file.lock().ok()?;
            file.seek(SeekFrom::Start(start as u64)).ok()?;
            file.read_exact(&mut data).ok()?;
        }
        if digest(&SHA256, &data).as_ref() != expected.as_ref() {
            return None;
        }
        serde_json::from_slice(&data).ok()
    }

    pub(in super::super) fn range(&self, range: Range<usize>) -> Option<Vec<AppTranscriptMessage>> {
        range.map(|index| self.read(index)).collect()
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
