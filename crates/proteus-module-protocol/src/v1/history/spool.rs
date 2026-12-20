//! Private, unnamed files; no file identifiers or paths cross the RPC boundary.
use std::{
    fs::File,
    io::{self, Read},
};

use serde_json::Value;

pub(super) fn create() -> io::Result<File> {
    // On Linux /tmp is often tmpfs. Prefer disk when the runtime has not
    // selected a temp directory. A sandbox may only expose its private /tmp.
    #[cfg(target_os = "linux")]
    if std::env::var_os("TMPDIR").is_none() {
        match tempfile::tempfile_in("/var/tmp") {
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound
                        | io::ErrorKind::PermissionDenied
                        | io::ErrorKind::ReadOnlyFilesystem
                ) => {}
            result => return result,
        }
    }
    tempfile::tempfile()
}

/// Bound the extra encoded copy even for a single very large tool output.
pub(super) fn read_json(
    reader: &mut impl Read,
    len: usize,
    scratch: &mut Vec<u8>,
) -> anyhow::Result<Value> {
    if len <= 512 * 1024 {
        scratch.resize(len, 0);
        reader.read_exact(scratch)?;
        return Ok(serde_json::from_slice(scratch)?);
    }
    let mut row = reader.take(len as u64);
    let value = serde_json::from_reader(&mut row)?;
    anyhow::ensure!(row.limit() == 0, "truncated history spool");
    Ok(value)
}
