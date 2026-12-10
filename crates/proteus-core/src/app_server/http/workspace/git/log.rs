//! Paged commit history, optionally across all branches for a commit graph.
use std::path::Path;

use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use serde::{Serialize, Serializer, ser::SerializeSeq};

use super::{
    command::run,
    history::{LOG_COMMIT_FORMAT, parse_commit_time},
    repository,
};

pub(crate) const DEFAULT_LOG_ENTRIES: usize = 50;
const MAX_LOG_ENTRIES: usize = 500;
const FIELDS: usize = 8;

pub(crate) struct LogQuery {
    pub(crate) limit: usize,
    pub(crate) skip: usize,
    pub(crate) all: bool,
}

#[derive(Serialize)]
struct Log<'a> {
    head: Option<String>,
    entries: Vec<LogEntry<'a>>,
    has_more: bool,
}

#[derive(Serialize)]
struct LogEntry<'a> {
    hash: &'a str,
    short: &'a str,
    #[serde(serialize_with = "parent_list")]
    parents: &'a str,
    summary: &'a str,
    author: &'a str,
    email: &'a str,
    time: i64,
    #[serde(serialize_with = "ref_list")]
    refs: &'a str,
}

#[derive(Serialize)]
struct Ref<'a> {
    name: &'a str,
    kind: &'static str,
}

pub(super) fn head_hash(root: &Path) -> Result<Option<String>> {
    let output = run(root, &["rev-parse", "--verify", "--quiet", "HEAD"])?;
    Ok(output
        .success
        .then(|| String::from_utf8_lossy(&output.bytes).trim().to_owned()))
}

/// Commits of HEAD (or every branch, remote branch and tag with `all`)
/// newest first; one extra commit is read to report `has_more`.
pub(crate) fn log_json(root: &Path, query: LogQuery) -> Result<Bytes> {
    ensure!(
        (1..=MAX_LOG_ENTRIES).contains(&query.limit),
        "log limit must be between 1 and {MAX_LOG_ENTRIES}"
    );
    let mut result = Log {
        head: None,
        entries: Vec::new(),
        has_more: false,
    };
    if !repository(root)? {
        return encode(&result);
    }
    result.head = head_hash(root)?;
    if result.head.is_none() && !query.all {
        return encode(&result);
    }
    let count = format!("--max-count={}", query.limit + 1);
    let skip = format!("--skip={}", query.skip);
    let mut args = vec![
        "log",
        "-z",
        &count,
        &skip,
        "--no-show-signature",
        "--decorate=full",
        LOG_COMMIT_FORMAT,
    ];
    if query.all {
        args.extend(["--date-order", "--branches", "--remotes", "--tags"]);
    }
    if let Some(head) = result.head.as_deref() {
        // Include the observed commit even if HEAD switches (or becomes unborn)
        // before Git enumerates the live branches, remotes and tags.
        args.push(head);
    }
    args.push("--");
    let output = run(root, &args)?.checked_or_truncated("log")?;
    // Stopped at the output cap: whatever was not read is still to come.
    result.has_more = output.truncated;
    let mut text = match String::from_utf8(output.bytes) {
        Ok(text) => text,
        Err(error) => String::from_utf8_lossy(error.as_bytes()).into_owned(),
    };
    // The borrowed fields keep this buffer alive through encoding, so release
    // any spare capacity from Git's bounded read first.
    text.shrink_to_fit();
    for [hash, short, parents, author, email, time, refs, summary] in log_records(&text) {
        if result.entries.len() == query.limit {
            result.has_more = true;
            break;
        }
        result.entries.push(LogEntry {
            hash,
            short,
            parents,
            summary,
            author,
            email,
            time: parse_commit_time(time).context("invalid Git commit time")?,
            refs,
        });
    }
    encode(&result)
}

fn encode(log: &Log<'_>) -> Result<Bytes> {
    Ok(serde_json::to_vec(log)?.into())
}

fn log_records(text: &str) -> impl Iterator<Item = [&str; FIELDS]> {
    // Keep split's final field, including an empty one. Ignore only short groups.
    let mut fields = text.split('\0');
    std::iter::from_fn(move || {
        Some([
            fields.next()?,
            fields.next()?,
            fields.next()?,
            fields.next()?,
            fields.next()?,
            fields.next()?,
            fields.next()?,
            fields.next()?,
        ])
    })
}

fn parent_list<S: Serializer>(text: &&str, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(text.split_whitespace())
}

/// `%D` with `--decorate=full`, e.g. `HEAD -> refs/heads/main, tag: refs/tags/v1`.
fn ref_list<S: Serializer>(text: &&str, serializer: S) -> Result<S::Ok, S::Error> {
    let mut refs = serializer.serialize_seq(None)?;
    for item in text.split(", ").filter(|item| !item.is_empty()) {
        let item = match item.strip_prefix("HEAD -> ") {
            Some(target) => {
                refs.serialize_element(&head())?;
                target
            }
            None if item == "HEAD" => {
                refs.serialize_element(&head())?;
                continue;
            }
            None => item,
        };
        let classified = [
            ("tag: refs/tags/", "tag"),
            ("refs/heads/", "branch"),
            ("refs/remotes/", "remote"),
        ]
        .into_iter()
        .find_map(|(prefix, kind)| item.strip_prefix(prefix).map(|name| (name, kind)));
        if let Some((name, kind)) = classified {
            refs.serialize_element(&Ref { name, kind })?;
        }
    }
    refs.end()
}

fn head() -> Ref<'static> {
    Ref {
        name: "HEAD",
        kind: "head",
    }
}
