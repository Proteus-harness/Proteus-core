use super::*;
use crate::{
    domain::{ContextChunk, FileSearchResult, HostedToolStatus, ToolCall, ToolResult},
    model_standard::{MessageRole, history_message_sha256},
};
use serde_json::json;

fn text(len: usize) -> CanonicalMessage {
    CanonicalMessage::text(MessageRole::Assistant, "x".repeat(len))
}

fn spill(pages: &HistoryPages, row: CanonicalMessage) -> CanonicalMessage {
    let mut rows = [row, text(HOT_BYTES)];
    assert!(pages.evict(&mut rows).unwrap() >= MIN_PAGE_BYTES);
    let [row, _] = rows;
    assert!(row.parts.is_cold());
    row
}

fn file_len(pages: &HistoryPages) -> u64 {
    pages
        .file
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .metadata()
        .unwrap()
        .len()
}

fn bindings(row: &CanonicalMessage) -> Vec<(PartId, Option<&str>, Option<&str>)> {
    let mut all = vec![];
    row.parts
        .for_each_binding(|id, call, result| all.push((id, call, result)));
    all
}

fn assert_digest(row: &CanonicalMessage) -> [u8; 32] {
    let actual = history_message_sha256(row).unwrap();
    let encoded = serde_json::to_vec(row).unwrap();
    assert_eq!(actual, digest(&SHA256, &encoded).as_ref());
    actual
}

#[test]
#[cfg(unix)]
fn session_file_is_anonymous_and_private() {
    use std::os::unix::fs::MetadataExt;
    let file = open_file().unwrap();
    let metadata = file.metadata().unwrap();
    assert_eq!(metadata.nlink(), 0);
    assert_eq!(metadata.mode() & 0o777, 0o600);
}

#[test]
fn budget_is_lazy_and_deref_copies_can_be_released_without_rewriting() {
    let pages = HistoryPages::default();
    let mut rows = vec![text(64), text(HOT_BYTES / 2), text(HOT_BYTES / 2)];
    let (released, allocations) = crate::test_alloc::measure(|| pages.evict(&mut rows).unwrap());
    assert_eq!(released, 0);
    assert_eq!(allocations.calls, 0);
    assert!(pages.file.lock().unwrap().is_none());
    rows.push(CanonicalMessage::new(
        MessageRole::Tool,
        vec![ContentPart::ToolResult {
            result: ToolResult::ok("call".into(), "a".repeat(HOT_BYTES / 2)),
        }],
    ));
    let expected = assert_digest(&rows[1]);
    assert_eq!(pages.evict(&mut rows).unwrap(), HOT_BYTES / 2);
    assert_eq!(
        rows.iter()
            .map(|row| row.parts.is_cold())
            .collect::<Vec<_>>(),
        [false, true, false, false]
    );
    let before = file_len(&pages);
    assert_eq!(pages.evict(&mut rows).unwrap(), 0);
    assert_eq!(rows[1].parts[0].part_id, bindings(&rows[1])[0].0);
    assert!(!rows[1].parts.is_cold());
    let snapshot = rows[1].clone();
    assert_eq!(pages.evict(&mut rows).unwrap(), HOT_BYTES / 2);
    assert!(rows[1].parts.is_cold());
    assert_eq!(file_len(&pages), before);
    assert_eq!(rows[1], snapshot);
    assert_eq!(history_message_sha256(&rows[1]).unwrap(), expected);
    drop(pages);
    assert_eq!(rows[1].display_text().len(), HOT_BYTES / 2);
    assert!(rows[1].parts.is_cold());
}

#[test]
fn recooling_a_modified_envelope_does_not_replace_the_shared_record_memo() {
    let pages = HistoryPages::default();
    let original = spill(&pages, text(4096));
    let bytes = file_len(&pages);
    let before = assert_digest(&original);
    let mut row = original.clone();
    row.metadata = json!({"edited":1}).into();
    assert_eq!(row.parts.as_slice().len(), 1);
    let changed = assert_digest(&row);
    assert_ne!(before, changed);
    pages.evict(std::slice::from_mut(&mut row)).unwrap();
    assert!(row.parts.is_cold());
    assert_eq!(file_len(&pages), bytes);
    assert!(Arc::ptr_eq(
        original.parts.record().unwrap(),
        row.parts.record().unwrap()
    ));
    // Both hashes are now independent of the backing file.
    pages
        .file
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .set_len(0)
        .unwrap();
    assert_eq!(history_message_sha256(&row).unwrap(), changed);
    assert_eq!(history_message_sha256(&original).unwrap(), before);
}

