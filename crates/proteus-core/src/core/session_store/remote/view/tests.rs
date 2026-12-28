mod publishing;
mod support;

use super::*;
use support::{Backend, append, full};

#[test]
fn prepared_view_never_mixes_an_older_summary_with_a_newer_transcript() {
    use super::super::prepared::PreparedSession;

    for retain_old_page in [false, true] {
        let (backend, store) = Backend::store();
        backend.append(51);
        let prepared =
            PreparedSession::from_dir(backend.clone(), store.session_dir().to_owned()).unwrap();
        let old_revision = RemoteCacheSource::read(&store).unwrap().revision().unwrap();
        if retain_old_page {
            store.project_read_model(full).unwrap();
        }
        // A second reader publishes a newer head before startup renders its fixed snapshot.
        backend.append(1);
        store.project_read_model(full).unwrap();

        let opens = backend.0.lock().unwrap().handles;
        let (_, view, _) = prepared.into_display_view(full).unwrap();
        assert_eq!(view.revision, 1);
        assert_eq!(view.summary.message_count, 51);
        assert_eq!(view.transcript.last().unwrap().text, "message-0-50");
        assert_eq!(backend.0.lock().unwrap().handles, opens);
        if retain_old_page {
            let cursor = view.cursor.expect("retained immutable page");
            assert_eq!(cursor.revision, old_revision);
            assert_eq!(cursor.before, 1);
            assert_eq!(view.transcript.len(), 50);
        } else {
            assert!(view.cursor.is_none());
            assert_eq!(view.transcript.len(), 51);
        }
    }
}

#[test]
fn cold_display_reuses_the_validated_records_without_another_storage_traversal() {
    let (backend, store) = Backend::store();
    for _ in 0..80 {
        backend.append(1);
    }
    let (model, _) = store
        .project_read_model(crate::app_server::journal_transcript_from_source)
        .unwrap();
    assert_eq!(model.transcript.len(), 80);
    assert_eq!(backend.0.lock().unwrap().record_reads, 2);
}

#[test]
fn tool_index_writes_only_the_latest_accepted_call() {
    use proteus_contracts::app_protocol::AppTranscriptTool;

    let (backend, store) = Backend::store();
    backend.append(4);
    let (model, _) = store.project_read_model(full).unwrap();
    let source = RemoteCacheSource::read(&store).unwrap();
    let mut rows = model.transcript;
    for (row, (name, call, status)) in rows.iter_mut().zip([
        ("read", "old", "completed"),
        ("find", "find", "completed"),
        ("read", "new", "completed"),
        ("read", "failed", "failed"),
    ]) {
        row.tool = Some(AppTranscriptTool {
            parent_call_id: None,
            terminal: None,
            call_id: call.to_owned(),
            name: name.to_owned(),
            args: serde_json::Value::Null,
            effective_args: None,
            status: status.to_owned(),
            result: None,
            metadata: serde_json::Value::Null,
        });
    }

    backend.0.lock().unwrap().writes.clear();
    let mut tools = std::collections::BTreeMap::new();
    cache::update_tools(&store, &source, &mut tools, &rows).unwrap();
    assert_eq!(backend.0.lock().unwrap().writes.len(), 2);
    assert_eq!(tools.len(), 2);
    let key = &tools["read"];
    let state = backend.0.lock().unwrap();
    assert_eq!(
        state.cache[&format!("display-data-{key}")]["call_id"],
        "new"
    );
}

#[test]
fn saved_plan_index_repairs_old_unconfirmed_rows_without_scanning_the_journal() {
    use proteus_contracts::app_protocol::{AppToolState, AppTranscriptTool};
    use serde_json::json;

    for confirmed in [None, Some(json!([])), Some(json!([{"step": "existing"}]))] {
        let (backend, store) = Backend::store();
        backend.append(7);
        let mut model = SessionReadModel::from_validated(
            &store,
            RemoteValidatedRead::open(store.clone()).unwrap(),
            full,
        )
        .unwrap();
        let plan_row = |id: &str, status: &str, plan| AppTranscriptTool {
            parent_call_id: None,
            terminal: None,
            call_id: id.into(),
            name: "update_plan".into(),
            args: json!({"plan": plan}),
            effective_args: None,
            status: status.into(),
            result: None,
            metadata: serde_json::Value::Null,
        };
        if let Some(plan) = &confirmed {
            model.transcript[0].tool = Some(plan_row("confirmed", "done", plan.clone()));
        }
        for (row, status) in model.transcript[1..].iter_mut().zip([
            "running",
            "interrupted",
            "failed",
            "denied",
            "completed",
            "unknown",
        ]) {
            row.tool = Some(plan_row(status, status, json!([{"step": status}])));
        }
        let source = RemoteCacheSource::read(&store).unwrap();
        store.save_read_model(&source, &model);
        let check = |state: AppLatestToolState| {
            assert_eq!(state.revision, source.revision().unwrap());
            assert_eq!(
                state.tool.as_ref().map(|tool| tool.call_id.as_str()),
                confirmed.as_ref().map(|_| "confirmed")
            );
            assert_eq!(state.tool.map(|tool| tool.args["plan"].clone()), confirmed);
        };
        check(store.saved_tool_state("update_plan").unwrap());

        let mut header = cache::header(&store).unwrap();
        let interrupted = plan_row("legacy", "interrupted", json!([]));
        let digest =
            cache::write_content(&store, &source, &AppToolState::from(&interrupted)).unwrap();
        header.tools.insert("update_plan".into(), digest.clone());
        cache::publish(&store, &header).unwrap();
        let reads = backend.0.lock().unwrap().record_reads;
        check(store.saved_tool_state("update_plan").unwrap());

        let repaired = cache::header(&store).unwrap();
        assert_ne!(repaired.tools.get("update_plan"), Some(&digest));
        assert_eq!(
            repaired.tools.contains_key("update_plan"),
            confirmed.is_some()
        );
        assert_eq!(repaired.transcript.rows, header.transcript.rows);
        assert_eq!(backend.0.lock().unwrap().record_reads, reads);
    }
}

