use std::{io::Write as _, num::ParseIntError, path::Path};

use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use serde::{Serialize, Serializer, ser::SerializeSeq};

use crate::json_wire::JsonWireBuffer;

use super::{super::MAX_ENTRIES, command::run, has_head, repository};

// The log row and detail card use the commit's author identity and committer
// time, not the author time. Their extra fields keep their own record order.
macro_rules! commit_author_and_time {
    () => {
        "%an%x00%ae%x00%ct"
    };
}

pub(super) const LOG_COMMIT_FORMAT: &str = concat!(
    "--format=%H%x00%h%x00%P%x00",
    commit_author_and_time!(),
    "%x00%D%x00%s"
);
pub(super) const DETAIL_COMMIT_FORMAT: &str =
    concat!("--format=%h%x00", commit_author_and_time!(), "%x00%s%x00%b");

pub(super) const DETAIL_WITH_PARENTS_FORMAT: &str = concat!(
    "--format=%P%x00%h%x00",
    commit_author_and_time!(),
    "%x00%s%x00%b"
);

pub(super) fn parse_commit_time(text: &str) -> Result<i64, ParseIntError> {
    text.parse()
}

#[derive(Serialize)]
pub(crate) struct CommitSummary {
    short: String,
    summary: String,
}

#[derive(Serialize)]
struct Branch<'a> {
    name: &'a str,
    upstream: Option<&'a str>,
    last_commit_time: Option<i64>,
    last_commit_summary: &'a str,
    author: &'a str,
}

pub(super) fn head_commit(root: &Path) -> Result<Option<CommitSummary>> {
    if !has_head(root)? {
        return Ok(None);
    }
    commit_summary(root, "HEAD").map(Some)
}

pub(super) fn commit_summary(root: &Path, revision: &str) -> Result<CommitSummary> {
    let output = run(
        root,
        &[
            "log",
            "-1",
            "--no-show-signature",
            "--format=%h%x00%s",
            revision,
            "--",
        ],
    )?
    .checked("log")?;
    let text = String::from_utf8_lossy(&output.bytes);
    let (short, summary) = text
        .trim_end_matches('\n')
        .split_once('\0')
        .context("invalid Git commit summary")?;
    Ok(CommitSummary {
        short: short.to_owned(),
        summary: summary.to_owned(),
    })
}

/// Local branches, most recently committed first. Encode directly from
/// the captured Git fields, before releasing the buffers on the blocking worker.
pub(crate) fn branches_json(root: &Path) -> Result<Bytes> {
    if !repository(root)? {
        return encode_branches(None, false, Vec::new());
    }
    let head = run(root, &["symbolic-ref", "--quiet", "HEAD"])?;
    let head = head.success.then(|| String::from_utf8_lossy(&head.bytes));
    let current = head
        .as_deref()
        // Git emits exactly one line terminator. Unicode whitespace can
        // belong to a ref name and must match the name in the branch rows.
        .and_then(|text| {
            text.strip_suffix('\n')
                .unwrap_or(text)
                .strip_prefix("refs/heads/")
        });
    let count = format!("--count={}", MAX_ENTRIES + 1);
    let output = run(
        root,
        &[
            "for-each-ref",
            &count,
            "--sort=refname",
            "--sort=-committerdate",
            "--format=%(refname:lstrip=2)%00%(upstream:short)%00%(committerdate:unix)%00%(authorname)%00%(contents:subject)",
            "refs/heads",
        ],
    )?;
    ensure!(
        output.success || output.truncated,
        "cannot list Git branches"
    );
    encode_branches(current, output.truncated, output.bytes)
}

