//! Reused spill rows only. Connections share a byte limit, never data or keys.
use super::{Body, INLINE_BYTES, Row};
use serde_json::Value;
use std::{
    io::{self, Write},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
};

const PER_BASE: usize = 4 * 1024 * 1024 - INLINE_BYTES;
static AVAILABLE: AtomicUsize = AtomicUsize::new(12 * 1024 * 1024);
// Allow for the Arc header, boxed slice, budget pointer and allocation overhead.
const OVERHEAD: usize = 64;

pub(super) struct Packed {
    json: Box<[u8]>,
    available: &'static AtomicUsize,
}

impl Drop for Packed {
    fn drop(&mut self) {
        self.available.fetch_add(self.charge(), Relaxed);
    }
}

impl Packed {
    pub(super) fn charge(&self) -> usize {
        self.json.len() + OVERHEAD
    }

    fn new(value: &Value, len: usize, available: &'static AtomicUsize) -> Option<Self> {
        let mut left = available.load(Relaxed);
        loop {
            let next = left.checked_sub(len + OVERHEAD)?;
            match available.compare_exchange_weak(left, next, Relaxed, Relaxed) {
                Ok(_) => break,
                Err(actual) => left = actual,
            }
        }
        // len comes from the local segment writer. Serialize the already
        // materialized value, never unverified bytes from the backing file.
        let mut packed = Self {
            json: vec![0; len].into_boxed_slice(),
            available,
        };
        let mut dest = &mut packed.json[..];
        serde_json::to_writer(&mut dest, value).ok()?;
        dest.is_empty().then_some(packed)
    }

    pub(super) fn load(&self) -> serde_json::Result<Value> {
        serde_json::from_slice(&self.json)
    }

    pub(super) fn matches(&self, value: &Value) -> bool {
        // Exact JSON, including the sign of zero. Different object order is
        // only a cache miss. Do not allocate a second copy of the whole row.
        struct Check<'a>(&'a [u8]);
        impl Write for Check<'_> {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0 = self.0.strip_prefix(buf).ok_or(io::ErrorKind::InvalidData)?;
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut check = Check(&self.json);
        serde_json::to_writer(&mut check, value).is_ok() && check.0.is_empty()
    }
}

