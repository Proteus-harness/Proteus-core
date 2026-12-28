//! Workspace browsing and the Git panel actions of clients; independent of agent tool execution.
pub(super) mod files;
pub(super) mod git;
mod requests;
pub(super) mod routes;
pub(super) mod search;

use std::{
    fs,
    io::Read,
    path::{Component, Path, PathBuf},
};

use anyhow::{Result, anyhow, bail};
use serde::{Serialize, Serializer, ser::SerializeStruct};

const MAX_ENTRIES: usize = 1000;
const MAX_BYTES: usize = 512 * 1024;

pub(super) struct WorkspaceEntry {
    path: String,
    name_start: usize,
    kind: &'static str,
}

impl WorkspaceEntry {
    fn new(path: String, name_len: usize, kind: &'static str) -> Self {
        // Both producers supply the length of the final UTF-8 basename.
        let name_start = path.len() - name_len;
        Self {
            path,
            name_start,
            kind,
        }
    }

    fn name(&self) -> &str {
        &self.path[self.name_start..]
    }
}

impl Serialize for WorkspaceEntry {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut row = serializer.serialize_struct("WorkspaceEntry", 3)?;
        row.serialize_field("name", self.name())?;
        row.serialize_field("path", &self.path)?;
        row.serialize_field("kind", self.kind)?;
        row.end()
    }
}

#[derive(Serialize)]
pub(super) struct WorkspaceListing {
    path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspace_path: Option<String>,
    entries: Vec<WorkspaceEntry>,
    truncated: bool,
}

#[derive(Serialize)]
pub(super) struct WorkspaceFile {
    path: String,
    size: u64,
    kind: &'static str,
    text: Option<String>,
}

fn resolve(root: &Path, relative: &str) -> Result<PathBuf> {
    let path = Path::new(relative);
    if path
        .components()
        .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
    {
        bail!("workspace path must be relative and cannot contain '..'");
    }
    let root = root.canonicalize()?;
    let resolved = root.join(path).canonicalize()?;
    if !resolved.starts_with(&root) {
        bail!("path is outside the session workspace");
    }
    Ok(resolved)
}

fn sort_listing_entries(entries: &mut [WorkspaceEntry]) {
    // Cache one folded key per short ASCII basename without allocating one
    // String per entry. Preserve Unicode lowercasing for every mixed listing.
    let mut needs_wide_key = false;
    if entries.len() >= 512
        && entries.iter().all(|entry| {
            let name = entry.name();
            needs_wide_key |= name.len() > 16;
            name.len() <= 32 && name.is_ascii()
        })
    {
        if needs_wide_key {
            entries.sort_by_cached_key(ascii_listing_key::<33>);
        } else {
            entries.sort_by_cached_key(ascii_listing_key::<17>);
        }
    } else if entries.len() >= 512 && mostly_short_ascii_names(entries) {
        entries.sort_by_cached_key(|entry| {
            (
                entry.kind != "directory",
                MixedListingName::new(entry.name()),
            )
        });
    } else {
        entries
            .sort_by_cached_key(|entry| (entry.kind != "directory", entry.name().to_lowercase()));
    }
}

fn ascii_listing_key<const N: usize>(entry: &WorkspaceEntry) -> [u8; N] {
    let name = entry.name().as_bytes();
    let mut key = [0; N];
    key[..name.len()].copy_from_slice(name);
    key[..N - 1].make_ascii_lowercase();
    // The unused ASCII high bit retains the directory-first grouping.
    // Length breaks ties arising from zero padding, without moving case ties.
    key[0] |= u8::from(entry.kind != "directory") << 7;
    key[N - 1] = name.len() as u8;
    key
}

const MIXED_INLINE_NAME_BYTES: usize = 16;

// Leave the general Unicode sorter alone for wide or Unicode-heavy
// directories. One exceptional name need not allocate every folded key.
fn mostly_short_ascii_names(entries: &[WorkspaceEntry]) -> bool {
    let mut exceptions = entries.len() / 8;
    entries.iter().all(|entry| {
        let name = entry.name();
        if name.len() <= MIXED_INLINE_NAME_BYTES && name.is_ascii() {
            true
        } else if let Some(remaining) = exceptions.checked_sub(1) {
            exceptions = remaining;
            true
        } else {
            false
        }
    })
}

enum MixedListingName {
    Inline([u8; MIXED_INLINE_NAME_BYTES + 1]),
    Folded(Box<str>),
}

impl MixedListingName {
    fn new(name: &str) -> Self {
        if name.len() > MIXED_INLINE_NAME_BYTES || !name.is_ascii() {
            return Self::Folded(name.to_lowercase().into_boxed_str());
        }
        let mut key = [0; MIXED_INLINE_NAME_BYTES + 1];
        key[..name.len()].copy_from_slice(name.as_bytes());
        key[..MIXED_INLINE_NAME_BYTES].make_ascii_lowercase();
        key[MIXED_INLINE_NAME_BYTES] = name.len() as u8;
        Self::Inline(key)
    }