#[test]
fn medium_messages_share_the_hot_budget_and_survive_repeated_cooling() {
    let pages = HistoryPages::default();
    let mut rows: Vec<_> = (0..1024).map(|_| text(3072)).collect();
    let first = rows[0].clone();
    let digest = assert_digest(&first);
    let hot = HOT_BYTES / 3072;
    let spilled = rows.len() - hot;
    assert_eq!(pages.evict(&mut rows).unwrap(), spilled * 3072);
    assert!(rows[..spilled].iter().all(|row| row.parts.is_cold()));
    assert!(rows[spilled..].iter().all(|row| !row.parts.is_cold()));
    assert_eq!(rows[0], first);
    assert_eq!(assert_digest(&rows[0]), digest);
    assert_eq!(pages.evict(&mut rows).unwrap(), 0);
    rows.push(text(3072));
    assert_eq!(pages.evict(&mut rows).unwrap(), 3072);
    assert_eq!(file_len(&pages), ((spilled + 1) * 3072) as u64);
    assert!(rows[spilled].parts.is_cold());
}

#[test]
fn simple_tool_output_uses_one_body_buffer_and_appends_past_earlier_reads() {
    let pages = HistoryPages::default();
    let mut row = CanonicalMessage::new(
        MessageRole::Tool,
        vec![ContentPart::ToolResult {
            result: ToolResult::ok("call".into(), "\0\n🚀".repeat(HOT_BYTES / 4)),
        }],
    );
    row.parts[0].scope = PartScope::Trace;
    row.parts[0].provenance = PartProvenance::Runtime;
    let original = row.clone();
    let (released, allocations) =
        crate::test_alloc::measure(|| pages.evict(std::slice::from_mut(&mut row)).unwrap());
    assert_eq!(released, 6 * (HOT_BYTES / 4));
    assert!(allocations.bytes < 64 * 1024, "{allocations:?}");
    let second = spill(&pages, text(8192));
    assert_eq!(row, original);
    assert_eq!(assert_digest(&row), assert_digest(&original));
    let third = spill(&pages, text(16384));
    assert_eq!(second.display_text().len(), 8192);
    assert_eq!(third.display_text().len(), 16384);
    assert!(row.parts.is_cold());
    assert!(second.parts.is_cold());
}

#[test]
fn scoped_reads_serde_binding_index_and_copy_on_write_keep_exact_payloads() {
    let pages = HistoryPages::default();
    let output = "\0\n🚀\"\\".repeat(1500);
    let original = CanonicalMessage::new(
        MessageRole::Tool,
        vec![
            ContentPart::Text {
                text: "note".into(),
            },
            ContentPart::ToolCall {
                call: ToolCall::new("xyz", "tool", json!({"nested":[-0.0]})),
            },
            ContentPart::ToolResult {
                result: ToolResult::ok("xyz".into(), &output)
                    .with_metadata(json!({"z":-0.0, "a":[u64::MAX, f64::MAX, f64::from_bits(1)]}))
                    .with_content(vec![ToolContent::Json {
                        value: json!([1.23, -0.0, "🚀"]),
                    }]),
            },
        ],
    )
    .with_name("named")
    .with_tool_call_id("xyz".repeat(100))
    .with_metadata(json!({"v":-0.0}));
    let original_hash = assert_digest(&original);
    let mut row = spill(&pages, original.clone());
    assert_eq!(row, original);
    assert_eq!(bindings(&row), bindings(&original));
    assert_eq!(row.parts.len(), 3);
    assert!(!row.parts.is_empty());
    assert_eq!(
        row.parts.with_parts(|p| p[2].part_id),
        original.parts[2].part_id
    );
    assert_eq!(row.display_text(), "note");
    assert_eq!(
        serde_json::to_vec(&row).unwrap(),
        serde_json::to_vec(&original).unwrap()
    );
    assert_eq!(Vec::from(row.parts.clone()), *original.parts);
    assert_eq!(assert_digest(&row), original_hash);
    row.metadata["v"] = json!(0.0);
    assert_ne!(assert_digest(&row), original_hash);
    assert!(row.parts.is_cold());
    let mut clone = row.clone();
    clone.parts.remove(1);
    assert_eq!(bindings(&clone)[1].2, Some("xyz"));
    assert_eq!(clone.parts.len(), 2);
    assert_ne!(assert_digest(&clone), assert_digest(&row));
    assert!(row.parts.is_cold());
    row.parts[2].payload = ContentPart::Text {
        text: "edited".into(),
    };
    assert_eq!(bindings(&row)[2].2, None);
    assert_eq!(row.display_text(), "note\nedited");
    assert_ne!(assert_digest(&row), original_hash);
}