pub(super) fn promote(rows: &mut [Row], values: &[Value]) {
    let used: usize = rows
        .iter()
        .map(|row| match &row.body {
            Body::Packed(data) => data.charge(),
            _ => 0,
        })
        .sum();
    let mut left = PER_BASE.saturating_sub(used);
    for (row, value) in rows.iter_mut().zip(values) {
        // New rows still have IndexOnly. Only a range reused from the
        // previous revision can have a Disk body at this point.
        if let Body::Disk(_, _, len) = &row.body
            && *len <= INLINE_BYTES
            && *len + OVERHEAD <= left
            && let Some(data) = Packed::new(value, *len, &AVAILABLE)
        {
            left -= data.charge();
            row.body = Body::Packed(Arc::new(data));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v1::history::reference::{HistoryRef, Scope, digest, retain};
    use anyhow::Result;
    use proteus_kernel_contracts::process_module::ProcessComponentExportRef;
    use serde_json::json;

    #[test]
    fn packed_bytes_are_charged_once_until_the_last_reference_and_fail_closed() -> Result<()> {
        static FREE: AtomicUsize = AtomicUsize::new(0);
        let value = json!({"nested": ["π\n\"", -0.0, u64::MAX, null, false]});
        let n = serde_json::to_vec(&value)?.len();
        let limit = n + OVERHEAD + 1;
        FREE.store(limit, Relaxed);
        for wrong in [n - 1, n + 1] {
            assert!(Packed::new(&value, wrong, &FREE).is_none());
            assert_eq!(FREE.load(Relaxed), limit);
        }
        let data = Arc::new(Packed::new(&value, n, &FREE).unwrap());
        assert_eq!(FREE.load(Relaxed), 1);
        assert!(Packed::new(&value, n, &FREE).is_none());
        assert!(data.matches(&value));
        assert_eq!(digest(&data.load()?), digest(&value));
        let mut changed = value.clone();
        changed["nested"][1] = json!(0.0);
        assert!(!data.matches(&changed));
        let mut row = Row::new(&value);
        row.body = Body::Packed(data);
        let saved = row.clone();
        drop(row);
        assert_eq!(FREE.load(Relaxed), 1);
        assert_eq!(
            Row::outgoing(&changed, Some(&saved)).digest,
            digest(&changed)
        );
        drop(saved);
        assert_eq!(FREE.load(Relaxed), limit);
        Ok(())
    }

    #[test]
    fn only_reused_spill_rows_are_packed_within_the_base_limit() -> Result<()> {
        let values = vec![json!("x".repeat(420 * 1024)); 12];
        let mut rows: Vec<_> = values.iter().map(Row::new).collect();
        retain(&mut rows, &values, "workflow")?;
        assert!(matches!(rows[0].body, Body::Inline(_)));
        assert!(rows[1..].iter().all(|r| matches!(r.body, Body::Disk(..))));
        retain(&mut rows, &values, "session_storage")?;
        assert!(rows[1..].iter().all(|r| matches!(r.body, Body::Disk(..))));
        for _ in 0..2 {
            retain(&mut rows, &values, "workflow")?;
            let bytes: usize = rows
                .iter()
                .map(|r| match &r.body {
                    Body::Packed(p) => p.charge(),
                    _ => 0,
                })
                .sum();
            assert!(bytes > 0 && bytes <= PER_BASE);
            assert!(matches!(rows.last().unwrap().body, Body::Disk(..)));
        }
        Ok(())
    }

    #[test]
    fn promotion_and_disk_only_peer_interoperate_and_still_detect_disk_corruption() -> Result<()> {
        use std::io::{Seek, SeekFrom};
        let scope = Scope([19; 16]);
        let export = ProcessComponentExportRef::new("hook", "example");
        let values = json!(["x".repeat(340 * 1024), {"body":"z".repeat(220 * 1024),"meta":[-0.0]}]);
        let mut wire = values.clone();
        let initial = HistoryRef::encode(scope, None, &export, "seed", &mut wire, true)?;
        let peer = HistoryRef::decode(scope, None, &export, "seed", &mut wire, true)?;
        let mut wire = values.clone();
        let hot = HistoryRef::encode(scope, Some(&initial), &export, "second", &mut wire, true)?;
        assert!(matches!(hot.rows[1].body, Body::Packed(_)));
        let cold = HistoryRef::decode(scope, Some(&peer), &export, "second", &mut wire, false)?;
        assert!(matches!(cold.rows[1].body, Body::Disk(..)));
        let mut wire = values.clone();
        let sent = HistoryRef::encode(scope, Some(&cold), &export, "third", &mut wire, false)?;
        let mut other = values.clone();
        let advanced = HistoryRef::encode(scope, Some(&hot), &export, "third", &mut other, true)?;
        assert_eq!(wire, other);
        assert_eq!(sent.revision, advanced.revision);
        HistoryRef::decode(scope, Some(&hot), &export, "third", &mut wire, false)?;
        assert_eq!(serde_json::to_vec(&wire)?, serde_json::to_vec(&values)?);

        let Body::Disk(segment, offset, _) = &cold.rows[1].body else {
            panic!()
        };
        {
            let mut cursor = segment.reader.lock().unwrap();
            let file = cursor.reader.get_mut();
            file.seek(SeekFrom::Start((*offset + 512) as u64))?;
            file.write_all(b"q")?;
        }
        let mut wire = values.clone();
        HistoryRef::encode(scope, Some(&hot), &export, "next", &mut wire, true)?;
        let error = HistoryRef::decode(scope, Some(&cold), &export, "next", &mut wire, true)
            .err()
            .unwrap();
        assert!(error.to_string().contains("history spool content mismatch"));
        Ok(())
    }
}