#[test]
fn acknowledged_turn_updates_saved_pages_without_reading_the_journal() {
    use crate::core::{JournalEntry, session_store::remote::snapshot::DisplayRecordWriter};
    use proteus_contracts::contracts::StorageConversation;

    let (backend, store) = Backend::store();
    backend.append(75);
    let (baseline, _) = store.project_read_model(full).unwrap();
    let start = RemoteCacheSource::read(&store).unwrap().snapshot;
    let mut records = DisplayRecordWriter::new().unwrap();
    let mut messages = baseline.conversation.messages;
    backend.append(1);
    {
        let backend = backend.0.lock().unwrap();
        let record = backend.records.last().unwrap();
        records.push(record);
        let JournalEntry::HistoryMutated(mutation) = &record.entry else {
            panic!("expected a committed append");
        };
        messages.extend(mutation.messages.clone());
    }
    let end = RemoteCacheSource::read(&store).unwrap().snapshot;
    let reads = backend.0.lock().unwrap().record_reads;
    let view = store
        .publish_committed_view(
            cache::header_for_append(&store).unwrap(),
            CommittedDisplay {
                start,
                end: end.clone(),
                conversation: StorageConversation {
                    messages,
                    revision: end.revision,
                    model_context: vec![],
                },
                usage: baseline.usage,
                records: records.finish().unwrap(),
            },
            crate::app_server::journal_transcript_append_committed,
        )
        .expect("acknowledged independent append must publish from the committed records");
    assert_eq!(view.cursor.unwrap().base.unwrap().common_prefix, 75);
    let saved = store.fresh_read_model().unwrap();
    assert_eq!(backend.0.lock().unwrap().record_reads, reads);
    let replayed = SessionReadModel::from_validated(
        &store,
        RemoteValidatedRead::open(store.clone()).unwrap(),
        full,
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(saved.transcript).unwrap(),
        serde_json::to_value(replayed.transcript).unwrap()
    );
    assert_eq!(saved.conversation, replayed.conversation);
}

#[test]
fn a_lagging_display_reads_only_the_verified_gap_and_keeps_both_turns() {
    use crate::core::JournalEntry;
    use proteus_contracts::contracts::StorageConversation;
    let (backend, store) = Backend::store();
    backend.append(75);
    let (baseline, _) = store.project_read_model(full).unwrap();
    let previous = cache::header_for_append(&store).unwrap();
    let base = previous.source.clone();
    backend.append(2);
    backend.append(2);
    let mut snapshot = store.snapshot().unwrap();
    let reads = backend.0.lock().unwrap().record_reads;
    let mut invalid = base.clone();
    invalid.snapshot.content_sha256 = "f".repeat(64);
    assert!(snapshot.verified_display_suffix(&invalid).is_none());
    assert_eq!(backend.0.lock().unwrap().record_reads, reads);
    let mut records = snapshot.verified_display_suffix(&base).unwrap();
    let mut messages = baseline.conversation.messages;
    let mut seqs = Vec::new();
    records
        .scan(|record| {
            seqs.push(record.session_seq);
            let JournalEntry::HistoryMutated(m) = record.entry else {
                panic!()
            };
            messages.extend(m.messages);
            Ok(())
        })
        .unwrap();
    assert_eq!(seqs, [2, 3]);
    let end = snapshot.descriptor().clone();
    let view = store
        .publish_committed_view(
            previous,
            CommittedDisplay {
                start: base.snapshot,
                conversation: StorageConversation {
                    messages,
                    revision: end.revision,
                    model_context: vec![],
                },
                end,
                usage: baseline.usage,
                records,
            },
            crate::app_server::journal_transcript_append_committed,
        )
        .unwrap();
    assert_eq!(view.cursor.unwrap().base.unwrap().common_prefix, 75);
    assert_eq!(view.summary.message_count, 79);
    assert_eq!(backend.0.lock().unwrap().record_reads, reads + 1);
    let saved = store.fresh_read_model().unwrap();
    assert_eq!(
        serde_json::to_value(saved.transcript).unwrap(),
        serde_json::to_value(full(&mut snapshot, &[]).unwrap()).unwrap()
    );
}

fn full_view(
    source: &mut RemoteJournalSnapshot,
    requests: &[ModelRequestUsage],
    _: &[CanonicalMessage],
) -> anyhow::Result<PendingRows> {
    full(source, requests)
        .map(DisplayRows::Full)
        .map(PendingRows::Memory)
}

#[test]
fn remote_display_append_reuses_prefix_pages_and_matches_full_projection() {
    let (backend, store) = Backend::store();
    backend.append(75);
    let first = store.project_read_view(full_view, append).unwrap();
    let first_cursor = first.cursor.unwrap();
    let header = cache::header(&store).unwrap();
    let retained = format!("display-data-{}", header.conversation.pages[0].hash);
    backend.0.lock().unwrap().writes.clear();
    backend.append(1);
    let view = store
        .project_read_view(
            |_, _, _| panic!("an independent append must use its suffix"),
            append,
        )
        .unwrap();
    let cursor = view.cursor.unwrap();
    assert_eq!(view.transcript.len(), 50);
    assert_eq!(view.summary.message_count, 76);
    assert_eq!(cursor.base.as_ref().unwrap().common_prefix, 75);
    assert_eq!(cursor.base.unwrap().revision, first_cursor.revision);
    assert!(!backend.0.lock().unwrap().writes.contains(&retained));
    let current = store.fresh_read_model().unwrap();
    let expected = SessionReadModel::from_validated(
        &store,
        RemoteValidatedRead::open(store.clone()).unwrap(),
        full,
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(current).unwrap(),
        serde_json::to_value(expected).unwrap()
    );
}

