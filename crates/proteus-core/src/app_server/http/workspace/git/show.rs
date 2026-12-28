//! One commit of the history: metadata, changed files and its patch.
use std::{
    borrow::Cow,
    collections::HashMap,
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
    stats::{numstat_counts, numstat_records, visible_numstat},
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
    // Raw status and numstat share rename detection and the same path order.
    // Do not ask Git to discover unique abbreviated object ids we won't use.
    let mut args = DIFF_FLAGS.to_vec();
    args.extend(["--raw", "--no-abbrev", "--numstat", "-z", base, hash, "--"]);
    if let Ok(output) = read(top, &os(&args), MAX_BYTES)
        && (output.success || output.truncated)
        && let Some((mut files, truncated, numstat_start)) =
            combined_records(&output.bytes, output.truncated)
    {
        if let Some(start) = numstat_start.filter(|_| !output.truncated) {
            add_combined_line_counts(&mut files, &output.bytes[start..], truncated);
        } else {
            // The status projection survived the cap, but line counts have
            // their own budget. Read only that section again.
            drop(output);
            let numstat = read_numstat(top, base, hash)?;
            add_line_counts(&mut files, &numstat.bytes, truncated);
        }
        return Ok((files, truncated));
    }
    // The raw status headers are larger than --name-status. If they reached
    // the cap before proving the response, keep the two original budgets.
    independent_files(top, base, hash)
}

fn read_numstat(top: &Path, base: &str, hash: &str) -> Result<super::command::Output> {
    let mut args = DIFF_FLAGS.to_vec();
    args.extend(["--numstat", "-z", base, hash, "--"]);
    read(top, &os(&args), MAX_BYTES)
}

fn independent_files(top: &Path, base: &str, hash: &str) -> Result<(Vec<CommitFile>, bool)> {
    let numstat = read_numstat(top, base, hash)?;
    let mut args = DIFF_FLAGS.to_vec();
    args.extend(["--name-status", "-z", base, hash, "--"]);
    let output = read(top, &os(&args), MAX_BYTES)?.checked_or_truncated("diff")?;
    let mut truncated = output.truncated;
    let mut files = Vec::new();
    let mut records = complete_records(&output.bytes);
    while let Some(code) = records.next() {
        let Some((original, path)) = change_paths(code, &mut records) else {
            break;
        };
        if files.len() == MAX_ENTRIES {
            truncated = true;
            break;
        }
        files.push(commit_file(code, original, path));
    }
    add_line_counts(&mut files, &numstat.bytes, truncated);
    Ok((files, truncated))
}

/// The raw section is followed by numstat, with no separate section marker.
/// Consume a rename's two paths before deciding whether a record is a header.
fn combined_records(bytes: &[u8], cut: bool) -> Option<(Vec<CommitFile>, bool, Option<usize>)> {
    let mut files = Vec::new();
    let mut capped = false;
    let mut offset = 0;
    let mut records = complete_records(bytes);
    while let Some(header) = records.next() {
        let Some(raw) = header.strip_prefix(b":") else {
            let mut stats_fields = header.splitn(3, |&byte| byte == b'\t');
            let [added, deleted, path] = std::array::from_fn(|_| stats_fields.next());
            let count = |value: Option<&[u8]>| {
                value.is_some_and(|value| {
                    value == b"-" || (!value.is_empty() && value.iter().all(u8::is_ascii_digit))
                })
            };
            return (offset != 0 && count(added) && count(deleted) && path.is_some()).then_some((
                files,
                capped,
                Some(offset),
            ));
        };
        let mut fields = raw.split(|&byte| byte == b' ');
        let [_, _, _, _, code] = std::array::from_fn(|_| fields.next());
        let code = code.filter(|code| !code.is_empty())?;
        if fields.next().is_some() {
            return None;
        }
        let Some((original, path)) = change_paths(code, &mut records) else {
            break;
        };
        offset += header.len() + 1 + path.len() + 1 + original.map_or(0, |path| path.len() + 1);
        if files.len() == MAX_ENTRIES {
            capped = true;
        } else {
            files.push(commit_file(code, original, path));
        }
    }
    if bytes.is_empty() && !cut {
        return Some((files, false, Some(0)));
    }
    // A complete extra raw row is enough to prove the cap even if the rest
    // of the status section was cut. An incomplete row never proves it.
    (cut && capped).then_some((files, true, None))
}

