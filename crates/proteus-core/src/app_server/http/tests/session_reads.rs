use super::*;

#[tokio::test]
async fn live_usage_endpoints_reuse_the_published_report_when_journal_advances() {
    use crate::{
        contracts::{ExecutionAttribution, ModelCallOrigin, OperationOwner},
        core::JournalEntry,
        domain::{ModelRef, new_exchange_id, new_execution_id},
        model_standard::{CanonicalModelRequest, CanonicalModelResponse, FinishReason, TokenUsage},
    };
    use proteus_contracts::storage::journal::{
        ModelRequestRecorded, ModelResponseOutcome, ModelResponseRecorded,
    };

    let (state, server, _root) = test_state().await;
    let store = server.runtime.session_store().unwrap();
    let attribution = ExecutionAttribution::detached(new_execution_id());
    let exchange_id = new_exchange_id();
    let request = CanonicalModelRequest::new(ModelRef::new("fixture", "metered"), vec![]);
    let response = CanonicalModelResponse::from_messages(vec![], vec![], FinishReason::Stop)
        .with_usage(TokenUsage::new(41, 7));
    store
        .append_execution_journal_entry(
            attribution,
            JournalEntry::ModelRequestRecorded(ModelRequestRecorded {
                owner: OperationOwner::Workflow,
                exchange_id,
                origin: ModelCallOrigin::Direct,
                request,
            }),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(2)).await;
    store
        .append_execution_journal_entry(
            attribution,
            JournalEntry::ModelResponseRecorded(ModelResponseRecorded {
                exchange_id,
                outcome: ModelResponseOutcome::Response { response },
            }),
        )
        .await
        .unwrap();

    let report = store.usage_snapshot().await.unwrap();
    assert_eq!(report.requests.len(), 1);
    assert_eq!(report.requests[0].usage.as_ref().unwrap().output_tokens, 7);
    let projected = store.clone();
    tokio::task::spawn_blocking(move || {
        crate::app_server::read_model::project_completed_transcript(&projected)
    })
    .await
    .unwrap()
    .unwrap();
    store
        .append_history(
            crate::domain::new_thread_id(),
            None,
            &[crate::model_standard::CanonicalMessage::text(
                crate::model_standard::MessageRole::User,
                "next message after the display checkpoint",
            )],
        )
        .await
        .unwrap();

    for endpoint in ["/usage", "/usage/latest"] {
        let uri = format!("{}&source=cache", session_uri(endpoint, &server));
        let response = route_request(state.clone(), authed_get_request(&uri))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(&response_bytes(response).await).unwrap();
        let row = &body["requests"][0];
        assert_eq!(row["usage"]["output_tokens"], 7);
        if endpoint == "/usage" {
            assert_eq!(row["usage"]["input_tokens"], 41);
        } else {
            assert!(
                row["finished_at_ms"].as_i64().unwrap() > row["started_at_ms"].as_i64().unwrap()
            );
        }
    }
    server.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn streamed_resume_admits_a_cold_session_and_recovers_history() {
    assert_streamed_resume_history(ResumeCache::Missing).await;
}

#[cfg(unix)]
#[tokio::test]
async fn streamed_resume_recovers_history_without_publishing_a_stale_page() {
    assert_streamed_resume_history(ResumeCache::Stale).await;
}

#[cfg(unix)]
#[tokio::test]
async fn streamed_resume_sends_a_checked_page_before_acknowledgement() {
    assert_streamed_resume_history(ResumeCache::Fresh).await;
}

#[cfg(unix)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum ResumeCache {
    Missing,
    Stale,
    Fresh,
}

