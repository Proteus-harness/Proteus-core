//! Fuzzy search over workspace file and directory paths. Inside a Git
//! repository the candidates are the files Git does not ignore; elsewhere
//! a bounded walk that skips `.git` provides them.
use std::{
    cmp::Ordering,
    collections::{BinaryHeap, HashSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Result, ensure};
use serde::Serialize;

use super::{super::query::query_params_for, WorkspaceEntry};

const MAX_RESULTS: usize = 200;
// A stale index can retain thousands of paths. Keep the extra work needed
// to distinguish an exact fit from overflow bounded on each search.
const MAX_OVERFLOW_PROBES: usize = 32;
const RANK_PREFIX: usize = MAX_RESULTS + MAX_OVERFLOW_PROBES;
const MAX_WALK_ENTRIES: usize = 50_000;
const MAX_LISTING_BYTES: usize = 32 * 1024 * 1024;

#[derive(Serialize)]
pub(crate) struct WorkspaceSearch {
    query: String,
    entries: Vec<WorkspaceEntry>,
    truncated: bool,
}

pub(crate) fn query_text(query: Option<&str>) -> Result<String> {
    let [text] = query_params_for(query, ["q"], "search")?;
    let text = text.unwrap_or_default();
    ensure!(!text.trim().is_empty(), "search requires a non-empty q");
    Ok(text)
}

fn terms(query: &str) -> Vec<String> {
    query.split_whitespace().map(str::to_lowercase).collect()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Ranked<'a> {
    score: i64,
    path: &'a str,
    directory: bool,
}

impl Ord for Ranked<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.score
            .cmp(&other.score)
            .then_with(|| other.path.len().cmp(&self.path.len()))
            .then_with(|| other.path.cmp(self.path))
            // A directory precedes a tracked file at the same path.
            .then_with(|| self.directory.cmp(&other.directory))
    }
}

impl PartialOrd for Ranked<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Default)]
struct RankedPrefix<'a> {
    rows: Vec<Ranked<'a>>,
    floor: Option<Ranked<'a>>,
}

impl<'a> RankedPrefix<'a> {
    fn push(&mut self, row: Ranked<'a>) {
        if self.floor.is_some_and(|floor| row <= floor) {
            return;
        }
        self.rows.push(row);
        if self.rows.len() == 2 * RANK_PREFIX {
            self.trim();
        }
    }

    fn trim(&mut self) {
        // Any row at or below this cutoff cannot improve the retained prefix.
        // Trim in batches so reverse-ranked arrival does not pay per-row heap
        // maintenance. An omitted row is reconsidered only on the fallback.
        let (_, floor, _) = self
            .rows
            .select_nth_unstable_by(RANK_PREFIX - 1, |a, b| b.cmp(a));
        self.floor = Some(*floor);
        self.rows.truncate(RANK_PREFIX);
    }

    fn into_descending(mut self) -> (Vec<Ranked<'a>>, bool) {
        if self.rows.len() > RANK_PREFIX {
            self.trim();
        }
        self.rows.sort_unstable_by(|a, b| b.cmp(a));
        (self.rows, self.floor.is_some())
    }
}

#[cfg(test)]
pub(in crate::app_server::http) fn search(root: &Path, query: String) -> Result<WorkspaceSearch> {
    search_until(root, query, &|| false)
}

fn check_canceled(canceled: &impl Fn() -> bool) -> Result<()> {
    ensure!(!canceled(), "workspace search canceled");
    Ok(())
}

pub(super) fn search_until(
    root: &Path,
    query: String,
    canceled: &impl Fn() -> bool,
) -> Result<WorkspaceSearch> {
    check_canceled(canceled)?;
    let terms = terms(&query);
    let canonical = root.canonicalize()?;
    let listing = super::git::visible_files(&canonical, MAX_LISTING_BYTES)?;
    check_canceled(canceled)?;
    let (entries, truncated) = match listing {
        Some(listing) => {
            let lexical = listing.lexical_directories(canceled)?;
            let needle = if lexical {
                AsciiNeedle::select(&terms, listing.search_probe_records())
            } else {
                None
            };
            rank_until(
                root,
                &terms,
                || listing.paths(),
                std::iter::empty,
                listing.truncated,
                lexical,
                needle,
                canceled,
            )?
        }
        None => {
            let (files, empty_dirs, truncated) = walk_until(&canonical, canceled)?;
            rank_until(
                root,
                &terms,
                || files.iter().map(String::as_str),
                || empty_dirs.iter().map(String::as_str),
                truncated,
                false,
                None,
                canceled,
            )?
        }
    };
    Ok(WorkspaceSearch {
        query,
        entries,
        truncated,
    })
}

