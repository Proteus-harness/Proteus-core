//! Line counts of changes: one bounded `git diff --numstat` plus capped
//! reads of untracked files.
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fs,
    io::{ErrorKind, Read},
    path::Path,
};

use anyhow::Result;

use super::{
    super::MAX_BYTES,
    command::{Output, os, read},
    complete_records, empty_tree, has_head,
    status::Change,
};

/// Untracked files above this size, or past the shared budget, are not counted.
const MAX_UNTRACKED_FILE_BYTES: u64 = 512 * 1024;
const MAX_UNTRACKED_TOTAL_BYTES: u64 = 4 * 1024 * 1024;

/// `None` marks a binary file or one that was not counted.
pub(super) type LineCounts = Option<(u64, u64)>;

/// Fills `added`/`deleted` of entries from the work tree against HEAD.
pub(super) fn annotate(
    root: &Path,
    entries: &mut [Change],
    head: Option<&str>,
    truncated: bool,
) -> Result<()> {
    // An empty view or one with only untracked files cannot use numstat.
    let output = if entries.iter().all(Change::untracked) {
        None
    } else {
        Some(tracked_numstat(root, head)?)
    };
    let counts = output
        .as_ref()
        .filter(|output| output.success || output.truncated)
        .map(|output| {
            if truncated {
                // Numstat can describe far more paths than the bounded status reply.
                // Keep Git's full diff for rename detection; retain only visible rows.
                let mut paths = HashSet::with_capacity(entries.len());
                paths.extend(
                    entries
                        .iter()
                        .filter(|entry| !entry.untracked())
                        .map(|entry| entry.path.as_str()),
                );
                parse_matching_numstat(&output.bytes, |path| paths.contains(path))
            } else {
                parse_numstat(&output.bytes)
            }
        })
        .unwrap_or_default();
    let mut budget = MAX_UNTRACKED_TOTAL_BYTES;
    for entry in entries {
        let lines = if entry.untracked() {
            count_untracked(root, &entry.path, &mut budget)
        } else {
            counts.get(entry.path.as_str()).copied().flatten()
        };
        entry.added = lines.map(|(added, _)| added);
        entry.deleted = lines.map(|(_, deleted)| deleted);
    }
    Ok(())
}

fn tracked_numstat(root: &Path, head: Option<&str>) -> Result<Output> {
    let empty;
    let base = if let Some(head) = head {
        head
    } else if has_head(root)? {
        "HEAD"
    } else {
        empty = empty_tree(root)?;
        &empty
    };
    read(
        root,
        &os(&[
            "diff",
            "--numstat",
            "-z",
            "-M",
            "--relative",
            "--no-ext-diff",
            "--no-textconv",
            "--ignore-submodules=all",
            base,
            "--",
        ]),
        MAX_BYTES,
    )
}

/// `-z` numstat keyed by the new path; a record cut at the output cap is dropped.
pub(super) fn parse_numstat(bytes: &[u8]) -> HashMap<Cow<'_, str>, LineCounts> {
    parse_matching_numstat(bytes, |_| true)
}

pub(super) fn parse_matching_numstat(
    bytes: &[u8],
    mut include: impl FnMut(&str) -> bool,
) -> HashMap<Cow<'_, str>, LineCounts> {
    let mut counts = HashMap::new();
    let mut records = complete_records(bytes);
    while let Some(record) = records.next() {
        let Ok(record) = std::str::from_utf8(record) else {
            continue;
        };
        let mut fields = record.splitn(3, '\t');
        let (Some(added), Some(deleted), Some(path)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let path = if path.is_empty() {
            // A rename: the source and destination follow as separate records.
            let (Some(_), Some(path)) = (records.next(), records.next()) else {
                break;
            };
            String::from_utf8_lossy(path)
        } else {
            Cow::Borrowed(path)
        };
        if !include(path.as_ref()) {
            continue;
        }
        let lines = added.parse().ok().zip(deleted.parse().ok());
        counts.insert(path, lines);
    }
    counts
}

fn count_untracked(root: &Path, relative: &str, budget: &mut u64) -> LineCounts {
    let path = root.join(relative);
    let metadata = fs::symlink_metadata(&path).ok()?;
    let size = metadata.len();
    if !metadata.is_file() || size > MAX_UNTRACKED_FILE_BYTES || size > *budget {
        return None;
    }
    *budget -= size;
    count_text_lines(fs::File::open(path).ok()?.take(MAX_UNTRACKED_FILE_BYTES))
}

fn count_text_lines(mut input: impl Read) -> LineCounts {
    let mut buffer = [0; 8 * 1024];
    let mut newlines = 0;
    let mut last = b'\n';
    loop {
        let len = match input.read(&mut buffer) {
            Ok(0) => break,
            Ok(len) => len,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        last = buffer[len - 1];
        // A chunk is at most 8 KiB. Reduce both byte tests together,
        // without branching once per byte of an ordinary text file.
        let (contains_nul, count) = buffer[..len].iter().fold((false, 0u16), |acc, &byte| {
            (acc.0 | (byte == 0), acc.1 + u16::from(byte == b'\n'))
        });
        if contains_nul {
            // Binary files have no line count. Admission already charged the
            // full metadata size, so the remaining bytes need not be read.
            return None;
        }
        newlines += u64::from(count);
    }
    Some((newlines + u64::from(last != b'\n'), 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_untracked_line_count_leaves_the_tail_unread() {
        let mut source = std::io::repeat(0).take(MAX_UNTRACKED_FILE_BYTES);
        assert_eq!(count_text_lines(&mut source), None);
        assert!(source.limit() > 0);
    }

    #[test]
    fn limited_numstat_keeps_last_counts_and_complete_rename_destinations() {
        let bytes = b"2\t1\tvisible\x003\t4\texcluded\x00-\t-\tvisible\x005\t6\t\x00old\x00new\x007\t8\tcut";
        let limited =
            parse_matching_numstat(bytes, |path| matches!(path, "visible" | "new" | "cut"));
        assert_eq!(limited.len(), 2);
        assert_eq!(limited.get("visible"), Some(&None));
        assert_eq!(limited.get("new"), Some(&Some((5, 6))));
    }

    #[test]
    fn numstat_borrows_valid_paths_and_keeps_lossy_rename_and_truncation_rules() {
        let counts = parse_numstat(
            b"1\t2\tordinary\x003\t4\t\x00old\x00new\x005\t6\t\x00old2\x00invalid\xff\x00-\t-\tbinary\x007\t8\tcut",
        );
        for (path, expected) in [("ordinary", (1, 2)), ("new", (3, 4))] {
            let (key, lines) = counts.get_key_value(path).unwrap();
            assert!(matches!(key, Cow::Borrowed(_)));
            assert_eq!(*lines, Some(expected));
        }
        let (key, lines) = counts.get_key_value("invalid�").unwrap();
        assert!(matches!(key, Cow::Owned(_)));
        assert_eq!(*lines, Some((5, 6)));
        assert_eq!(counts.get("binary"), Some(&None));
        assert!(!counts.contains_key("cut"));
        assert_eq!(counts.len(), 4);
    }
}