#[cfg(unix)]
async fn assert_streamed_resume_history(cache: ResumeCache) {
    use proteus_contracts::app_protocol::http::ResumeUpdate;

    use crate::contracts::{SessionStorage, SessionStorageRequest, SessionStorageResponse};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingStorage {
        inner: crate::core::StorageService,
        opens: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl SessionStorage for CountingStorage {
        fn supports_model_request_summary(&self) -> bool {
            self.inner.supports_model_request_summary()
        }

        fn supports_checkpoint_suffix(&self) -> bool {
            self.inner.supports_checkpoint_suffix()
        }

        fn supports_display_projection(&self) -> bool {
            self.inner.supports_display_projection()
        }

        fn supports_display_tail(&self) -> bool {
            self.inner.supports_display_tail()
        }

        fn supports_workspace_health(&self) -> bool {
            self.inner.supports_workspace_health()
        }

        fn supports_attachment_retention(&self) -> bool {
            self.inner.supports_attachment_retention()
        }

        fn supports_delete_closed(&self) -> bool {
            self.inner.supports_delete_closed()
        }

        async fn execute(
            &self,
            request: SessionStorageRequest,
        ) -> anyhow::Result<SessionStorageResponse> {
            if matches!(request, SessionStorageRequest::Open { .. }) {
                self.opens.fetch_add(1, Ordering::SeqCst);
            }
            self.inner.execute(request).await
        }

        async fn execute_borrowed(
            &self,
            request: &SessionStorageRequest,
        ) -> anyhow::Result<SessionStorageResponse> {
            if matches!(request, SessionStorageRequest::Open { .. }) {
                self.opens.fetch_add(1, Ordering::SeqCst);
            }
            self.inner.execute_borrowed(request).await
        }

        fn execute_blocking(
            &self,
            request: SessionStorageRequest,
        ) -> anyhow::Result<SessionStorageResponse> {
            if matches!(request, SessionStorageRequest::Open { .. }) {
                self.opens.fetch_add(1, Ordering::SeqCst);
            }
            self.inner.execute_blocking(request)
        }
    }

    let (mut state, server, root) = test_state().await;
    let storage = server.storage.clone().unwrap();
    let supports_display_tail = storage.supports_display_tail();
    let store = crate::core::SessionStore::new(
        storage,
        root.path(),
        root.path(),
        crate::domain::new_session_id(),
    )
    .unwrap();
    let prime_cache = || async {
        let response = route_request(
            state.clone(),
            authed_get_request(&format!(
                "/history/page?session_dir={}",
                store.session_dir().display()
            )),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(store.saved_display_page().unwrap().total, 1);
    };
    if cache == ResumeCache::Stale {
        store
            .append_history(
                crate::domain::new_thread_id(),
                None,
                &[crate::model_standard::CanonicalMessage::text(
                    crate::model_standard::MessageRole::User,
                    "old cached history",
                )],
            )
            .await
            .unwrap();
        prime_cache().await;
    }
    store
        .append_history(
            crate::domain::new_thread_id(),
            None,
            &[crate::model_standard::CanonicalMessage::text(
                crate::model_standard::MessageRole::User,
                "cold streamed history",
            )],
        )
        .await
        .unwrap();
    if cache == ResumeCache::Fresh {
        prime_cache().await;
    }
    assert_eq!(
        store.saved_display_page().is_some(),
        cache != ResumeCache::Missing
    );
    let dir = store.session_dir().to_owned();
    let journal = store.journal_path().to_owned();
    let session_id = store.session_id();
    let before = std::fs::read(&journal).unwrap();
    drop(store);
    let opens = Arc::new(AtomicUsize::new(0));
    state.storage = Some(Arc::new(CountingStorage {
        inner: state.storage_service().unwrap(),
        opens: opens.clone(),
    }));
    let request = Request::post("/resume/stream")
        .header(AUTHORIZATION, "Bearer session-secret")
        .body(Full::new(Bytes::from(
            serde_json::to_vec(&json!({
                "id": "streamed-open", "session_dir": dir
            }))
            .unwrap(),
        )))
        .unwrap();
    let mut body = route_request(state.clone(), request)
        .await
        .unwrap()
        .into_body();
    let first = body.frame().await.unwrap().unwrap().into_data().unwrap();
    let first: ResumeUpdate = serde_json::from_slice(&first).unwrap();
    let total = 1 + usize::from(cache == ResumeCache::Stale);
    let expects_page = cache == ResumeCache::Fresh || !supports_display_tail;
    assert_eq!(matches!(first, ResumeUpdate::History { .. }), expects_page);
    let (page, finished) = match first {
        ResumeUpdate::History { session_dir, page } => {
            assert_eq!(session_dir, dir);
            assert_eq!((page.start, page.total), (0, total));
            let done = body.frame().await.unwrap().unwrap().into_data().unwrap();
            (Some(page), serde_json::from_slice(&done).unwrap())
        }
        finished => (None, finished),
    };
    assert!(matches!(finished,
        ResumeUpdate::Finished {
            response: StdioOutput::Response { ok: true, id: Some(id), .. }
        } if id == "streamed-open"));
    assert!(body.frame().await.is_none());
    assert_eq!(
        opens.load(Ordering::SeqCst),
        1,
        "cold canonical resume must reuse the gated Open"
    );
    let live = state.server_for_session_dir(&dir).await.unwrap();
    assert_eq!(live.session_id(), session_id);
    let rows = live.transcript().await.unwrap();
    assert_eq!(rows.len(), total);
    assert_eq!(rows.last().unwrap().text, "cold streamed history");
    if cache == ResumeCache::Stale {
        assert_eq!(rows[0].text, "old cached history");
    }
    if let Some(page) = page {
        assert_eq!(
            serde_json::to_vec(&rows).unwrap(),
            serde_json::to_vec(&page.messages).unwrap(),
        );
    }
    assert_eq!(std::fs::read(journal).unwrap(), before);
    shutdown_test_servers(&state).await;
}

#[cfg(unix)]
#[tokio::test]
async fn paged_snapshot_full_history_and_revision_checked_pages_agree() {
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let config = root.path().join("config.toml");
    let store = crate::core::SessionStore::new(
        crate::test_support::storage(std::path::Path::new(".")),
        root.path(),
        cwd.path(),
        crate::domain::new_session_id(),
    )
    .unwrap();
    let messages: Vec<_> = (0..121)
        .map(|i| {
            crate::model_standard::CanonicalMessage::text(
                crate::model_standard::MessageRole::User,
                format!("row {i}"),
            )
        })
        .collect();
    store
        .append_history(crate::domain::new_thread_id(), None, &messages)
        .await
        .unwrap();
    let faults = crate::app_server::read_model::faults::CacheFaults::default();
    let store = faults.store(store);
    let before = std::fs::read(store.journal_path()).unwrap();
    let server = AgentAppServer::launch_resumed_with_storage(
        crate::test_model::config().into(),
        cwd.path().into(),
        Some(&config),
        store.session_dir().into(),
        store.service.clone(),
    )
    .await
    .unwrap();
    let (shutdown, _) = broadcast::channel(1);
    let state = HttpAppState::new(server.clone(), shutdown, test_security()).await;
    let mut events = server.subscribe_session();
    let snapshot = loop {
        if let AppServerEvent::SessionSnapshot { snapshot } = events.recv().await.unwrap() {
            break snapshot;
        }
    };
    assert_eq!(snapshot.transcript.len(), 50);
    assert_eq!(snapshot.transcript[0].text, "row 71");
    let cursor = snapshot.history.unwrap();
    assert_eq!(cursor.before, 71);
    let full = server.transcript().await.unwrap();
    assert_eq!(full.len(), 121);
    assert_eq!(full[0].text, "row 0");
    assert_eq!(
        server.transcript_summary().await.unwrap(),
        (121, Some("row 0".into()))
    );
    assert!(full.iter().all(|row| row.timestamp_ms.is_some()));
    let query = format!(
        "session_dir={}&before=71&revision={}",
        store.session_dir().display(),
        cursor.revision
    );
    let page = super::super::sessions::history_page_json(&state, Some(&query), false)
        .await
        .unwrap();
    assert_eq!((page.start, page.messages.len()), (21, 50));
    // An arbitrary display boundary can span several physical 50-row leaves.
    for (before, limit, start) in [
        (117, 100, 17),
        (71, 100, 0),
        (0, 100, 0),
        (91, 1, 90),
        (71, 36, 35),
    ] {
        let request = format!(
            "session_dir={}&before={before}&revision={}&limit={limit}",
            store.session_dir().display(),
            cursor.revision
        );
        let window = super::super::sessions::history_page_json(&state, Some(&request), false)
            .await
            .unwrap();
        assert_eq!(window.revision, cursor.revision);
        assert_eq!(window.total, full.len());
        assert_eq!(
            (window.start, window.messages.len()),
            (start, before - start)
        );
        assert_eq!(
            serde_json::to_value(&window.messages).unwrap(),
            serde_json::to_value(&full[start..before]).unwrap()
        );
    }
    for invalid in ["0", "101", "-1", "huge", "18446744073709551616"] {
        let request = format!("{query}&limit={invalid}");
        assert!(
            super::super::sessions::history_page_json(&state, Some(&request), false)
                .await
                .is_err()
        );
    }
    // The HTTP encoder must discard all previously encoded rows on a late miss.
    let url = format!("/history?session_dir={}", store.session_dir().display());
    let request = || route_request(state.clone(), authed_get_request(&url));
    let reads = faults.content_reads();
    let expected = serde_json::to_vec(&full).unwrap();
    let response = request().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response_bytes(response).await.as_ref(), expected);
    let leaves = faults.content_reads() - reads;
    assert!(leaves >= 3);
    faults.corrupt_nth_content_read(leaves);
    let journal_reads = faults.journal_reads();
    let response = request().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response_bytes(response).await.as_ref(), expected);
    assert!(faults.journal_reads() > journal_reads);

    // Full active-session reads and revision-bound pages must both survive a
    // disposable-index failure. Exercise each path independently: the first
    // recovery must not mask the second by repairing its cache beforehand.
    for damage in ["missing", "malformed", "checksum", "unwritable"] {
        for read in ["full", "page", "summary"] {
            faults.set("none");
            store
                .project_read_model(crate::app_server::journal_transcript_from_source)
                .unwrap();
            faults.set(damage);
            if read == "full" {
                assert_eq!(
                    serde_json::to_value(server.transcript().await.unwrap()).unwrap(),
                    serde_json::to_value(&full).unwrap(),
                    "{damage}: active full history"
                );
            } else if read == "summary" {
                assert_eq!(
                    server.transcript_summary().await.unwrap(),
                    (121, Some("row 0".into())),
                    "{damage}: active history summary"
                );
            } else {
                let recovered =
                    super::super::sessions::history_page_json(&state, Some(&query), false)
                        .await
                        .unwrap();
                assert_eq!(recovered.revision, cursor.revision, "{damage}");
                assert_eq!((recovered.start, recovered.total), (21, 121), "{damage}");
                assert_eq!(
                    serde_json::to_value(&recovered.messages).unwrap(),
                    serde_json::to_value(&full[21..71]).unwrap(),
                    "{damage}: older page"
                );
            }
            assert_eq!(
                std::fs::read(store.journal_path()).unwrap(),
                before,
                "{damage}"
            );
        }
    }
    let query = format!(
        "session_dir={}&before=71&revision=wrong",
        store.session_dir().display()
    );
    assert!(
        super::super::sessions::history_page_json(&state, Some(&query), false)
            .await
            .is_err()
    );
    let query = format!("session_dir={}&before=abc", store.session_dir().display());
    assert!(
        super::super::sessions::history_page_json(&state, Some(&query), false)
            .await
            .is_err()
    );
    assert_eq!(std::fs::read(store.journal_path()).unwrap(), before);
    let _ = server.events.send(AppServerEvent::UserMessageSubmitted {
        text: "pending live row".into(),
        images: Vec::new(),
    });
    let live = server.transcript().await.unwrap();
    assert_eq!(live.len(), full.len() + 1);
    assert_eq!(live.last().unwrap().text, "pending live row");
    let response = request().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response_bytes(response).await.as_ref(),
        serde_json::to_vec(&live).unwrap()
    );
    assert_eq!(
        server.transcript_summary().await.unwrap(),
        (122, Some("row 0".into()))
    );
    assert_eq!(
        serde_json::to_value(&live[..full.len()]).unwrap(),
        serde_json::to_value(&full).unwrap()
    );
    assert_eq!(std::fs::read(store.journal_path()).unwrap(), before);
    server.shutdown().await;
    let query = format!(
        "session_dir={}&before=71&revision={}",
        store.session_dir().display(),
        cursor.revision
    );
    let reopened = super::super::sessions::history_page_json(&state, Some(&query), false)
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(&reopened.messages).unwrap(),
        serde_json::to_value(&full[21..71]).unwrap()
    );
    assert_eq!(std::fs::read(store.journal_path()).unwrap(), before);
}

