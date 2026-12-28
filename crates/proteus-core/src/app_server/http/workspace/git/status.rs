use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde::Serialize;

use super::{
    super::{MAX_BYTES, MAX_ENTRIES},
    command::{Output, os, read, run},
    complete_records,
    history::{CommitSummary, commit_summary, head_commit},
    prefix, repository, revision, stats, worktree_prefix,
};

#[derive(Default, Serialize)]
pub(crate) struct Changes {
    repository: bool,
    branch: Option<String>,
    head: Option<StatusHead>,
    refs_revision: Option<String>,
    upstream: Option<String>,
    ahead: u64,
    behind: u64,
    added: u64,
    deleted: u64,
    entries: Vec<Change>,
    truncated: bool,
}

/// Full status alone knows the object ID from this scan. A legacy fallback
/// can still describe HEAD, but must not attach a different scan's identity.
#[derive(Serialize)]
struct StatusHead {
    #[serde(flatten)]
    summary: CommitSummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    hash: Option<String>,
}

#[derive(Serialize)]
pub(super) struct Change {
    pub(super) path: String,
    pub(super) original: Option<String>,
    pub(super) status: ChangeStatus,
    pub(super) staged: Option<ChangeStatus>,
    pub(super) unstaged: Option<ChangeStatus>,
    pub(super) added: Option<u64>,
    pub(super) deleted: Option<u64>,
    revision: Option<String>,
    #[serde(skip)]
    index: String,
}

impl Change {
    pub(super) fn untracked(&self) -> bool {
        self.unstaged == Some(ChangeStatus::Untracked)
    }
}

// Stronger states win when the index and worktree disagree. Serialization
// uses the existing wire labels; the parser never stores stringly typed states.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum ChangeStatus {
    Modified,
    Added,
    Deleted,
    Renamed,
    Untracked,
    Conflict,
}

/// Status of the given literal pathspecs, relative to the session cwd.
pub(super) struct Scan<T = Change> {
    head_oid: Option<String>,
    branch: Option<String>,
    upstream: Option<String>,
    ahead: u64,
    behind: u64,
    pub(super) entries: Vec<T>,
    pub(super) truncated: bool,
}

#[derive(Default, Serialize)]
pub(crate) struct ChangesSummary {
    repository: bool,
    branch: Option<String>,
    detached_head: Option<String>,
    upstream: Option<String>,
    ahead: u64,
    behind: u64,
    count: usize,
    truncated: bool,
}

/// The badge needs the branch, sync state and bounded number of changed paths.
/// Let Git apply the session directory pathspec; no filenames leave this call.
pub(crate) fn changes_summary(root: &Path) -> Result<ChangesSummary> {
    let output = match read_status(root, &[".".to_owned()], true) {
        Ok(output) if output.success || output.truncated => output,
        // The read-only Git preflight can reject the directory before status runs.
        _ if !repository(root)? => return Ok(ChangesSummary::default()),
        result => result?,
    };
    let (mut scan, count) = parse_status::<()>(output, "", MAX_ENTRIES, |_| None)?;
    scan.resolve_branch(root)?;
    let detached_head = if let (None, Some(oid)) = (&scan.branch, &scan.head_oid) {
        let head = run(root, &["rev-parse", "--short", oid])?.checked("rev-parse")?;
        Some(String::from_utf8(head.bytes)?.trim_end().to_owned())
    } else {
        None
    };
    Ok(ChangesSummary {
        repository: true,
        branch: scan.branch,
        detached_head,
        upstream: scan.upstream,
        ahead: scan.ahead,
        behind: scan.behind,
        count,
        truncated: scan.truncated,
    })
}

#[derive(Default, Serialize)]
pub(crate) struct ChangesPaths {
    repository: bool,
    entries: Vec<PathChange>,
    truncated: bool,
}

#[derive(Serialize)]
struct PathChange {
    path: String,
    status: ChangeStatus,
}

// The lightweight tree poll can afford more paths than the detailed Git
// panel. Both still stop at MAX_BYTES of Git output, even on huge worktrees.
const MAX_DECORATION_PATHS: usize = 10_000;

