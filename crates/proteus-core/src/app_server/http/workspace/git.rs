//! Bounded Git views and actions on the live session workspace.
mod command;
mod diff;
mod history;
mod ignore;
mod log;
mod remote;
mod revision;
mod show;
mod stash;
mod stats;
mod status;
mod write;

use std::{
    fs,
    path::{Component, Path, PathBuf},
};

use anyhow::{Result, bail, ensure};

pub(crate) use diff::diff;
pub(crate) use history::branches_json;
pub(crate) use ignore::{IgnoreTarget, ignore};
pub(crate) use log::{DEFAULT_LOG_ENTRIES, LogQuery, log_json};
pub(crate) use remote::{fetch, pull, push};
pub(crate) use revision::changes_refs;
pub(crate) use show::{commit_details, commit_diff, commit_inspector};
pub(crate) use stash::{stash, stash_pop, uncommit};
pub(crate) use status::{changes, changes_paths, changes_summary};
pub(crate) use write::{CommitOptions, Selection, checkout, commit, discard, stage, unstage};

use command::{os, read, run};

/// Text kept alive by borrowed fields until a display response is encoded.
fn compact_display_text(bytes: Vec<u8>) -> String {
    let mut text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => String::from_utf8_lossy(error.as_bytes()).into_owned(),
    };
    text.shrink_to_fit();
    text
}

fn repository(root: &Path) -> Result<bool> {
    let result = run(root, &["rev-parse", "--is-inside-work-tree"])?;
    Ok(result.success && result.bytes == b"true\n")
}

/// Keep absence of a worktree separate from a worktree with no commits.
struct WorktreeHead {
    head: Option<String>,
}

/// Both Git graph readers need these two facts; a single rev-parse yields
/// the worktree marker even when HEAD is unborn (exit status 1).
fn worktree_head(root: &Path) -> Result<Option<WorktreeHead>> {
    let output = run(
        root,
        &[
            "rev-parse",
            "--is-inside-work-tree",
            "--verify",
            "--quiet",
            "HEAD",
        ],
    )?;
    let Some(head) = output.bytes.strip_prefix(b"true\n") else {
        return Ok(None);
    };
    Ok(Some(WorktreeHead {
        head: output
            .success
            .then(|| String::from_utf8_lossy(head).trim().to_owned()),
    }))
}

fn require_repository(root: &Path) -> Result<()> {
    ensure!(
        repository(root)?,
        "session workspace is not a Git repository"
    );
    Ok(())
}

fn has_head(root: &Path) -> Result<bool> {
    Ok(run(root, &["rev-parse", "--verify", "--quiet", "HEAD"])?.success)
}

/// Absolute root of the working tree that contains the session cwd.
fn toplevel(root: &Path) -> Result<PathBuf> {
    let output = run(root, &["rev-parse", "--show-toplevel"])?.checked("rev-parse")?;
    decode_toplevel(&output.bytes)
}

fn decode_toplevel(bytes: &[u8]) -> Result<PathBuf> {
    let path = std::str::from_utf8(bytes)?;
    // Git supplies exactly one final newline. Other newlines may belong
    // to the repository path, including at the end of a Unix directory.
    Ok(PathBuf::from(path.strip_suffix('\n').unwrap_or(path)))
}

/// The empty tree in the repository's object format: the base of a root commit.
fn empty_tree(root: &Path) -> Result<String> {
    let output = run(root, &["hash-object", "-t", "tree", "--stdin"])?.checked("hash-object")?;
    Ok(String::from_utf8(output.bytes)?.trim().to_owned())
}

/// Location of the session cwd inside the repository, with a trailing `/`.
fn prefix(root: &Path) -> Result<String> {
    let prefix = run(root, &["rev-parse", "--show-prefix"])?;
    ensure!(
        prefix.success && !prefix.truncated,
        "cannot resolve Git workspace prefix"
    );
    decode_prefix(&prefix.bytes)
}

/// Worktree detection and session prefix from the same Git discovery.
fn worktree_prefix(root: &Path) -> Result<Option<String>> {
    const INSIDE: &[u8] = b"true\n";
    let output = read(
        root,
        &os(&["rev-parse", "--is-inside-work-tree", "--show-prefix"]),
        super::MAX_BYTES + INSIDE.len(),
    )?;
    let Some(prefix) = output.bytes.strip_prefix(INSIDE) else {
        return Ok(None);
    };
    ensure!(
        output.success && !output.truncated,
        "cannot resolve Git workspace prefix"
    );
    decode_prefix(prefix).map(Some)
}

fn decode_prefix(bytes: &[u8]) -> Result<String> {
    Ok(std::str::from_utf8(bytes)?
        .strip_suffix('\n')
        .unwrap_or_default()
        .to_owned())
}

/// Files of the workspace that Git does not ignore, relative to `root`:
/// tracked and untracked ones. `None` outside a repository; the flag
/// reports a listing cut at `limit` bytes.
pub(super) fn visible_files(root: &Path, limit: usize) -> Result<Option<VisibleFiles>> {
    if !repository(root)? {
        return Ok(None);
    }
    let output = read(
        root,
        &os(&[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
            "--deduplicate",
            "--",
            ".",
        ]),
        limit,
    )?;
    ensure!(
        output.success || output.truncated,
        "cannot list workspace files"
    );
    Ok(Some(VisibleFiles {
        bytes: output.bytes,
        truncated: output.truncated,
    }))
}

pub(super) struct VisibleFiles {
    bytes: Vec<u8>,
    pub(super) truncated: bool,
}

impl VisibleFiles {
    pub(super) fn paths(&self) -> impl Iterator<Item = &str> {
        complete_records(&self.bytes).filter_map(|path| std::str::from_utf8(path).ok())
    }
}

/// Borrow one fixed-width group. Each Git format owns its delimiters,
/// trailing-field rules and handling of incomplete records.
fn take_fields<'a, const N: usize>(
    mut fields: impl Iterator<Item = &'a str>,
) -> Option<[&'a str; N]> {
    let mut row = [""; N];
    for field in &mut row {
        *field = fields.next()?;
    }
    Some(row)
}

/// NUL-terminated records; an incomplete final record cut at the cap is dropped.
fn complete_records(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    let complete = bytes.iter().rposition(|b| *b == 0).map_or(0, |i| i + 1);
    bytes[..complete]
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
}

// Deleted files have no canonical leaf. Check every existing ancestor and reject
// lexical traversal before Git receives the original, literal workspace path.
pub(super) fn validate(root: &Path, relative: &str) -> Result<PathBuf> {
    ensure!(!relative.is_empty(), "a workspace path is required");
    let root = root.canonicalize()?;
    let mut path = root.clone();
    for part in Path::new(relative).components() {
        match part {
            Component::Normal(name) => path.push(name),
            Component::CurDir => continue,
            _ => bail!("workspace path must be relative and cannot contain '..'"),
        }
        match fs::symlink_metadata(&path) {
            Ok(_) => ensure!(
                path.canonicalize()?.starts_with(&root),
                "path is outside the session workspace"
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    ensure!(
        path != root,
        "a workspace path below the session root is required"
    );
    Ok(path)
}

/// A validated path in the normalized form passed to Git as a literal pathspec.
fn pathspec(root: &Path, relative: &str) -> Result<String> {
    validate(root, relative)?;
    Ok(Path::new(relative)
        .components()
        .filter_map(|part| match part {
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/"))
}