#[tokio::test]
async fn cold_history_and_conversation_keep_exact_bytes_after_late_cache_misses() {
    let cwd = tempfile::tempdir().unwrap();
    let config_root = tempfile::tempdir().unwrap();
    let config_path = config_root.path().join("config.toml");
    let store = crate::core::SessionStore::new(
        crate::test_support::storage(std::path::Path::new(".")),
        config_root.path(),
        cwd.path(),
        crate::domain::new_session_id(),
    )
    .unwrap();
    use crate::model_standard::{CanonicalMessage, MessageRole};
    let messages: Vec<_> = (0..121)
        .map(|i| {
            let role = if i % 2 == 0 {
                MessageRole::User
            } else {
                MessageRole::Assistant
            };
            CanonicalMessage::text(role, format!("{i}: escaped \" \\ \n and Unicode Ж"))
        })
        .collect();
    store
        .append_history(crate::domain::new_thread_id(), None, &messages)
        .await
        .unwrap();
    let journal = std::fs::read(store.journal_path()).unwrap();
    let faults = crate::app_server::read_model::faults::CacheFaults::default();
    let server = AgentAppServer::launch_http_draft(
        crate::test_model::config().into(),
        cwd.path().into(),
        Some(&config_path),
        Some(faults.wrap(store.service.clone())),
        None,
    )
    .await
    .unwrap();
    let (shutdown, _) = broadcast::channel(1);
    let state = HttpAppState::new(server.clone(), shutdown, test_security()).await;
    let url = format!("/history?session_dir={}", store.session_dir().display());
    let request = || authed_get_request(&url);
    let response = route_request(state.clone(), request()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[hyper::header::CONTENT_TYPE],
        "application/json"
    );
    let rebuilt = response_bytes(response).await;
    let typed: Vec<proteus_contracts::app_protocol::AppTranscriptMessage> =
        serde_json::from_slice(&rebuilt).unwrap();
    assert_eq!(typed.len(), messages.len());
    assert_eq!(rebuilt.as_ref(), serde_json::to_vec(&typed).unwrap());

    let before = faults.content_reads();
    let before_journal_reads = faults.journal_reads();
    let response = route_request(state.clone(), request()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response_bytes(response).await, rebuilt);
    let leaves = faults.content_reads() - before;
    assert!(leaves >= 3);
    let journal_reads = faults.journal_reads();
    let warm_journal_reads = journal_reads - before_journal_reads;
    faults.corrupt_nth_content_read(leaves);
    let response = route_request(state.clone(), request()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response_bytes(response).await, rebuilt);
    assert!(
        faults.journal_reads() - journal_reads > warm_journal_reads,
        "must recover after a late miss"
    );

    let url = format!(
        "/conversation?session_dir={}",
        store.session_dir().display()
    );
    let request = || route_request(state.clone(), authed_get_request(&url));
    let owned = crate::app_server::conversation::project_view(
        store.session_id(),
        store.conversation_snapshot().unwrap(),
    );
    assert_eq!(owned.conversation.messages, messages);
    let expected = serde_json::to_vec(&owned).unwrap();
    let before = faults.content_reads();
    let journal_reads = faults.journal_reads();
    let response = request().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response_bytes(response).await.as_ref(), expected);
    let leaves = faults.content_reads() - before;
    let usual_journal_reads = faults.journal_reads() - journal_reads;
    assert!(leaves >= 3);
    for missing in [2, leaves] {
        // A missing middle canonical page leaves a partial JSON array; a
        // missing last validation page vetoes an already encoded response.
        faults.corrupt_nth_content_read(missing);
        let journal_reads = faults.journal_reads();
        let response = request().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[hyper::header::CONTENT_TYPE],
            "application/json"
        );
        assert_eq!(response_bytes(response).await.as_ref(), expected);
        assert!(faults.journal_reads() - journal_reads > usual_journal_reads);
    }
    assert!(
        state
            .server_for_session_dir(store.session_dir())
            .await
            .is_none()
    );
    assert_eq!(std::fs::read(store.journal_path()).unwrap(), journal);
    server.shutdown().await;
}

