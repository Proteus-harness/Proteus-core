use super::*;
use crate::{
    core::summarize_context_history,
    domain::{ToolResult, new_session_id},
    model_standard::{ContentPart, MessageRole},
};
use proteus_contracts::contracts::{SessionLocator, StorageRevision, StorageSnapshot};
use serde_json::json;

fn source() -> RemoteCacheSource {
    RemoteCacheSource {
        snapshot: StorageSnapshot {
            session: SessionLocator {
                session_id: new_session_id(),
                key: "fixture".to_owned(),
            },
            snapshot_id: "pinned".to_owned(),
            revision: StorageRevision {
                session_seq: 9876,
                history_revision: 4321,
            },
            content_sha256: "source".to_owned(),
        },
    }
}

fn prefix() -> Vec<CanonicalMessage> {
    std::iter::repeat_with(|| CanonicalMessage::text(MessageRole::User, "é🦀"))
        .take(MIN_HISTORY_ROWS)
        .collect()
}

#[test]
fn published_counts_extend_without_rounding_the_prefix_twice() {
    let previous = source();
    let mut rows = prefix();
    let mut tool = CanonicalMessage::new(
        MessageRole::Tool,
        vec![ContentPart::ToolResult {
            result: ToolResult::ok("some-call".into(), "日本語")
                .with_metadata(json!({"nested": [true,"x"]})),
        }],
    );
    tool.metadata = json!({"author": "someone", "x": [1, 2]}).into();
    rows.push(CanonicalMessage::text(MessageRole::Assistant, "a"));
    rows.push(tool);
    let step = |rows: &[CanonicalMessage]| {
        rows.iter()
            .map(|row| row.history_context_size().0 + 4)
            .sum::<usize>()
            % 4
    };
    if step(&rows) == 0 {
        rows.push(CanonicalMessage::text(MessageRole::User, "x"));
    }
    assert_ne!(step(&rows), 0, "fixture must have an unrounded remainder");
    let n = rows.len();
    let cache = ContextCountMemo::default();
    let seed = cache.after_verified_prefix(&previous, "previous", 0, &rows);
    assert!(cache.matching_prefix(&previous, "previous", n).is_none());
    cache.remember_published(&previous, Some("previous".to_owned()), seed);
    assert!(cache.matching_prefix(&previous, "previous", n).is_some());

    // Vary the unrounded suffix and check exact totals, including rounding.
    for len in 0..9 {
        let trailing = CanonicalMessage::text(MessageRole::Developer, "x".repeat(len));
        rows.push(trailing);
        let fast = cache.after_verified_prefix(&previous, "previous", n, &rows);
        assert_eq!(fast.summary(), summarize_context_history(&rows));
        rows.pop();
    }
}

#[test]
fn stale_and_unpublished_hints_cannot_seed_another_append() {
    let mut rows = prefix();
    let previous = source();
    let cache = ContextCountMemo::default();
    let seed = cache.after_verified_prefix(&previous, "previous", 0, &rows);
    cache.remember_published(&previous, Some("previous".to_owned()), seed);
    let n = rows.len();
    assert!(cache.matching_prefix(&previous, "different", n).is_none());
    assert!(
        cache
            .matching_prefix(&previous, "previous", n + 1)
            .is_none()
    );

    let mut later = previous.clone();
    later.snapshot.content_sha256 = "different committed source".to_owned();
    rows[0] = CanonicalMessage::text(MessageRole::Assistant, "different row");
    let refreshed = cache.after_verified_prefix(&later, "previous", n, &rows);
    assert_eq!(refreshed.summary(), summarize_context_history(&rows));
    // Simulate publishing a display without a reusable prefix.
    cache.remember_published(&later, None, refreshed);
    assert!(cache.matching_prefix(&previous, "previous", n).is_none());

    // The same committed content can have a different read handle, but not a
    // different session or published prefix.
    let seed = cache.after_verified_prefix(&later, "next", 0, &rows);
    cache.remember_published(&later, Some("next".to_owned()), seed);
    later.snapshot.snapshot_id = "other handle".to_owned();
    assert!(cache.matching_prefix(&later, "next", n).is_some());
    later.snapshot.session.session_id = new_session_id();
    assert!(cache.matching_prefix(&later, "next", n).is_none());
}
