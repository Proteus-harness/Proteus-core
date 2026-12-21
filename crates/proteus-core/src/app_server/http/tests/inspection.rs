use super::*;

#[tokio::test]
async fn quota_endpoint_requires_auth_and_distinguishes_unsupported() {
    let cwd = tempfile::tempdir().unwrap();
    let config_dir = tempfile::tempdir().expect("config dir");
    let config_path = config_dir.path().join("config.toml");
    let server = AgentAppServer::launch(
        crate::test_model::config(),
        cwd.path().to_owned(),
        Some(&config_path),
    )
    .await
    .unwrap();
    let (shutdown, _) = broadcast::channel(1);
    let state = HttpAppState::new(server.clone(), shutdown, test_security()).await;
    let unauthorized = route_request(
        state.clone(),
        Request::builder()
            .uri("/model/quota")
            .body(empty_body())
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
    let response = route_request(
        state,
        authed_get_request(&session_uri("/model/quota", &server)),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<Value>(&response_bytes(response).await).unwrap(),
        Value::Null
    );
    server.shutdown().await;
}

#[test]
fn pending_journal_reads_keep_storage_without_a_live_session_owner() {
    let routes = ["/analysis", "/usage", "/usage/latest", "/usage/summary"];
    let retained = routes.map(pending_journal_read_retains_owner);
    assert_eq!(
        retained, [false; 4],
        "retained session owners for {routes:?}"
    );
}

fn pending_journal_read_retains_owner(route: &str) -> bool {
    use crate::{
        contracts::ExecutionAttribution,
        core::{JournalEntry, TurnOpened},
        domain::{AgentTask, new_execution_id, new_thread_id, new_turn_id},
    };
    use std::{future::Future, task::Poll};

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap()
        .block_on(async {
            let (state, server, root) = test_state().await;
            let store = server.runtime.session_store().unwrap();
            let turn = new_turn_id();
            let attribution = ExecutionAttribution::for_turn(
                new_execution_id(),
                store.session_id(),
                new_thread_id(),
                turn,
            );
            store
                .append_execution_journal_entry(
                    attribution,
                    JournalEntry::TurnOpened(TurnOpened {
                        task: AgentTask::new("synthetic analysis", root.path().to_path_buf()),
                        intent: None,
                        base_history_revision: 0,
                        module_epoch: 0,
                        config_snapshot: json!({"profile_name":"test"}),
                    }),
                )
                .await
                .unwrap();
            let journal = store.journal_path();
            let before = std::fs::read(&journal).unwrap();
            let route_with_query = if route == "/analysis" {
                format!("{route}?turn_id={turn}")
            } else {
                route.to_owned()
            };
            let uri = session_uri(&route_with_query, &server);
            let session_dir = server.session_dir_path().unwrap();
            let owner = Arc::downgrade(&server.inner);
            let expected = route_request(state.clone(), authed_get_request(&uri))
                .await
                .unwrap();
            assert_eq!(expected.status(), StatusCode::OK);
            let expected = response_bytes(expected).await;
            if route == "/analysis" {
                assert!(String::from_utf8_lossy(&expected).contains("synthetic analysis"));
            }

            let (ready, waiting) = tokio::sync::oneshot::channel();
            let (release, held) = tokio::sync::oneshot::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || {
                let _ = ready.send(());
                let _ = held.blocking_recv();
            });
            tokio::time::timeout(Duration::from_secs(5), waiting)
                .await
                .expect("blocking worker starts")
                .unwrap();
            let mut read = std::pin::pin!(route_request(state.clone(), authed_get_request(&uri)));
            assert!(
                std::future::poll_fn(|cx| Poll::Ready(read.as_mut().poll(cx)))
                    .await
                    .is_pending(),
                "active route must wait for the journal worker"
            );
            drop(server);
            drop(state.remove_session_server(&session_dir).await.unwrap());
            let retained = owner.upgrade().is_some();
            release.send(()).unwrap();
            blocker.await.unwrap();

            let result = tokio::time::timeout(Duration::from_secs(5), read)
                .await
                .expect("admitted read completes")
                .unwrap();
            assert_eq!(result.status(), StatusCode::OK);
            assert_eq!(response_bytes(result).await, expected);
            let cold = route_request(state.clone(), authed_get_request(&uri))
                .await
                .unwrap();
            assert_eq!(cold.status(), StatusCode::OK);
            assert_eq!(response_bytes(cold).await, expected);
            assert!(state.server_for_session_dir(&session_dir).await.is_none());
            assert_eq!(std::fs::read(journal).unwrap(), before);
            retained
        })
}