#[tokio::test]
async fn route_history_can_read_requested_cold_session_without_changing_live_registry() {
    let cwd = tempfile::tempdir().expect("cwd");
    let config_dir = tempfile::tempdir().expect("config dir");
    let config_path = config_dir.path().join("config.toml");
    let saved_session_id = crate::domain::new_session_id();
    let saved_store = crate::core::SessionStore::new(
        crate::test_support::storage(std::path::Path::new(".")),
        config_dir.path(),
        cwd.path(),
        saved_session_id,
    )
    .expect("session store");
    saved_store
        .append_history(
            crate::domain::new_thread_id(),
            None,
            &[crate::model_standard::CanonicalMessage::text(
                crate::model_standard::MessageRole::User,
                "saved cold history",
            )],
        )
        .await
        .expect("append saved history");
    let faults = crate::app_server::read_model::faults::CacheFaults::default();
    let server = AgentAppServer::launch_http_draft(
        crate::test_model::config().into(),
        cwd.path().to_path_buf(),
        Some(&config_path),
        Some(faults.wrap(saved_store.service.clone())),
        None,
    )
    .await
    .expect("app server");
    let (shutdown, _) = broadcast::channel(1);
    let state = HttpAppState::new(server.clone(), shutdown, test_security()).await;

    let preview = format!(
        "/history/cached-tail?session_dir={}",
        saved_store.session_dir().display()
    );
    let reads = faults.journal_reads();
    let response = route_request(state.clone(), authed_get_request(&preview))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response_bytes(response).await.as_ref(), b"null");
    assert_eq!(faults.journal_reads(), reads);

    for endpoint in ["/usage", "/usage/latest"] {
        let uri = format!(
            "{endpoint}?session_dir={}&source=cache",
            saved_store.session_dir().display()
        );
        let response = route_request(state.clone(), authed_get_request(&uri))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response_bytes(response).await.as_ref(), b"null");
        assert_eq!(faults.journal_reads(), reads);
    }

    let response = route_request(
        state.clone(),
        authed_get_request(&format!(
            "/history?session_dir={}",
            saved_store.session_dir().display()
        )),
    )
    .await
    .expect("history response");

    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response_bytes(response).await;
    let transcript: Vec<Value> = serde_json::from_slice(&bytes).expect("history JSON");
    assert_eq!(transcript.len(), 1);
    assert_eq!(
        transcript[0].get("role").and_then(Value::as_str),
        Some("user")
    );
    assert_eq!(
        transcript[0].get("text").and_then(Value::as_str),
        Some("saved cold history")
    );
    let reads_after_rebuild = faults.journal_reads();
    assert!(reads_after_rebuild > reads);
    let response = route_request(state.clone(), authed_get_request(&preview))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let page: proteus_contracts::app_protocol::AppTranscriptPage =
        serde_json::from_slice(&response_bytes(response).await).unwrap();
    assert_eq!((page.start, page.total), (0, 1));
    assert_eq!(
        serde_json::to_value(page.messages).unwrap(),
        Value::Array(transcript)
    );
    assert_eq!(faults.journal_reads(), reads_after_rebuild);
    let turns_route = format!(
        "/history/turns?session_dir={}&revision={}",
        saved_store.session_dir().display(),
        page.revision
    );
    let response = route_request(state.clone(), authed_get_request(&turns_route))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let turns: proteus_contracts::app_protocol::AppTranscriptTurns =
        serde_json::from_slice(&response_bytes(response).await).unwrap();
    assert_eq!(turns.revision, page.revision);
    assert_eq!(turns.total, 1);
    assert_eq!(turns.user_rows, [0]);
    assert_eq!(faults.journal_reads(), reads_after_rebuild);
    faults.set("checksum");
    let response = route_request(state.clone(), authed_get_request(&preview))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response_bytes(response).await.as_ref(), b"null");
    assert_eq!(faults.journal_reads(), reads_after_rebuild);
    faults.set("none");

    let analysis = route_request(
        state.clone(),
        authed_get_request(&format!(
            "/analysis?session_dir={}",
            saved_store.session_dir().display()
        )),
    )
    .await
    .unwrap();
    assert_eq!(analysis.status(), StatusCode::OK);
    let analysis: proteus_contracts::app_protocol::analysis::AppSessionAnalysis =
        serde_json::from_slice(&response_bytes(analysis).await).unwrap();
    assert_eq!(analysis.session_id, saved_session_id);
    assert!(analysis.turns.is_empty());
    assert!(analysis.selected.is_none());
    let live_dir = server.session_dir_path().expect("live session dir");
    assert!(!live_dir.exists());
    let analysis = route_request(
        state.clone(),
        authed_get_request(&format!("/analysis?session_dir={}", live_dir.display())),
    )
    .await
    .unwrap();
    assert_eq!(analysis.status(), StatusCode::OK);
    let analysis: proteus_contracts::app_protocol::analysis::AppSessionAnalysis =
        serde_json::from_slice(&response_bytes(analysis).await).unwrap();
    assert_eq!(analysis.session_id, server.session_id());
    assert!(analysis.turns.is_empty() && analysis.selected.is_none());
    assert!(!live_dir.exists());
    assert!(
        state
            .server_for_session_dir(saved_store.session_dir())
            .await
            .is_none()
    );
    assert!(
        state
            .server_for_session_dir(
                server
                    .session_dir_path()
                    .expect("live session dir")
                    .as_path(),
            )
            .await
            .is_some()
    );

    server.shutdown().await;
}