fn change_paths<'a>(
    code: &[u8],
    records: &mut impl Iterator<Item = &'a [u8]>,
) -> Option<(Option<&'a [u8]>, &'a [u8])> {
    let original = if matches!(code.first(), Some(b'R' | b'C')) {
        Some(records.next()?)
    } else {
        None
    };
    Some((original, records.next()?))
}

fn commit_file(code: &[u8], original: Option<&[u8]>, path: &[u8]) -> CommitFile {
    CommitFile {
        status: match code.first() {
            Some(b'A' | b'C') => "added",
            Some(b'D') => "deleted",
            Some(b'R') => "renamed",
            _ => "modified",
        },
        original: original.map(|path| String::from_utf8_lossy(path).into_owned()),
        path: String::from_utf8_lossy(path).into_owned(),
        added: None,
        deleted: None,
    }
}

fn add_combined_line_counts(files: &mut [CommitFile], bytes: &[u8], truncated: bool) {
    // Git normally emits both sections in the same order. Require unique
    // display names before applying any counts positionally; lossy or
    // reordered names can require the original keyed join.
    if truncated || files.len() < 64 || !files.windows(2).all(|pair| pair[0].path < pair[1].path) {
        add_line_counts(files, bytes, truncated);
        return;
    }

    let mut records = numstat_records(bytes);
    let mut unmatched = None;
    for file in files.iter_mut() {
        let Some((path, fields)) = records.next() else {
            return;
        };
        if path != file.path.as_str() {
            unmatched = Some((path, fields));
            break;
        }
        if let Some((added, deleted)) = numstat_counts(fields) {
            file.added = Some(added);
            file.deleted = Some(deleted);
        }
    }

    let Some(first) = unmatched.or_else(|| records.next()) else {
        return;
    };
    // A later duplicate takes precedence, even a binary count. Only the
    // remaining records need indexing: earlier paths matched uniquely.
    let remaining: HashMap<_, _> = std::iter::once(first)
        .chain(records)
        .map(|(path, fields)| (path, numstat_counts(fields)))
        .collect();
    for file in files {
        if let Some(lines) = remaining.get(file.path.as_str()) {
            file.added = lines.map(|(added, _)| added);
            file.deleted = lines.map(|(_, deleted)| deleted);
        }
    }
}

