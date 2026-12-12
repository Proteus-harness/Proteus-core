//! A report owns a bounded snapshot, including every originating execution ID.
//! No source file is renamed, removed, or needed to reopen a published report.
use std::{
    collections::HashSet,
    fs::{File, OpenOptions},
    io::{ErrorKind, Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use proteus_contracts::app_protocol::execution::{
    EXECUTION_REPORT_FORMAT, ExecutionReport, ExecutionReportRow, MAX_REPORT_ROWS,
    report_checksum_input,
};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use uuid::Uuid;

use crate::{aggregate_execution::check_directory, digest_hex::json_sha256_hex};

const MAX_BYTES: usize = 32 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Artifact {
    format: String,
    report: ExecutionReport,
}

fn destination(root: &Path, report_id: Uuid) -> PathBuf {
    root.join(format!("execution-report-{report_id}.json"))
}

fn checksum(id: Uuid, rows: &[ExecutionReportRow]) -> Result<String> {
    json_sha256_hex(&report_checksum_input(id, rows))
}

pub(super) fn read(root: &Path, id: Uuid) -> Result<Option<ExecutionReport>> {
    if !super::super::unix::present(root)? {
        return Ok(None);
    }
    check_directory(root)?;
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(destination(root, id))
    {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("open execution report"),
    };
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file()
            && metadata.permissions().mode() & 0o077 == 0
            && metadata.len() <= MAX_BYTES as u64,
        "expected a bounded private report file"
    );
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MAX_BYTES, "report exceeds the byte limit");
    let artifact: Artifact = serde_json::from_slice(&bytes)?;
    let report = artifact.report;
    let mut ids = HashSet::new();
    ensure!(
        artifact.format == EXECUTION_REPORT_FORMAT
            && report.report_id == id
            && (1..=MAX_REPORT_ROWS).contains(&report.rows.len())
            && report.rows.iter().all(|row| {
                !row.execution_id.into_uuid().is_nil() && ids.insert(row.execution_id)
            })
            && report.sha256 == checksum(id, &report.rows)?,
        "invalid execution report"
    );
    Ok(Some(report))
}

/// A canceled writer drops its private temporary file. Publication requires the
/// owning stream to consume its terminal frame, and never overwrites a winner.
pub(super) struct Staged {
    root: PathBuf,
    directory: File,
    file: NamedTempFile,
    pub report: ExecutionReport,
}

impl Staged {
    pub(super) fn prepare(root: PathBuf, id: Uuid, rows: Vec<ExecutionReportRow>) -> Result<Self> {
        check_directory(&root)?;
        let artifact = Artifact {
            format: EXECUTION_REPORT_FORMAT.to_owned(),
            report: ExecutionReport {
                report_id: id,
                sha256: checksum(id, &rows)?,
                rows,
            },
        };
        let bytes = serde_json::to_vec(&artifact)?;
        ensure!(bytes.len() <= MAX_BYTES, "report exceeds the byte limit");
        let directory = File::open(&root)?;
        let mut file = NamedTempFile::new_in(&root)?;
        file.write_all(&bytes)?;
        file.as_file().sync_all()?;
        Ok(Self {
            root,
            directory,
            file,
            report: artifact.report,
        })
    }

    pub(super) fn publish(self) -> Result<(ExecutionReport, bool)> {
        let id = self.report.report_id;
        check_directory(&self.root)?;
        match self.file.persist_noclobber(destination(&self.root, id)) {
            Ok(_) => {
                self.directory
                    .sync_all()
                    .context("sync published execution report")?;
                Ok((self.report, true))
            }
            Err(error) if error.error.kind() == ErrorKind::AlreadyExists => {
                let existing = read(&self.root, id)?.context("winning report disappeared")?;
                Ok((existing, false))
            }
            Err(error) => Err(error.error).context("publish execution report"),
        }
    }
}
