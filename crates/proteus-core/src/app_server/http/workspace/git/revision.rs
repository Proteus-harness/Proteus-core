//! Opaque cache revisions of a HEAD-to-worktree diff. A revision combines
//! the actual full HEAD, this path's index stages and filesystem metadata;
//! it is an invalidation hint, not a cryptographic content digest.
use std::{
    collections::hash_map::DefaultHasher,
    fs,
    hash::{Hash, Hasher},
    path::Path,
};

#[derive(serde::Serialize)]
pub(crate) struct ChangesRefs {
    refs_revision: Option<String>,
}

/// Graph invalidation uses HEAD and refs, never the index or file contents.
pub(crate) fn changes_refs(root: &Path) -> anyhow::Result<ChangesRefs> {
    if !super::repository(root)? {
        return Ok(ChangesRefs {
            refs_revision: None,
        });
    }
    let head = super::log::head_hash(root)?;
    let symbolic = super::command::run(root, &["symbolic-ref", "--quiet", "HEAD"])?;
    let branch = if symbolic.different {
        // Git exits 1 when HEAD is detached.
        None
    } else {
        let symbolic = symbolic.checked("symbolic-ref")?;
        anyhow::ensure!(
            !symbolic.truncated,
            "Git HEAD exceeds the revision byte budget"
        );
        let name = std::str::from_utf8(&symbolic.bytes)?.trim_end_matches('\n');
        status_branch(name.strip_prefix("refs/heads/").unwrap_or("(null)")).map(str::to_owned)
    };
    Ok(ChangesRefs {
        refs_revision: Some(refs(root, head.as_deref(), branch.as_deref())?),
    })
}

/// The branch label used by Git's porcelain-v2 branch header.
pub(super) fn status_branch(label: &str) -> Option<&str> {
    (label != "(detached)").then_some(label)
}

/// All refs affect branch pickers and graph decorations, even when HEAD does
/// not move. Reject an incomplete listing instead of caching a partial token.
pub(super) fn refs(
    root: &Path,
    head: Option<&str>,
    branch: Option<&str>,
) -> anyhow::Result<String> {
    let output = super::command::run(
        root,
        &[
            "for-each-ref",
            "--sort=refname",
            "--format=%(refname)%00%(objectname)%00",
        ],
    )?
    .checked("for-each-ref")?;
    anyhow::ensure!(
        !output.truncated,
        "Git refs exceed the revision byte budget"
    );
    let mut hash = DefaultHasher::new();
    "git-refs-v1".hash(&mut hash);
    head.hash(&mut hash);
    branch.hash(&mut hash);
    output.bytes.hash(&mut hash);
    Ok(format!("{:016x}", hash.finish()))
}

/// The same canonical stage record for porcelain-v2 status and ls-files.
pub(super) fn append_stage(out: &mut String, mode: &str, oid: &str, number: u8) {
    use std::fmt::Write;

    if mode == "000000" {
        return;
    }
    // Git stage numbers are one digit; reserve for both spaces and the terminator.
    out.reserve(mode.len() + oid.len() + 4);
    write!(out, "{mode} {oid} {number}\0").expect("write to String");
}

pub(super) fn stages(bytes: &[u8]) -> Option<String> {
    let mut result = String::new();
    for record in super::complete_records(bytes) {
        let end = record.iter().position(|b| *b == b'\t')?;
        let text = std::str::from_utf8(&record[..end]).ok()?;
        let mut fields = text.split_whitespace();
        let (mode, oid, number) = (fields.next()?, fields.next()?, fields.next()?);
        if fields.next().is_some() {
            return None;
        }
        append_stage(&mut result, mode, oid, number.parse().ok()?);
    }
    Some(result)
}

/// Missing paths are versioned too: a deletion's diff still depends on
/// HEAD and the index. Unsupported/inaccessible metadata is not cacheable.
pub(super) fn token(root: &Path, path: &str, head: Option<&str>, index: &str) -> Option<String> {
    let mut hash = DefaultHasher::new();
    "git-source-v1".hash(&mut hash);
    path.hash(&mut hash);
    head.hash(&mut hash);
    index.hash(&mut hash);
    match fs::symlink_metadata(root.join(path)) {
        Ok(meta) => {
            true.hash(&mut hash);
            meta.is_file().hash(&mut hash);
            meta.is_dir().hash(&mut hash);
            meta.file_type().is_symlink().hash(&mut hash);
            meta.len().hash(&mut hash);
            meta.modified().ok()?.hash(&mut hash);
            meta.permissions().readonly().hash(&mut hash);
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                meta.dev().hash(&mut hash);
                meta.ino().hash(&mut hash);
                meta.mode().hash(&mut hash);
                meta.ctime().hash(&mut hash);
                meta.ctime_nsec().hash(&mut hash);
            }
            #[cfg(not(unix))]
            meta.created().ok().hash(&mut hash);
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false.hash(&mut hash),
        Err(_) => return None,
    }
    Some(format!("{:016x}", hash.finish()))
}