#[cfg(test)]
fn rank<'a>(
    root: &Path,
    terms: &[String],
    files: impl Iterator<Item = &'a str> + Clone,
    empty_dirs: impl Iterator<Item = &'a str> + Clone,
    truncated: bool,
) -> (Vec<WorkspaceEntry>, bool) {
    rank_until(
        root,
        terms,
        || files.clone(),
        || empty_dirs.clone(),
        truncated,
        false,
        None,
        &|| false,
    )
    .unwrap()
}

fn rank_until<'a, F, D>(
    root: &Path,
    terms: &[String],
    files: impl Fn() -> F,
    empty_dirs: impl Fn() -> D,
    truncated: bool,
    lexical: bool,
    needle: Option<AsciiNeedle>,
    canceled: &impl Fn() -> bool,
) -> Result<(Vec<WorkspaceEntry>, bool)>
where
    F: Iterator<Item = &'a str>,
    D: Iterator<Item = &'a str>,
{
    let mut prefix = RankedPrefix::default();
    score_captured(
        terms,
        files(),
        empty_dirs(),
        lexical,
        canceled,
        needle,
        |row| prefix.push(row),
    )?;
    let (ranked, omitted) = prefix.into_descending();
    let (entries, has_more) = classify(root, ranked, truncated, omitted, canceled)?;
    if !omitted || (entries.len() == MAX_RESULTS && has_more) {
        return Ok((entries, has_more));
    }

    // Stale Git entries or distinct ranks for one live path can fill the
    // prefix. Preserve exact ordering and the original overflow probe
    // semantics by replaying the captured listing, not by invoking Git again.
    drop(entries);
    check_canceled(canceled)?;
    let mut full = Vec::new();
    score_captured(
        terms,
        files(),
        empty_dirs(),
        lexical,
        canceled,
        needle,
        |row| full.push(row),
    )?;
    let mut heap = BinaryHeap::from(full);
    classify(
        root,
        std::iter::from_fn(|| heap.pop()),
        truncated,
        false,
        canceled,
    )
}

fn score_captured<'a>(
    terms: &[String],
    files: impl Iterator<Item = &'a str>,
    empty_dirs: impl Iterator<Item = &'a str>,
    lexical: bool,
    canceled: &impl Fn() -> bool,
    needle: Option<AsciiNeedle>,
    mut admit: impl FnMut(Ranked<'a>),
) -> Result<()> {
    // Git lists files, not directories. Score each unique borrowed
    // parent at discovery, reusing the separators needed to find it.
    let requires_unicode = terms.iter().any(|term| !term.is_ascii());
    let mut directories = HashSet::new();
    let mut ascii_scratch = String::new();
    let mut previous_parent = None;
    let mut previous_path = "";
    let mut score_path = |path: &'a str, directory: bool| {
        let parent_end = path.rfind('/');
        let parent = parent_end.map(|end| &path[..end]);
        let name_start = parent_end.map_or(0, |end| end + 1);
        let depth = if let Some((last, depth)) = previous_parent
            && last == parent
        {
            // Consecutive siblings have already discovered exactly the
            // same directory candidates. Rank only the new basename.
            depth
        } else {
            let depth = parent.map_or(0, |parent| {
                1 + parent.bytes().filter(|&byte| byte == b'/').count() as i64
            });
            let mut separators = path.match_indices('/').rev().peekable();
            let mut parent_depth = depth;
            while let Some((index, _)) = separators.next() {
                let prefix = &path[..index];
                let seen = if lexical {
                    // In the verified Git-only order, all paths starting with
                    // a directory plus '/' are contiguous. Comparing that
                    // prefix to the previous file is sufficient.
                    previous_path
                        .as_bytes()
                        .starts_with(&path.as_bytes()[..=index])
                } else {
                    // The nonlexical listing can revisit a prefix later.
                    !directories.insert(prefix)
                };
                if seen {
                    break;
                }
                parent_depth -= 1;
                let component_start = separators.peek().map_or(0, |&(end, _)| end + 1);
                if let Some(score) = score(
                    terms,
                    prefix,
                    component_start,
                    parent_depth,
                    requires_unicode,
                    &mut ascii_scratch,
                ) {
                    admit(Ranked {
                        score,
                        path: prefix,
                        directory: true,
                    });
                }
            }
            previous_parent = Some((parent, depth));
            depth
        };
        previous_path = path;
        if (!directory || directories.insert(path))
            && let Some(score) = score(
                terms,
                path,
                name_start,
                depth,
                requires_unicode,
                &mut ascii_scratch,
            )
        {
            admit(Ranked {
                score,
                path,
                directory,
            });
        }
    };
    let mut paths = files
        .map(|path| (path, false))
        .chain(empty_dirs.map(|path| (path, true)))
        .enumerate();
    if let Some(byte) = needle {
        let (mut tried, mut possible) = (0_u8, 0_u8);
        for (index, (path, directory)) in paths.by_ref() {
            if index % 64 == 0 {
                check_canceled(canceled)?;
            }
            tried += 1;
            if path.len() > 1024 || byte.might_match(path.as_bytes()) {
                score_path(path, directory);
                possible += 1;
                if possible > 8 {
                    // Resume at the next original index using the same
                    // directory state, with no mask probe in a dense suffix.
                    break;
                }
            }
            // Removing no-match paths leaves the remaining paths sorted.
            if tried == 32 {
                (tried, possible) = (0, 0);
            }
        }
    }
    for (index, (path, directory)) in paths {
        if index % 64 == 0 {
            check_canceled(canceled)?;
        }
        score_path(path, directory);
    }
    check_canceled(canceled)
}

