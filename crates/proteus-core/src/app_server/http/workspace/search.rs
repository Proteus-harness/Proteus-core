//! Fuzzy search over workspace file and directory paths. Inside a Git
//! repository the candidates are the files Git does not ignore; elsewhere
//! a bounded walk that skips `.git` provides them.
use std::{
    cmp::Ordering,
    collections::{BTreeSet, BinaryHeap},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Result, ensure};
use serde::Serialize;

use super::{super::query::query_params_for, WorkspaceEntry};

const MAX_RESULTS: usize = 200;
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

#[derive(Eq, PartialEq)]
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

pub(crate) fn search(root: &Path, query: String) -> Result<WorkspaceSearch> {
    let terms = terms(&query);
    let canonical = root.canonicalize()?;
    let (entries, truncated) = match super::git::visible_files(&canonical, MAX_LISTING_BYTES)? {
        Some(listing) => rank(
            root,
            &terms,
            listing.paths(),
            std::iter::empty(),
            listing.truncated,
        ),
        None => {
            let (files, empty_dirs, truncated) = walk(&canonical);
            rank(
                root,
                &terms,
                files.iter().map(String::as_str),
                empty_dirs.iter().map(String::as_str),
                truncated,
            )
        }
    };
    Ok(WorkspaceSearch {
        query,
        entries,
        truncated,
    })
}

fn rank<'a>(
    root: &Path,
    terms: &[String],
    files: impl Iterator<Item = &'a str>,
    empty_dirs: impl Iterator<Item = &'a str>,
    truncated: bool,
) -> (Vec<WorkspaceEntry>, bool) {
    // Git lists files, not directories. Score each unique borrowed
    // parent at discovery, reusing the separators needed to find it.
    let mut directories = BTreeSet::new();
    let mut scored = Vec::new();
    let mut ascii_scratch = String::new();
    for (path, directory) in files
        .map(|path| (path, false))
        .chain(empty_dirs.map(|path| (path, true)))
    {
        let mut name_start = 0;
        let mut depth = 0;
        for (index, _) in path.match_indices('/') {
            let prefix = &path[..index];
            if directories.insert(prefix)
                && let Some(score) = score(terms, prefix, name_start, depth, &mut ascii_scratch)
            {
                scored.push(Ranked {
                    score,
                    path: prefix,
                    directory: true,
                });
            }
            depth += 1;
            name_start = index + 1;
        }
        if (!directory || directories.insert(path))
            && let Some(score) = score(terms, path, name_start, depth, &mut ascii_scratch)
        {
            scored.push(Ranked {
                score,
                path,
                directory,
            });
        }
    }
    drop((directories, ascii_scratch));
    // Heapify the borrowed candidates and rank only the matches we need.
    let mut scored = BinaryHeap::from(scored);
    let mut entries = Vec::new();
    let mut candidate = PathBuf::new();
    while entries.len() < MAX_RESULTS {
        let Some(Ranked {
            path, directory, ..
        }) = scored.pop()
        else {
            break;
        };
        // Tracked files deleted from the work tree are still in the index.
        root.clone_into(&mut candidate);
        candidate.push(path);
        if fs::symlink_metadata(&candidate).is_err() {
            continue;
        }
        let name_len = path.rsplit('/').next().unwrap_or(path).len();
        entries.push(WorkspaceEntry::new(
            path.to_owned(),
            name_len,
            if directory { "directory" } else { "file" },
        ));
    }
    (entries, truncated || !scored.is_empty())
}

/// Files and otherwise invisible empty directories below `root`, without following symlinks.
fn walk(root: &Path) -> (Vec<String>, Vec<String>, bool) {
    let mut empty_dirs = Vec::new();
    let mut files = Vec::new();
    let mut pending: Vec<PathBuf> = vec![PathBuf::new()];
    let mut seen = 0;
    while let Some(dir) = pending.pop() {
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
            if seen > MAX_WALK_ENTRIES {
                return (files, empty_dirs, true);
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
    (files, empty_dirs, false)
}

/// Every term must match the path; `None` otherwise. Higher is better:
/// a match in the file name beats one spread over directories, a
/// contiguous match beats a scattered subsequence.
fn score(
    terms: &[String],
    path: &str,
    mut name_start: usize,
    depth: i64,
    ascii_scratch: &mut String,
) -> Option<i64> {
    let folded;
    let lower = if path
        .bytes()
        .all(|byte| byte.is_ascii() && !byte.is_ascii_uppercase())
    {
        path
    } else if path.is_ascii() {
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
        } else {
            subsequence(term, lower, name_start)?
        };
    }
    Some(total - depth)
}

/// Scattered match: points for characters that start a segment or fall in
/// the file name, penalties for gaps.
fn subsequence(term: &str, path: &str, name_start: usize) -> Option<i64> {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn score(terms: &[String], path: &str) -> Option<i64> {
        super::score(
            terms,
            path,
            path.rfind('/').map_or(0, |index| index + 1),
            path.matches('/').count() as i64,
            &mut String::new(),
        )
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
        // The index still knows a file at the same path. Preserve the
        // existing directory-before-file tie and the bounded ranking.
        assert_eq!(result.entries[1].path, "report");
        assert_eq!(result.entries[1].kind, "file");
        for (index, entry) in result.entries[2..].iter().enumerate() {
            assert_eq!(entry.path, format!("report-{index:03}.txt"));
            assert_eq!(entry.kind, "file");
        }
        let result = search(root, "report-hidden".to_owned()).unwrap();
        assert!(result.entries.is_empty());
        assert!(!result.truncated);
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
