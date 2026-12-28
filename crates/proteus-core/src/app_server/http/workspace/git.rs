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
        Err(error) => lossy_display_text(error),
    };
    text.shrink_to_fit();
    text
}

#[cold]
fn lossy_display_text(error: std::string::FromUtf8Error) -> String {
    const MIN_VALID_PREFIX: usize = 128 * 1024;
    const MAX_SUFFIX: usize = 4 * 1024;
    let invalid = error.utf8_error();
    let start = invalid.valid_up_to();
    let bytes = error.into_bytes();
    let suffix = bytes.len() - start;
    let bytes = if start >= MIN_VALID_PREFIX && suffix <= MAX_SUFFIX {
        let end = start + invalid.error_len().unwrap_or(suffix);
        match reuse_single_lossy_suffix(bytes, start, end) {
            Ok(text) => return text,
            Err(bytes) => bytes,
        }
    } else {
        bytes
    };
    String::from_utf8_lossy(&bytes).into_owned()
}

fn reuse_single_lossy_suffix(
    mut bytes: Vec<u8>,
    start: usize,
    end: usize,
) -> Result<String, Vec<u8>> {
    // The standard validator gives a valid prefix and the length of the
    // first malformed sequence (max three bytes, including an incomplete
    // final sequence). A wholly valid suffix needs exactly one replacement.
    const REPLACEMENT: &[u8] = "\u{fffd}".as_bytes();
    let len = bytes.len();
    let extra = REPLACEMENT.len() - (end - start);
    if extra > bytes.capacity() - len || std::str::from_utf8(&bytes[end..]).is_err() {
        return Err(bytes);
    }
    // Do not allocate a second large UTF-8 string while the Git output
    // buffer is still live. Only the short suffix can move.
    bytes.resize(len + extra, 0);
    bytes.copy_within(end..len, start + REPLACEMENT.len());
    bytes[start..start + REPLACEMENT.len()].copy_from_slice(REPLACEMENT);
    Ok(String::from_utf8(bytes).expect("valid prefix, replacement and checked suffix"))
}

#[cfg(test)]
#[test]
fn git_lossy_display_reuses_only_a_proved_late_replacement() {
    for suffix in [
        &[0xff, b'x', 0, b'\n'][..],
        &[0xe0, 0xa0, b'x'][..],
        &[0xf0, 0x90, 0x80][..],
        &[0xff, b'x', 0xff, b'z'][..],
        &b"ordinary\0text"[..],
    ] {
        for slack in [0, 1, 2, 8, 8192] {
            let prefix = 140_000;
            let mut bytes = Vec::with_capacity(prefix + suffix.len() + slack);
            bytes.resize(prefix, b'x');
            bytes.extend_from_slice(suffix);
            let expected = String::from_utf8_lossy(&bytes).into_owned();
            let text = compact_display_text(bytes);
            assert_eq!(text, expected);
            assert_eq!(text.len(), text.capacity());
        }
    }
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

    // Bound raw bytes, not decoded paths: malformed UTF-8, empty records,
    // and unterminated path names cannot force an additional listing scan.
    pub(super) fn search_probe_records(&self) -> impl Iterator<Item = &[u8]> {
        const MAX_PROBE_BYTES: usize = 32 * 1024;
        complete_records(&self.bytes[..self.bytes.len().min(MAX_PROBE_BYTES)])
    }

    pub(super) fn lexical_directories(&self, canceled: &impl Fn() -> bool) -> Result<bool> {
        // Small or mostly flat listings don't build much directory state.
        if self.bytes.len() < 64 * 1024 {
            return Ok(false);
        }
        // Git can concatenate tracked and untracked runs. A bound at
        // either edge usually rejects mixed ordering without a full scan.
        let Some(end) = memchr::memrchr(0, &self.bytes) else {
            return Ok(false);
        };
        let mut next = None;
        for path in self.bytes[..end]
            .rsplit(|&byte| byte == 0)
            .filter(|path| !path.is_empty())
            .take(16)
        {
            if next.is_some_and(|next| path > next) {
                return Ok(false);
            }
            next = Some(path);
        }

        let mut previous: &[u8] = &[];
        let mut prior_parent = None;
        let mut parent_changes = 0;
        for (index, path) in complete_records(&self.bytes).enumerate() {
            if index % 256 == 0 {
                ensure!(!canceled(), "workspace search canceled");
            }
            if previous > path {
                return Ok(false);
            }
            if index < 64 {
                let parent = memchr::memrchr(b'/', path).map(|slash| &path[..slash]);
                parent_changes += usize::from(parent.is_some() && parent != prior_parent);
                prior_parent = parent;
            } else if index == 64 && parent_changes < 16 {
                return Ok(false);
            }
            previous = path;
        }
        // Invalid UTF-8 names are still filtered at the original decode boundary.
        // Discarding them can't change the confirmed order of the remaining rows.
        Ok(parent_changes >= 16)
    }
}