/// Paths and decoration states only, without reading diff stats or revisions.
pub(crate) fn changes_paths(root: &Path) -> Result<ChangesPaths> {
    let Some(prefix) = worktree_prefix(root)? else {
        return Ok(ChangesPaths::default());
    };
    // Files only needs entry decoration. Do not make Git walk the upstream
    // branch to calculate ahead/behind counts that this response never sends.
    let output = read_status(root, &[".".to_owned()], false)?;
    let (scan, _) = parse_status(output, &prefix, MAX_DECORATION_PATHS, |row| {
        Some(PathChange {
            path: row.path.to_owned(),
            status: combined(row.staged, row.unstaged),
        })
    })?;
    Ok(ChangesPaths {
        repository: true,
        entries: scan.entries,
        truncated: scan.truncated,
    })
}

pub(crate) fn changes(root: &Path) -> Result<Changes> {
    let Some(prefix) = worktree_prefix(root)? else {
        return Ok(Changes::default());
    };
    let mut scan = scan_with_prefix(root, &[".".to_owned()], &prefix, |row| {
        Some(change_row(row))
    })?;
    let refs_revision = revision::refs(root, scan.head_oid.as_deref(), scan.branch.as_deref())?;
    // Use the same full OID for derived commit metadata and line counts.
    // An absent or incomplete status header keeps the original fallback.
    let head = scan.head_oid.as_deref();
    let snapshot_head = head
        .filter(|oid| matches!(oid.len(), 40 | 64) && oid.bytes().all(|b| b.is_ascii_hexdigit()));
    stats::annotate(root, &mut scan.entries, snapshot_head, scan.truncated)?;
    for entry in &mut scan.entries {
        // Index stages are only input to the revision, never part of the reply.
        let index = std::mem::take(&mut entry.index);
        entry.revision = revision::token(root, &entry.path, head, &index);
    }
    Ok(Changes {
        repository: true,
        refs_revision: Some(refs_revision),
        head: match (snapshot_head, head) {
            (Some(oid), _) => Some(StatusHead {
                summary: commit_summary(root, oid)?,
                hash: scan.head_oid.take(),
            }),
            (None, Some(_)) => head_commit(root)?.map(|summary| StatusHead {
                summary,
                hash: None,
            }),
            (None, None) => None,
        },
        branch: scan.branch,
        upstream: scan.upstream,
        ahead: scan.ahead,
        behind: scan.behind,
        added: scan.entries.iter().filter_map(|entry| entry.added).sum(),
        deleted: scan.entries.iter().filter_map(|entry| entry.deleted).sum(),
        entries: scan.entries,
        truncated: scan.truncated,
    })
}

// Index and display metadata belong to a status response, not a write's
// already parsed selection. Both projections still count every accepted row.
pub(super) struct SelectedChange {
    pub(super) path: String,
    pub(super) original: Option<String>,
    pub(super) staged: bool,
    pub(super) untracked: bool,
}

pub(super) fn scan_selected(
    root: &Path,
    pathspecs: &[String],
    rename_only: bool,
) -> Result<Scan<SelectedChange>> {
    let prefix = prefix(root)?;
    // A write selection uses only the paths and truncation flag. Asking for
    // branch data here can walk both sides of a divergent upstream twice.
    let output = read_status(root, pathspecs, false)?;
    parse_status(output, &prefix, MAX_ENTRIES, |row| {
        selected_row(row, rename_only)
    })
    .map(|(scan, _)| scan)
}