#[tokio::test]
async fn route_inspect_topology_returns_json_and_mermaid() {
    let cwd = tempfile::tempdir().expect("cwd");
    let config_dir = tempfile::tempdir().expect("config dir");
    let config_path = config_dir.path().join("config.toml");
    let mut config = crate::test_model::config();
    crate::test_model::add_direct_patch_tool(&mut config);
    config.tools.enabled = vec!["apply_patch".to_owned()];
    let server = AgentAppServer::launch(config, cwd.path().to_path_buf(), Some(&config_path))
        .await
        .expect("app server");
    let (shutdown, _) = broadcast::channel(1);
    let state = HttpAppState::new(server.clone(), shutdown, test_security()).await;

    let response = route_request(
        state.clone(),
        authed_get_request(&session_uri("/inspect/topology", &server)),
    )
    .await
    .expect("topology response");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/json")
    );
    let body = response_bytes(response).await;
    let topology: Value = serde_json::from_slice(&body).expect("topology JSON");
    assert_eq!(
        topology.pointer("/profile").and_then(Value::as_str),
        Some("dev-basic")
    );
    // A runtime-only permission change must still be visible without rebuilding
    // the assembly. Compare the whole response with the owned legacy API.
    let old_mode = server.permission_mode().await;
    server
        .runtime
        .set_permission_mode(crate::domain::PermissionMode::Plan)
        .await;
    let (module_epoch, plan, tools) = server.runtime.assembly_observation().await;
    let expected = crate::core::build_topology_snapshot(crate::core::TopologyBuildInput {
        plan: &plan,
        tools: &tools,
        module_epoch,
        permission_mode: crate::domain::PermissionMode::Plan,
        extra_warnings: Vec::new(),
    });
    assert_ne!(plan.permission_mode, crate::domain::PermissionMode::Plan);
    let response = route_request(
        state.clone(),
        authed_get_request(&session_uri("/inspect/topology", &server)),
    )
    .await
    .expect("updated topology response");
    assert_eq!(response.status(), StatusCode::OK);
    let updated: Value = serde_json::from_slice(&response_bytes(response).await).unwrap();
    assert_eq!(updated, serde_json::to_value(expected).unwrap());
    server.runtime.set_permission_mode(old_mode).await;

    let slots = topology
        .pointer("/slots")
        .and_then(Value::as_array)
        .expect("topology slots");
    assert!(
        slots
            .iter()
            .any(|slot| slot.get("id").and_then(Value::as_str) == Some("workflow"))
    );
    assert!(
        !slots
            .iter()
            .any(|slot| slot.get("id").and_then(Value::as_str) == Some("tool"))
    );
    let tools = topology
        .pointer("/tools")
        .and_then(Value::as_array)
        .expect("topology tools");
    let registered_tool = tools
        .iter()
        .find(|tool| tool.get("registered").and_then(Value::as_bool) == Some(true))
        .and_then(|tool| tool.get("name").and_then(Value::as_str))
        .expect("registered topology tool");
    let registered_tool_node = format!("tool:{registered_tool}");
    let edges = topology
        .pointer("/edges")
        .and_then(Value::as_array)
        .expect("topology edges");
    assert!(edges.iter().any(|edge| {
        edge.get("kind").and_then(Value::as_str) == Some("selects")
            || edge.get("kind").and_then(Value::as_str) == Some("runtime")
    }));
    assert!(!edges.iter().any(|edge| {
        edge.get("from").and_then(Value::as_str) == Some("slot:tool")
            || edge.get("to").and_then(Value::as_str) == Some("slot:tool")
    }));
    assert!(edges.iter().any(|edge| {
        edge.get("from").and_then(Value::as_str) == Some("slot:hook")
            && edge.get("to").and_then(Value::as_str) == Some("tools")
            && edge.get("kind").and_then(Value::as_str) == Some("runtime")
    }));
    assert!(edges.iter().any(|edge| {
        edge.get("from").and_then(Value::as_str) == Some("slot:policy")
            && edge.get("to").and_then(Value::as_str) == Some("tools")
            && edge.get("kind").and_then(Value::as_str) == Some("runtime")
    }));
    assert!(edges.iter().any(|edge| {
        edge.get("from").and_then(Value::as_str) == Some("tools")
            && edge.get("to").and_then(Value::as_str) == Some(registered_tool_node.as_str())
            && edge.get("kind").and_then(Value::as_str) == Some("registered_tool")
    }));

    let response = route_request(
        state.clone(),
        authed_get_request(&session_uri("/inspect/plan", &server)),
    )
    .await
    .expect("assembly plan response");
    assert_eq!(response.status(), StatusCode::OK);
    let body = response_bytes(response).await;
    assert_eq!(body.as_ref(), serde_json::to_vec(&plan).unwrap());
    let plan: Value = serde_json::from_slice(&body).expect("assembly plan JSON");
    assert_eq!(plan["schema_version"], 4);
    assert_eq!(plan["hooks"], json!([]));
    assert_eq!(plan["profile"], "dev-basic");
    assert_eq!(plan["model"]["provider"], "fake");
    assert_eq!(plan["tools"]["agent_control_surface"], "task");
    assert!(plan["tools"].get("subagent_surface").is_none());
    assert!(plan["slots"].as_array().is_some_and(|slots| {
        slots
            .iter()
            .any(|slot| slot["id"] == "hook" && slot["module_id"].is_null())
    }));
    assert!(plan.get("config").is_none(), "raw config leaked into plan");

    let response = route_request(
        state.clone(),
        authed_get_request(&session_uri("/inspect/topology.mmd", &server)),
    )
    .await
    .expect("mermaid response");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("text/plain; charset=utf-8")
    );
    let body = String::from_utf8(response_bytes(response).await.to_vec()).expect("utf8");
    assert!(body.starts_with("flowchart LR"));
    assert!(body.contains("Turn pipeline"));
    assert!(body.contains("workflow<br/>"));
    assert!(body.contains("Backends / post-turn"));
    assert!(body.contains("session_storage"));
    assert!(body.contains("ToolRegistry"));
    assert!(body.contains("selects modules"));
    assert!(!body.contains("Warnings"));

    let response = route_request(
        state.clone(),
        authed_get_request(&session_uri("/inspect/topology.map", &server)),
    )
    .await
    .expect("map response");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("text/plain; charset=utf-8")
    );
    let body = String::from_utf8(response_bytes(response).await.to_vec()).expect("utf8");
    assert!(body.starts_with("Proteus topology map"));
    assert!(body.contains("Slot/module map"));
    assert!(body.contains("ToolRegistry map"));

    let response = route_request(
        state.clone(),
        authed_get_request(&session_uri("/inspect/topology.runtime", &server)),
    )
    .await
    .expect("runtime response");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("text/plain; charset=utf-8")
    );
    let body = String::from_utf8(response_bytes(response).await.to_vec()).expect("utf8");
    assert!(body.starts_with("Proteus runtime path"));
    assert!(body.contains("Active product path"));
    assert!(body.contains("ToolRegistry"));

    let response = route_request(
        state,
        authed_get_request(&session_uri("/inspect/topology.runtime.mmd", &server)),
    )
    .await
    .expect("runtime mermaid response");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("text/plain; charset=utf-8")
    );
    let body = String::from_utf8(response_bytes(response).await.to_vec()).expect("utf8");
    assert!(body.starts_with("flowchart LR"));
    assert!(body.contains("ToolRegistry"));
    assert!(body.contains("Final output"));
    server.shutdown().await;
}

#[tokio::test]
async fn event_stream_flushes_initial_heartbeat() {
    let (state, server, _config_dir) = test_state().await;
    let request = Request::builder()
        .method(Method::GET)
        .uri(session_uri("/events?token=session-secret", &server))
        .header(ORIGIN, "http://127.0.0.1:1430")
        .body(empty_body())
        .expect("request");

    let response = route_request(state, request).await.expect("response");

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("text/event-stream")
    );

    let mut body = response.into_body();
    let frame = tokio::time::timeout(Duration::from_secs(1), body.frame())
        .await
        .expect("SSE should flush a first frame")
        .expect("SSE body should stay open")
        .expect("SSE frame should be valid");
    assert_eq!(
        frame.data_ref().expect("heartbeat should be data"),
        &Bytes::from_static(b": connected\n\n")
    );
    drop(body);
    server.shutdown().await;
}