#[test]
fn published_view_rejects_displaced_head_and_rechecks_source_after_page_read() {
    let (backend, store) = Backend::store();
    backend.append(51);
    store.project_read_view(full_view, append).unwrap();
    let old = RemoteCacheSource::read(&store).unwrap();
    backend.append(1);
    store.project_read_view(full_view, append).unwrap();
    let latest_header = cache::header(&store).unwrap();
    backend.0.lock().unwrap().cache_reads.clear();

    assert!(cache::load_published_view(&store, &old).is_none());
    assert_eq!(
        backend.0.lock().unwrap().cache_reads,
        ["display-view-v2-head"]
    );

    assert!(cache::load_published_view(&store, &latest_header.source).is_some());
    let last_page = latest_header.transcript.pages.last().unwrap();
    backend.0.lock().unwrap().append_on_cache_read =
        Some(format!("display-data-{}", last_page.hash));
    assert!(cache::load_published_view(&store, &latest_header.source).is_none());
    assert!(cache::load_startup_view(&store).is_none());
    assert_eq!(
        store.saved_display_page().unwrap().revision,
        latest_header.source.revision().unwrap()
    );
}

#[test]
fn resume_projects_the_current_source_and_keeps_the_old_named_revision_coherent() {
    let (backend, store) = Backend::store();
    backend.append(75);
    let old = store.project_read_view(full_view, append).unwrap();
    let revision = old.cursor.unwrap().revision;
    backend.append(1);
    assert!(store.fresh_read_model().is_none());
    assert!(store.saved_transcript_page(None, None).is_none());
    assert_eq!(store.saved_display_page().unwrap().total, 75);
    let prepared = super::super::prepared::PreparedSession::from_dir(
        backend.clone(),
        store.session_dir().to_owned(),
    )
    .unwrap();
    let (_, current, cached_source) = prepared.into_display_view(full).unwrap();
    assert!(cached_source.is_none());
    assert_eq!(current.summary.message_count, 76);
    assert_eq!(current.transcript.last().unwrap().text, "message-1-0");
    assert_eq!(store.saved_transcript(&revision).unwrap().len(), 75);
}

#[test]
fn missing_requested_page_rebuilds_and_failed_publication_keeps_verified_result() {
    let (backend, store) = Backend::store();
    backend.append(75);
    store.project_read_view(full_view, append).unwrap();
    let header = cache::header(&store).unwrap();
    backend.0.lock().unwrap().cache.remove(&format!(
        "display-data-{}",
        header.transcript.pages.last().unwrap().hash
    ));
    assert!(store.saved_display_page().is_none());
    let view = store.project_read_view(full_view, append).unwrap();
    assert_eq!(view.transcript.len(), 50);
    assert!(store.fresh_read_model().is_some());
    backend.append(1);
    backend.0.lock().unwrap().fail_head = true;
    let view = store.project_read_view(full_view, append).unwrap();
    assert_eq!(view.summary.message_count, 76);
    assert_eq!(view.transcript.len(), 76);
    assert!(view.cursor.is_none());
    assert!(store.fresh_read_model().is_none());
}

#[test]
fn cache_pages_have_a_byte_budget_and_tool_index_repairs_without_journal_scan() {
    use proteus_contracts::app_protocol::AppTranscriptTool;
    let (backend, store) = Backend::store();
    backend.append(4);
    let mut model = SessionReadModel::from_validated(
        &store,
        RemoteValidatedRead::open(store.clone()).unwrap(),
        full,
    )
    .unwrap();
    for row in &mut model.transcript {
        row.text = "x".repeat(2 * 1024 * 1024);
    }
    model.transcript.last_mut().unwrap().tool = Some(AppTranscriptTool {
        parent_call_id: None,
        terminal: None,
        call_id: "one-tool".into(),
        name: "edit".into(),
        args: serde_json::json!({"path":"a"}),
        effective_args: None,
        status: "completed".into(),
        result: Some("large result".repeat(100)),
        metadata: serde_json::Value::Null,
    });
    let source = RemoteCacheSource::read(&store).unwrap();
    store.save_read_model(&source, &model);
    let header = cache::header(&store).unwrap();
    assert!(
        header.transcript.pages.len() >= 2,
        "byte limits must split a small number of large rows"
    );
    let tail = store.saved_transcript_page(None, None).unwrap();
    assert_eq!((tail.start, tail.messages.len(), tail.total), (3, 1, 4));
    let view = store.cached_startup_view().unwrap().1;
    assert_eq!(view.archived_rows, tail.messages.len());
    assert_eq!(view.cursor.unwrap().before + view.archived_rows, tail.total);
    let archive = store
        .saved_transcript_page(Some(tail.start), Some(&tail.revision))
        .unwrap();
    assert_eq!(archive.start + archive.messages.len(), tail.start);
    assert_eq!(archive.start, 0);
    let bounded = crate::core::session_read_cache::TranscriptWindow::new(Some(tail.start), 50)
        .unwrap()
        .bounded();
    let adjacent = store
        .read_saved_transcript_page(bounded, Some(&tail.revision))
        .unwrap()
        .unwrap();
    assert_eq!((adjacent.start, adjacent.messages.len()), (2, 1));
    let tool = header.tools.get("edit").unwrap();
    backend
        .0
        .lock()
        .unwrap()
        .cache
        .remove(&format!("display-data-{tool}"));
    let reads = backend.0.lock().unwrap().record_reads;
    let state = store.saved_tool_state("edit").unwrap().tool.unwrap();
    assert_eq!(state.call_id, "one-tool");
    assert_eq!(state.args["path"], "a");
    assert_eq!(
        backend.0.lock().unwrap().record_reads,
        reads,
        "compact index repair uses verified cached rows only"
    );
}

