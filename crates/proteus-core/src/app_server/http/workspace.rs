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
use serde::Serialize;

const MAX_ENTRIES: usize = 1000;
const MAX_BYTES: usize = 512 * 1024;

#[derive(Serialize)]
pub(super) struct WorkspaceEntry {
    name: String,
    path: String,
    kind: &'static str,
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

pub(super) fn query_path(query: Option<&str>) -> Result<String> {
    Ok(query_param(query, Some("path"))?.unwrap_or_default())
}

/// The single optional parameter `name` of a workspace query; any other key
/// except addressing and auth is rejected.
fn query_param(query: Option<&str>, name: Option<&str>) -> Result<Option<String>> {
    match name {
        Some(name) => Ok(query_params(query, [name])?.into_iter().next().flatten()),
        None => query_params(query, []).map(|_| None),
    }
}

/// Optional parameters `names` of a workspace query, each at most once.
pub(super) fn query_params<const N: usize>(
    query: Option<&str>,
    names: [&str; N],
) -> Result<[Option<String>; N]> {
    let mut found = [const { None }; N];
    for pair in query
        .unwrap_or_default()
        .split('&')
        .filter(|s| !s.is_empty())
    {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if matches!(key, "session_dir" | "token") {
            continue;
        }
        match names.iter().position(|name| *name == key) {
            Some(index) if found[index].is_none() => {
                found[index] = Some(super::sessions::percent_decode_query_value(value)?)
            }
            _ => bail!("unknown or duplicate workspace query parameter: {key}"),
        }
    }
    Ok(found)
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
        let path = Path::new(&relative)
            .join(&name)
            .to_string_lossy()
            .into_owned();
        entries.push(WorkspaceEntry { name, path, kind });
    }
    entries.sort_by_cached_key(|entry| (entry.kind != "directory", entry.name.to_lowercase()));
    let workspace_path = if relative.is_empty() {
        path.to_str().map(str::to_owned)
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
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_BYTES {
        return Ok(result);
    }
    result.kind = "binary";
    if !bytes.contains(&0)
        && let Ok(text) = String::from_utf8(bytes)
    {
        result.kind = "text";
        result.text = Some(text);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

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
                .into_iter()
                .map(|entry| entry.name)
                .collect::<Vec<_>>(),
            expected
                .into_iter()
                .map(|(_, name)| name)
                .collect::<Vec<_>>()
        );
        Ok(())
    }
}
