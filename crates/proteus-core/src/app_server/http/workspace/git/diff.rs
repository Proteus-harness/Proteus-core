use std::{fs, path::Path};

use anyhow::{Result, ensure};
use serde::Serialize;

use super::{
    super::MAX_BYTES,
    command::{Output, run},
    revision, validate, worktree_head,
};

#[derive(Serialize)]
pub(crate) struct Diff {
    path: String,
    kind: &'static str,
    patch: Option<String>,
    revision: Option<String>,
}

impl Diff {
    pub(super) fn unavailable(path: String) -> Self {
        Self {
            path,
            kind: "unavailable",
            patch: None,
            revision: None,
        }
    }

    /// Classifies the output of a single-file `git diff` as text, binary or too large.
    pub(super) fn classify(mut self, output: Output) -> Result<Self> {
        if output.truncated {
            self.kind = "too_large";
            return Ok(self);
        }
        ensure!(output.success || output.different, "cannot read Git diff");
        self.kind = "binary";
        if let Ok(patch) = String::from_utf8(output.bytes)
            && is_text_patch(&patch)
        {
            self.kind = "text";
            self.patch = Some(patch);
        }
        Ok(self)
    }
}

fn is_text_patch(patch: &str) -> bool {
    const MIN_WIDE_BYTES: usize = 8 * 1024;
    const PREFIX: &str = "Binary files ";
    let binary_line = |patch: &str| {
        patch
            .lines()
            .any(|line| line.starts_with(PREFIX) && line.ends_with(" differ"))
    };
    if patch.len() < MIN_WIDE_BYTES {
        return !patch.contains('\0') && !binary_line(patch);
    }

    let bytes = patch.as_bytes();
    if memchr::memchr(0, bytes).is_some() {
        return false;
    }
    if patch.starts_with(PREFIX) || memchr::memchr_iter(b'\n', &bytes[..1024]).nth(7).is_none() {
        // A few long lines already make the ordinary scan cheap.
        return !binary_line(patch);
    }
    let first = memchr::memmem::find(bytes, b"\nBinary files ");
    // An ASCII newline proves a UTF-8 boundary. Ignore the prefix only after
    // ruling out an earlier candidate, and keep lines()'s CRLF/EOF rules.
    first.is_none_or(|offset| !binary_line(&patch[offset + 1..]))
}

#[cfg(test)]
#[test]
fn wide_text_diff_still_honors_marker_line_boundaries() {
    let mut patch = "+example patch body\r\n".repeat(1_024);
    patch.push_str("Binary files old and new differ\r");
    assert!(is_text_patch(&patch), "unterminated CR is content");

    patch.push('\n');
    assert!(!is_text_patch(&patch), "CRLF terminates a real marker");

    let offset = patch.rfind("Binary files ").unwrap();
    patch.insert(offset, '+');
    assert!(is_text_patch(&patch), "an added line is not a marker");

    patch.push('\0');
    assert!(!is_text_patch(&patch), "NUL still makes the patch binary");
}

pub(crate) fn diff(root: &Path, relative: String) -> Result<Diff> {
    let path = validate(root, &relative)?;
    // Worktree discovery and the starting HEAD are one observation. The
    // second, independent HEAD/index sample still guards the revision token.
    let Some(state) = worktree_head(root)? else {
        return Ok(Diff::unavailable(relative));
    };
    let head = state.head.as_deref();
    let (before, tracked) = {
        let index = read_index(root, &relative)?;
        (
            source_revision(root, &relative, head, &index),
            !index.bytes.is_empty(),
        )
    };
    // Using the same captured base even if HEAD moves away and then back
    // keeps the patch tied to the revision checked on both sides of the read.
    let mut result = working_diff(root, path, relative, head, tracked)?;
    let head = run(root, &["rev-parse", "--verify", "--quiet", "HEAD"])?;
    let index = read_index(root, &result.path)?;
    let after = std::str::from_utf8(&head.bytes).ok().and_then(|oid| {
        source_revision(
            root,
            &result.path,
            head.success.then_some(oid.trim()),
            &index,
        )
    });
    // Never associate a patch with a newer source snapshot if a write,
    // checkout or staging operation raced its construction.
    result.revision = before.filter(|before| Some(before) == after.as_ref());
    Ok(result)
}