#[test]
fn cache_fingerprints_ignore_independent_worker_object_order() {
    let first: serde_json::Value = serde_json::from_str(r#"{"b":2,"a":{"z":0,"x":1}}"#).unwrap();
    let second: serde_json::Value = serde_json::from_str(r#"{"a":{"x":1,"z":0},"b":2}"#).unwrap();
    assert_eq!(
        proteus_contracts::contracts::storage_value_etag(&first).unwrap(),
        proteus_contracts::contracts::storage_value_etag(&second).unwrap()
    );
    let (backend, store) = Backend::store();
    backend.append(51);
    store.project_read_view(full_view, append).unwrap();
    for value in backend.0.lock().unwrap().cache.values_mut() {
        value.sort_all_objects();
    }
    assert_eq!(store.saved_transcript_page(None, None).unwrap().total, 51);
    assert!(store.fresh_read_model().is_some());
}

#[test]
fn full_cache_reads_keep_physical_order_and_pinned_history() {
    use crate::model_standard::CanonicalMessage;
    use proteus_contracts::contracts::ModelContextObservation;

    let (backend, store) = Backend::store();
    backend.append(953);
    let (model, _) = store.project_read_model(full).unwrap();
    let header = cache::header(&store).unwrap();
    let revision = header.source.revision().unwrap();
    let records = backend.0.lock().unwrap().record_reads;
    let rows = serde_json::to_value(&model.transcript).unwrap();

    // Establish the reference traversal from the general section readers.
    backend.0.lock().unwrap().cache_reads.clear();
    cache::read_section::<CanonicalMessage>(
        &store,
        &header.conversation,
        0,
        header.conversation.rows,
    )
    .unwrap();
    cache::read_section::<ModelContextObservation>(&store, &header.context, 0, header.context.rows)
        .unwrap();
    let mut current_reads = vec!["display-view-v2-head".to_owned()];
    current_reads.append(&mut backend.0.lock().unwrap().cache_reads);
    cache::read_section::<AppTranscriptMessage>(
        &store,
        &header.transcript,
        0,
        header.transcript.rows,
    )
    .unwrap();
    let body_reads = std::mem::take(&mut backend.0.lock().unwrap().cache_reads);
    current_reads.extend(body_reads.iter().cloned());

    let current = store.fresh_read_model().unwrap();
    assert_eq!(current.conversation, model.conversation);
    assert_eq!(serde_json::to_value(current.transcript).unwrap(), rows);
    assert_eq!(
        std::mem::take(&mut backend.0.lock().unwrap().cache_reads),
        current_reads,
    );
    assert_eq!(
        serde_json::to_value(store.fresh_read_transcript().unwrap()).unwrap(),
        rows,
    );
    assert_eq!(
        std::mem::take(&mut backend.0.lock().unwrap().cache_reads),
        current_reads,
    );

    // Even when the latest revision changes during the read, the stored
    // named revision stays available and cannot become the current result.
    backend.0.lock().unwrap().append_on_cache_read = body_reads.last().cloned();
    assert!(store.fresh_read_transcript().is_none());
    assert_eq!(
        std::mem::take(&mut backend.0.lock().unwrap().cache_reads),
        current_reads,
    );
    assert_eq!(
        serde_json::to_value(store.saved_transcript(&revision).unwrap()).unwrap(),
        rows,
    );
    let mut expected = vec![format!("display-revision-{revision}")];
    expected.extend(body_reads);
    let state = backend.0.lock().unwrap();
    assert_eq!(state.cache_reads, expected);
    assert_eq!(state.record_reads, records);
}

#[test]
fn conversation_projection_validates_every_transcript_page_without_reading_history() {
    let (backend, store) = Backend::store();
    backend.append(75);
    let (model, _) = store.project_read_model(full).unwrap();
    let reads = backend.0.lock().unwrap().record_reads;
    assert_eq!(store.fresh_read_conversation().unwrap(), model.conversation);
    assert_eq!(backend.0.lock().unwrap().record_reads, reads);

    let header = cache::header(&store).unwrap();
    let last = format!(
        "display-data-{}",
        header.transcript.pages.last().unwrap().hash
    );
    backend.0.lock().unwrap().append_on_cache_read = Some(last.clone());
    assert!(store.fresh_read_conversation().is_none());
    assert_eq!(backend.0.lock().unwrap().record_reads, reads);

    store.project_read_model(full).unwrap();
    let header = cache::header(&store).unwrap();
    let last = format!(
        "display-data-{}",
        header.transcript.pages.last().unwrap().hash
    );
    backend.0.lock().unwrap().cache.remove(&last);
    assert!(store.fresh_read_conversation().is_none());
}

#[test]
fn full_cache_reads_reject_bad_unused_manifest_and_bad_typed_body() {
    use serde_json::json;

    const HEAD: &str = "display-view-v2-head";
    let (backend, store) = Backend::store();
    backend.append(4);
    store.project_read_model(full).unwrap();
    let revision = cache::header(&store).unwrap().source.revision().unwrap();
    let named = format!("display-revision-{revision}");
    let head = backend.0.lock().unwrap().cache[HEAD].clone();

    // A corrupt context manifest is rejected even for a named transcript,
    // where the context body would not otherwise be accessed.
    let mut bad_header = head.clone();
    bad_header["context"]["rows"] = json!(1);
    {
        let mut state = backend.0.lock().unwrap();
        state.cache.insert(HEAD.to_owned(), bad_header.clone());
        state.cache.insert(named.clone(), bad_header);
        state.cache_reads.clear();
    }
    assert!(store.fresh_read_model().is_none());
    assert!(store.fresh_read_transcript().is_none());
    assert!(store.saved_transcript(&revision).is_none());
    assert_eq!(
        std::mem::take(&mut backend.0.lock().unwrap().cache_reads),
        [HEAD.to_owned(), HEAD.to_owned(), named],
    );

    // A valid manifest and matching content hash cannot bypass typed decoding.
    let bad_body = json!([0, 1, 2, 3]);
    let hash = proteus_contracts::contracts::storage_value_etag(&bad_body).unwrap();
    let key = format!("display-data-{hash}");
    let mut checked_shape = head;
    checked_shape["conversation"]["pages"][0]["hash"] = json!(hash);
    checked_shape["conversation"]["pages"][0]["bytes"] =
        json!(serde_json::to_vec(&bad_body).unwrap().len());
    {
        let mut state = backend.0.lock().unwrap();
        state.cache.insert(HEAD.to_owned(), checked_shape);
        state.cache.insert(key.clone(), bad_body);
    }
    assert!(store.fresh_read_transcript().is_none());
    assert_eq!(
        backend.0.lock().unwrap().cache_reads,
        [HEAD.to_owned(), key]
    );
}

mod latest_page;
mod packs;

#[test]
fn full_reprojection_compares_changed_archived_leaf_and_preserves_pinned_history() {
    let (backend, store) = Backend::store();
    backend.append(953);
    let (original, _) = store.project_read_model(full).unwrap();
    let old_header = cache::header(&store).unwrap();
    let old_revision = old_header.source.revision().unwrap();
    let changed = 401usize;
    backend.append(1);
    let mut current = SessionReadModel::from_validated(
        &store,
        RemoteValidatedRead::open(store.clone()).unwrap(),
        full,
    )
    .unwrap();
    current.transcript[changed].text = "replacement".to_string();
    let source = RemoteCacheSource::read(&store).unwrap();
    store.save_read_model(&source, &current);
    let current_page = store.saved_transcript_page(Some(425), None).unwrap();
    let base = current_page.base.unwrap();
    assert_eq!(base.revision, old_revision);
    assert_eq!(base.common_prefix, changed);
    assert_eq!(
        current_page.messages[changed - current_page.start].text,
        "replacement"
    );
    let pinned = store
        .saved_transcript_page(Some(425), Some(&old_revision))
        .unwrap();
    assert_eq!(
        pinned.messages[changed - pinned.start].text,
        original.transcript[changed].text
    );
    // Evicting only the old pack must never resolve this revision against the
    // newer pack, even though both manifests refer to leaf index 8.
    let old = serde_json::to_value(old_header.transcript).unwrap();
    let digest = old["packs"][1]["hash"].as_str().unwrap();
    backend
        .0
        .lock()
        .unwrap()
        .cache
        .remove(&format!("display-data-{digest}"));
    assert!(
        store
            .saved_transcript_page(Some(425), Some(&old_revision))
            .is_none()
    );
    assert!(store.saved_transcript_page(Some(425), None).is_some());
}

mod startup_save;

#[test]
fn transcript_collection_keeps_order_across_whole_and_partial_pages() {
    let (backend, store) = Backend::store();
    backend.append(173);
    let (model, _) = store.project_read_model(full).unwrap();
    let header = cache::header(&store).unwrap();
    let revision = header.source.revision().unwrap();

    for (start, end) in [(0, 0), (12, 25), (50, 100), (12, 173), (0, 173)] {
        let rows: Vec<AppTranscriptMessage> =
            cache::read_section(&store, &header.transcript, start, end).unwrap();
        assert_eq!(
            serde_json::to_vec(&rows).unwrap(),
            serde_json::to_vec(&model.transcript[start..end]).unwrap(),
        );
    }
    let named = store.saved_transcript(&revision).unwrap();
    assert_eq!(
        serde_json::to_vec(&named).unwrap(),
        serde_json::to_vec(&model.transcript).unwrap(),
    );
}

#[test]
fn named_summary_does_not_stop_validation_after_it_finds_a_preview() {
    let (backend, store) = Backend::store();
    backend.append(121);
    let (model, _) = store.project_read_model(full).unwrap();
    let header = cache::header(&store).unwrap();
    let revision = header.source.revision().unwrap();
    let (count, preview) = store.saved_transcript_summary(&revision).unwrap();
    assert_eq!(count, model.transcript.len());
    assert_eq!(
        preview.finish(),
        proteus_session_semantics::session_preview::from_text_rows(
            &model.transcript,
            |row| row.role == "user",
            |row| &row.text,
        )
    );
    let last = header.transcript.pages.last().unwrap();
    let key = format!("display-data-{}", last.hash);
    assert!(backend.0.lock().unwrap().cache.remove(&key).is_some());
    assert!(store.saved_transcript(&revision).is_none());
    assert!(store.saved_transcript_summary(&revision).is_none());
}

#[test]
fn named_read_reuses_only_a_revision_verified_against_the_header() {
    let (backend, store) = Backend::store();
    backend.append(73);
    store.project_read_model(full).unwrap();
    let head = store.saved_transcript_page(None, None).unwrap();
    let revision = head.revision.clone();
    let named = store.saved_transcript_page(None, Some(&revision)).unwrap();
    assert_eq!(
        serde_json::to_vec(&named).unwrap(),
        serde_json::to_vec(&head).unwrap(),
    );
    assert_eq!(
        store.saved_transcript_turns(&revision).unwrap().revision,
        revision
    );

    // A valid header stored under a different name still cannot serve that name.
    let alias = "0".repeat(64);
    assert_ne!(alias, revision);
    let mut state = backend.0.lock().unwrap();
    let header = state.cache[&format!("display-revision-{revision}")].clone();
    state
        .cache
        .insert(format!("display-revision-{alias}"), header);
    state.cache_reads.clear();
    drop(state);

    assert!(store.saved_transcript_page(None, Some(&alias)).is_none());
    assert!(store.saved_transcript_turns(&alias).is_none());
    assert_eq!(
        backend.0.lock().unwrap().cache_reads,
        vec![format!("display-revision-{alias}"); 2],
    );
}

#[test]
fn evicted_named_header_uses_only_an_identical_head_without_replay() {
    let (backend, store) = Backend::store();
    backend.append(121);
    store.project_read_model(full).unwrap();
    let revision = cache::header(&store).unwrap().source.revision().unwrap();
    let page = store
        .saved_transcript_page(Some(50), Some(&revision))
        .unwrap();
    let reads = {
        let mut state = backend.0.lock().unwrap();
        state
            .cache
            .remove(&format!("display-revision-{revision}"))
            .unwrap();
        state.record_reads
    };
    let recovered = store
        .saved_transcript_page(Some(50), Some(&revision))
        .unwrap();
    assert_eq!(
        serde_json::to_value(recovered).unwrap(),
        serde_json::to_value(page).unwrap()
    );
    assert_eq!(backend.0.lock().unwrap().record_reads, reads);
    backend.append(1);
    store.project_read_model(full).unwrap();
    assert!(
        store
            .saved_transcript_page(Some(50), Some(&revision))
            .is_none()
    );
}

#[test]
fn named_turns_cover_unloaded_pages_and_reuse_the_compact_index() {
    let (backend, store) = Backend::store();
    let positions = [0, 11, 25, 37, 52, 69, 72, 91, 110];
    let render = |source: &mut RemoteJournalSnapshot, requests: &[ModelRequestUsage]| {
        let mut rows = full(source, requests)?;
        for (ix, row) in rows.iter_mut().enumerate() {
            row.role = if positions.contains(&ix) || ix == 121 {
                "user"
            } else {
                "assistant"
            }
            .into();
        }
        Ok(rows)
    };
    backend.append(121);
    store.project_read_model(render).unwrap();
    let first = store.saved_transcript_page(None, None).unwrap();
    assert_eq!(
        first
            .messages
            .iter()
            .filter(|row| row.role == "user")
            .count(),
        3
    );
    let reads = backend.0.lock().unwrap().record_reads;
    let turns = store.saved_transcript_turns(&first.revision).unwrap();
    assert_eq!(turns.total, 121);
    assert_eq!(turns.user_rows, positions);
    assert_eq!(backend.0.lock().unwrap().record_reads, reads);
    backend.0.lock().unwrap().cache_reads.clear();
    assert_eq!(
        store.saved_transcript_turns(&first.revision),
        Some(turns.clone())
    );
    assert_eq!(
        backend.0.lock().unwrap().cache_reads,
        [
            format!("display-revision-{}", first.revision),
            format!("display-turns-v1-{}", first.revision),
        ]
    );

    backend.append(1);
    store.project_read_model(render).unwrap();
    let current = store.saved_transcript_page(None, None).unwrap();
    backend.0.lock().unwrap().cache_reads.clear();
    let index = store.saved_transcript_turns(&current.revision).unwrap();
    // Reuse two sealed pages. Recompute the old partial page, including
    // position 110, without duplicating any positions.
    let page_reads = || {
        backend
            .0
            .lock()
            .unwrap()
            .cache_reads
            .iter()
            .filter(|key| key.starts_with("display-data-"))
            .count()
    };
    assert_eq!(page_reads(), 1);
    assert_eq!(index.total, 122);
    assert_eq!(index.user_rows, [positions.as_slice(), &[121]].concat());
    assert_eq!(store.saved_transcript_turns(&first.revision), Some(turns));
    assert!(store.saved_transcript_turns(&"a".repeat(64)).is_none());

    // An invalid parent index cannot supply even a single position. The
    // current revision remains independently readable.
    {
        let mut state = backend.0.lock().unwrap();
        state
            .cache
            .remove(&format!("display-turns-v1-{}", current.revision));
        let previous = format!("display-turns-v1-{}", first.revision);
        state.cache.get_mut(&previous).unwrap()["user_rows"] = serde_json::json!([1, 1]);
        state.cache_reads.clear();
    }
    assert_eq!(store.saved_transcript_turns(&current.revision), Some(index));
    assert_eq!(page_reads(), 3);
}

#[test]
fn confirmed_http_reopen_and_latest_page_do_not_open_history_snapshots() {
    use super::super::prepared::PreparedSession;
    let (backend, store) = Backend::store();
    backend.append(65);
    store.project_read_model(full).unwrap();
    backend.0.lock().unwrap().display_tail = true;
    let handles = backend.0.lock().unwrap().handles;
    let prepared =
        PreparedSession::from_dir_for_http(backend.clone(), store.session_dir().to_owned())
            .unwrap();
    let (_, view, restore) = prepared.into_display_view(full).unwrap();
    assert!(restore.is_none());
    assert_eq!(view.transcript.len(), 50);
    assert!(cache::latest_transcript_page(&store, None.into(), false).is_some());
    assert!(cache::fresh_header(&store).is_some());
    assert_eq!(backend.0.lock().unwrap().handles, handles);
    backend.append(1);
    assert!(cache::latest_transcript_page(&store, None.into(), false).is_none());
}

#[cfg(unix)]
#[test]
fn startup_receipt_reuses_only_persisted_named_tail_at_that_exact_source() {
    let (backend, store) = Backend::store();
    backend.append(51);
    let before = store.project_read_view(full_view, append).unwrap();
    let old_revision = before.cursor.unwrap().revision;
    backend.append(1);

    let read = RemoteValidatedRead::open_for_display(store.clone()).unwrap();
    let (startup, receipt) = store
        .project_startup_view_with_receipt(
            read,
            true,
            true,
            None.into(),
            |snapshot, usage, _, _| {
                full(snapshot, usage)
                    .map(DisplayRows::Full)
                    .map(PendingRows::Memory)
            },
        )
        .unwrap();
    let receipt = receipt.expect("small startup persisted synchronously");
    let key = receipt.revision().unwrap();
    let named_key = format!("display-revision-{key}");
    let head_key = "display-view-v2-head";
    let expect_cursor = startup.cursor.unwrap();
    assert_eq!(expect_cursor.base.as_ref().unwrap().revision, old_revision);
    let expected_rows = serde_json::to_value(startup.transcript).unwrap();

    backend.0.lock().unwrap().cache_reads.clear();
    let reused = store.current_startup_receipt_view(&receipt).unwrap();
    assert_eq!(reused.cursor.unwrap(), expect_cursor);
    assert_eq!(
        serde_json::to_value(reused.transcript).unwrap(),
        expected_rows
    );
    let (head, named, last_leaf_key) = {
        let mut state = backend.0.lock().unwrap();
        let reads = std::mem::take(&mut state.cache_reads);
        assert_eq!(&reads[..2], [head_key, named_key.as_str()]);
        let leaf = reads
            .iter()
            .rfind(|key| key.starts_with("display-data-"))
            .unwrap();
        (
            state.cache[head_key].clone(),
            state.cache[&named_key].clone(),
            leaf.clone(),
        )
    };

    backend.0.lock().unwrap().cache.remove(head_key);
    assert!(store.current_startup_receipt_view(&receipt).is_none());
    backend
        .0
        .lock()
        .unwrap()
        .cache
        .insert(head_key.into(), head.clone());
    backend.0.lock().unwrap().cache.remove(&named_key);
    assert!(store.current_startup_receipt_view(&receipt).is_none());
    let mut different = named.clone();
    different["base"]["common_prefix"] = serde_json::json!(1);
    backend
        .0
        .lock()
        .unwrap()
        .cache
        .insert(named_key.clone(), different);
    assert!(store.current_startup_receipt_view(&receipt).is_none());
    backend
        .0
        .lock()
        .unwrap()
        .cache
        .insert(named_key.clone(), named);

    let leaf = backend
        .0
        .lock()
        .unwrap()
        .cache
        .insert(last_leaf_key.clone(), serde_json::json!(null));
    assert!(store.current_startup_receipt_view(&receipt).is_none());
    backend
        .0
        .lock()
        .unwrap()
        .cache
        .insert(last_leaf_key.clone(), leaf.unwrap());

    backend.0.lock().unwrap().append_on_cache_read = Some(last_leaf_key);
    assert!(store.current_startup_receipt_view(&receipt).is_none());
    assert!(store.saved_transcript_page(None, Some(&key)).is_some());
    assert!(
        store
            .saved_transcript_page(None, Some(&old_revision))
            .is_some()
    );
    assert_eq!(backend.0.lock().unwrap().cache[head_key], head);
}

#[cfg(unix)]
#[test]
fn startup_receipt_is_absent_if_publishing_head_failed() {
    let (backend, store) = Backend::store();
    backend.append(2);
    backend.0.lock().unwrap().fail_head = true;
    let read = RemoteValidatedRead::open_for_display(store.clone()).unwrap();
    let (_, receipt) = store
        .project_startup_view_with_receipt(
            read,
            true,
            true,
            None.into(),
            |snapshot, usage, _, _| {
                full(snapshot, usage)
                    .map(DisplayRows::Full)
                    .map(PendingRows::Memory)
            },
        )
        .unwrap();
    assert!(receipt.is_none());
}

#[test]
#[ignore = "large in-memory navigation index benchmark"]
fn compare_navigation_index_recovery() {
    for count in [5_000, 50_000] {
        let (backend, store) = Backend::store();
        backend.append(count);
        store.project_read_model(full).unwrap();
        let first = store.saved_transcript_page(None, None).unwrap();
        store.saved_transcript_turns(&first.revision).unwrap();
        backend.append(1);
        store.project_read_model(full).unwrap();
        let next = store.saved_transcript_page(None, None).unwrap();
        for reuse in [true, false] {
            {
                let mut state = backend.0.lock().unwrap();
                state
                    .cache
                    .remove(&format!("display-turns-v1-{}", next.revision));
                if !reuse {
                    let header = format!("display-revision-{}", next.revision);
                    state.cache.get_mut(&header).unwrap()["base"] = serde_json::Value::Null;
                }
                state.cache_reads.clear();
            }
            let now = std::time::Instant::now();
            let result = store.saved_transcript_turns(&next.revision).unwrap();
            let elapsed = now.elapsed();
            assert_eq!(result.user_rows, (0..count + 1).collect::<Vec<_>>());
            let state = backend.0.lock().unwrap();
            let data_reads = state
                .cache_reads
                .iter()
                .filter(|key| key.starts_with("display-data-"))
                .count();
            eprintln!(
                "count={count} reuse={reuse} elapsed={elapsed:?} data_reads={data_reads} total_reads={}",
                state.cache_reads.len()
            );
        }
    }
}

#[test]
fn conditional_usage_skips_ledger_and_display_cache_on_an_unchanged_source() {
    let query = UsageSummaryQuery {
        window: 2,
        split: 100,
        models: vec![],
    };
    let (backend, store) = Backend::store();
    backend.append(5);
    store.project_read_model(full).unwrap();
    let (source, stamp) = store.project_usage_if_changed(None, None, &query).unwrap();
    assert!(stamp.is_some());
    let stamp = source.revision().unwrap();
    let (reads, handles) = {
        let mut state = backend.0.lock().unwrap();
        state.cache_reads.clear();
        state.display_tail = true;
        (state.record_reads, state.handles)
    };
    // This fixture does not implement ReadUsage. Nor may an unchanged
    // poll load the full ledger embedded in a display header.
    for previous in [Some(stamp.as_str()), None] {
        let (current, result) = store
            .project_usage_if_changed(previous, Some(&source), &query)
            .unwrap();
        assert_eq!(current, source);
        assert!(result.is_none());
    }
    {
        let mut state = backend.0.lock().unwrap();
        assert_eq!(state.handles, handles);
        state.display_tail = false;
    }
    // Without confirmation the conditional token alone cannot prove freshness.
    let (_, result) = store
        .project_usage_if_changed(Some(&stamp), None, &query)
        .unwrap();
    assert!(result.is_none());
    let state = backend.0.lock().unwrap();
    assert_eq!(state.handles, handles + 1);
    assert_eq!(state.record_reads, reads);
    assert!(state.cache_reads.is_empty());
}

#[test]
fn usage_summary_rejects_an_unconfirmed_source_even_at_the_same_revision() {
    let query = UsageSummaryQuery {
        window: 2,
        split: 100,
        models: vec![],
    };
    let (backend, store) = Backend::store();
    backend.append(5);
    store.project_read_model(full).unwrap();
    backend.0.lock().unwrap().display_tail = true;
    let handles = backend.0.lock().unwrap().handles;
    let (source, _) = store.project_usage_if_changed(None, None, &query).unwrap();
    assert_eq!(backend.0.lock().unwrap().handles, handles);
    let mut stale = source.clone();
    stale.snapshot.content_sha256 = "f".repeat(64);
    let (current, stamp) = store
        .project_usage_if_changed(stale.revision().as_deref(), Some(&stale), &query)
        .unwrap();
    assert_eq!(current, source);
    assert!(stamp.is_some());
    let stamp = current.revision();
    assert_eq!(stamp, source.revision());
    assert_eq!(backend.0.lock().unwrap().handles, handles);

    // An external append bypasses Core's writer. Neither a stale HEAD nor a
    // failed strict read may return the old projection as a success.
    backend.append(1);
    assert!(
        store
            .project_usage_if_changed(stamp.as_deref(), Some(&source), &query)
            .is_err()
    );
    assert_eq!(backend.0.lock().unwrap().handles, handles + 1);
}

#[test]
fn deferred_tools_publish_the_same_history_and_keep_results_on_cache_failure() {
    use crate::{
        core::{JournalEntry, session_read_cache::TranscriptWindow},
        domain::{ToolCall, ToolResult},
        model_standard::{ContentPart, MessageRole},
    };
    use serde_json::json;
    let (backend, store) = Backend::store();
    for n in 0..10 {
        backend.append(0);
        let mut state = backend.0.lock().unwrap();
        let JournalEntry::HistoryMutated(change) = &mut state.records.last_mut().unwrap().entry
        else {
            unreachable!()
        };
        let id = format!("old-{n}");
        change.messages.push(CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::ToolCall {
                call: ToolCall::new(id.clone(), "test", json!({"input": n})),
            }],
        ));
        let mut text = "x".repeat(1_510_000);
        if n < 2 {
            text.replace_range(..131072, &"\0".repeat(131072));
        }
        let mut msg = CanonicalMessage::new(
            MessageRole::Tool,
            vec![ContentPart::ToolResult {
                result: ToolResult::ok(id.clone(), text).with_metadata(json!({"n":n})),
            }],
        );
        msg.tool_call_id = Some(id);
        change.messages.push(msg);
    }
    backend.append(55);
    let render = |snapshot: &mut RemoteJournalSnapshot,
                  requests: &[ModelRequestUsage],
                  history: &[CanonicalMessage]| {
        let result = crate::app_server::journal_transcript_for_view(snapshot, requests, history)?;
        let PendingRows::Staged(stage) = &result else {
            panic!("expected staged large tools")
        };
        // JSON escaping makes the first two results exceed the 4 MiB live
        // window despite their raw content fitting together.
        let page = stage
            .page(TranscriptWindow::new(Some(2), 2).unwrap().bounded(), "test")
            .unwrap();
        assert_eq!(page.start, 1);
        assert_eq!(
            page.messages[0]
                .tool
                .as_ref()
                .unwrap()
                .result
                .as_deref()
                .unwrap()
                .len(),
            1_510_000
        );
        Ok(result)
    };
    let expected = SessionReadModel::from_validated(
        &store,
        RemoteValidatedRead::open(store.clone()).unwrap(),
        crate::app_server::journal_transcript_from_source,
    )
    .unwrap();
    let view = store.project_read_view(render, append).unwrap();
    assert_eq!(view.cursor.unwrap().before, expected.transcript.len() - 50);
    let actual = store.fresh_read_transcript().unwrap();
    let same_rows = |actual: &[AppTranscriptMessage]| {
        assert_eq!(actual.len(), expected.transcript.len());
        for (a, b) in actual.iter().zip(&expected.transcript) {
            assert!(serde_json::to_vec(a).unwrap() == serde_json::to_vec(b).unwrap());
        }
    };
    same_rows(&actual);
    {
        let mut state = backend.0.lock().unwrap();
        state.cache.clear();
        state.fail_head = true;
    }
    let view = store.project_read_view(render, append).unwrap();
    assert!(view.cursor.is_none());
    same_rows(&view.transcript);
}