#[tokio::test]
async fn route_context_can_read_requested_cold_session_without_changing_live_registry() {
    use std::io::Write;

    let cwd = tempfile::tempdir().expect("cwd");
    let config_dir = tempfile::tempdir().expect("config dir");
    let config_path = config_dir.path().join("config.toml");
    let saved_session_id = crate::domain::new_session_id();
    let saved_store = crate::core::SessionStore::new(
        crate::test_support::storage(std::path::Path::new(".")),
        config_dir.path(),
        cwd.path(),
        saved_session_id,
    )
    .expect("session store");
    saved_store
        .append_history(
            crate::domain::new_thread_id(),
            None,
            &[crate::model_standard::CanonicalMessage::text(
                crate::model_standard::MessageRole::User,
                "saved cold context",
            )],
        )
        .await
        .expect("append saved history");
    let config = crate::test_model::config();
    let log = crate::core::event_log_path(
        &config.event_log.path,
        Some(&config_path),
        &saved_store.workspace_path().expect("saved workspace path"),
    );
    let server = AgentAppServer::launch(config, cwd.path().to_path_buf(), Some(&config_path))
        .await
        .expect("app server");
    let (shutdown, _) = broadcast::channel(1);
    let state = HttpAppState::new(server.clone(), shutdown, test_security()).await;

    let journal = std::fs::read(saved_store.journal_path()).unwrap();
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .unwrap();
    let token_usage = crate::domain::TokenUsageSnapshot::new(
        crate::domain::ModelRef::new("fixture", "context-model"),
        42,
        Vec::new(),
    )
    .with_max_input_tokens(Some(1000));
    let envelope = crate::domain::EventEnvelope::new(
        crate::domain::EventContext::new(saved_session_id, crate::domain::new_thread_id(), None),
        1,
        crate::domain::Event::TokenUsageUpdated { usage: token_usage },
    );
    serde_json::to_writer(&mut file, &envelope).unwrap();
    writeln!(file).unwrap();

    #[cfg(unix)]
    assert!(saved_store.fresh_context_summary().is_none());
    let usage = route_request(
        state.clone(),
        authed_get_request(&format!(
            "/context?session_dir={}&view=usage",
            saved_store.session_dir().display()
        )),
    )
    .await
    .expect("compact context response");
    assert_eq!(usage.status(), StatusCode::OK);
    let usage: Value = serde_json::from_slice(&response_bytes(usage).await).unwrap();
    assert!(usage.get("projection_revision").is_none());
    let projection = route_request(
        state.clone(),
        authed_get_request(&format!(
            "/context?session_dir={}&view=projection",
            saved_store.session_dir().display()
        )),
    )
    .await
    .unwrap();
    assert_eq!(projection.status(), StatusCode::OK);
    assert_eq!(response_bytes(projection).await.as_ref(), b"null");
    assert_eq!(usage["latest_usage"]["estimated_input_tokens"], 42);
    assert_eq!(usage["latest_usage"]["max_input_tokens"], 1000);
    #[cfg(unix)]
    assert!(saved_store.fresh_context_summary().is_none());
    assert_eq!(journal, std::fs::read(saved_store.journal_path()).unwrap());

    let response = route_request(
        state.clone(),
        authed_get_request(&format!(
            "/context?session_dir={}",
            saved_store.session_dir().display()
        )),
    )
    .await
    .expect("context response");

    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response_bytes(response).await;
    let snapshot: Value = serde_json::from_slice(&bytes).expect("context JSON");
    assert_eq!(usage, json!({"latest_usage": snapshot["latest_usage"]}));
    assert_eq!(
        snapshot
            .pointer("/history/messages")
            .and_then(Value::as_u64),
        Some(1)
    );
    // The first HTTP read materializes the projection. A later handle read
    // can use its summary without loading conversation or transcript rows.
    #[cfg(unix)]
    assert!(saved_store.fresh_context_summary().is_some());
    assert_eq!(
        journal,
        std::fs::read(saved_store.journal_path()).unwrap(),
        "first cold HTTP context read must not change the canonical journal"
    );
    let via_handle = server
        .context_map_snapshot_for_session_dir(saved_store.session_dir().to_owned(), None)
        .await
        .expect("stored context via handle");
    assert_eq!(snapshot, serde_json::to_value(via_handle).unwrap());

    let activity = crate::app_server::AppSessionActivity::from_counts(1, 2, 0);
    let via_handle = server
        .context_map_snapshot_for_session_dir(
            saved_store.session_dir().to_owned(),
            Some(activity.clone()),
        )
        .await
        .expect("stored context with independent caller activity");
    let mut expected = snapshot.clone();
    expected["activity"] = serde_json::to_value(activity).unwrap();
    assert_eq!(expected, serde_json::to_value(via_handle).unwrap());
    assert_eq!(journal, std::fs::read(saved_store.journal_path()).unwrap());

    let expected_session_id = saved_session_id.to_string();
    assert_eq!(
        snapshot.get("session_id").and_then(Value::as_str),
        Some(expected_session_id.as_str())
    );
    assert!(
        snapshot
            .get("diagnostics")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
    );
    assert!(
        state
            .server_for_session_dir(saved_store.session_dir())
            .await
            .is_none()
    );
    assert!(
        state
            .server_for_session_dir(
                server
                    .session_dir_path()
                    .expect("live session dir")
                    .as_path(),
            )
            .await
            .is_some()
    );

    server.shutdown().await;
}