    fn bytes(&self) -> &[u8] {
        match self {
            Self::Inline(key) => &key[..key[MIXED_INLINE_NAME_BYTES] as usize],
            Self::Folded(text) => text.as_bytes(),
        }
    }
}

impl Ord for MixedListingName {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        match (self, other) {
            (Self::Inline(left), Self::Inline(right)) => left.cmp(right),
            _ => self.bytes().cmp(other.bytes()),
        }
    }
}

impl PartialOrd for MixedListingName {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for MixedListingName {
    fn eq(&self, other: &Self) -> bool {
        self.bytes() == other.bytes()
    }
}

impl Eq for MixedListingName {}

pub(super) fn list(root: &Path, relative: String) -> Result<WorkspaceListing> {
    let path = resolve(root, &relative)?;
    let mut entries = Vec::new();
    let mut truncated = false;
    for entry in fs::read_dir(&path)? {
        if entries.len() == MAX_ENTRIES {
            truncated = true;
            break;
        }
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow!("workspace contains a non-UTF-8 filename"))?;
        let kind = entry.file_type()?;
        let kind = if kind.is_symlink() {
            "symlink"
        } else if kind.is_dir() {
            "directory"
        } else if kind.is_file() {
            "file"
        } else {
            "special"
        };
        let name_len = name.len();
        let path = if relative.is_empty() {
            name
        } else {
            Path::new(&relative)
                .join(&name)
                .into_os_string()
                .into_string()
                .unwrap_or_else(|path| path.to_string_lossy().into_owned())
        };
        entries.push(WorkspaceEntry::new(path, name_len, kind));
    }
    sort_listing_entries(&mut entries);
    let workspace_path = if relative.is_empty() {
        path.into_os_string().into_string().ok()
    } else {
        None
    };
    Ok(WorkspaceListing {
        workspace_path,
        path: relative,
        entries,
        truncated,
    })
}

