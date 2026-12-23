//! A disposable, session-local copy of immutable canonical rows. It is not a
//! journal or a display cache. A read is only a candidate: either an authenticated
//! checkpoint or a matching response from the live writer must name its digest.
//! No path or offset is ever taken from an RPC or the checkpoint.
use super::{CanonicalMessage, SESSION_STORAGE_MAX_RECORD_BYTES, SessionId};
use crate::model_standard::{HistoryPages, history_message_sha256};
use anyhow::{Result, ensure};
use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{BufReader, BufWriter, Read, Write},
    os::unix::fs::MetadataExt,
    path::Path,
};

const FILE: &str = ".storage-resume-v1";
const MAX_ROWS: usize = 262_144;
const MAX_BYTES: usize = 512 << 20;
// Leave space for the envelope of an exceptional single row. Do not use
// this optimization to admit a row too large for ordinary paged resume.
const MAX_ROW: usize = SESSION_STORAGE_MAX_RECORD_BYTES - (1 << 20);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrefixReceipt {
    pub rows: usize,
    pub sha256: [u8; 32],
    pub bytes: usize,
}

/// Private fields keep the verified lengths and hashes bound to the exact
/// in-memory rows (including their anonymous backing) through admission.
pub struct LocalPrefix {
    receipt: PrefixReceipt,
    messages: Vec<CanonicalMessage>,
}

impl PrefixReceipt {
    pub fn matches(&self, history: &[CanonicalMessage]) -> Result<bool> {
        if self.rows == 0
            || self.rows > history.len()
            || self.rows > MAX_ROWS
            || self.bytes > MAX_BYTES
        {
            return Ok(false);
        }
        let mut digest = Context::new(&SHA256);
        for row in &history[..self.rows] {
            digest.update(&history_message_sha256(row)?);
        }
        Ok(digest.finish().as_ref() == self.sha256)
    }

    /// Publish at most one file, by atomic replacement. A simultaneous
    /// replacement can only turn another reader's offer into a cache miss.
    pub fn publish(dir: &Path, id: SessionId, history: &[CanonicalMessage]) -> Result<Self> {
        ensure!(
            (1..=MAX_ROWS).contains(&history.len()),
            "invalid prefix length"
        );
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        let mut out = BufWriter::with_capacity(128 << 10, temp.as_file_mut());
        out.write_all(id.as_bytes())?;
        let mut bytes = 0;
        let mut digest = Context::new(&SHA256);
        let mut buf = Vec::new();
        for row in history {
            buf.clear();
            // Single rows can be much larger than the normal page budget.
            struct Row<'a>(&'a mut Vec<u8>);
            impl Write for Row<'_> {
                fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                    if data.len() > MAX_ROW - self.0.len() {
                        return Err(std::io::Error::other("oversize prefix row"));
                    }
                    self.0.extend_from_slice(data);
                    Ok(data.len())
                }
                fn flush(&mut self) -> std::io::Result<()> {
                    Ok(())
                }
            }
            serde_json::to_writer(Row(&mut buf), row)?;
            bytes += 4 + buf.len();
            ensure!(bytes <= MAX_BYTES, "oversize prefix");
            digest.update(ring::digest::digest(&SHA256, &buf).as_ref());
            out.write_all(&(buf.len() as u32).to_le_bytes())?;
            out.write_all(&buf)?;
        }
        out.flush()?;
        drop(out);
        temp.persist(dir.join(FILE))?;
        Ok(Self {
            rows: history.len(),
            sha256: digest.finish().as_ref().try_into().unwrap(),
            bytes,
        })
    }
}

impl LocalPrefix {
    pub fn receipt(&self) -> PrefixReceipt {
        self.receipt
    }
    pub fn into_messages(self) -> Vec<CanonicalMessage> {
        self.messages
    }

    pub fn read(dir: &Path, id: SessionId) -> Result<Self> {
        use rustix::fs::{Mode, OFlags, open};
        let file = File::from(open(
            dir.join(FILE),
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        )?);
        let meta = file.metadata()?;
        ensure!(
            meta.is_file()
                && meta.nlink() == 1
                && meta.mode() & 0o077 == 0
                && meta.uid() == dir.metadata()?.uid(),
            "unsafe resume prefix"
        );
        let len = usize::try_from(meta.len())?;
        ensure!(
            len > 16 && len <= MAX_BYTES + 16,
            "invalid resume prefix size"
        );
        let mut input = BufReader::with_capacity(128 << 10, file);
        let mut session = [0; 16];
        input.read_exact(&mut session)?;
        ensure!(&session == id.as_bytes(), "different session prefix");
        let mut remaining = len - session.len();
        let mut digest = Context::new(&SHA256);
        let mut messages = Vec::new();
        let pages = HistoryPages::default();
        let mut buf = Vec::new();
        while remaining != 0 {
            ensure!(
                remaining > 4 && messages.len() < MAX_ROWS,
                "invalid prefix boundary"
            );
            let mut size = [0; 4];
            input.read_exact(&mut size)?;
            let size = u32::from_le_bytes(size) as usize;
            ensure!(
                size <= MAX_ROW && size <= remaining - 4,
                "invalid prefix row size"
            );
            remaining -= 4 + size;
            buf.resize(size, 0);
            input.read_exact(&mut buf)?;
            let (row, hash) = pages.read_prefix_row(&buf)?;
            digest.update(&hash);
            messages.push(row);
        }
        ensure!(input.read(&mut [0])? == 0, "prefix grew");
        Ok(Self {
            receipt: PrefixReceipt {
                rows: messages.len(),
                sha256: digest.finish().as_ref().try_into().unwrap(),
                bytes: len - 16,
            },
            messages,
        })
    }
}