fn scan_with_prefix<T>(
    root: &Path,
    pathspecs: &[String],
    prefix: &str,
    project: impl FnMut(StatusRow<'_>) -> Option<T>,
) -> Result<Scan<T>> {
    let output = read_status(root, pathspecs, true)?;
    let (mut scan, _) = parse_status(output, prefix, MAX_ENTRIES, project)?;
    scan.resolve_branch(root)?;
    Ok(scan)
}

fn selected_row(row: StatusRow<'_>, rename_only: bool) -> Option<SelectedChange> {
    if rename_only && row.original.is_none() {
        return None;
    }
    Some(SelectedChange {
        path: row.path.to_owned(),
        original: row.original.map(str::to_owned),
        staged: row.staged.is_some(),
        untracked: row.unstaged == Some(ChangeStatus::Untracked),
    })
}

fn change_row(row: StatusRow<'_>) -> Change {
    Change {
        path: row.path.to_owned(),
        original: row.original.map(str::to_owned),
        status: combined(row.staged, row.unstaged),
        staged: row.staged,
        unstaged: row.unstaged,
        added: None,
        deleted: None,
        revision: None,
        index: row.index.token(),
    }
}

fn read_status(root: &Path, pathspecs: &[String], with_branch: bool) -> Result<Output> {
    let mut args = os(&["status", "--porcelain=v2"]);
    if with_branch {
        args.push(std::ffi::OsStr::new("--branch"));
    }
    args.extend(os(&[
        "-z",
        "--untracked-files=all",
        "--ignore-submodules=all",
        "--",
    ]));
    args.extend(pathspecs.iter().map(std::ffi::OsStr::new));
    read(root, &args, MAX_BYTES)
}

enum Index<'a> {
    Empty,
    Normal(&'a str, &'a str),
    Unmerged([(&'a str, &'a str); 3]),
}

impl Index<'_> {
    fn token(self) -> String {
        let mut token = String::new();
        match self {
            Self::Empty => {}
            Self::Normal(mode, oid) => revision::append_stage(&mut token, mode, oid, 0),
            Self::Unmerged(stages) => {
                for (i, (mode, oid)) in stages.into_iter().enumerate() {
                    revision::append_stage(&mut token, mode, oid, (i + 1) as u8);
                }
            }
        }
        token
    }
}

struct StatusRow<'a> {
    path: &'a str,
    original: Option<&'a str>,
    staged: Option<ChangeStatus>,
    unstaged: Option<ChangeStatus>,
    index: Index<'a>,
}