pub(super) fn read(root: &Path, relative: String) -> Result<WorkspaceFile> {
    let path = resolve(root, &relative)?;
    // Reject directories and special nodes before opening (e.g. a FIFO).
    let metadata = fs::metadata(&path)?;
    if !metadata.is_file() {
        bail!("preview requires a regular file");
    }
    let size = metadata.len();
    let mut result = WorkspaceFile {
        path: relative,
        size,
        kind: "too_large",
        text: None,
    };
    if size > MAX_BYTES as u64 {
        return Ok(result);
    }
    let file = fs::File::open(path)?;
    // The admitted regular file already has a size hint. Keep the bounded
    // read because it may grow, but avoid geometric growth for a stable file.
    let mut bytes = Vec::with_capacity(size as usize);
    file.take((MAX_BYTES + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_BYTES {
        return Ok(result);
    }
    result.kind = "binary";
    if !bytes.contains(&0)
        && let Ok(mut text) = String::from_utf8(bytes)
    {
        // Concurrent size changes can leave spare capture capacity.
        if text.len() != size as usize {
            text.shrink_to_fit();
        }
        result.kind = "text";
        result.text = Some(text);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_display_rows_keep_path_spelling_and_borrow_the_basename() -> Result<()> {
        let root = tempfile::tempdir()?;
        fs::create_dir(root.path().join("Проект"))?;
        fs::write(root.path().join("Проект/Ω🦀.rs"), "")?;
        fs::write(root.path().join("Ω🦀.rs"), "")?;

        for relative in ["", "Проект", "Проект/."] {
            let listing = list(root.path(), relative.to_owned())?;
            let entry = listing
                .entries
                .iter()
                .find(|entry| entry.kind == "file")
                .unwrap();
            let name = "Ω🦀.rs";
            let path = Path::new(relative)
                .join(name)
                .into_os_string()
                .into_string()
                .unwrap();
            let quoted_name = serde_json::to_string(name)?;
            let quoted_path = serde_json::to_string(&path)?;
            assert_eq!(
                serde_json::to_string(entry)?,
                format!(r#"{{"name":{quoted_name},"path":{quoted_path},"kind":"file"}}"#)
            );
            assert_eq!(
                entry.name().as_ptr(),
                entry.path.as_bytes()[entry.path.len() - name.len()..].as_ptr()
            );
        }
        let search = serde_json::to_value(search::search(root.path(), "Ω🦀".into())?)?;
        let entries = search["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 2);
        let nested = Path::new("Проект").join("Ω🦀.rs");
        let nested = nested.to_str().unwrap();
        for expected_path in [nested, "Ω🦀.rs"] {
            let entry = entries
                .iter()
                .find(|entry| entry["path"] == expected_path)
                .unwrap();
            // Preserve search's slash-based name projection, distinct from
            // listing's native basename source.
            assert_eq!(entry["name"], expected_path.rsplit('/').next().unwrap());
        }
        Ok(())
    }

    #[test]
    fn short_ascii_listing_keys_match_owned_lowercase_and_keep_equal_keys_stable() {
        let shapes = [
            "",
            "A",
            "a",
            "A-B",
            "a-b",
            "A.B",
            "a  ",
            "\u{0001}",
            "\u{007f}",
            "012345678901234567890123456789AB",
        ];
        let make = |fallback: Option<&str>, keys: &[&str]| {
            (0..512)
                .map(|i| {
                    let name = if i == 511 {
                        fallback.unwrap_or(keys[(i * 37) % keys.len()])
                    } else {
                        keys[(i * 37) % keys.len()]
                    };
                    let kind = if i % 3 == 0 { "directory" } else { "file" };
                    WorkspaceEntry::new(format!("fixture/{i}/{name}"), name.len(), kind)
                })
                .collect::<Vec<_>>()
        };
        let long = "X".repeat(33);
        for keys in [&shapes[..], &shapes[..shapes.len() - 1]] {
            for fallback in [
                None,
                Some("Final Σ"),
                Some("İ"),
                Some(long.as_str()),
                Some("a\0"),
            ] {
                let mut expected = make(fallback, keys);
                expected.sort_by_cached_key(|item| {
                    (item.kind != "directory", item.name().to_lowercase())
                });
                let mut actual = make(fallback, keys);
                sort_listing_entries(&mut actual);
                assert_eq!(
                    serde_json::to_vec(&actual).unwrap(),
                    serde_json::to_vec(&expected).unwrap()
                );
            }
        }
    }

    #[test]
    fn sparse_unicode_listing_keeps_full_case_mapping_and_ties() {
        let names = [
            "A.txt",
            "a.txt",
            "x\0",
            "X",
            "k.txt",
            "K.txt",
            "a",
            "long-ascii-exception.rs",
            "K.txt",
            "ΟΣ.txt",
            "İ.txt",
            "Кириллица.rs",
        ];
        for size in [511, 512, 1_000] {
            let fixture = || {
                (0..size)
                    .map(|i| {
                        let name = if i % 121 == 0 {
                            names[7 + i / 121 % 5]
                        } else {
                            names[i * 5 % 7]
                        };
                        let kind = if i % 3 == 0 { "directory" } else { "file" };
                        WorkspaceEntry::new(format!("fixture/{i}/{name}"), name.len(), kind)
                    })
                    .collect::<Vec<_>>()
            };
            let mut expected = fixture();
            expected.sort_by_cached_key(|entry| {
                (entry.kind != "directory", entry.name().to_lowercase())
            });
            let mut actual = fixture();
            assert!(mostly_short_ascii_names(&actual));
            sort_listing_entries(&mut actual);
            assert!(
                actual
                    .iter()
                    .zip(expected)
                    .all(|(actual, expected)| actual.path == expected.path
                        && actual.kind == expected.kind)
            );
        }
    }

    #[test]
    fn listing_keeps_directory_first_unicode_order_and_stable_case_ties() -> Result<()> {
        let root = tempfile::tempdir()?;
        for name in ["яя", "Z-dir", "A-dir"] {
            fs::create_dir(root.path().join(name))?;
        }
        for name in ["a.txt", "A.txt", "Ю.txt", "я.txt", "z.txt", "İ.txt"] {
            fs::write(root.path().join(name), "")?;
        }

        // Capture directory enumeration, since equal basenames after Unicode
        // lowercasing retain their order from the filesystem, not a raw tie-break.
        let mut expected = fs::read_dir(root.path())?
            .map(|entry| {
                let entry = entry?;
                Ok((
                    !entry.file_type()?.is_dir(),
                    entry.file_name().into_string().unwrap(),
                ))
            })
            .collect::<std::io::Result<Vec<_>>>()?;
        expected.sort_by(|(a_dir, a), (b_dir, b)| {
            (a_dir, a.to_lowercase()).cmp(&(b_dir, b.to_lowercase()))
        });
        let listing = list(root.path(), String::new())?;
        assert!(!listing.truncated);
        assert!(
            listing
                .entries
                .first()
                .is_some_and(|entry| entry.kind == "directory")
        );
        assert_eq!(
            listing
                .entries
                .iter()
                .map(WorkspaceEntry::name)
                .collect::<Vec<_>>(),
            expected
                .into_iter()
                .map(|(_, name)| name)
                .collect::<Vec<_>>()
        );
        Ok(())
    }
}