#[tokio::test]
async fn live_history_reads_only_contiguous_answer_bytes_before_completion() {
    use crate::{
        app_server::events::RuntimeEventSink,
        contracts::EventSink,
        domain::{Event, EventContext, EventEnvelope, new_message_id, new_thread_id, new_turn_id},
    };

    let (state, server, _root) = test_state().await;
    let sink = RuntimeEventSink::default();
    assert!(sink.0.set(server.events.clone()).is_ok());
    let turn_id = new_turn_id();
    let context = EventContext::new(server.runtime.session_id(), new_thread_id(), Some(turn_id));
    sink.append(EventEnvelope::new(
        context.clone(),
        1,
        Event::TurnStarted {
            session_id: context.session_id,
            thread_id: context.thread_id,
            turn_id,
        },
    ))
    .await
    .unwrap();

    let message_id = new_message_id();
    let delta = |offset, text: &str| Event::AssistantTextDelta {
        message_id,
        offset,
        phase: None,
        text: text.into(),
    };
    let uri = format!(
        "/history?session_dir={}",
        server.session_dir_path().unwrap().display()
    );
    for (step, (event, expected, streaming)) in [
        (delta(0, "Я🦀"), "Я🦀", true),
        (delta(0, "Я🦀"), "Я🦀", true),
        (delta(9, "gap"), "Я🦀", true),
        (delta("Я".len(), "🦀 дальше"), "Я🦀 дальше", true),
        (
            Event::AssistantMessageCompleted {
                message_id,
                phase: None,
                text: "Готово".into(),
            },
            "Готово",
            false,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        sink.append(EventEnvelope::new(context.clone(), step as u64 + 2, event))
            .await
            .unwrap();
        let response = route_request(state.clone(), authed_get_request(&uri))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let rows: Vec<crate::app_server::AppTranscriptMessage> =
            serde_json::from_slice(&response_bytes(response).await).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].message_id, rows[0].text.as_str(), rows[0].streaming),
            (Some(message_id), expected, streaming)
        );
    }
    server.shutdown().await;
}

