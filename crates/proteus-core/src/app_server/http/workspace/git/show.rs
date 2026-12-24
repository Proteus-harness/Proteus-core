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
    history::{DETAIL_COMMIT_FORMAT, DETAIL_WITH_PARENTS_FORMAT, parse_commit_time},
    prefix,
    stats::visible_numstat,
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
    let (top, hash) = resolve_commit(root, hash)?;
    let output = commit_metadata(root, &hash, DETAIL_WITH_PARENTS_FORMAT)?;
    let (output, independent_parents) = if output.truncated {
        // An unusually large parent list/body may exceed the shared frame.
        // Retain the independent parent and metadata caps on that rare path.
        drop(output);
        let parents: Vec<String> =
            read_parents(root, &hash, |parents| parents.map(str::to_owned).collect())?;
        (
            commit_metadata(root, &hash, DETAIL_COMMIT_FORMAT)?,
            Some(parents),
        )
    } else {
        (output, None)
    };
    let output = output.checked("log")?;
    let mut body = match String::from_utf8(output.bytes) {
        Ok(text) => text,
        Err(error) => String::from_utf8_lossy(error.as_bytes()).into_owned(),
    };
    let (parents, metadata) = if let Some(parents) = independent_parents {
        (parents, body.as_str())
    } else {
        let (parents, metadata) = body
            .split_once('\0')
            .context("invalid Git commit parent record")?;
        (
            parents.split_whitespace().map(str::to_owned).collect(),
            metadata,
        )
    };
    let Some([short, author, email, time, summary, message]) =
        super::take_fields(metadata.splitn(6, '\0'))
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

fn commit_metadata(root: &Path, hash: &str, format: &str) -> Result<super::command::Output> {
    run(
        root,
        &["log", "-1", "--no-show-signature", format, hash, "--"],
    )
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
    let (top, hash) = resolve_commit(root, hash)?;
    let parent = read_parents(root, &hash, |mut parents| parents.next().map(str::to_owned))?;
    let base = diff_base(root, parent.as_deref())?;
    let mut args = DIFF_FLAGS.to_vec();
    args.extend([base.as_ref(), hash.as_str(), "--", path.as_str()]);
    let output = read(&top, &os(&args), MAX_BYTES)?;
    if output.success && !output.truncated && output.bytes.is_empty() {
        return Ok(Diff::unavailable(path));
    }
    Diff::unavailable(path).classify(output)
}

fn resolve_commit(root: &Path, hash: &str) -> Result<(PathBuf, String)> {
    ensure!(
        (4..=64).contains(&hash.len()) && hash.bytes().all(|b| b.is_ascii_hexdigit()),
        "commit hash must be 4 to 64 hexadecimal digits"
    );
    const INSIDE: &[u8] = b"true\n";
    let revision = format!("{hash}^{{commit}}");
    // A single process resolves the enclosing worktree and commit from the
    // same discovery. The worktree marker is still emitted for an unknown
    // commit in a valid repository.
    let output = read(
        root,
        &os(&[
            "rev-parse",
            "--is-inside-work-tree",
            "--show-toplevel",
            "--verify",
            "--quiet",
            &revision,
        ]),
        MAX_BYTES + INSIDE.len(),
    )?;
    let Some(bytes) = output.bytes.strip_prefix(INSIDE) else {
        bail!("session workspace is not a Git repository");
    };
    ensure!(output.success, "unknown commit: {hash}");
    ensure!(
        !output.truncated,
        "Git commit resolution exceeds the byte budget"
    );
    // The OID is the final line; the directory itself can contain newlines.
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    let boundary = bytes
        .iter()
        .rposition(|&byte| byte == b'\n')
        .context("invalid Git commit resolution")?;
    let full = std::str::from_utf8(&bytes[boundary + 1..])?;
    ensure!(
        matches!(full.len(), 40 | 64) && full.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "invalid Git commit resolution"
    );
    Ok((
        super::decode_toplevel(&bytes[..=boundary])?,
        full.to_owned(),
    ))
}

fn read_parents<T>(
    root: &Path,
    hash: &str,
    project: impl FnOnce(std::str::SplitWhitespace<'_>) -> T,
) -> Result<T> {
    let output = run(root, &["log", "-1", "--format=%P", hash, "--"])?.checked("log")?;
    Ok(project(
        String::from_utf8_lossy(&output.bytes).split_whitespace(),
    ))
}

#[cfg(all(test, unix))]
#[test]
fn git_roots_keep_newlines_at_the_end_of_the_directory_name() -> Result<()> {
    let temp = tempfile::tempdir()?;
    for name in ["plain", "line\nbreak", "repository\n\n"] {
        let root = temp.path().join(name);
        let child = root.join("nested");
        std::fs::create_dir_all(&child)?;
        run(&root, &["init", "-q"])?.checked("init")?;
        run(
            &root,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-qm",
                "first",
                "--allow-empty",
            ],
        )?
        .checked("commit")?;
        let head = run(&root, &["rev-parse", "HEAD"])?.checked("rev-parse")?;
        let head = std::str::from_utf8(&head.bytes)?.trim();
        let expected = root.canonicalize()?;
        assert_eq!(super::toplevel(&child)?, expected);
        assert_eq!(resolve_commit(&child, head)?, (expected, head.to_owned()));
    }
    Ok(())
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
    let counts = visible_numstat(
        &numstat.bytes,
        truncated,
        files.iter().map(|file| file.path.as_str()),
    );
    for file in &mut files {
        if let Some(Some((added, deleted))) = counts.get(file.path.as_str()) {
            file.added = Some(*added);
            file.deleted = Some(*deleted);
        }
    }
    Ok((files, truncated))
}