fn read_index(root: &Path, relative: &str) -> Result<Output> {
    run(root, &["ls-files", "--stage", "-z", "--", relative])?.checked("ls-files")
}

fn source_revision(root: &Path, path: &str, head: Option<&str>, index: &Output) -> Option<String> {
    let stages = revision::stages(&index.bytes)?;
    revision::token(root, path, head, &stages)
}

fn working_diff(
    root: &Path,
    path: std::path::PathBuf,
    relative: String,
    head: Option<&str>,
    tracked: bool,
) -> Result<Diff> {
    let mut result = Diff::unavailable(relative);
    let metadata = match fs::metadata(&path) {
        Ok(metadata) => {
            if !metadata.is_file() {
                return Ok(result);
            }
            if metadata.len() > MAX_BYTES as u64 {
                result.kind = "too_large";
                return Ok(result);
            }
            Some(metadata)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    // Index membership already selects the HEAD comparison. Only an
    // index-absent path needs a tree lookup to distinguish a staged deletion
    // from a genuinely untracked file.
    let base = match head {
        Some(oid)
            if tracked
                || !run(root, &["ls-tree", "--name-only", oid, "--", &result.path])?
                    .bytes
                    .is_empty() =>
        {
            Some(oid)
        }
        _ => None,
    };
    let output = if let Some(base) = base {
        run(
            root,
            &[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--no-renames",
                "--relative",
                base,
                "--",
                &result.path,
            ],
        )?
    } else if metadata.is_some() {
        #[cfg(unix)]
        let null = "/dev/null";
        #[cfg(windows)]
        let null = "NUL";
        run(
            root,
            &[
                "diff",
                "--no-index",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--",
                null,
                &format!("./{}", result.path),
            ],
        )?
    } else {
        return Ok(result);
    };
    result.classify(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_discovery_keeps_non_worktrees_and_unborn_repositories_distinct() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::write(root.join("note"), "new file\n")?;
        let outside = diff(root, "note".into())?;
        assert_eq!(outside.kind, "unavailable");
        assert!(outside.revision.is_none());

        run(root, &["init", "-q"])?.checked("init")?;
        let first = diff(root, "note".into())?;
        assert_eq!(first.kind, "text");
        assert!(first.patch.as_deref().unwrap().contains("+new file\n"));
        assert!(first.revision.is_some());
        assert_eq!(first.revision, diff(root, "note".into())?.revision);

        run(root, &["add", "--", "note"])?.checked("add")?;
        let staged = diff(root, "note".into())?;
        assert_eq!(staged.patch, first.patch);
        assert!(staged.revision.is_some());
        assert_ne!(staged.revision, first.revision);
        Ok(())
    }

    #[test]
    fn base_stays_at_captured_commit_for_tracked_file_and_staged_deletion() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let git = |args: &[&str]| run(root, args)?.checked(args[0]);
        git(&["init", "-q"])?;
        fs::write(root.join("note"), "observed base\n")?;
        git(&["add", "note"])?;
        git(&[
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "observed",
        ])?;
        let head = worktree_head(root)?.unwrap();
        let oid = head.head.as_deref().unwrap();
        git(&["rm", "-q", "note"])?;
        git(&[
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "HEAD moved",
        ])?;
        fs::write(root.join("note"), "worktree text\n")?;
        for tracked in [false, true] {
            if tracked {
                git(&["add", "note"])?;
            }
            let result = working_diff(root, root.join("note"), "note".into(), Some(oid), tracked)?;
            let patch = result.patch.expect("text diff");
            assert!(patch.contains("-observed base\n"));
            assert_eq!(patch.contains("+worktree text\n"), tracked);
        }
        Ok(())
    }
}