#[test]
fn nonfinite_scores_preserve_bits_and_nonreflexive_equality() {
    let pages = HistoryPages::default();
    let nan32 = f32::from_bits(0xffc12345);
    let nan64 = f64::from_bits(0xfff8000000000032);
    let row = CanonicalMessage::new(
        MessageRole::Assistant,
        vec![
            ContentPart::Context {
                chunk: ContextChunk::new("repo", "a".repeat(8192)).with_score(nan32),
            },
            ContentPart::HostedToolActivity {
                activity: HostedToolActivity::FileSearch {
                    id: "file".into(),
                    status: HostedToolStatus::Completed,
                    queries: vec![],
                    results: [Some(nan64), Some(f64::NEG_INFINITY), None, Some(-0.0)]
                        .into_iter()
                        .map(|score| FileSearchResult::new("a", None, score, None, json!(null)))
                        .collect(),
                },
            },
        ],
    );
    assert_ne!(row, row.clone());
    let expected = assert_digest(&row);
    let row = spill(&pages, row);
    assert_ne!(row, row.clone());
    assert_eq!(assert_digest(&row), expected);
    row.parts.with_parts(|parts| {
        let ContentPart::Context { chunk } = &parts[0].payload else {
            panic!()
        };
        assert_eq!(chunk.score.unwrap().to_bits(), nan32.to_bits());
        let ContentPart::HostedToolActivity {
            activity: HostedToolActivity::FileSearch { results, .. },
        } = &parts[1].payload
        else {
            panic!()
        };
        assert_eq!(results[0].score.unwrap().to_bits(), nan64.to_bits());
        assert_eq!(results[1].score, Some(f64::NEG_INFINITY));
        assert_eq!(results[2].score, None);
        assert_eq!(results[3].score.unwrap().to_bits(), (-0.0f64).to_bits());
    });
    assert!(row.parts.is_cold());
}

#[test]
fn corruption_is_detected_but_memo_equality_and_bindings_never_read_the_file() {
    let pages = HistoryPages::default();
    let row = CanonicalMessage::new(
        MessageRole::Tool,
        vec![ContentPart::ToolResult {
            result: ToolResult::ok("call".into(), "x".repeat(8192)),
        }],
    )
    .with_name("a")
    .with_metadata(json!({"n":-0.0}));
    let expected = assert_digest(&row);
    let bytes = serde_json::to_vec(&row).unwrap().len();
    let id = row.parts[0].part_id;
    let mut row = spill(&pages, row);
    let plain = spill(&pages, text(8192));
    let plain_digest = assert_digest(&plain);
    {
        let slot = pages.file.lock().unwrap();
        let mut file = slot.as_deref().unwrap();
        // Change just one valid byte in the output, and truncate the next record.
        file.seek(SeekFrom::Start(1024)).unwrap();
        file.write_all(b"z").unwrap();
        file.set_len(plain.parts.record().unwrap().offset).unwrap();
    }
    assert!(
        serde_json::to_vec(&row)
            .unwrap_err()
            .to_string()
            .contains("checksum")
    );
    assert!(serde_json::to_vec(&plain).is_err());
    assert_eq!(row.cached_history_json_len(), Some(bytes));
    assert_eq!(row, row.clone());
    assert_eq!(plain, plain.clone());
    assert_eq!(history_message_sha256(&row).unwrap(), expected);
    let detached = row.clone().with_metadata(json!({"n":-0.0}));
    assert_eq!(history_message_sha256(&detached).unwrap(), expected);
    assert!(history_message_sha256(&row.clone().with_name("other")).is_err());
    assert_eq!(history_message_sha256(&plain).unwrap(), plain_digest);
    assert_eq!(bindings(&row), [(id, None, Some("call"))]);
    assert_eq!(pages.evict(std::slice::from_mut(&mut row)).unwrap(), 0);
    assert!(row.parts.is_cold());
    row.metadata["n"] = json!(0.0);
    assert!(history_message_sha256(&row).is_err());
}