#[derive(Clone, Copy)]
struct AsciiNeedle {
    byte: u8,
    word: u64,
}

impl AsciiNeedle {
    fn select<'a>(terms: &[String], records: impl Iterator<Item = &'a [u8]>) -> Option<Self> {
        // Require a small bounded prefix that confirms this is a sparse
        // query, not a dense scan. A missing byte is proof only for an
        // individual path, never a claim about later paths.
        let byte = *terms.first()?.as_bytes().first()?;
        let needle = Self::new(byte.is_ascii().then_some(byte)?);
        let (mut rows, mut possible) = (0_u8, 0_u8);
        for path in records.take(32) {
            if path.len() > 1024 {
                return None;
            }
            rows += 1;
            possible += u8::from(needle.might_match(path));
            if possible > 8 {
                return None;
            }
        }
        (rows == 32).then_some(needle)
    }

    fn new(byte: u8) -> Self {
        // ASCII case pairs differ by 0x20. Other aliases can only keep a
        // candidate on the unchanged scorer, never reject a real match.
        let byte = byte | 0x20;
        Self {
            byte,
            word: u64::from_ne_bytes([byte; 8]),
        }
    }

    fn might_match(self, path: &[u8]) -> bool {
        const HIGH: u64 = u64::from_ne_bytes([0x80; 8]);
        const ONES: u64 = u64::from_ne_bytes([1; 8]);
        const FOLD: u64 = u64::from_ne_bytes([0x20; 8]);
        let (words, tail) = path.as_chunks::<8>();
        for &bytes in words {
            let word = u64::from_ne_bytes(bytes);
            let x = (word | FOLD) ^ self.word;
            // Retain every Unicode path for the existing Unicode fold.
            if word & HIGH != 0 || x.wrapping_sub(ONES) & !x & HIGH != 0 {
                return true;
            }
        }
        tail.iter()
            .any(|&byte| !byte.is_ascii() || byte | 0x20 == self.byte)
    }
}

fn classify<'a>(
    root: &Path,
    ranked: impl IntoIterator<Item = Ranked<'a>>,
    truncated: bool,
    omitted: bool,
    canceled: &impl Fn() -> bool,
) -> Result<(Vec<WorkspaceEntry>, bool)> {
    let mut entries = Vec::new();
    let mut emitted = HashSet::new();
    let mut candidate = PathBuf::new();
    let mut overflow_probes = 0;
    for (classified, Ranked { path, .. }) in ranked.into_iter().enumerate() {
        if classified % 64 == 0 {
            check_canceled(canceled)?;
        }
        let at_limit = entries.len() == MAX_RESULTS;
        if at_limit && (truncated || overflow_probes == MAX_OVERFLOW_PROBES) {
            return Ok((entries, true));
        }
        overflow_probes += usize::from(at_limit);
        // A stale Git index can name a file at the same path as a directory
        // inferred from a child. Track only paths already returned, bounded
        // by MAX_RESULTS, to keep the result list and its limit unique.
        if emitted.contains(path) {
            continue;
        }
        // Classify the live leaf without following links. An indexed
        // directory such as a submodule still appears even without children.
        root.clone_into(&mut candidate);
        candidate.push(path);
        let Ok(metadata) = fs::symlink_metadata(&candidate) else {
            continue;
        };
        if at_limit {
            return Ok((entries, true));
        }
        emitted.insert(path);
        let name_len = path.rsplit('/').next().unwrap_or(path).len();
        entries.push(WorkspaceEntry::new(
            path.to_owned(),
            name_len,
            if metadata.is_dir() {
                "directory"
            } else {
                "file"
            },
        ));
    }
    // The original scan reports truncation upon seeing an additional
    // candidate after exhausting its overflow probes.
    let probe_limit =
        omitted && entries.len() == MAX_RESULTS && overflow_probes == MAX_OVERFLOW_PROBES;
    Ok((entries, truncated || probe_limit))
}

