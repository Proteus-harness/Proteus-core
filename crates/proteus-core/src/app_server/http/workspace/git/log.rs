//! Paged commit history, optionally across all branches for a commit graph.
use std::path::Path;

use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use serde::{Serialize, Serializer, ser::SerializeSeq};

use super::{
    command::run,
    history::{LOG_COMMIT_FORMAT, encode_log_window, encode_window, parse_commit_time},
    worktree_head,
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

/// Commits of HEAD (or every branch, remote branch and tag with `all`)
/// newest first; one extra commit is read to report `has_more`.
pub(crate) fn log_json(root: &Path, query: LogQuery) -> Result<Bytes> {
    ensure!(
        (1..=MAX_LOG_ENTRIES).contains(&query.limit),
        "log limit must be between 1 and {MAX_LOG_ENTRIES}"
    );
    let Some(state) = worktree_head(root)? else {
        return encode_log(None, Vec::new(), query.limit, false);
    };
    let head = state.head;
    if head.is_none() && !query.all {
        return encode_log(None, Vec::new(), query.limit, false);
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
    if let Some(head) = head.as_deref() {
        // Include the observed commit even if HEAD switches (or becomes unborn)
        // before Git enumerates the live branches, remotes and tags.
        args.push(head);
    }
    args.push("--");
    let output = run(root, &args)?.checked_or_truncated("log")?;
    encode_log(head.as_deref(), output.bytes, query.limit, output.truncated)
}

fn encode_log(
    head: Option<&str>,
    mut bytes: Vec<u8>,
    limit: usize,
    truncated: bool,
) -> Result<Bytes> {
    // Exclude the last delimiter: on capped output it either terminates a
    // complete row or belongs to an incomplete one. The bytes after it
    // cannot form a display row and need not be validated or decoded.
    if truncated {
        let end = bytes.iter().rposition(|&byte| byte == b'\0').unwrap_or(0);
        bytes.truncate(end);
    }
    let text = super::compact_display_text(bytes);
    let keys = (br#"{"head":"#.as_slice(), br#","entries":"#.as_slice());
    fn parse(
        [hash, short, parents, author, email, time, refs, summary]: [&str; FIELDS],
    ) -> Result<LogEntry<'_>> {
        Ok(LogEntry {
            hash,
            short,
            parents,
            summary,
            author,
            email,
            time: parse_commit_time(time).context("invalid Git commit time")?,
            refs,
        })
    }
    let rows = log_records(&text);
    let (mut body, more) = if crate::json_wire::JsonWireBuffer::may_help_with_text(&text) {
        encode_log_window(keys, head, rows, limit, truncated, parse)?
    } else {
        encode_window(keys, head, rows, limit, truncated, parse)?
    };
    let footer = if more {
        br#","has_more":true}"#.as_slice()
    } else {
        br#","has_more":false}"#.as_slice()
    };
    body.extend_from_slice(footer);
    Ok(body.into())
}

fn log_records(text: &str) -> impl Iterator<Item = [&str; FIELDS]> {
    // The capture is already UTF-8; a NUL byte always separates complete
    // scalars. Keep split's final field, including the empty terminal field.
    let mut fields = memchr::memchr_iter(0, text.as_bytes())
        .chain(std::iter::once(text.len()))
        .scan(0, move |start, end| {
            let field = &text[*start..end];
            *start = end + 1;
            Some(field)
        });
    std::iter::from_fn(move || super::take_fields(&mut fields))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_plain_subject_keeps_small_slack_through_older_commits() {
        let wide = "wide subject 🧪 ".repeat(65_536);
        let head = format!("wide\0wide\0\0author\0a@b\x001\0\0{wide}\0");
        let older = "old\0old\0\0author\0a@b\x000\0\0one ordinary subject\0";
        let body = encode_log(
            Some("wide"),
            (head + &older.repeat(72)).into_bytes(),
            100,
            false,
        )
        .unwrap();
        let wire: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(wire["entries"][0]["summary"], wide);
        assert_eq!(wire["entries"].as_array().unwrap().len(), 73);
        assert_eq!(wire["has_more"], false);
        let buffer = body.try_into_mut().unwrap();
        assert!(buffer.capacity() - buffer.len() <= 32 * 1024);
    }

    #[test]
    fn capped_log_only_emits_terminated_rows_including_empty_subjects() {
        let first = "a\0a\0\0Author\0a@b\x001\0\0\0";
        let second = "b\0b\0a\0Author\0a@b\x002\0\0é subject\0";
        for cut in 0..second.len() {
            let mut capture = first.as_bytes().to_vec();
            capture.extend_from_slice(&second.as_bytes()[..cut]);
            let body = encode_log(None, capture, 10, true).unwrap();
            let wire: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(wire["entries"].as_array().unwrap().len(), 1, "cut {cut}");
            assert_eq!(wire["entries"][0]["summary"], "");
            assert_eq!(wire["has_more"], true);
        }
        let invalid_suffix = [first.as_bytes(), b"\xff\xff"].concat();
        let body = encode_log(None, invalid_suffix, 10, true).unwrap();
        let wire: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(wire["entries"].as_array().unwrap().len(), 1);
        assert_eq!(wire["has_more"], true);
        let both = format!("{first}{second}");
        let body = encode_log(None, both.into_bytes(), 10, true).unwrap();
        let wire: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(wire["entries"].as_array().unwrap().len(), 2);
        assert_eq!(wire["entries"][1]["summary"], "é subject");
        assert_eq!(wire["has_more"], true);
    }
}

#[cfg(test)]
mod graph_probe_tests {
    use super::super::changes_refs;
    use super::*;
    use serde_json::Value;
    use std::process::Command;

    fn git(root: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {:?}", out.stderr);
        String::from_utf8(out.stdout).unwrap().trim_end().to_owned()
    }

    fn graph(root: &Path, all: bool) -> (Value, Value) {
        let body = log_json(
            root,
            LogQuery {
                limit: 10,
                skip: 0,
                all,
            },
        )
        .unwrap();
        (
            serde_json::from_slice(&body).unwrap(),
            serde_json::to_value(changes_refs(root).unwrap()).unwrap(),
        )
    }

    #[test]
    fn git_graph_handles_nonworktree_unborn_detached_and_live_refs() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path();
        let (log, refs) = graph(outside, false);
        assert!(log["head"].is_null() && refs["refs_revision"].is_null());
        git(outside, &["init", "-q", "--bare", "bare"]);
        let (log, refs) = graph(&outside.join("bare"), false);
        assert!(log["head"].is_null() && refs["refs_revision"].is_null());

        git(outside, &["init", "-q", "-b", "main", "worktree"]);
        let root = &outside.join("worktree");
        let (log, unborn) = graph(root, false);
        assert!(log["head"].is_null());
        assert_eq!(log["entries"].as_array().unwrap().len(), 0);
        assert!(unborn["refs_revision"].is_string());

        git(
            root,
            &[
                "-c",
                "user.name=Proteus",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "root sample",
            ],
        );
        let head = git(root, &["rev-parse", "HEAD"]);
        let (log, committed) = graph(root, false);
        assert_eq!(log["head"], head);
        assert_eq!(log["entries"][0]["hash"], head);
        assert_ne!(committed, unborn);

        git(root, &["checkout", "-q", "--detach"]);
        let (log, detached) = graph(root, false);
        assert_eq!(log["head"], head);
        assert_ne!(detached, committed);

        git(root, &["checkout", "-q", "--orphan", "new-root"]);
        let (all, _) = graph(root, true);
        assert!(all["head"].is_null());
        assert_eq!(all["entries"][0]["hash"], head);
    }
}
