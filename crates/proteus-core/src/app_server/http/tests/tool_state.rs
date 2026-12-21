#![cfg(unix)]
use super::*;
use crate::model_standard::{CanonicalMessage, ContentPart, MessageRole};

#[tokio::test]
async fn latest_tool_state_http_validates_query_and_distinguishes_not_ready_from_absent() {
    let (state, server, root) = test_state().await;
    let store = crate::core::SessionStore::new(
        crate::test_support::storage(std::path::Path::new(".")),
        root.path(),
        root.path(),
        crate::domain::new_session_id(),
    )
    .unwrap();
    store
        .append_history(
            crate::domain::new_thread_id(),
            None,
            &[
                CanonicalMessage::new(
                    MessageRole::Assistant,
                    vec![ContentPart::ToolCall {
                        call: ToolCall::new("compact", "opaque / exact", json!({"steps":[]})),
                    }],
                ),
                CanonicalMessage::new(
                    MessageRole::Tool,
                    vec![ContentPart::ToolResult {
                        result: crate::domain::ToolResult::ok("compact".into(), "SECRET_OUTPUT")
                            .with_metadata(json!({"SECRET_METADATA":true})),
                    }],
                ),
            ],
        )
        .await
        .unwrap();
    let base = format!(
        "/history/tool-state?session_dir={}",
        store.session_dir().display()
    );
    let journal = std::fs::read(store.journal_path()).unwrap();
    for suffix in [
        "",
        "&name=",
        "&name=%00",
        "&name=x&name=y",
        "&name=x&unknown=y",
        "&name=%FF",
    ] {
        let response = route_request(
            state.clone(),
            authed_get_request(&format!("{base}{suffix}")),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{suffix}");
    }
    let query = format!("{base}&name=opaque%20%2F%20exact");
    let response = route_request(state.clone(), authed_get_request(&query))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(!store.session_dir().join(".read-view.sqlite").exists());
    store
        .project_read_model(crate::app_server::journal_transcript_from_source)
        .unwrap();
    let response = route_request(state.clone(), authed_get_request(&query))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response_bytes(response).await;
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(value["tool"]["call_id"], "compact");
    assert_eq!(value["tool"]["args"], json!({"steps":[]}));
    assert_eq!(value["tool"].as_object().unwrap().len(), 5);
    assert!(
        !String::from_utf8(bytes.to_vec())
            .unwrap()
            .contains("SECRET")
    );
    let response = route_request(
        state.clone(),
        authed_get_request(&format!("{base}&name=missing")),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let value: Value = serde_json::from_slice(&response_bytes(response).await).unwrap();
    assert!(value["tool"].is_null());
    assert!(
        value["revision"]
            .as_str()
            .is_some_and(|revision| !revision.is_empty())
    );
    assert!(
        state
            .server_for_session_dir(store.session_dir())
            .await
            .is_none()
    );
    assert_eq!(std::fs::read(store.journal_path()).unwrap(), journal);
    std::fs::write(store.journal_path(), b"{corrupt complete record}\n").unwrap();
    let corrupt = std::fs::read(store.journal_path()).unwrap();
    let response = route_request(state.clone(), authed_get_request(&query))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(std::fs::read(store.journal_path()).unwrap(), corrupt);
    let response = route_request(
        state,
        authed_get_request("/history/tool-state?session_dir=relative&name=x"),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    server.shutdown().await;
}

#[tokio::test]
async fn cold_history_inspection_reuses_its_opened_session() {
    use crate::{
        contracts::ExecutionAttribution,
        core::{JournalEntry, TurnOpened},
        domain::{AgentTask, new_execution_id, new_thread_id, new_turn_id},
    };

    let (mut state, server, root) = test_state().await;
    let store = server.runtime.session_store().unwrap();
    let turn = new_turn_id();
    let thread = new_thread_id();
    store
        .append_execution_journal_entry(
            ExecutionAttribution::for_turn(new_execution_id(), store.session_id(), thread, turn),
            JournalEntry::TurnOpened(TurnOpened {
                task: AgentTask::new("inspect saved chat", root.path().to_path_buf()),
                intent: None,
                base_history_revision: 0,
                module_epoch: 0,
                config_snapshot: json!({"profile_name":"test"}),
            }),
        )
        .await
        .unwrap();
    store
        .append_history(
            thread,
            Some(turn),
            &[CanonicalMessage::new(
                MessageRole::Assistant,
                vec![ContentPart::ToolCall {
                    call: ToolCall::new("view-call", "fixture", json!({"steps":[]})),
                }],
            )],
        )
        .await
        .unwrap();
    let dir = store.session_dir().to_owned();
    let journal = store.journal_path();
    let before = std::fs::read(&journal).unwrap();
    store
        .project_read_model(crate::app_server::journal_transcript_from_source)
        .unwrap();
    let faults = crate::app_server::read_model::faults::CacheFaults::default();
    state.storage = Some(faults.wrap(state.storage_service().unwrap()));
    let get = async |uri: String| {
        let response = route_request(state.clone(), authed_get_request(&uri))
            .await
            .unwrap();
        (response.status(), response_bytes(response).await)
    };
    let urls = |path: &std::path::Path| {
        [
            format!("/analysis?session_dir={}&turn_id={turn}", path.display()),
            format!(
                "/history/tool-state?session_dir={}&name=fixture",
                path.display()
            ),
        ]
    };
    let [analysis, tool_state] = urls(&dir);
    let live = [get(analysis).await, get(tool_state).await];
    assert_eq!([live[0].0, live[1].0], [StatusCode::OK; 2]);
    assert!(String::from_utf8_lossy(&live[0].1).contains("inspect saved chat"));
    let tool: Value = serde_json::from_slice(&live[1].1).unwrap();
    assert_eq!(tool["tool"]["call_id"], "view-call");
    drop(state.remove_session_server(&dir).await.unwrap());

    let mut cold_opens = Vec::new();
    for path in [&dir, &journal] {
        for (uri, expected) in urls(path).into_iter().zip(&live) {
            let opens = faults.locator_opens();
            assert_eq!(&get(uri).await, expected);
            cold_opens.push(faults.locator_opens() - opens);
        }
    }
    assert!(state.server_for_session_dir(&dir).await.is_none());
    assert_eq!(std::fs::read(&journal).unwrap(), before);
    let missing = root.path().join("missing-session");
    for uri in urls(&missing) {
        let (status, _) = get(uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    assert!(!missing.exists());

    // Exercise normal owned deletion, then verify that no read can resurrect it.
    let (shutdown, _) = broadcast::channel(1);
    let deletion = HttpAppState::new(server, shutdown, test_security()).await;
    let response = route_request(
        deletion,
        authed_json_request("/delete-session", json!({"session_dir":dir})),
    )
    .await
    .unwrap();
    assert!(matches!(
        response_output(response).await,
        StdioOutput::Response { ok: true, .. }
    ));
    for uri in urls(&dir) {
        assert_eq!(get(uri).await.0, StatusCode::BAD_REQUEST);
    }
    assert!(!dir.exists());
    assert_eq!(cold_opens, [1, 1, 1, 1], "one locator Open per cold read");
}
