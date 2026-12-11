//! One commit of the history: metadata, changed files and its patch.
use std::{
    borrow::Cow,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;

use super::{
    super::{MAX_BYTES, MAX_ENTRIES},
    command::{os, read, run},
    complete_records,
    diff::Diff,
    empty_tree,
    history::{DETAIL_COMMIT_FORMAT, parse_commit_time},
    prefix,
    stats::{parse_matching_numstat, parse_numstat},
};

#[derive(Serialize)]
struct CommitSummary {
    hash: String,
    short: String,
    summary: String,
    body: String,
    author: String,
    email: String,
    time: i64,
    parents: Vec<String>,
    prefix: String,
    files: Vec<CommitFile>,
    files_truncated: bool,
}

#[derive(Serialize)]
pub(crate) struct CommitDetails {
    #[serde(flatten)]
    summary: CommitSummary,
    patch: String,
    truncated: bool,
}

#[derive(Serialize)]
pub(crate) struct CommitInspector {
    commit_summary: CommitSummary,
}

#[derive(Serialize)]
struct CommitFile {
    path: String,
    original: Option<String>,
    status: &'static str,
    added: Option<u64>,
    deleted: Option<u64>,
}

const DIFF_FLAGS: [&str; 5] = ["diff", "-M", "--no-color", "--no-ext-diff", "--no-textconv"];

/// Metadata and diff of a commit against its first parent (a root commit
/// against the empty tree). Paths are relative to the repository root.
pub(crate) fn commit_details(root: &Path, hash: &str) -> Result<CommitDetails> {
    let (summary, (patch, truncated)) = read_commit(root, hash, aggregate_patch)?;
    Ok(CommitDetails {
        summary,
        patch,
        truncated,
    })
}

pub(crate) fn commit_inspector(root: &Path, hash: &str) -> Result<CommitInspector> {
    let (commit_summary, ()) = read_commit(root, hash, |_, _, _| Ok(()))?;
    Ok(CommitInspector { commit_summary })
}

fn read_commit<P>(
    root: &Path,
    hash: &str,
    project_patch: impl FnOnce(&Path, &str, &str) -> Result<P>,
) -> Result<(CommitSummary, P)> {
    let (top, hash, parents) = resolve(root, hash, |parents| {
        parents.map(str::to_owned).collect::<Vec<_>>()
    })?;
    let output = run(
        root,
        &[
            "log",
            "-1",
            "--no-show-signature",
            DETAIL_COMMIT_FORMAT,
            &hash,
            "--",
        ],
    )?
    .checked("log")?;
    let mut body = match String::from_utf8(output.bytes) {
        Ok(text) => text,
        Err(error) => String::from_utf8_lossy(error.as_bytes()).into_owned(),
    };
    let mut fields = body.splitn(6, '\0');
    let [
        Some(short),
        Some(author),
        Some(email),
        Some(time),
        Some(summary),
        Some(message),
    ] = std::array::from_fn(|_| fields.next())
    else {
        bail!("invalid Git commit record");
    };
    let message_start = body.len() - message.len();
    let message_end = message_start + message.trim_end().len();
    let (short, author, email, time, summary) = (
        short.to_owned(),
        author.to_owned(),
        email.to_owned(),
        parse_commit_time(time),
        summary.to_owned(),
    );
    // The response needs only the message. Move the captured buffer into it
    // instead of retaining the Git record through the diff and copying it.
    body.truncate(message_end);
    drop(body.drain(..message_start));
    body.shrink_to_fit();
    let base = diff_base(root, parents.first().map(String::as_str))?;
    let (files, files_truncated) = files(&top, &base, &hash)?;
    let projected = project_patch(&top, &base, &hash)?;
    Ok((
        CommitSummary {
            short,
            summary,
            body,
            author,
            email,
            // Preserve diff/files error precedence over malformed timestamps.
            time: time.context("invalid Git commit time")?,
            prefix: prefix(root)?,
            hash,
            parents,
            files,
            files_truncated,
        },
        projected,
    ))
}

fn aggregate_patch(top: &Path, base: &str, hash: &str) -> Result<(String, bool)> {
    let mut args = DIFF_FLAGS.to_vec();
    args.extend([base, hash, "--"]);
    let patch = read(top, &os(&args), MAX_BYTES)?.checked_or_truncated("diff")?;
    let mut bytes = patch.bytes;
    if patch.truncated {
        // Cut at a line boundary so clients never see half a line.
        bytes.truncate(bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1));
    }
    Ok((
        match String::from_utf8(bytes) {
            Ok(mut text) => {
                // Move valid output, but don't retain the reader's spare
                // capacity after truncating at the last complete line.
                text.shrink_to_fit();
                text
            }
            Err(error) => String::from_utf8_lossy(error.as_bytes()).into_owned(),
        },
        patch.truncated,
    ))
}