#[tokio::test]
async fn live_history_matches_cold_journal_after_turn_settlement() {
    let (state, server, _config_dir) = dogfood_loop_state().await;
    server
        .send_user_message("hello".to_owned())
        .await
        .expect("settled turn");
    let session_dir = server.session_dir_path().expect("session directory");
    let uri = format!("/history?session_dir={}", session_dir.display());
    let live_response = route_request(state.clone(), authed_get_request(&uri))
        .await
        .unwrap();
    assert_eq!(live_response.status(), StatusCode::OK);
    let live_bytes = response_bytes(live_response).await;
    let live: Vec<crate::app_server::AppTranscriptMessage> =
        serde_json::from_slice(&live_bytes).expect("live history");
    assert!(live.iter().any(|message| message.role == "assistant"));
    assert!(live.iter().all(|message| message.timestamp_ms.is_some()));
    let journal_path = session_dir.join("journal.jsonl");
    let journal = std::fs::read(&journal_path).unwrap();

    server.shutdown().await;
    state.remove_session_server(&session_dir).await;
    let cold = route_request(state.clone(), authed_get_request(&uri))
        .await
        .unwrap();
    assert_eq!(cold.status(), StatusCode::OK);
    assert_eq!(live_bytes, response_bytes(cold).await);
    assert_eq!(std::fs::read(journal_path).unwrap(), journal);
}

