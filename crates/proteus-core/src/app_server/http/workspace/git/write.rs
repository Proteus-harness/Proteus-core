//! Index, worktree and branch changes requested by the client's Git panel.
use std::{
    ffi::OsStr,
    fs,
    path::{Component, Path},
};

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;

use super::{
    command::{os, run, write},
    has_head,
    history::{CommitSummary, head_commit},
    pathspec, require_repository,
    status::{Changes, SelectedChange, changes, scan_selected},
    validate,
};

/// Paths of the session workspace an action applies to.
pub(crate) enum Selection {
    All,
    Paths(Vec<String>),
}

impl Selection {
    pub(crate) fn new(paths: Vec<String>, all: bool) -> Result<Self> {
        match (all, paths.is_empty()) {
            (true, true) => Ok(Self::All),
            (true, false) => bail!("paths must be empty when all is true"),
            (false, true) => bail!("paths must not be empty unless all is true"),
            (false, false) => Ok(Self::Paths(paths)),
        }
    }

    fn pathspecs(&self, root: &Path) -> Result<Vec<String>> {
        match self {
            Self::All => Ok(vec![".".to_owned()]),
            Self::Paths(paths) => paths.iter().map(|path| pathspec(root, path)).collect(),
        }
    }
}

#[derive(Default)]
pub(crate) struct CommitOptions {
    pub(crate) amend: bool,
    pub(crate) signoff: bool,
    pub(crate) no_verify: bool,
    /// Stage every tracked change under the session cwd first.
    pub(crate) all_tracked: bool,
}

#[derive(Serialize)]
pub(crate) struct Committed {
    commit: CommitSummary,
    changes: Changes,
}

pub(crate) fn stage(root: &Path, selection: Selection) -> Result<Changes> {
    require_repository(root)?;
    let pathspecs = selection.pathspecs(root)?;
    git(root, &["add", "-A", "--"], &pathspecs, "add")?;
    changes(root)
}

pub(crate) fn unstage(root: &Path, selection: Selection) -> Result<Changes> {
    require_repository(root)?;
    let selected = selected(root, &selection)?;
    // A staged rename is undone only together with its source.
    let paths = with_sources(selected.iter().filter(|change| change.staged));
    if !paths.is_empty() {
        if has_head(root)? {
            git(root, &["restore", "--staged", "--"], &paths, "restore")?;
        } else {
            let args = ["rm", "--cached", "-r", "-f", "-q", "--ignore-unmatch", "--"];
            git(root, &args, &paths, "rm")?;
        }
    }
    changes(root)
}

/// Restores tracked paths from HEAD and deletes files Git reports as untracked.
pub(crate) fn discard(root: &Path, selection: Selection) -> Result<Changes> {
    require_repository(root)?;
    let selected = selected(root, &selection)?;
    let tracked = with_sources(selected.iter().filter(|change| !change.untracked));
    if !tracked.is_empty() {
        if has_head(root)? {
            let args = ["restore", "--source=HEAD", "--staged", "--worktree", "--"];
            git(root, &args, &tracked, "restore")?;
        } else {
            git(
                root,
                &["rm", "-r", "-f", "-q", "--ignore-unmatch", "--"],
                &tracked,
                "rm",
            )?;
        }
    }
    for change in selected.iter().filter(|change| change.untracked) {
        remove_untracked(root, &change.path)?;
    }
    changes(root)
}

pub(crate) fn commit(root: &Path, message: &str, options: CommitOptions) -> Result<Committed> {
    let message = message.trim();
    ensure!(!message.is_empty(), "commit message must not be empty");
    require_repository(root)?;
    if options.all_tracked {
        git(root, &["add", "-u", "--"], &[".".to_owned()], "add")?;
    }
    if !options.amend {
        let staged = run(root, &["diff", "--cached", "--quiet"])?;
        ensure!(!staged.success, "nothing is staged to commit");
        if !staged.different {
            staged.checked("diff")?;
        }
    }
    let mut args = vec!["commit", "-q", "-m", message];
    for (enabled, flag) in [
        (options.amend, "--amend"),
        (options.signoff, "--signoff"),
        (options.no_verify, "--no-verify"),
    ] {
        if enabled {
            args.push(flag);
        }
    }
    write(root, &os(&args))?.checked("commit")?;
    Ok(Committed {
        commit: head_commit(root)?.context("commit did not create HEAD")?,
        changes: changes(root)?,
    })
}

/// Switches to a local branch; `create` makes it from HEAD first.
pub(crate) fn checkout(root: &Path, branch: &str, create: bool) -> Result<Changes> {
    ensure!(
        !branch.is_empty() && !branch.starts_with('-'),
        "branch must name a local branch"
    );
    require_repository(root)?;
    let reference = format!("refs/heads/{branch}");
    let exists = run(root, &["rev-parse", "--verify", "--quiet", &reference])?.success;
    if create {
        ensure!(!exists, "local branch already exists: {branch}");
        run(root, &["check-ref-format", "--branch", branch])?
            .checked("check-ref-format")
            .map_err(|_| anyhow::anyhow!("invalid branch name: {branch}"))?;
        write(root, &os(&["switch", "-q", "-c", branch]))?.checked("switch")?;
    } else {
        ensure!(exists, "unknown local branch: {branch}");
        write(root, &os(&["switch", "-q", "--no-guess", "--", branch]))?.checked("switch")?;
    }
    changes(root)
}