#[cfg(test)]
mod visible_path_tests {
    use super::{VisibleFiles, complete_records};

    #[test]
    fn nul_records_borrow_complete_ranges_and_leave_path_validation_to_callers() {
        let raw = b"\0one\0\0\xff two\0partial";
        let records = complete_records(raw).collect::<Vec<_>>();
        assert_eq!(records, [b"one".as_slice(), b"\xff two"]);
        assert_eq!(records[0].as_ptr(), raw[1..].as_ptr());
        assert_eq!(records[1].as_ptr(), raw[6..].as_ptr());
        assert!(complete_records(b"unterminated").next().is_none());
        assert!(complete_records(b"\0\0").next().is_none());
    }

    #[test]
    fn lexical_order_is_verified_on_complete_paths_and_cannot_hide_a_late_inversion() {
        let ranked = |bytes: Vec<u8>| VisibleFiles {
            bytes,
            truncated: true,
        };
        let mut bytes: Vec<u8> = (0..2_048)
            .flat_map(|i| format!("section-{i:05}/sub/ordinary-client-file.rs\0").into_bytes())
            .collect();
        bytes.extend_from_slice(b"ignored-partial");
        let mut complete = bytes.clone();
        complete.truncate(complete.len() - b"ignored-partial".len());
        let ordered = ranked(bytes);
        assert!(ordered.lexical_directories(&|| false).unwrap());
        assert!(ordered.lexical_directories(&|| true).is_err());
        complete.extend_from_slice(b"section-00000/sub/another-file.rs\0");
        assert!(!ranked(complete).lexical_directories(&|| false).unwrap());
        let mut interior = ordered.bytes.clone();
        let mid =
            memchr::memchr(0, &interior[interior.len() / 2..]).unwrap() + interior.len() / 2 + 1;
        interior.splice(mid..mid, b"section-00000/sub/interior.rs\0".iter().copied());
        assert!(!ranked(interior).lexical_directories(&|| false).unwrap());
        let flat = (0..3_048)
            .flat_map(|i| format!("ordinary-client-file-{i:05}.rs\0").into_bytes())
            .collect();
        assert!(!ranked(flat).lexical_directories(&|| false).unwrap());
    }

    #[test]
    fn search_probe_bounds_raw_bytes_before_decoding_or_completing_a_cut_row() {
        const CAP: usize = 32 * 1024;
        for truncated in [false, true] {
            let prefix = b"\0valid/prefix.rs\0invalid/\xff\0";
            let edge = b"last-complete\0";
            let mut bytes = prefix.to_vec();
            bytes.resize(CAP - edge.len() - 1, 0);
            bytes.extend_from_slice(edge);
            bytes.extend_from_slice(b"crosses-the-cap\0only-after-cap.rs\0unfinished");
            let listing = VisibleFiles { bytes, truncated };
            assert_eq!(
                listing.search_probe_records().collect::<Vec<_>>(),
                [
                    b"valid/prefix.rs".as_slice(),
                    b"invalid/\xff",
                    b"last-complete"
                ],
            );
            assert_eq!(
                listing.paths().collect::<Vec<_>>(),
                [
                    "valid/prefix.rs",
                    "last-complete",
                    "crosses-the-cap",
                    "only-after-cap.rs"
                ],
            );
        }
    }

    #[test]
    fn visible_paths_borrow_only_complete_individually_valid_names() {
        for prefix in [0, 1, 7, 8, 15, 16, 31, 32, 63, 64, 127] {
            let mut bytes = vec![b'x'; prefix];
            bytes.extend_from_slice(b"\0\0mixed\xff\0");
            let first = bytes.len();
            let unicode = "folder/проект\n🦀.rs";
            bytes.extend_from_slice(unicode.as_bytes());
            bytes.push(0);
            let last = bytes.len();
            bytes.extend_from_slice(b"small\0partial.txt");
            for truncated in [false, true] {
                let listing = VisibleFiles {
                    bytes: bytes.clone(),
                    truncated,
                };
                let actual: Vec<_> = listing.paths().collect();
                if prefix > 0 {
                    assert_eq!(actual[0], "x".repeat(prefix));
                }
                let valid = &actual[usize::from(prefix > 0)..];
                assert_eq!(valid, [unicode, "small"]);
                assert_eq!(valid[0].as_ptr(), listing.bytes[first..].as_ptr());
                assert_eq!(valid[1].as_ptr(), listing.bytes[last..].as_ptr());
            }
        }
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
    memchr::memchr_iter(0, bytes)
        .scan(0, |begin, end| {
            let record = &bytes[*begin..end];
            *begin = end + 1;
            Some(record)
        })
        .filter(|record| !record.is_empty())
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