/// The diff of one repository-relative file in a commit, shaped like `/workspace/diff`.
pub(crate) fn commit_diff(root: &Path, hash: &str, path: String) -> Result<Diff> {
    ensure!(!path.is_empty(), "a repository path is required");
    ensure!(
        Path::new(&path)
            .components()
            .all(|part| matches!(part, Component::Normal(_))),
        "commit path must be relative to the repository root and cannot contain '..'"
    );
    let (top, hash, parent) = resolve(root, hash, |mut parents| parents.next().map(str::to_owned))?;
    let base = diff_base(root, parent.as_deref())?;
    let mut args = DIFF_FLAGS.to_vec();
    args.extend([base.as_ref(), hash.as_str(), "--", path.as_str()]);
    let output = read(&top, &os(&args), MAX_BYTES)?;
    if output.success && !output.truncated && output.bytes.is_empty() {
        return Ok(Diff::unavailable(path));
    }
    Diff::unavailable(path).classify(output)
}

/// Resolve the commit once; only the detail card needs the entire parent list.
fn resolve<T>(
    root: &Path,
    hash: &str,
    project_parents: impl FnOnce(std::str::SplitWhitespace<'_>) -> T,
) -> Result<(PathBuf, String, T)> {
    ensure!(
        (4..=64).contains(&hash.len()) && hash.bytes().all(|b| b.is_ascii_hexdigit()),
        "commit hash must be 4 to 64 hexadecimal digits"
    );
    let top = commit_worktree(root)?;
    let revision = format!("{hash}^{{commit}}");
    let output = run(root, &["rev-parse", "--verify", "--quiet", &revision])?;
    ensure!(output.success, "unknown commit: {hash}");
    let full = String::from_utf8_lossy(&output.bytes).trim().to_owned();
    let output = run(root, &["log", "-1", "--format=%P", &full, "--"])?.checked("log")?;
    let parents = project_parents(String::from_utf8_lossy(&output.bytes).split_whitespace());
    Ok((top, full, parents))
}

fn commit_worktree(root: &Path) -> Result<PathBuf> {
    const INSIDE: &[u8] = b"true\n";
    let output = read(
        root,
        &os(&["rev-parse", "--is-inside-work-tree", "--show-toplevel"]),
        MAX_BYTES + INSIDE.len(),
    )?;
    ensure!(
        output.bytes.starts_with(INSIDE),
        "session workspace is not a Git repository"
    );
    let output = output.checked("rev-parse")?;
    // The root can contain newlines; split off only the leading status.
    let top = std::str::from_utf8(&output.bytes[INSIDE.len()..])?;
    Ok(PathBuf::from(top.trim_end_matches('\n')))
}

fn diff_base<'a>(root: &Path, parent: Option<&'a str>) -> Result<Cow<'a, str>> {
    match parent {
        Some(parent) => Ok(Cow::Borrowed(parent)),
        None => empty_tree(root).map(Cow::Owned),
    }
}

fn files(top: &Path, base: &str, hash: &str) -> Result<(Vec<CommitFile>, bool)> {
    let mut args = DIFF_FLAGS.to_vec();
    args.extend(["--numstat", "-z", base, hash, "--"]);
    let numstat = read(top, &os(&args), MAX_BYTES)?;
    args.truncate(DIFF_FLAGS.len());
    args.extend(["--name-status", "-z", base, hash, "--"]);
    let output = read(top, &os(&args), MAX_BYTES)?.checked_or_truncated("diff")?;
    let mut truncated = output.truncated;
    let mut files = Vec::new();
    let mut records = complete_records(&output.bytes).map(String::from_utf8_lossy);
    while let Some(code) = records.next() {
        let renamed = code.starts_with(['R', 'C']);
        let original = if renamed { records.next() } else { None };
        let Some(path) = records.next() else { break };
        if files.len() == MAX_ENTRIES {
            truncated = true;
            break;
        }
        files.push(CommitFile {
            status: match code.as_bytes().first() {
                Some(b'A') | Some(b'C') => "added",
                Some(b'D') => "deleted",
                Some(b'R') => "renamed",
                _ => "modified",
            },
            original: original.map(|original| original.into_owned()),
            path: path.into_owned(),
            added: None,
            deleted: None,
        });
    }
    // Git may return many more numstat rows than this bounded card displays.
    let counts = if truncated {
        let visible: std::collections::HashSet<_> =
            files.iter().map(|file| file.path.as_str()).collect();
        parse_matching_numstat(&numstat.bytes, |path| visible.contains(path))
    } else {
        parse_numstat(&numstat.bytes)
    };
    for file in &mut files {
        if let Some(Some((added, deleted))) = counts.get(file.path.as_str()) {
            file.added = Some(*added);
            file.deleted = Some(*deleted);
        }
    }
    Ok((files, truncated))
}