#[cfg(unix)]
#[tokio::test]
async fn full_page_and_conversation_share_one_cold_repair() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::{
        contracts::{SessionStorage, SessionStorageRequest as Req, SessionStorageResponse as Res},
        core::{SessionStore, StorageService, session_read_cache::SourceFingerprint},
        domain::{new_session_id, new_thread_id},
        model_standard::{CanonicalMessage, MessageRole},
    };

    struct Storage {
        inner: StorageService,
        misses: tokio::sync::mpsc::UnboundedSender<()>,
        builds: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl SessionStorage for Storage {
        fn supports_display_projection(&self) -> bool {
            self.inner.supports_display_projection()
        }

        fn supports_display_tail(&self) -> bool {
            self.inner.supports_display_tail()
        }

        async fn execute(&self, request: Req) -> anyhow::Result<Res> {
            self.inner.execute(request).await
        }

        fn execute_blocking(&self, request: Req) -> anyhow::Result<Res> {
            let head =
                matches!(&request, Req::ReadCache { key, .. } if key == "display-view-v2-head");
            if matches!(&request, Req::OpenDisplaySnapshot { .. }) {
                self.builds.fetch_add(1, Ordering::SeqCst);
            }
            let response = self.inner.execute_blocking(request)?;
            if head && matches!(&response, Res::Metadata { document: None }) {
                let _ = self.misses.send(());
            }
            Ok(response)
        }
    }

    let (mut state, _server, root) = test_state().await;
    let storage = state.storage_service().unwrap();
    assert!(storage.supports_display_projection());
    let seed =
        SessionStore::new(storage.clone(), root.path(), root.path(), new_session_id()).unwrap();
    seed.append_history(
        new_thread_id(),
        None,
        &[CanonicalMessage::text(
            MessageRole::User,
            "shared cold repair",
        )],
    )
    .await
    .unwrap();
    let revision = SourceFingerprint::try_read(&seed)
        .unwrap()
        .revision()
        .unwrap();
    let before = std::fs::read(seed.journal_path()).unwrap();
    let (misses, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let builds = Arc::new(AtomicUsize::new(0));
    let tracked: StorageService = Arc::new(Storage {
        inner: storage,
        misses,
        builds: builds.clone(),
    });
    state.storage = Some(tracked.clone());
    let same_generation = SessionStore::open(tracked, seed.session_dir().to_owned()).unwrap();
    let first = same_generation.lock_display_repair().await;
    let paths = ["/history", "/history", "/history/page", "/conversation"];
    let calls: Vec<_> = paths
        .iter()
        .map(|path| {
            let state = state.clone();
            let uri = format!("{path}?session_dir={}", seed.session_dir().display());
            let req = authed_get_request(&uri);
            tokio::spawn(async move { route_request(state, req).await.unwrap() })
        })
        .collect();
    tokio::time::timeout(Duration::from_secs(5), async {
        for _ in 0..calls.len() {
            seen.recv().await.unwrap();
        }
    })
    .await
    .expect("four requests reached the absent HEAD");
    assert_eq!(builds.load(Ordering::SeqCst), 0);
    drop(first);

    let mut history = None;
    for (path, call) in paths.into_iter().zip(calls) {
        let response = tokio::time::timeout(Duration::from_secs(5), call)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response_bytes(response).await;
        match path {
            "/history" => {
                let rows: Vec<proteus_contracts::app_protocol::AppTranscriptMessage> =
                    serde_json::from_slice(&bytes).unwrap();
                assert_eq!(rows[0].text, "shared cold repair");
                let expected = history.get_or_insert_with(|| bytes.clone());
                assert_eq!(bytes.as_ref(), expected.as_ref());
            }
            "/history/page" => {
                let page: proteus_contracts::app_protocol::AppTranscriptPage =
                    serde_json::from_slice(&bytes).unwrap();
                assert_eq!(page.revision, revision);
                assert_eq!(page.messages[0].text, "shared cold repair");
            }
            "/conversation" => {
                let raw: Value = serde_json::from_slice(&bytes).unwrap();
                assert!(raw.is_object());
                assert!(
                    std::str::from_utf8(&bytes)
                        .unwrap()
                        .contains("shared cold repair")
                );
            }
            _ => unreachable!(),
        }
    }
    assert_eq!(builds.load(Ordering::SeqCst), 1);
    assert_eq!(std::fs::read(seed.journal_path()).unwrap(), before);
    shutdown_test_servers(&state).await;
}

#[tokio::test]
async fn usage_summary_tracks_finished_rows_and_scopes_conditional_reads() {
    use crate::{
        contracts::{ExecutionAttribution, ModelCallOrigin, OperationOwner},
        core::JournalEntry,
        domain::{ModelRef, new_exchange_id, new_execution_id},
        model_standard::{CanonicalModelRequest, CanonicalModelResponse, FinishReason, TokenUsage},
    };
    use proteus_contracts::storage::journal::{
        ModelRequestRecorded, ModelResponseOutcome, ModelResponseRecorded,
    };
    let (state, server, _root) = test_state().await;
    let uri = session_uri(
        "/usage/summary?window=2&split=100&models=first%2Csecond",
        &server,
    );
    let fetch = async |url: &str| {
        let response = route_request(state.clone(), authed_get_request(url))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        serde_json::from_slice::<Value>(&response_bytes(response).await).unwrap()
    };
    let empty = fetch(&uri).await;
    assert_eq!(empty["requests"], 0);
    assert!(empty["input"].is_null());
    let store = server.runtime.session_store().unwrap();
    let mut previous = empty;
    for (model, input, cached, written) in [
        ("first", 100, Some(40), 10),
        ("first", 200, Some(160), 0),
        ("second", 10, Some(11), 0),
        ("first", 0, None, 0),
        ("unknown", 5, None, 0),
        ("second", 10, Some(5), 6),
    ] {
        let attribution = ExecutionAttribution::detached(new_execution_id());
        let exchange_id = new_exchange_id();
        let request = CanonicalModelRequest::new(ModelRef::new("fixture", model), vec![]);
        store
            .append_execution_journal_entry(
                attribution,
                JournalEntry::ModelRequestRecorded(ModelRequestRecorded {
                    owner: OperationOwner::Workflow,
                    exchange_id,
                    origin: ModelCallOrigin::Direct,
                    request,
                }),
            )
            .await
            .unwrap();
        let pending = fetch(&format!(
            "{uri}&if_current={}",
            previous["revision"].as_str().unwrap()
        ))
        .await;
        assert!(pending["last"].is_null());
        let conditional = format!("{uri}&if_current={}", pending["revision"].as_str().unwrap());
        assert_eq!(fetch(&conditional).await, json!({"unchanged":true}));
        let response = CanonicalModelResponse::from_messages(vec![], vec![], FinishReason::Stop)
            .with_usage(
                TokenUsage::new(input, 3)
                    .with_cached_input_tokens(cached)
                    .with_cache_creation_input_tokens(Some(written)),
            );
        store
            .append_execution_journal_entry(
                attribution,
                JournalEntry::ModelResponseRecorded(ModelResponseRecorded {
                    exchange_id,
                    outcome: ModelResponseOutcome::Response { response },
                }),
            )
            .await
            .unwrap();
        previous = fetch(&conditional).await;
        assert_eq!(previous["requests"], pending["requests"]);
        assert_ne!(previous["revision"], pending["revision"]);
    }
    let conditional = format!(
        "{uri}&if_current={}",
        previous["revision"].as_str().unwrap()
    );
    assert_eq!(fetch(&conditional).await, json!({"unchanged":true}));
    for changed in [
        conditional.replace("window=2", "window=1"),
        conditional.replace("split=100", "split=99"),
        conditional.replace("first%2Csecond", "second"),
    ] {
        assert_eq!(fetch(&changed).await["requests"], 6);
    }
    assert_eq!(previous["input"], 325);
    assert_eq!(previous["output"], 18);
    assert_eq!(previous["cache_input"], 310);
    assert_eq!(previous["cache_hits"], 205);
    assert_eq!(previous["cache_unmeasured"], 2);
    assert_eq!(previous["mean"]["n"], 3);
    assert_eq!(previous["last"], 0.5);
    assert_eq!(previous["recent"], json!({"n":1,"sum":0.5}));
    assert_eq!(
        previous["groups"],
        json!([
            {"model":"first", "long":false, "requests":2, "fresh":50,"cached":40,"written":10,"output":6},
            {"model":"first", "long":true, "requests":1, "fresh":40,"cached":160,"written":0,"output":3},
        ])
    );
    assert!(previous.to_string().len() < 1024);
    let endpoint = session_uri("/usage/summary", &server);
    for suffix in [
        "source=cache",
        "window=0",
        "window=1001",
        "window=1&window=2",
        "split=-1",
        "models=a,a",
        "models=,a",
    ] {
        let response = route_request(
            state.clone(),
            authed_get_request(&format!("{endpoint}&{suffix}")),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    server.shutdown().await;
}