#[cfg(test)]
fn walk(root: &Path) -> (Vec<String>, Vec<String>, bool) {
    walk_until(root, &|| false).unwrap()
}

/// Files and otherwise invisible empty directories below `root`, without following symlinks.
fn walk_until(
    root: &Path,
    canceled: &impl Fn() -> bool,
) -> Result<(Vec<String>, Vec<String>, bool)> {
    let mut empty_dirs = Vec::new();
    let mut files = Vec::new();
    let mut pending: Vec<PathBuf> = vec![PathBuf::new()];
    let mut seen = 0;
    while let Some(dir) = pending.pop() {
        check_canceled(canceled)?;
        let Ok(read) = fs::read_dir(root.join(&dir)) else {
            continue;
        };
        let mut read = read.peekable();
        if read.peek().is_none() {
            if !dir.as_os_str().is_empty()
                && let Ok(path) = dir.into_os_string().into_string()
            {
                // Ranking uses Git-style separators for parent and basename.
                #[cfg(windows)]
                let path = path.replace('\\', "/");
                empty_dirs.push(path);
            }
            continue;
        }
        for entry in read.flatten() {
            seen += 1;
            if seen % 64 == 0 {
                check_canceled(canceled)?;
            }
            if seen > MAX_WALK_ENTRIES {
                return Ok((files, empty_dirs, true));
            }
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() && name == ".git" {
                continue;
            }
            let relative = if dir.as_os_str().is_empty() {
                PathBuf::from(name)
            } else {
                let mut path = PathBuf::with_capacity(dir.as_os_str().len() + 1 + name.len());
                path.push(&dir);
                path.push(name);
                path
            };
            if kind.is_dir() {
                pending.push(relative);
            } else if let Ok(path) = relative.into_os_string().into_string() {
                files.push(path);
            }
        }
    }
    Ok((files, empty_dirs, false))
}

/// ASCII without uppercase can borrow the original pathname for scoring.
fn ascii_without_uppercase(bytes: &[u8]) -> bool {
    const HIGH: u64 = u64::from_ne_bytes([0x80; 8]);
    const FIRST: u64 = u64::from_ne_bytes([b'A'; 8]);
    const END: u64 = u64::from_ne_bytes([b'Z' + 1; 8]);
    // Keep the ordinary early exit for a leading uppercase/Unicode name.
    if bytes
        .first()
        .is_some_and(|byte| !byte.is_ascii() || byte.is_ascii_uppercase())
    {
        return false;
    }
    let (words, tail) = bytes.as_chunks::<8>();
    words.iter().all(|&bytes| {
        let word = u64::from_ne_bytes(bytes);
        // With every high bit set, subtracting either bound cannot borrow
        // across byte lanes. The lane keeps that bit iff it meets the bound.
        let marked = word | HIGH;
        let uppercase = (marked - FIRST) & !(marked - END);
        (word | uppercase) & HIGH == 0
    }) && tail
        .iter()
        .all(|byte| byte.is_ascii() && !byte.is_ascii_uppercase())
}

/// Every term must match the path; `None` otherwise. Higher is better:
/// a match in the file name beats one spread over directories, a
/// contiguous match beats a scattered subsequence.
fn score(
    terms: &[String],
    path: &str,
    mut name_start: usize,
    depth: i64,
    requires_unicode: bool,
    ascii_scratch: &mut String,
) -> Option<i64> {
    let folded;
    let lower = if !requires_unicode && ascii_without_uppercase(path.as_bytes()) {
        path
    } else if path.is_ascii() {
        // An ASCII path stays ASCII under lowercasing. It cannot contain
        // the required non-ASCII scalar, even as a scattered match.
        if requires_unicode {
            return None;
        }
        // ASCII case folding preserves byte offsets. Reuse storage across
        // files and parent candidates without changing Unicode case mapping.
        ascii_scratch.clear();
        ascii_scratch.push_str(path);
        ascii_scratch.make_ascii_lowercase();
        ascii_scratch
    } else {
        folded = path.to_lowercase();
        // Unicode lowercasing can change the byte offset of the name.
        name_start = folded.rfind('/').map_or(0, |index| index + 1);
        folded.as_str()
    };
    let name = &lower[name_start..];
    let mut total = 0;
    for term in terms {
        total += if name == term {
            4000
        } else if name.starts_with(term) {
            3000
        } else if name.contains(term) {
            2000
        } else if name_start != 0 && lower.contains(term) {
            // For a top-level candidate the name was already the whole path.
            1000
        } else if term.len() == 1 {
            // Both exact substring searches already rejected this one-byte term.
            return None;
        } else {
            subsequence(term, lower, name_start)?
        };
    }
    Some(total - depth)
}