#[test]
fn failed_append_leaves_hot_data_usable() {
    let pages = HistoryPages::default();
    // Inject a read-only handle without changing process-wide temp settings.
    let temp = tempfile::NamedTempFile::new().unwrap();
    *pages.file.lock().unwrap() = Some(Arc::new(File::open(temp.path()).unwrap()));
    let mut rows = [text(HOT_BYTES + 1)];
    let before = assert_digest(&rows[0]);
    assert!(pages.evict(&mut rows).is_err());
    assert!(!rows[0].parts.is_cold());
    assert_eq!(assert_digest(&rows[0]), before);
    *pages.file.lock().unwrap() = None;
    assert_eq!(pages.evict(&mut rows).unwrap(), HOT_BYTES + 1);
    assert_eq!(assert_digest(&rows[0]), before);
}

#[test]
fn complex_page_facts_survive_without_loading_the_body_but_never_replace_integrity_checks() {
    let pages = HistoryPages::default();
    let metadata = json!({"elapsed":11,"nested":["\nπ",true]});
    let content = ToolContent::Json {
        value: json!(["quoted \"", {"nested":42}]),
    };
    let expected = 8192
        + serde_json::to_vec(&metadata).unwrap().len()
        + serde_json::to_vec(&content).unwrap().len()
        + 4; // null envelope metadata
    let row = CanonicalMessage::new(
        MessageRole::Tool,
        vec![ContentPart::ToolResult {
            result: ToolResult::ok("call".into(), "x".repeat(8192))
                .with_metadata(metadata)
                .with_content(vec![content]),
        }],
    );
    assert_eq!(row.history_context_size(), (expected, 1));
    let row = spill(&pages, row);
    assert!(row.parts.stored_plain_body_bytes().is_none());
    pages
        .file
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .set_len(0)
        .unwrap();
    assert!(row.can_share_for_redaction());
    assert_eq!(row.history_context_size(), (expected, 1));
    let changed = row.clone().with_metadata(json!({"API-Key":"synthetic"}));
    assert!(!changed.can_share_for_redaction());
    assert_eq!(
        changed.history_context_size(),
        (
            expected - 4 + serde_json::to_vec(&changed.metadata).unwrap().len(),
            1
        )
    );
    assert!(row.parts.is_cold());
    assert!(serde_json::to_vec(&row).is_err());
}

#[cfg(unix)]
#[test]
fn checkpoint_rows_derive_facts_from_the_verified_body_and_detach_on_edit() {
    let pages = HistoryPages::default();
    let row = CanonicalMessage::new(
        MessageRole::Assistant,
        vec![ContentPart::ToolCall {
            call: ToolCall::new("call", "shell", json!({"query":"x".repeat(2048)})),
        }],
    );
    let bytes = serde_json::to_vec(&row).unwrap();
    let (mut restored, _) = pages.read_prefix_row(&bytes).unwrap();
    assert_eq!(restored.cached_history_json_len(), Some(bytes.len()));
    assert!(restored.parts.is_cold());
    assert!(restored.can_share_for_redaction());
    assert_eq!(restored.history_context_size(), row.history_context_size());
    let saved = restored.clone();
    let ContentPart::ToolCall { call } = &mut restored.parts[0].payload else {
        panic!()
    };
    call.args["nested"] = json!([{"AcCeSs-ToKeN":"synthetic"}]);
    assert!(!restored.can_share_for_redaction());
    assert_eq!(restored.cached_history_json_len(), None);
    assert_ne!(restored.history_context_size(), row.history_context_size());
    assert!(saved.can_share_for_redaction());
    assert!(saved.parts.is_cold());
    assert_eq!(serde_json::to_vec(&saved).unwrap(), bytes);
}