fn git(root: &Path, args: &[&str], paths: &[impl AsRef<OsStr>], action: &str) -> Result<()> {
    let mut args = os(args);
    args.extend(paths.iter().map(AsRef::as_ref));
    write(root, &args)?.checked(action)?;
    Ok(())
}

/// Current changes under the selection; refuses to act on a partial listing.
fn selected(root: &Path, selection: &Selection) -> Result<Vec<SelectedChange>> {
    let scoped = scan_selected(root, &selection.pathspecs(root)?, false)?;
    ensure!(
        !scoped.truncated,
        "too many changes in the selection; narrow it down"
    );
    let entries = scoped.entries;
    if let Selection::Paths(_) = selection {
        // A pathspec hides the other side of a staged rename from status, so the
        // pair is taken from the bounded listing of the whole cwd.
        let renames = scan_selected(root, &[".".to_owned()], true)?.entries;
        return Ok(merge_selected_renames(entries, renames));
    }
    Ok(entries)
}

fn merge_selected_renames(
    mut entries: Vec<SelectedChange>,
    renames: Vec<SelectedChange>,
) -> Vec<SelectedChange> {
    if entries.len() < 32 || renames.len() < 32 {
        for rename in renames {
            let paired = |change: &SelectedChange| {
                change.path == rename.path || rename.original.as_ref() == Some(&change.path)
            };
            if entries.iter().any(paired) {
                entries.retain(|change| !paired(change));
                entries.push(rename);
            }
        }
        return entries;
    }

    // Track every active row, including paths reported twice (such as an index
    // deletion and an untracked replacement). Renames become candidates for
    // later pairs exactly as in the small path. Compact only once at the end.
    use std::collections::HashMap;
    let mut current = HashMap::with_capacity(entries.len());
    // Only initial rows can share a path; a rename removes its whole pair
    // before inserting itself as the sole row for its destination.
    let mut previous = Vec::with_capacity(entries.len());
    let mut keep = vec![false; entries.len() + renames.len()];
    for (index, entry) in entries.iter().enumerate() {
        previous.push(current.insert(entry.path.as_str(), index));
        keep[index] = true;
    }
    for (rename_index, rename) in renames.iter().enumerate() {
        let mut matched = false;
        for path in [Some(rename.path.as_str()), rename.original.as_deref()]
            .into_iter()
            .flatten()
        {
            let mut row = current.remove(path);
            while let Some(index) = row {
                keep[index] = false;
                matched = true;
                row = previous.get(index).copied().flatten();
            }
        }
        if matched {
            let index = entries.len() + rename_index;
            keep[index] = true;
            current.insert(rename.path.as_str(), index);
        }
    }
    drop((current, previous));
    entries
        .into_iter()
        .chain(renames)
        .zip(keep)
        .filter_map(|(entry, keep)| keep.then_some(entry))
        .collect()
}

/// Exact entry paths plus rename sources that lie inside the session cwd.
fn with_sources<'a>(changes: impl Iterator<Item = &'a SelectedChange>) -> Vec<&'a str> {
    let mut paths = Vec::new();
    for change in changes {
        paths.push(change.path.as_str());
        paths.extend(change.original.as_deref());
    }
    paths
}

fn remove_untracked(root: &Path, relative: &str) -> Result<()> {
    let path = Path::new(relative);
    ensure!(
        path.components()
            .all(|part| matches!(part, Component::Normal(_))),
        "invalid untracked path from Git: {relative}"
    );
    let name = path.file_name().context("untracked path has no name")?;
    // The leaf itself may be a symlink pointing anywhere: only its directory is resolved.
    let parent = match path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        Some(parent) => validate(root, parent.to_str().context("non-UTF-8 path")?)?,
        None => root.canonicalize()?,
    };
    let target = parent.join(name);
    match fs::symlink_metadata(&target) {
        // A nested repository is reported as an untracked directory; keep it.
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Ok(fs::remove_file(target)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
#[test]
fn bulk_rename_paths_borrow_both_buffers_in_git_argument_order() {
    let entries = (0..400)
        .map(|index| SelectedChange {
            path: format!("rename-{index}"),
            original: Some(format!("original-{index}")),
            staged: true,
            untracked: false,
        })
        .collect::<Vec<_>>();
    let arguments = with_sources(entries.iter());
    assert_eq!(arguments.len(), 800);
    for (pair, entry) in arguments.chunks_exact(2).zip(&entries) {
        assert_eq!(pair[0].as_ptr(), entry.path.as_ptr());
        assert_eq!(pair[1].as_ptr(), entry.original.as_ref().unwrap().as_ptr());
    }
}