/// Scattered match: points for characters that start a segment or fall in
/// the file name, penalties for gaps.
fn subsequence(term: &str, path: &str, name_start: usize) -> Option<i64> {
    // A byte from an ASCII query cannot match inside a multibyte scalar.
    // Only ASCII separators earn a boundary bonus, even in a Unicode path.
    if path.len() >= 24 && term.is_ascii() {
        return ascii_subsequence(term.as_bytes(), path.as_bytes(), name_start);
    }
    let mut score = 0;
    let mut chars = path.char_indices();
    let mut previous: Option<char> = None;
    let mut next: Option<usize> = None;
    for wanted in term.chars() {
        loop {
            let (index, current) = chars.next()?;
            let before = previous;
            previous = Some(current);
            if current != wanted {
                continue;
            }
            if matches!(before, None | Some('/' | '_' | '-' | '.' | ' ')) {
                score += 30;
            }
            if index >= name_start {
                score += 10;
            }
            match next {
                Some(expected) if index == expected => score += 15,
                Some(_) => score -= 3,
                None => {}
            }
            next = Some(index + current.len_utf8());
            break;
        }
    }
    Some(score)
}

fn ascii_subsequence(term: &[u8], path: &[u8], name_start: usize) -> Option<i64> {
    let mut score = 0;
    let mut next = 0;
    for &wanted in term {
        let index = next + memchr::memchr(wanted, path.get(next..)?)?;
        if index == 0 || matches!(path[index - 1], b'/' | b'_' | b'-' | b'.' | b' ') {
            score += 30;
        }
        if index >= name_start {
            score += 10;
        }
        if next != 0 {
            score += if index == next { 15 } else { -3 };
        }
        next = index + 1;
    }
    Some(score)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_scatter_keeps_separator_bonuses_and_unicode_path_offsets() {
        let path = "modules/very-long-目录/éa_b-c.rs";
        let name_start = path.rfind('/').unwrap() + 1;
        assert_eq!(subsequence("abc", path, name_start), Some(84));
        assert_eq!(subsequence("éac", path, name_start), Some(102));
        assert_eq!(subsequence("abcd", path, name_start), None);
        assert_eq!(score(&terms("z"), path), None);
        assert_eq!(score(&terms("a"), path), Some(1998));

        // Kelvin sign folds to one byte. The basename offset needs to be
        // recomputed before the scattered ASCII match on the 25-byte path.
        let folded = format!("{}K/a_b-c", "x".repeat(18));
        assert_eq!(score(&terms("abc"), &folded), Some(113));

        for len in [23, 24, 25] {
            let path = format!("{}/a_b-c.rs", "x".repeat(len - 9));
            assert_eq!(path.len(), len);
            assert_eq!(subsequence("abc", &path, len - 8), Some(114));
        }
    }

    fn score(terms: &[String], path: &str) -> Option<i64> {
        super::score(
            terms,
            path,
            path.rfind('/').map_or(0, |index| index + 1),
            path.matches('/').count() as i64,
            terms.iter().any(|term| !term.is_ascii()),
            &mut String::new(),
        )
    }

    #[test]
    fn lexical_git_directory_admission_matches_the_full_set_in_path_order() {
        let mut paths = [
            "Alpha/界.rs",
            "alpha",
            "alpha-plain/file",
            "alpha/beta",
            "alpha/beta/child",
            "alpha/beta/child/résumé document",
            "alpha/beta/child/résumé document",
            "alpha/beta/δ example",
            "alpha/gamma/tokens",
            "α::test/🦀.rs",
        ];
        paths.sort_unstable();
        for query in ["alpha", "a b", "界", "α", "a", "🦀", "absent"] {
            let terms = terms(query);
            let collect = |lexical| {
                let mut scores = Vec::new();
                score_captured(
                    &terms,
                    paths.into_iter(),
                    std::iter::empty(),
                    lexical,
                    &|| false,
                    None,
                    |score| scores.push(score),
                )
                .unwrap();
                scores
            };
            assert_eq!(collect(false), collect(true), "{query}");
        }
    }

    #[test]
    fn broad_search_keeps_a_bounded_prefix_with_the_exact_rank_order() {
        let names: Vec<_> = (0..100_000).map(|n| format!("needle-{n:05}")).collect();
        let query = terms("needle");
        let count = names.len();
        for reversed in [false, true] {
            let paths = || (0..count).map(move |n| if reversed { count - n - 1 } else { n });
            let mut baseline = Vec::new();
            let mut prefix = RankedPrefix::default();
            let mut peak = 0;
            score_captured(
                &query,
                paths().map(|n| names[n].as_str()),
                std::iter::empty(),
                false,
                &|| false,
                None,
                |row| {
                    baseline.push(row);
                    prefix.push(row);
                    peak = peak.max(prefix.rows.capacity());
                },
            )
            .unwrap();
            baseline.sort_unstable_by(|a, b| b.cmp(a));
            assert_eq!(baseline.len(), names.len());
            let (ranked, omitted) = prefix.into_descending();
            assert!(omitted);
            assert!(peak <= (2 * RANK_PREFIX).next_power_of_two(), "{peak}");
            assert_eq!(ranked, baseline[..RANK_PREFIX]);
        }
    }

    #[test]
    fn advertised_omitted_tail_preserves_the_overflow_probe_fence() {
        let temp = tempfile::tempdir().unwrap();
        let prefix_paths: Vec<_> = (0..RANK_PREFIX).map(|n| format!("needle-{n:03}")).collect();
        for path in &prefix_paths[..MAX_RESULTS] {
            fs::write(temp.path().join(path), "").unwrap();
        }
        let prefix = || {
            prefix_paths.iter().map(|path| Ranked {
                score: 3000,
                path,
                directory: false,
            })
        };
        let (exact, clipped) = classify(temp.path(), prefix(), false, false, &|| false).unwrap();
        assert_eq!(exact.len(), MAX_RESULTS);
        assert!(!clipped);
        let (same, clipped) = classify(temp.path(), prefix(), false, true, &|| false).unwrap();
        assert_eq!(same.len(), MAX_RESULTS);
        assert!(clipped);
    }

    #[test]
    fn stale_prefix_fallback_can_be_cancelled_before_rescoring() {
        use std::cell::Cell;

        let temp = tempfile::tempdir().unwrap();
        let paths: Vec<_> = (0..(RANK_PREFIX + 1))
            .map(|n| format!("needle-{n:03}"))
            .collect();
        let scans = Cell::new(0);
        let result = rank_until(
            temp.path(),
            &terms("needle"),
            || {
                scans.set(scans.get() + 1);
                paths.iter().map(String::as_str)
            },
            std::iter::empty,
            false,
            false,
            None,
            &|| scans.get() == 2,
        );
        assert_eq!(scans.get(), 2);
        assert_eq!(
            result.err().unwrap().to_string(),
            "workspace search canceled"
        );
    }

    #[test]
    fn sibling_paths_reuse_exact_parent_ranking_without_hiding_empty_directories() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let folder = "a/needle/b/c";
        fs::create_dir_all(root.join(folder).join("needle-empty")).unwrap();
        fs::create_dir_all(root.join("else/needle-parent")).unwrap();
        fs::write(root.join(folder).join("needle.txt"), "").unwrap();
        let mut files = (0..4_096)
            .map(|n| format!("{folder}/z{n:04}"))
            .collect::<Vec<_>>();
        files.push(format!("{folder}/needle.txt"));
        let (entries, truncated) = rank(
            root,
            &terms("needle"),
            files.iter().map(String::as_str),
            ["a/needle/b/c/needle-empty", "else/needle-parent"].into_iter(),
            false,
        );
        assert!(!truncated);
        assert_eq!(
            entries
                .iter()
                .map(|entry| (entry.path.as_str(), entry.kind))
                .collect::<Vec<_>>(),
            [
                ("a/needle", "directory"),
                ("else/needle-parent", "directory"),
                ("a/needle/b/c/needle.txt", "file"),
                ("a/needle/b/c/needle-empty", "directory"),
                ("a/needle/b", "directory"),
                ("a/needle/b/c", "directory"),
            ],
        );
    }

    #[test]
    fn adjacent_distinct_parents_keep_all_shared_ancestor_ranks() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let deep = "start/needle/α/β/γ/δ";
        let mut files = Vec::new();
        for prefix in [deep, "else/needle"] {
            for leaf in ["c", "a", "b"] {
                let parent = format!("{prefix}/{leaf}");
                fs::create_dir_all(root.join(&parent)).unwrap();
                let file = format!("{parent}/needle.txt");
                fs::write(root.join(&file), "").unwrap();
                files.push(file);
            }
        }
        files.swap(1, 4);
        let git_like = rank(
            root,
            &terms("needle"),
            files.iter().map(String::as_str),
            std::iter::empty(),
            false,
        );
        let (walked, dirs, truncated) = walk(root);
        let walked = rank(
            root,
            &terms("needle"),
            walked.iter().map(String::as_str),
            dirs.iter().map(String::as_str),
            truncated,
        );
        assert!(!git_like.1 && !walked.1);
        let paths = |rows: &[WorkspaceEntry]| {
            rows.iter()
                .map(|entry| entry.path.clone())
                .collect::<Vec<_>>()
        };
        let ranked = paths(&git_like.0);
        assert_eq!(ranked, paths(&walked.0));
        assert_eq!(ranked.first().map(String::as_str), Some("else/needle"));
        assert!(ranked.iter().any(|path| path == deep));
        assert_eq!(ranked.len(), 18);
    }

    #[cfg(unix)]
    #[test]
    fn non_git_search_reuses_root_names_without_changing_walk_scope() {
        use std::os::unix::{ffi::OsStrExt, fs::symlink};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("sub/.git")).unwrap();
        fs::write(root.join("needle"), "").unwrap();
        fs::write(root.join("sub/needle-λ"), "").unwrap();
        fs::write(root.join("sub/.git/needle-hidden"), "").unwrap();
        fs::write(root.join(std::ffi::OsStr::from_bytes(b"needle-\xff")), "").unwrap();
        symlink(root.join("sub"), root.join("needle-link")).unwrap();

        let result = search(root, "needle".to_owned()).unwrap();
        let mut paths: Vec<_> = result.entries.iter().map(|row| row.path.as_str()).collect();
        paths.sort_unstable();
        assert_eq!(paths, ["needle", "needle-link", "sub/needle-λ"]);
        assert!(!result.truncated);
    }

    #[test]
    fn git_workspace_search_keeps_ties_ignores_and_result_cap() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(root)
                .output()
                .unwrap();
            assert!(output.status.success(), "{:?}: {:?}", args, output.stderr);
        };
        git(&["init", "-q"]);
        fs::write(root.join(".gitignore"), "report-hidden\n").unwrap();
        fs::write(root.join("report"), "").unwrap();
        fs::write(root.join("report-missing"), "").unwrap();
        git(&["add", "--", "report", "report-missing"]);
        fs::remove_file(root.join("report")).unwrap();
        fs::remove_file(root.join("report-missing")).unwrap();
        fs::create_dir(root.join("report")).unwrap();
        fs::write(root.join("report/data.txt"), "").unwrap();
        fs::write(root.join("report-hidden"), "").unwrap();
        for index in 0..205 {
            fs::write(root.join(format!("report-{index:03}.txt")), "").unwrap();
        }

        let result = search(root, "REPORT".to_owned()).unwrap();
        assert!(result.truncated);
        assert_eq!(result.entries.len(), MAX_RESULTS);
        assert_eq!(result.entries[0].path, "report");
        assert_eq!(result.entries[0].kind, "directory");
        // The old tracked file should not obscure the real directory or
        // consume a row of the bounded results.
        assert_eq!(
            result
                .entries
                .iter()
                .filter(|entry| entry.path == "report")
                .count(),
            1
        );
        for (index, entry) in result.entries[1..].iter().enumerate() {
            assert_eq!(entry.path, format!("report-{index:03}.txt"));
            assert_eq!(entry.kind, "file");
        }
        let result = search(root, "report-hidden".to_owned()).unwrap();
        assert!(result.entries.is_empty());
        assert!(!result.truncated);
    }

    #[test]
    fn git_search_uses_the_live_kind_even_without_a_visible_child() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(root)
                .output()
                .unwrap();
            assert!(output.status.success(), "{:?}: {:?}", args, output.stderr);
        };
        git(&["init", "-q"]);
        let path = root.join("indexed-entry");
        fs::write(&path, "").unwrap();
        git(&["add", "--", "indexed-entry"]);
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();

        let result = search(root, "indexed-entry".to_owned()).unwrap();
        assert_eq!(result.entries.len(), 1);
        assert_eq!(result.entries[0].path, "indexed-entry");
        assert_eq!(result.entries[0].kind, "directory");
    }

    #[test]
    fn git_search_cap_is_not_truncated_by_a_deleted_tracked_file() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let run = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(root)
                .output()
                .unwrap();
            assert!(output.status.success(), "{args:?}: {:?}", output.stderr);
        };
        run(&["init", "-q"]);
        let missing = "report-zzzzzzzz-archive";
        fs::write(root.join(missing), "").unwrap();
        run(&["add", "--", missing]);
        fs::remove_file(root.join(missing)).unwrap();
        for index in 0..MAX_RESULTS {
            fs::write(root.join(format!("report-{index:03}")), "").unwrap();
        }

        let exact = search(root, "report".into()).unwrap();
        assert_eq!(exact.entries.len(), MAX_RESULTS);
        assert!(
            !exact.truncated,
            "a deleted tracked path is not a hidden result"
        );

        fs::write(root.join("report-extra"), "").unwrap();
        let overflow = search(root, "report".into()).unwrap();
        assert_eq!(overflow.entries.len(), MAX_RESULTS);
        assert!(overflow.truncated);
    }

    #[test]
    fn duplicate_does_not_claim_more_search_results_at_the_cap() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let directory = "report-zzzzzzzz-archive";
        fs::create_dir(root.join(directory)).unwrap();
        let mut files = vec![directory.to_owned()];
        for index in 0..MAX_RESULTS - 1 {
            let file = format!("report-{index:03}");
            fs::write(root.join(&file), "").unwrap();
            files.push(file);
        }
        let (entries, truncated) = rank(
            root,
            &terms("report"),
            files.iter().map(String::as_str),
            [directory].into_iter(),
            false,
        );
        assert_eq!(entries.len(), MAX_RESULTS);
        assert_eq!(entries.last().unwrap().path, directory);
        assert!(!truncated, "an already emitted path is not a hidden result");
    }

    #[test]
    fn name_matches_rank_above_scattered_ones() {
        let query = terms("tree");
        let exact = score(&query, "src/files/tree").unwrap();
        let prefix = score(&query, "src/files/tree.rs").unwrap();
        let inside = score(&query, "src/subtree.rs").unwrap();
        let directory = score(&query, "tree/mod.rs").unwrap();
        let scattered = score(&query, "src/t_r_e_e.rs").unwrap();
        assert!(exact > prefix && prefix > inside && inside > directory);
        assert!(directory > scattered);
        assert_eq!(score(&query, "src/main.rs"), None);
        assert_eq!(score(&query, "t_r_e_e.rs"), Some(scattered + 1));
    }

    #[test]
    fn unicode_terms_keep_lowercase_expansions_and_scattered_matches() {
        // U+0130 lowercases to two scalars: i + combining dot above.
        assert_eq!(score(&terms("İ"), "путь/i\u{307}"), Some(3999));
        assert_eq!(score(&terms("ЖЯ"), "Я/Ж_Я"), Some(76));
        assert_eq!(score(&terms("ЖЯ İ"), "Я/Ж_Я"), None);
    }

    #[test]
    fn packed_ascii_classification_matches_each_byte_at_each_offset() {
        let mut bytes = [b';'; 31];
        for offset in 0..bytes.len() {
            for value in 0..=u8::MAX {
                bytes[offset] = value;
                assert_eq!(
                    ascii_without_uppercase(&bytes),
                    value.is_ascii() && !value.is_ascii_uppercase(),
                    "{offset}: {value}"
                );
            }
            bytes[offset] = b';';
        }
    }

    #[test]
    fn unicode_terms_reject_only_paths_that_cannot_supply_them() {
        assert_eq!(score(&terms("file 界"), "src/FILE.rs"), None);
        assert_eq!(score(&terms("file 界"), "src/FILE-界.rs"), Some(4999));
        assert_eq!(score(&terms("İ"), "src/I.rs"), None);
        assert_eq!(score(&terms("İ"), "src/İ.rs"), Some(2999));
        // Normalize the query before classifying it: Kelvin sign becomes 'k'.
        assert_eq!(score(&terms("K"), "src/K.rs"), Some(2999));
        assert_eq!(score(&terms("K"), "src/K.rs"), Some(2999));
    }

    #[test]
    fn every_term_must_match() {
        assert!(score(&terms("files tree"), "src/files/tree.rs").is_some());
        assert_eq!(score(&terms("files graph"), "src/files/tree.rs"), None);
        assert!(score(&terms("FTR"), "src/files/tree.rs").is_some());
    }

    #[test]
    fn non_git_search_finds_empty_directories_and_their_parents() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("needle-parent/needle-empty")).unwrap();
        fs::create_dir_all(root.join("else/.git/needle-hidden")).unwrap();
        let result = search(root, "needle".into()).unwrap();
        let mut paths: Vec<_> = result
            .entries
            .iter()
            .map(|row| (row.path.as_str(), row.kind))
            .collect();
        paths.sort_unstable();
        assert_eq!(
            paths,
            [
                ("needle-parent", "directory"),
                ("needle-parent/needle-empty", "directory"),
            ]
        );
        assert!(!result.truncated);
    }
}
