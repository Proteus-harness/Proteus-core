//! Adding workspace paths to the repository's ignore files.
use std::{
    collections::HashSet,
    fs,
    io::{BufRead, BufReader, Write},
    path::Path,
};

use anyhow::{Result, ensure};
use serde::Deserialize;

use super::{
    command::run,
    pathspec, prefix, require_repository,
    status::{Changes, changes},
    toplevel,
};

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum IgnoreTarget {
    /// `.gitignore` at the root of the working tree.
    Gitignore,
    /// `.git/info/exclude`: local to this clone.
    Exclude,
}

/// Appends an anchored `/<path>` pattern per path, skipping lines already present.
pub(crate) fn ignore(root: &Path, paths: &[String], target: IgnoreTarget) -> Result<Changes> {
    ensure!(!paths.is_empty(), "paths must not be empty");
    require_repository(root)?;
    let prefix = prefix(root)?;
    let mut patterns = Vec::with_capacity(paths.len());
    for path in paths {
        patterns.push(format!(
            "/{}",
            escape(&format!("{prefix}{}", pathspec(root, path)?))
        ));
    }
    let file = match target {
        IgnoreTarget::Gitignore => toplevel(root)?.join(".gitignore"),
        IgnoreTarget::Exclude => {
            let output =
                run(root, &["rev-parse", "--git-path", "info/exclude"])?.checked("rev-parse")?;
            root.join(String::from_utf8(output.bytes)?.trim_end_matches('\n'))
        }
    };
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut options = fs::OpenOptions::new();
    options.read(true).create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let mut destination = options.open(&file)?;
    let metadata = destination.metadata()?;
    ensure!(
        metadata.is_file(),
        "ignore destination is not a regular file"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        ensure!(
            metadata.nlink() == 1,
            "ignore destination has multiple hard links"
        );
    }
    let addition = missing_patterns(BufReader::new(&mut destination), &patterns)?;
    if addition.trim().is_empty() {
        return changes(root);
    }
    destination.write_all(addition.as_bytes())?;
    changes(root)
}

fn missing_patterns(mut existing: impl BufRead, patterns: &[String]) -> Result<String> {
    let mut pending = HashSet::new();
    let single = match patterns {
        [pattern] => Some(pattern.as_str()),
        _ => {
            pending.extend(patterns.iter().map(String::as_str));
            None
        }
    };
    let mut single_missing = single.is_some();
    let mut line = String::new();
    let mut needs_newline = false;
    while existing.read_line(&mut line)? != 0 {
        needs_newline = !line.ends_with('\n');
        // Match str::lines: CR is stripped only as part of CRLF.
        let rule = line.strip_suffix('\n').map_or(line.as_str(), |line| {
            line.strip_suffix('\r').unwrap_or(line)
        });
        // Git only ignores trailing ASCII spaces. Tabs and other Unicode
        // whitespace can be literal parts of an existing filename rule.
        let unpadded = || rule.trim_end_matches(' ');
        if let Some(single) = single {
            single_missing = single_missing && rule != single && unpadded() != single;
        } else if !pending.is_empty() {
            // Match exact escaped trailing spaces before the normalized form.
            pending.remove(rule);
            pending.remove(unpadded());
        }
        // Finish reading even when all matches were found: an invalid UTF-8
        // suffix must still fail before any append, as with the full read.
        line.clear();
    }
    let mut out = String::new();
    if needs_newline {
        out.push('\n');
    }
    for pattern in patterns {
        if single_missing || pending.remove(pattern.as_str()) {
            out.push_str(pattern);
            out.push('\n');
        }
    }
    Ok(out)
}

/// Makes a literal path a gitignore pattern: wildcards, backslashes and a
/// trailing space are escaped.
fn escape(path: &str) -> String {
    let mut escaped = String::with_capacity(path.len());
    for c in path.chars() {
        if matches!(c, '\\' | '*' | '?' | '[') {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    if escaped.ends_with(' ') {
        escaped.pop();
        escaped.push_str("\\ ");
    }
    escaped
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn ignore_validates_the_tail_before_appending_any_rules() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        run(root, &["init", "-q"])?.checked("init")?;
        let path = root.join(".gitignore");
        let invalid = b"/present\r\n\xff";
        fs::write(&path, invalid)?;
        assert!(ignore(root, &["present".into()], IgnoreTarget::Gitignore).is_err());
        assert!(ignore(root, &["new".into()], IgnoreTarget::Gitignore).is_err());
        assert_eq!(fs::read(&path)?, invalid);
        fs::write(&path, b"/present\r\n/comment-without-final-lf\r")?;
        ignore(
            root,
            &["present".into(), "new".into()],
            IgnoreTarget::Gitignore,
        )?;
        assert_eq!(
            fs::read(&path)?,
            b"/present\r\n/comment-without-final-lf\r\n/new\n"
        );
        Ok(())
    }

    #[test]
    fn ignore_keeps_non_space_whitespace_significant_when_matching_rules() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        run(root, &["init", "-q"])?.checked("init")?;
        let destination = root.join(".gitignore");
        let existing = "/tab\t\r\n/unicode\u{a0}\r\n/already   \r\n";
        fs::write(&destination, existing)?;
        let names = ["tab", "unicode", "already"];
        for name in ["tab", "tab\t", "unicode", "unicode\u{a0}", "already"] {
            fs::write(root.join(name), "data")?;
        }
        let visible = || -> Result<Vec<u8>> {
            Ok(
                run(root, &["ls-files", "--others", "--exclude-standard", "-z"])?
                    .checked("ls-files")?
                    .bytes,
            )
        };
        // Real Git treats a terminal tab or nonbreaking space as part of the
        // filename, but normalizes unescaped terminal ASCII spaces.
        assert_eq!(visible()?, b".gitignore\0tab\0unicode\0");
        let paths = names.map(str::to_owned);
        ignore(root, &paths, IgnoreTarget::Gitignore)?;
        let expected = format!("{existing}/tab\n/unicode\n");
        assert_eq!(fs::read_to_string(&destination)?, expected);
        assert_eq!(visible()?, b".gitignore\0");
        ignore(root, &paths, IgnoreTarget::Gitignore)?;
        assert_eq!(fs::read_to_string(&destination)?, expected);
        Ok(())
    }

    #[test]
    fn workspace_ignore_is_idempotent_for_escaped_trailing_space_paths() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        run(root, &["init", "-q"])?.checked("init")?;
        let destination = root.join(".gitignore");
        fs::write(&destination, "/present   ")?;
        for path in ["present", "ends ", "other"] {
            fs::write(root.join(path), "data")?;
        }
        let paths = ["other", "present", "ends ", "other"].map(str::to_owned);
        ignore(root, &paths, IgnoreTarget::Gitignore)?;
        let expected = b"/present   \n/other\n/ends\\ \n";
        assert_eq!(fs::read(&destination)?, expected);
        let visible = run(root, &["ls-files", "--others", "--exclude-standard", "-z"])?
            .checked("ls-files")?;
        assert_eq!(visible.bytes, b".gitignore\0");

        ignore(root, &paths, IgnoreTarget::Gitignore)?;
        assert_eq!(fs::read(&destination)?, expected);
        ignore(root, &["ends ".into()], IgnoreTarget::Gitignore)?;
        assert_eq!(fs::read(&destination)?, expected);
        Ok(())
    }
}