fn add_line_counts(files: &mut [CommitFile], bytes: &[u8], truncated: bool) {
    let counts = visible_numstat(
        bytes,
        truncated,
        files.iter().map(|file| file.path.as_str()),
    );
    for file in files {
        if let Some(Some((added, deleted))) = counts.get(file.path.as_str()) {
            file.added = Some(*added);
            file.deleted = Some(*deleted);
        }
    }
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

    #[cfg(unix)]
    #[test]
    fn one_diff_preserves_status_and_counts_for_renames_binary_and_literal_paths() {
        use std::fs;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        git(root, &["init", "-q"]);
        git(root, &["config", "user.name", "fixture"]);
        git(root, &["config", "user.email", "fixture@example.invalid"]);
        git(root, &["config", "commit.gpgsign", "false"]);
        fs::write(root.join("old"), "distinct moved text\nstays here\n").unwrap();
        fs::write(root.join("drop"), "only removed\n").unwrap();
        fs::write(root.join("0\t0\t:note"), "before\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-qm", "base"]);
        let base = git(root, &["rev-parse", "HEAD"]);
        let destination = ":move\twith\nnewline";
        fs::rename(root.join("old"), root.join(destination)).unwrap();
        fs::remove_file(root.join("drop")).unwrap();
        fs::write(root.join("0\t0\t:note"), "before\nafter\n").unwrap();
        fs::write(root.join("binary"), [0, 255]).unwrap();
        git(root, &["add", "-A", "."]);
        git(root, &["commit", "-qm", "change"]);
        let head = git(root, &["rev-parse", "HEAD"]);

        let reference = independent_files(root, &base, &head).unwrap();
        let output = files(root, &base, &head).unwrap();
        assert_eq!(
            serde_json::to_vec(&output).unwrap(),
            serde_json::to_vec(&reference).unwrap()
        );
        let mut args = DIFF_FLAGS.to_vec();
        args.extend([
            "--raw",
            "--no-abbrev",
            "--numstat",
            "-z",
            &base,
            &head,
            "--",
        ]);
        let raw = read(root, &os(&args), MAX_BYTES).unwrap();
        assert!(raw.success && !raw.truncated);
        let (mut combined, capped, start) = combined_records(&raw.bytes, false).unwrap();
        add_line_counts(&mut combined, &raw.bytes[start.unwrap()..], capped);
        assert_eq!(
            serde_json::to_vec(&(combined, capped)).unwrap(),
            serde_json::to_vec(&reference).unwrap()
        );
        let moved = output
            .0
            .iter()
            .find(|file| file.path == destination)
            .unwrap();
        assert_eq!(
            (
                moved.status,
                moved.original.as_deref(),
                moved.added,
                moved.deleted
            ),
            ("renamed", Some("old"), Some(0), Some(0))
        );
        let binary = output.0.iter().find(|file| file.path == "binary").unwrap();
        assert_eq!((binary.added, binary.deleted), (None, None));
    }

    #[test]
    fn aligned_counts_keep_keyed_join_precedence_on_partial_and_duplicate_rows() {
        fn files() -> Vec<CommitFile> {
            (0..96)
                .map(|n| commit_file(b"M", None, format!("path-{n:04}").as_bytes()))
                .collect()
        }
        fn compare(bytes: &[u8], duplicate: bool, reordered: bool, truncated: bool) {
            let mut keyed = files();
            if duplicate {
                keyed[63].path = keyed[62].path.clone();
            }
            if reordered {
                keyed.swap(81, 82);
            }
            let mut aligned = files();
            for (file, expected) in aligned.iter_mut().zip(&keyed) {
                file.path.clone_from(&expected.path);
            }
            add_line_counts(&mut keyed, bytes, truncated);
            add_combined_line_counts(&mut aligned, bytes, truncated);
            assert_eq!(
                serde_json::to_vec(&aligned).unwrap(),
                serde_json::to_vec(&keyed).unwrap(),
            );
        }
        let records: Vec<_> = (0..96).map(|n| format!("{n}\t1\tpath-{n:04}\0")).collect();
        for mismatch in [0, 1, 63, 64, 81, 95] {
            let mut raw = String::new();
            for (n, record) in records.iter().enumerate() {
                if n == mismatch {
                    raw.push_str("5\t6\twrong\0");
                }
                raw.push_str(record);
            }
            raw.push_str("-\t-\tpath-0000\0");
            raw.push_str("3\t9\t\0old\0path-0081\0");
            raw.push_str("4\t8\tpath-0080");
            compare(raw.as_bytes(), false, false, false);
            compare(raw.as_bytes(), true, false, false);
            compare(raw.as_bytes(), false, true, false);
            compare(raw.as_bytes(), false, false, true);
        }
        for count in 0..=records.len() {
            compare(records[..count].concat().as_bytes(), false, false, false);
        }
    }

    #[test]
    fn raw_cap_needs_one_complete_extra_row_or_the_separate_stats_section() {
        // Truncating the raw header before the destination cannot prove either
        // the old status byte cap or that a row was omitted.
        let mut raw = Vec::new();
        for _ in 0..MAX_ENTRIES {
            raw.extend_from_slice(b":100644 100644 aaaa bbbb M\0path\0");
        }
        assert!(combined_records(&raw, true).is_none());
        raw.extend_from_slice(b":100644 100644 aaaa bbbb R100\0prior\0");
        assert!(combined_records(&raw, true).is_none());
        raw.extend_from_slice(b"new\0");
        let (names, capped, counts) = combined_records(&raw, true).unwrap();
        assert_eq!(names.len(), MAX_ENTRIES);
        assert!(capped && counts.is_none());

        let mut raw = b":000000 100644 0000 aaaa A\0path\0".to_vec();
        let offset = raw.len();
        raw.extend_from_slice(b"1\t0\tpath\0partial");
        let (names, capped, counts) = combined_records(&raw, true).unwrap();
        assert_eq!(names.len(), 1);
        assert!(!capped);
        assert_eq!(counts, Some(offset));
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
