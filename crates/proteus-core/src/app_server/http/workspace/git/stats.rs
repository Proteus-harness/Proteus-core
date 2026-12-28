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
    if entries.iter().any(|entry| !entry.untracked()) {
        let output = tracked_numstat(root, head)?;
        let counts = if output.success || output.truncated {
            visible_numstat(
                &output.bytes,
                truncated,
                entries
                    .iter()
                    .filter(|entry| !entry.untracked())
                    .map(|entry| entry.path.as_str()),
            )
        } else {
            HashMap::new()
        };
        for entry in entries.iter_mut().filter(|entry| !entry.untracked()) {
            let lines = counts.get(entry.path.as_str()).copied().flatten();
            set_line_counts(entry, lines);
        }
        // Both the raw numstat and its borrowed index die here. A long
        // untracked file read no longer holds the tracked listing in memory.
    }

    let mut budget = MAX_UNTRACKED_TOTAL_BYTES;
    for entry in entries.iter_mut().filter(|entry| entry.untracked()) {
        let lines = count_untracked(root, &entry.path, &mut budget);
        set_line_counts(entry, lines);
    }
    Ok(())
}

fn set_line_counts(entry: &mut Change, lines: LineCounts) {
    entry.added = lines.map(|(added, _)| added);
    entry.deleted = lines.map(|(_, deleted)| deleted);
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

/// A truncated display needs counts only for rows it actually retained.
pub(super) fn visible_numstat<'bytes, 'path>(
    bytes: &'bytes [u8],
    truncated: bool,
    paths: impl Iterator<Item = &'path str>,
) -> HashMap<Cow<'bytes, str>, LineCounts> {
    if !truncated {
        return parse_matching_numstat(bytes, |_| true);
    }
    let mut visible = HashSet::with_capacity(paths.size_hint().1.unwrap_or(0));
    visible.extend(paths);
    parse_matching_numstat(bytes, |path| visible.contains(path))
}

/// `-z` numstat keyed by the new path; a record cut at the output cap is dropped.
fn parse_matching_numstat(
    bytes: &[u8],
    mut include: impl FnMut(&str) -> bool,
) -> HashMap<Cow<'_, str>, LineCounts> {
    let mut counts = HashMap::new();
    let mut records = complete_records(bytes);
    while let Some(record) = records.next() {
        if let Some((path, fields)) = numstat_record(record, &mut records)
            && include(path.as_ref())
        {
            counts.insert(path, numstat_counts(fields));
        }
    }
    counts
}

#[inline]
pub(super) fn numstat_counts([added, deleted]: [&str; 2]) -> LineCounts {
    added.parse().ok().zip(deleted.parse().ok())
}

pub(super) fn numstat_records(bytes: &[u8]) -> impl Iterator<Item = (Cow<'_, str>, [&str; 2])> {
    let mut records = complete_records(bytes);
    std::iter::from_fn(move || {
        while let Some(record) = records.next() {
            if let Some(row) = numstat_record(record, &mut records) {
                return Some(row);
            }
        }
        None
    })
}

#[inline(always)]
fn numstat_record<'a>(
    record: &'a [u8],
    records: &mut impl Iterator<Item = &'a [u8]>,
) -> Option<(Cow<'a, str>, [&'a str; 2])> {
    let record = std::str::from_utf8(record).ok()?;
    let [added, deleted, path] = super::take_fields(record.splitn(3, '\t'))?;
    let path = if path.is_empty() {
        // A rename: the source and destination follow as separate records.
        records.next()?;
        String::from_utf8_lossy(records.next()?)
    } else {
        Cow::Borrowed(path)
    };
    Some((path, [added, deleted]))
}

fn count_untracked(root: &Path, relative: &str, budget: &mut u64) -> LineCounts {
    let path = root.join(relative);
    let metadata = fs::symlink_metadata(&path).ok()?;
    let size = metadata.len();
    if !metadata.is_file() || size > MAX_UNTRACKED_FILE_BYTES || size > *budget {
        return None;
    }
    *budget -= size;
    // Count only the prefix charged to this refresh. A growing log must not
    // spend the enclosing scan's remaining budget a second time.
    count_text_lines(fs::File::open(path).ok()?.take(size))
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
        // Keep the inner reduction in byte lanes: every group fits a u8
        // count, including an input made entirely of LF. Widen only once
        // per group, and stop counting the current read if it is binary.
        for group in buffer[..len].chunks(192) {
            let (contains_nul, count) = group.iter().fold((false, 0u8), |acc, &byte| {
                (acc.0 | (byte == 0), acc.1 + u8::from(byte == b'\n'))
            });
            if contains_nul {
                // Admission charged the full file size before reading.
                return None;
            }
            newlines += u64::from(count);
        }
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
    fn text_line_count_crosses_counter_and_reader_boundaries() {
        let mut text = vec![b'\n'; 8_192 * 2 + 3];
        let expected = Some((text.len() as u64, 0));
        assert_eq!(count_text_lines(text.as_slice()), expected);
        *text.last_mut().unwrap() = b'x';
        assert_eq!(count_text_lines(text.as_slice()), expected);
        for offset in [0, 191, 192, 383, 384, 8_191, 8_192, text.len() - 1] {
            let previous = std::mem::replace(&mut text[offset], 0);
            assert_eq!(count_text_lines(text.as_slice()), None, "NUL at {offset}");
            text[offset] = previous;
        }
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
        let counts = visible_numstat(
            b"1\t2\tordinary\x003\t4\t\x00old\x00new\x005\t6\t\x00old2\x00invalid\xff\x00-\t-\tbinary\x007\t8\tcut",
            false,
            std::iter::empty(),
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
