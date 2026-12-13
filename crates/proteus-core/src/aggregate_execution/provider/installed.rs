//! Fixed, build-approved fixture pair. Not a module installer or an OS sandbox.
use std::{
    fs::{OpenOptions, Permissions},
    io::{Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use ring::digest::{Context as Sha256, SHA256};

use super::Implementation;

const FOLD_SHA256: [u8; 32] = sha256_pin(env!("PROTEUS_LAB_AGGREGATE_FOLD_SHA256"));
const SORTED_SHA256: [u8; 32] = sha256_pin(env!("PROTEUS_LAB_AGGREGATE_SORTED_SHA256"));
const MAX_WORKER_BYTES: u64 = 128 * 1024 * 1024;

const fn sha256_pin(hex: &str) -> [u8; 32] {
    let hex = hex.as_bytes();
    let mut bytes = [0; 32];
    assert!(
        hex.len() == 64,
        "fixture pin requires 64 lowercase hex characters"
    );
    let mut i = 0;
    while i < hex.len() {
        let digit = match hex[i] {
            b'0'..=b'9' => hex[i] - b'0',
            b'a'..=b'f' => hex[i] - b'a' + 10,
            _ => panic!("fixture pin requires lowercase SHA-256 hex"),
        };
        bytes[i / 2] = (bytes[i / 2] << 4) | digit;
        i += 1;
    }
    bytes
}

const _: () = {
    let mut i = 0;
    while i < FOLD_SHA256.len() && FOLD_SHA256[i] == SORTED_SHA256[i] {
        i += 1;
    }
    assert!(
        i < FOLD_SHA256.len(),
        "fixture executable digests must differ"
    );
};

#[derive(Clone, Copy)]
struct Worker {
    name: &'static str,
    sha256: [u8; 32],
}

impl Worker {
    fn select(implementation: Implementation) -> Self {
        match implementation {
            Implementation::Fold => Self {
                name: "proteus-lab-aggregate-fold",
                sha256: FOLD_SHA256,
            },
            Implementation::Sorted => Self {
                name: "proteus-lab-aggregate-sorted",
                sha256: SORTED_SHA256,
            },
        }
    }

    fn stage(self, install: &Path, scratch: &Path) -> Result<PathBuf> {
        let source = install.join(self.name);
        let source = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&source)
            .with_context(|| format!("open installed fixture {}", self.name))?;
        let metadata = source.metadata()?;
        let mode = metadata.permissions().mode();
        ensure!(
            metadata.is_file() && mode & 0o222 == 0 && mode & 0o100 != 0,
            "installed fixture {} must be a read-only executable regular file",
            self.name
        );
        ensure!(
            (1..=MAX_WORKER_BYTES).contains(&metadata.len()),
            "installed fixture {} exceeds the bounded copy size or is empty",
            self.name
        );

        // Only bytes that match the build pin can be made executable. Launch a
        // private copy, not a second path lookup in the mutable install directory.
        // Scratch is not a barrier against another process of the same uid.
        let staged = scratch.join(self.name);
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&staged)?;
        let mut hash = Sha256::new(&SHA256);
        let mut remaining = source.take(MAX_WORKER_BYTES + 1);
        let mut buffer = [0_u8; 8192];
        loop {
            let count = remaining.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            hash.update(&buffer[..count]);
            output.write_all(&buffer[..count])?;
        }
        ensure!(
            remaining.limit() > 0,
            "installed fixture grew beyond copy size"
        );
        ensure!(
            hash.finish().as_ref() == self.sha256.as_slice(),
            "digest mismatch for installed fixture {}",
            self.name
        );
        output.set_permissions(Permissions::from_mode(0o500))?;
        Ok(staged)
    }
}

pub(super) fn stage(
    implementation: Implementation,
    host: &Path,
    scratch: &Path,
) -> Result<PathBuf> {
    let install = host
        .parent()
        .context("aggregate host has no install directory")?;
    Worker::select(implementation).stage(install, scratch)
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::symlink};

    use ring::digest::digest;

    use super::*;

    #[test]
    fn staging_marks_only_build_approved_bytes_executable() -> Result<()> {
        let install = tempfile::tempdir()?;
        let scratch = tempfile::tempdir()?;
        let bytes = b"pinned fixture bytes";
        let worker = Worker {
            name: "fixture",
            sha256: digest(&SHA256, bytes).as_ref().try_into()?,
        };
        let source = install.path().join(worker.name);
        let failure = |message: &str| {
            let scratch = tempfile::tempdir().unwrap();
            let error = worker.stage(install.path(), scratch.path()).unwrap_err();
            assert!(error.to_string().contains(message), "{error:#}");
            let bad_path = scratch.path().join(worker.name);
            if let Ok(meta) = fs::metadata(bad_path) {
                assert_eq!(meta.permissions().mode() & 0o111, 0);
            }
        };

        failure("open installed");
        fs::write(&source, bytes)?;
        fs::set_permissions(&source, Permissions::from_mode(0o755))?;
        failure("read-only executable regular file");
        fs::set_permissions(&source, Permissions::from_mode(0o555))?;
        let staged = worker.stage(install.path(), scratch.path())?;
        assert_eq!(fs::read(&staged)?.as_slice(), bytes.as_slice());
        assert_eq!(fs::metadata(staged)?.permissions().mode() & 0o777, 0o500);

        fs::remove_file(&source)?;
        let target = install.path().join("target");
        fs::write(&target, bytes)?;
        fs::set_permissions(&target, Permissions::from_mode(0o555))?;
        symlink(target, &source)?;
        failure("open installed");

        fs::remove_file(&source)?;
        fs::write(&source, b"not the approved bytes")?;
        fs::set_permissions(&source, Permissions::from_mode(0o555))?;
        failure("digest mismatch");
        Ok(())
    }
}