fn encode_branches(current: Option<&str>, truncated: bool, mut bytes: Vec<u8>) -> Result<Bytes> {
    // Git ref names never contain newlines. Discard the incomplete last row
    // before decoding: even lossy text from that suffix cannot be displayed.
    let end = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    bytes.truncate(end);
    let text = super::compact_display_text(bytes);
    let lines = text.split('\n').filter(|line| !line.is_empty());
    let (mut body, truncated) = encode_window(
        (br#"{"current":"#, br#","branches":"#),
        current,
        lines,
        MAX_ENTRIES,
        truncated,
        |line| {
            let mut fields = line.split('\0');
            let (Some([name, upstream, time, author, summary]), None) =
                (super::take_fields(&mut fields), fields.next())
            else {
                anyhow::bail!("invalid Git branch record");
            };
            Ok(Branch {
                name,
                upstream: (!upstream.is_empty()).then_some(upstream),
                last_commit_time: parse_commit_time(time).ok(),
                last_commit_summary: summary,
                author,
            })
        },
    )?;
    let suffix = if truncated {
        br#","truncated":true}"#.as_slice()
    } else {
        br#","truncated":false}"#.as_slice()
    };
    drop(text);
    body.reserve_exact(suffix.len());
    body.extend_from_slice(suffix);
    Ok(body.into())
}

macro_rules! encode_rows {
    ($body:ident, $rows:ident, $limit:ident, $parse:ident) => {{
        let mut encoder = serde_json::Serializer::new(&mut $body);
        let mut encoded = encoder.serialize_seq(None)?;
        for row in $rows.by_ref().take($limit) {
            encoded.serialize_element(&$parse(row)?)?;
        }
        encoded.end()?;
    }};
}

/// Encode only complete accepted rows; inspect at most one sentinel row,
/// without parsing it, to report whether the bounded display is incomplete.
pub(super) fn encode_window<Item, Row: Serialize>(
    (header, rows_key): (&[u8], &[u8]),
    selected: Option<&str>,
    mut rows: impl Iterator<Item = Item>,
    limit: usize,
    truncated: bool,
    mut parse: impl FnMut(Item) -> Result<Row>,
) -> Result<(Vec<u8>, bool)> {
    let mut body = Vec::with_capacity(128);
    body.extend_from_slice(header);
    serde_json::to_writer(&mut body, &selected)?;
    body.extend_from_slice(rows_key);
    encode_rows!(body, rows, limit, parse);
    Ok((body, truncated || rows.next().is_some()))
}

#[inline(never)]
pub(super) fn encode_log_window<Item, Row: Serialize>(
    (header, rows_key): (&[u8], &[u8]),
    selected: Option<&str>,
    mut rows: impl Iterator<Item = Item>,
    limit: usize,
    truncated: bool,
    mut parse: impl FnMut(Item) -> Result<Row>,
) -> Result<(Vec<u8>, bool)> {
    // A wide commit subject is often followed by ordinary older rows. Leave
    // room for that tail rather than just the shared writer's delimiters.
    let mut body = JsonWireBuffer::<{ 32 * 1024 }>::with_dominant_suffix_reserve();
    body.write_all(header)?;
    serde_json::to_writer(&mut body, &selected)?;
    body.write_all(rows_key)?;
    encode_rows!(body, rows, limit, parse);
    Ok((body.into_vec(), truncated || rows.next().is_some()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn branch_wire_keeps_order_nulls_escaping_and_truncated_tail() {
        let raw = b"topic\x00origin/topic\x00-7\x00Author\x00subject \"\\\xff\nmain\x00\x00invalid\x00\x00\ncut\xff";
        let bytes = encode_branches(Some("topic"), true, raw.to_vec()).unwrap();
        assert_eq!(
            bytes.as_ref(),
            r#"{"current":"topic","branches":[{"name":"topic","upstream":"origin/topic","last_commit_time":-7,"last_commit_summary":"subject \"\\�","author":"Author"},{"name":"main","upstream":null,"last_commit_time":null,"last_commit_summary":"","author":""}],"truncated":true}"#.as_bytes()
        );
        assert_eq!(
            encode_branches(None, false, b"invalid complete record\n".to_vec())
                .unwrap_err()
                .to_string(),
            "invalid Git branch record"
        );
    }

    #[test]
    fn branch_limit_keeps_the_old_cut_before_an_extra_record() {
        let mut raw = "name\0\0\0author\0subject\n".repeat(MAX_ENTRIES);
        raw.push_str("invalid complete record past the entry budget\n");
        let bytes = encode_branches(None, false, raw.into_bytes()).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["branches"].as_array().unwrap().len(), MAX_ENTRIES);
        assert_eq!(value["truncated"], true);
    }
}
#[test]
fn branches_report_the_exact_current_ref_including_unicode_whitespace() -> Result<()> {
    let worktree = tempfile::tempdir()?;
    let root = worktree.path();
    let branch = "release\u{00a0}";
    run(root, &["init", "-q", "-b", branch])?.checked("init")?;
    run(
        root,
        &[
            "-c",
            "user.name=Example",
            "-c",
            "user.email=author@example.invalid",
            "commit",
            "--allow-empty",
            "--no-gpg-sign",
            "-qm",
            "initial",
        ],
    )?
    .checked("commit")?;
    let wire: serde_json::Value = serde_json::from_slice(&branches_json(root)?)?;
    assert_eq!(wire["branches"][0]["name"], branch);
    assert_eq!(wire["current"], wire["branches"][0]["name"]);
    Ok(())
}