#[cfg(unix)]
#[test]
fn occupied_append_cursor_does_not_delay_verified_page_reads() {
    use std::{sync::mpsc, time::Duration};

    let pages = HistoryPages::default();
    let raw = spill(&pages, text(32_768));
    let json = spill(
        &pages,
        CanonicalMessage::new(
            MessageRole::Tool,
            vec![ContentPart::ToolResult {
                result: ToolResult::ok("structured".into(), "π\n🦀".repeat(4096))
                    .with_metadata(json!({"nested":["keep"]})),
            }],
        ),
    );
    let expected = [
        serde_json::to_vec(&raw).unwrap(),
        serde_json::to_vec(&json).unwrap(),
    ];

    let write_guard = pages.file.lock().unwrap();
    let mut cursor = write_guard.as_ref().unwrap().try_clone().unwrap();
    cursor.seek(SeekFrom::Start(7)).unwrap();
    std::thread::scope(|scope| {
        let (tx, rx) = mpsc::channel();
        for (i, row) in [&raw, &json].into_iter().enumerate() {
            let tx = tx.clone();
            scope.spawn(move || tx.send((i, serde_json::to_vec(row).unwrap())).unwrap());
        }
        let first = rx.recv_timeout(Duration::from_secs(2));
        let second = rx.recv_timeout(Duration::from_secs(2));
        // Release before asserting so a regression cannot strand scoped threads.
        drop(write_guard);
        for (index, encoded) in [first.unwrap(), second.unwrap()] {
            assert_eq!(encoded, expected[index]);
        }
    });
    assert_eq!(cursor.stream_position().unwrap(), 7);

    std::thread::scope(|scope| {
        scope.spawn(|| {
            for _ in 0..8 {
                let later = spill(&pages, text(6144));
                assert_eq!(later.display_text().len(), 6144);
            }
        });
        for _ in 0..16 {
            assert_eq!(serde_json::to_vec(&raw).unwrap(), expected[0]);
            assert_eq!(serde_json::to_vec(&json).unwrap(), expected[1]);
        }
    });
    drop(pages);
    assert_eq!(serde_json::to_vec(&raw).unwrap(), expected[0]);
    assert_eq!(serde_json::to_vec(&json).unwrap(), expected[1]);
    assert!(raw.parts.is_cold() && json.parts.is_cold());
}

#[test]
fn stored_tool_output_requires_exact_identity_and_bytes_without_pinning() {
    let pages = HistoryPages::default();
    let body = "🦀\r\n\0".repeat(1024);
    let mut handles = Vec::new();
    for metadata in [serde_json::Value::Null, json!({"cost": 42})] {
        let row = spill(
            &pages,
            CanonicalMessage::new(
                MessageRole::Tool,
                vec![ContentPart::ToolResult {
                    result: ToolResult::ok("source".into(), &body).with_metadata(metadata),
                }],
            ),
        );
        let parts = row.parts;
        assert!(parts.stored_tool_output("other", &body).is_none());
        assert!(
            parts
                .stored_tool_output("source", &body.replace('\0', "!"))
                .is_none()
        );
        let handle = parts.stored_tool_output("source", &body).unwrap();
        assert!(handle.read("other").is_err());
        assert!(parts.is_cold());
        handles.push(handle);
    }
    for handle in &handles {
        assert_eq!(handle.read("source").unwrap(), body);
    }
    pages
        .file
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .set_len(0)
        .unwrap();
    for handle in handles {
        assert!(handle.read("source").is_err());
    }
}