/// Count, paths-only and full projections validate the same porcelain records.
/// Materialize only the chosen rows, after prefix and entry-budget checks.
fn parse_status<T>(
    output: Output,
    prefix: &str,
    limit: usize,
    mut project: impl FnMut(StatusRow<'_>) -> Option<T>,
) -> Result<(Scan<T>, usize)> {
    ensure!(
        output.success || output.truncated,
        "cannot read Git changes"
    );
    let mut scan = Scan {
        head_oid: None,
        branch: None,
        upstream: None,
        ahead: 0,
        behind: 0,
        entries: Vec::new(),
        truncated: output.truncated,
    };
    let mut count = 0;
    let mut records = complete_records(&output.bytes);
    while let Some(record) = records.next() {
        let record = std::str::from_utf8(record).context("Git status is not UTF-8")?;
        if let Some(header) = record.strip_prefix("# ") {
            scan.header(header)?;
            continue;
        }
        let (path, original, staged, unstaged, index) = match record.as_bytes().first() {
            Some(b'1') => {
                let (xy, mode, oid, path) = normal_fields(record)?;
                let (staged, unstaged) = states(xy)?;
                (path, None, staged, unstaged, Index::Normal(mode, oid))
            }
            Some(b'2') => {
                let fields = status_fields::<10>(record)?;
                let Some(original) = records.next() else {
                    ensure!(output.truncated, "incomplete Git rename record");
                    break;
                };
                let original = std::str::from_utf8(original).context("Git path is not UTF-8")?;
                let (staged, unstaged) = states(fields[1])?;
                (
                    fields[9],
                    Some(original),
                    staged,
                    unstaged,
                    Index::Normal(fields[4], fields[7]),
                )
            }
            Some(b'u') => {
                let fields = status_fields::<11>(record)?;
                let index =
                    Index::Unmerged(std::array::from_fn(|i| (fields[3 + i], fields[7 + i])));
                (
                    fields[10],
                    None,
                    Some(ChangeStatus::Conflict),
                    Some(ChangeStatus::Conflict),
                    index,
                )
            }
            Some(b'?') => {
                let path = record
                    .strip_prefix("? ")
                    .context("invalid Git status record")?;
                (
                    path,
                    None,
                    None,
                    Some(ChangeStatus::Untracked),
                    Index::Empty,
                )
            }
            _ => continue,
        };
        let Some(path) = path.strip_prefix(prefix) else {
            continue;
        };
        if count == limit {
            scan.truncated = true;
            break;
        }
        count += 1;
        if let Some(entry) = project(StatusRow {
            path,
            original: original.and_then(|original| original.strip_prefix(prefix)),
            staged,
            unstaged,
            index,
        }) {
            scan.entries.push(entry);
        }
    }
    Ok((scan, count))
}

fn normal_fields(record: &str) -> anyhow::Result<(&str, &str, &str, &str)> {
    const SEPARATORS: [usize; 8] = [1, 4, 9, 16, 23, 30, 71, 112];
    // The first eight spaces in an ordinary tracked record delimit its
    // fields. Prove the complete prefix shape before borrowing fixed ranges;
    // other widths and unusual fields use the original parser.
    if let Some(header) = record.as_bytes().first_chunk::<113>()
        && SEPARATORS.iter().all(|&i| header[i] == b' ')
        && header
            .iter()
            .fold(0u8, |spaces, &b| spaces + u8::from(b == b' '))
            == 8
    {
        // Both sides of every proved ASCII separator are UTF-8 boundaries.
        return Ok((
            &record[2..4],
            &record[17..23],
            &record[72..112],
            &record[113..],
        ));
    }

    let fields = status_fields::<9>(record)?;
    Ok((fields[1], fields[4], fields[7], fields[8]))
}

fn status_fields<const N: usize>(record: &str) -> Result<[&str; N]> {
    let mut fields = [""; N];
    if let Some((last, prefix)) = fields.split_last_mut() {
        let mut separators = memchr::memchr_iter(b' ', record.as_bytes());
        let mut start = 0;
        for slot in prefix {
            let end = separators.next().context("invalid Git status record")?;
            // An ASCII delimiter always starts on a UTF-8 character boundary.
            *slot = &record[start..end];
            start = end + 1;
        }
        // The last field is the path, including any more spaces.
        *last = &record[start..];
    }
    Ok(fields)
}

impl<T> Scan<T> {
    fn resolve_branch(&mut self, root: &Path) -> Result<()> {
        if let Some(label @ ("(detached)" | "(null)")) = self.branch.as_deref() {
            // Porcelain v2 uses these labels for a detached HEAD and a HEAD
            // outside refs/heads, but both are also legal branch names. Only
            // accept the scanned name if symbolic-ref still confirms it.
            self.branch = revision::symbolic_branch(root)?.filter(|name| name == label);
        }
        Ok(())
    }

    fn header(&mut self, header: &str) -> Result<()> {
        let (key, value) = header.split_once(' ').unwrap_or((header, ""));
        match key {
            "branch.oid" => self.head_oid = (value != "(initial)").then(|| value.to_owned()),
            "branch.head" => self.branch = Some(value.to_owned()),
            "branch.upstream" => self.upstream = Some(value.to_owned()),
            "branch.ab" => {
                let (ahead, behind) = value.split_once(' ').context("invalid Git branch.ab")?;
                self.ahead = ahead.trim_start_matches('+').parse()?;
                self.behind = behind.trim_start_matches('-').parse()?;
            }
            _ => {}
        }
        Ok(())
    }
}

fn states(xy: &str) -> Result<(Option<ChangeStatus>, Option<ChangeStatus>)> {
    let bytes = xy.as_bytes();
    ensure!(bytes.len() == 2, "invalid Git status code");
    Ok((state(bytes[0]), state(bytes[1])))
}

fn state(code: u8) -> Option<ChangeStatus> {
    match code {
        b'.' => None,
        b'A' | b'C' => Some(ChangeStatus::Added),
        b'D' => Some(ChangeStatus::Deleted),
        b'R' => Some(ChangeStatus::Renamed),
        b'U' => Some(ChangeStatus::Conflict),
        _ => Some(ChangeStatus::Modified),
    }
}

fn combined(staged: Option<ChangeStatus>, unstaged: Option<ChangeStatus>) -> ChangeStatus {
    staged.max(unstaged).unwrap_or(ChangeStatus::Modified)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_status_fields_preserve_empty_fields_and_the_remaining_path() {
        fn compare<const N: usize>(record: &str) {
            assert_eq!(
                status_fields::<N>(record).ok(),
                super::super::take_fields(record.splitn(N, ' '))
            );
        }

        for value in [
            "",
            "        ",
            "prefix   field tail with spaces",
            "1 M. N... 100644 100644 100644 a b  src/é name ",
            "u UU N... 1 2 3 4 a b c path\n🦀",
        ] {
            for end in 0..=value.len() {
                let Some(record) = value.get(..end) else {
                    continue;
                };
                compare::<0>(record);
                compare::<1>(record);
                compare::<2>(record);
                compare::<9>(record);
                compare::<10>(record);
                compare::<11>(record);
            }
        }
    }

    #[test]
    fn normal_git_fields_keep_literal_boundaries_and_fallback() {
        let ordinary = format!(
            "1 M. N... 100644 100644 100644 {} {} path/with spaces 🦀",
            "a".repeat(40),
            "b".repeat(40),
        );
        let long_ids = ordinary.replace(&"a".repeat(40), &"a".repeat(64));
        let extra_separator = ordinary.replacen("100644", "10 644", 1);
        let unicode_field = ordinary.replacen("100644", "λ0644", 1);
        for record in [ordinary, long_ids, extra_separator, unicode_field] {
            for end in 0..=record.len() {
                let Some(prefix) = record.get(..end) else {
                    continue;
                };
                let expected = status_fields::<9>(prefix)
                    .ok()
                    .map(|fields| (fields[1], fields[4], fields[7], fields[8]));
                assert_eq!(normal_fields(prefix).ok(), expected);
            }
        }
    }

    #[test]
    fn derived_git_status_uses_the_captured_commit_when_head_moves() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        for args in [
            &["init", "-q"][..],
            &["config", "user.name", "Fixture"],
            &["config", "user.email", "fixture@example.invalid"],
        ] {
            run(root, args)?.checked(args[0])?;
        }
        std::fs::write(root.join("tracked"), "before\n")?;
        run(root, &["add", "--", "tracked"])?.checked("add")?;
        run(root, &["commit", "-qm", "first"])?.checked("commit")?;
        std::fs::write(root.join("tracked"), "before\nafter\n")?;
        run(root, &["add", "--", "tracked"])?.checked("add")?;

        let view = changes(root)?;
        assert_eq!(view.entries.len(), 1);
        assert!(view.entries[0].revision.is_some());
        assert_eq!(view.entries[0].index.capacity(), 0);

        let mut scan = scan_with_prefix(root, &[".".to_owned()], &prefix(root)?, |row| {
            Some(change_row(row))
        })?;
        let captured = scan
            .head_oid
            .as_deref()
            .context("status must record HEAD")?;
        run(root, &["commit", "-qm", "second"])?.checked("commit")?;

        let saved = serde_json::to_value(view.head)?;
        assert_eq!(saved["hash"], captured);
        assert_eq!(saved["summary"], "first");
        let fresh = serde_json::to_value(changes(root)?.head)?;
        assert_ne!(fresh["hash"], saved["hash"]);
        assert_eq!(fresh["summary"], "second");
        let unpinned = StatusHead {
            summary: commit_summary(root, captured)?,
            hash: None,
        };
        assert!(serde_json::to_value(unpinned)?.get("hash").is_none());

        stats::annotate(root, &mut scan.entries, Some(captured), scan.truncated)?;
        assert_eq!(scan.entries.len(), 1);
        assert_eq!(scan.entries[0].added, Some(1));
        assert_eq!(scan.entries[0].deleted, Some(0));
        let summary = serde_json::to_value(commit_summary(root, captured)?)?;
        assert_eq!(summary["summary"], "first");
        assert_eq!(
            serde_json::to_value(head_commit(root)?)?["summary"],
            "second"
        );
        stats::annotate(root, &mut scan.entries, None, scan.truncated)?;
        assert_eq!(scan.entries[0].added, None);
        Ok(())
    }

    #[test]
    fn literal_detached_branch_and_detached_head_are_distinct() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        for args in [
            &["init", "-qb", "(detached)"][..],
            &["config", "user.name", "Fixture"],
            &["config", "user.email", "fixture@example.invalid"],
            &["commit", "-qm", "first", "--allow-empty"],
        ] {
            run(root, args)?.checked(args[0])?;
        }

        let summary = serde_json::to_value(changes_summary(root)?)?;
        assert_eq!(summary["branch"], "(detached)");
        assert!(summary["detached_head"].is_null());
        let full = serde_json::to_value(changes(root)?)?;
        assert_eq!(full["branch"], "(detached)");
        let refs = serde_json::to_value(revision::changes_refs(root)?)?;
        assert_eq!(full["refs_revision"], refs["refs_revision"]);

        run(root, &["switch", "--detach", "-q"])?.checked("switch")?;
        let summary = serde_json::to_value(changes_summary(root)?)?;
        assert!(summary["branch"].is_null());
        assert!(summary["detached_head"].is_string());
        let detached = serde_json::to_value(changes(root)?)?;
        let detached_refs = serde_json::to_value(revision::changes_refs(root)?)?;
        assert!(detached["branch"].is_null());
        assert_eq!(detached["refs_revision"], detached_refs["refs_revision"]);
        assert_ne!(detached["refs_revision"], full["refs_revision"]);
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn ordered_worktree_counts_match_keyed_join_with_renames_and_late_overrides() {
    let make = |path: String, unstaged| Change {
        path,
        original: None,
        status: ChangeStatus::Modified,
        staged: None,
        unstaged,
        added: Some(77),
        deleted: Some(99),
        revision: None,
        index: String::new(),
    };

    let mut rows: Vec<_> = (0..200)
        .map(|i| make(format!("entry-{i:03}"), None))
        .collect();
    rows.push(make("name-�".into(), None));
    rows.push(make("untracked".into(), Some(ChangeStatus::Untracked)));
    let mut ordered = Vec::new();
    for i in 0..200 {
        if i % 7 != 1 {
            ordered.extend_from_slice(format!("3\t2\tentry-{i:03}\0").as_bytes());
            if i % 13 == 0 {
                ordered.extend_from_slice(format!("-\t-\tentry-{i:03}\0").as_bytes());
            }
        }
    }
    // Fully consume an ordinary and a lossy rename, and ignore a cut record.
    ordered.extend_from_slice(b"4\t8\t\0old\0name-\xff\0");
    let mut reordered = ordered.clone();
    reordered.extend_from_slice(b"7\t1\tentry-004\0-\t-\tname-\xef\xbf\xbd\0");
    for input in [&mut ordered, &mut reordered] {
        input.extend_from_slice(b"99\t88\tentry-009");
        for truncated in [false, true] {
            for scramble in [false, true] {
                if scramble {
                    rows.swap(7, 8);
                }
                let counts = stats::visible_numstat(
                    input,
                    truncated,
                    rows.iter()
                        .filter(|row| !row.untracked())
                        .map(|row| row.path.as_str()),
                );
                let expected: Vec<_> = rows
                    .iter()
                    .map(|row| {
                        if row.untracked() {
                            row.added.zip(row.deleted)
                        } else {
                            counts.get(row.path.as_str()).copied().flatten()
                        }
                    })
                    .collect();
                stats::apply_tracked_counts(&mut rows, input, truncated);
                assert!(
                    rows.iter()
                        .map(|row| row.added.zip(row.deleted))
                        .eq(expected)
                );
                if scramble {
                    rows.swap(7, 8);
                }
            }
        }
    }
}