#[cfg(test)]
mod commit_parent_tests {
    use super::*;
    use std::process::Command;

    fn git(root: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {:?}", output.stderr);
        String::from_utf8(output.stdout)
            .unwrap()
            .trim_end()
            .to_owned()
    }

    #[test]
    fn inspector_preserves_parent_order_and_large_metadata_fallback() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        git(root, &["init", "-q", "-b", "main"]);
        git(root, &["config", "user.name", "Proteus"]);
        git(root, &["config", "user.email", "test@example.invalid"]);
        git(root, &["config", "core.abbrev", "7"]);
        git(root, &["config", "commit.gpgsign", "false"]);
        std::fs::write(root.join("a"), "first\n").unwrap();
        git(root, &["add", "a"]);
        git(root, &["commit", "-qm", "root sample"]);
        let original = git(root, &["rev-parse", "HEAD"]);
        let summary = commit_inspector(root, &original[..12])
            .unwrap()
            .commit_summary;
        assert!(summary.parents.is_empty());
        assert_eq!(summary.files[0].path, "a");

        git(root, &["checkout", "-qb", "second"]);
        std::fs::write(root.join("b"), "child\n").unwrap();
        git(root, &["add", "b"]);
        git(root, &["commit", "-qm", "side sample"]);
        let side = git(root, &["rev-parse", "HEAD"]);
        git(root, &["checkout", "-q", "main"]);
        git(
            root,
            &["commit", "-q", "--allow-empty", "-m", "first parent"],
        );
        let first = git(root, &["rev-parse", "HEAD"]);
        git(
            root,
            &[
                "merge",
                "-q",
                "--no-ff",
                "second",
                "-m",
                "merge sample",
                "-m",
                "merge body",
            ],
        );
        let merge = git(root, &["rev-parse", "HEAD"]);
        let details = commit_details(root, &merge[..12]).unwrap();
        assert_eq!(details.summary.parents, [first, side]);
        assert_eq!(details.summary.summary, "merge sample");
        assert_eq!(details.summary.body, "merge body");
        assert_eq!(details.summary.files[0].path, "b");
        assert!(details.patch.contains("+child"));

        // The old independent metadata fits near the limit, but a combined
        // record with its parent does not. Neither should clip the saved body.
        let body = "x".repeat(MAX_BYTES - 82);
        std::fs::write(root.join("message"), format!("bounded sample\n\n{body}\n")).unwrap();
        git(root, &["commit", "-q", "--allow-empty", "-F", "message"]);
        let large = git(root, &["rev-parse", "HEAD"]);
        let summary = commit_inspector(root, &large[..12]).unwrap().commit_summary;
        assert_eq!(summary.parents, [merge]);
        assert_eq!(summary.body, body);
        assert_eq!(summary.summary, "bounded sample");
        assert!(summary.files.is_empty());
    }
}

#[cfg(all(test, unix))]
#[test]
fn commit_resolution_keeps_trailing_newlines_and_unknown_commit_diagnostics() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("repo\n\n");
    let child = root.join("nested");
    std::fs::create_dir_all(&child)?;
    for args in [
        &["init", "-q"][..],
        &["config", "user.name", "Fixture"],
        &["config", "user.email", "fixture@example.invalid"],
    ] {
        run(&root, args)?.checked(args[0])?;
    }
    std::fs::write(root.join("tracked"), "line\n")?;
    run(&root, &["add", "--", "tracked"])?.checked("add")?;
    run(&root, &["commit", "-qm", "first"])?.checked("commit")?;
    let head = run(&root, &["rev-parse", "HEAD"])?.checked("rev-parse")?;
    let hash = std::str::from_utf8(&head.bytes)?.trim();

    let inspector = serde_json::to_value(commit_inspector(&child, &hash[..12])?)?;
    assert_eq!(inspector["commit_summary"]["hash"], hash);
    assert_eq!(inspector["commit_summary"]["prefix"], "nested/");
    assert_eq!(inspector["commit_summary"]["files"][0]["path"], "tracked");
    let diff = serde_json::to_value(commit_diff(&child, hash, "tracked".to_owned())?)?;
    assert!(diff["patch"].as_str().unwrap().contains("+line"));

    let absent = "ffffffffffffffffffffffffffffffffffffffff";
    let error = commit_inspector(&child, absent)
        .err()
        .context("unknown commit accepted")?;
    assert_eq!(error.to_string(), format!("unknown commit: {absent}"));
    let error = commit_inspector(temp.path(), hash)
        .err()
        .context("nonrepository accepted")?;
    assert_eq!(
        error.to_string(),
        "session workspace is not a Git repository"
    );
    Ok(())
}
