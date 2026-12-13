use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use proteus_contracts::{
    contracts::{CancellationToken, ExecutionAttribution, Tool, ToolContext},
    domain::{
        ToolCall, ToolContent, ToolResult, ToolSafety, ToolSurface, new_call_id, new_execution_id,
    },
};
use proteus_core::core::{
    AppConfig, ConfiguredMcpServerConfig, ModuleCatalog, ProcessEnvironmentConfig,
};
use serde_json::{Value, json};

#[path = "mcp_client/background_gui.rs"]
mod background_gui;
#[path = "mcp_client/discovery.rs"]
mod discovery;
#[cfg(target_os = "linux")]
#[path = "mcp_client/sandbox.rs"]
mod sandbox;
#[path = "support/model.rs"]
mod test_model;

struct Fixture {
    dir: tempfile::TempDir,
    config: AppConfig,
    events: PathBuf,
    generations: PathBuf,
}

impl Fixture {
    fn new(timeout_ms: u64, max_response_bytes: Option<usize>) -> Self {
        Self::with_init_mode(timeout_ms, max_response_bytes, "ok")
    }

    fn with_init_mode(timeout_ms: u64, max_response_bytes: Option<usize>, init_mode: &str) -> Self {
        let dir = tempfile::tempdir().expect("fixture temp dir");
        let events = dir.path().join("events.log");
        let generations = dir.path().join("generations.log");
        let mut config = AppConfig::default();
        config.tools.enabled.clear();
        config.agent_control.surface = proteus_core::core::AgentControlSurface::None;
        config.tools.mcp_servers.push(ConfiguredMcpServerConfig {
            enabled: true,
            cwd: None,
            sandbox: Default::default(),
            name: "fixture".into(),
            command: "python3".into(),
            args: vec![server_path().display().to_string()],
            environment: ProcessEnvironmentConfig {
                env_allowlist: vec!["PATH".into()],
                env: BTreeMap::from([
                    ("MCP_FIXTURE_EVENT_LOG".into(), events.display().to_string()),
                    (
                        "MCP_FIXTURE_GENERATION_FILE".into(),
                        generations.display().to_string(),
                    ),
                    ("MCP_FIXTURE_INIT_MODE".into(), init_mode.into()),
                    ("MCP_LITERAL_ENV".into(), "literal-value".into()),
                ]),
            },
            protocol_version: "2025-11-25".into(),
            safety: ToolSafety::ReadOnly,
            supports_parallel_tool_calls: true,
            timeout_ms: Some(timeout_ms),
            max_response_bytes,
            metadata: Value::Null,
        });
        Self {
            dir,
            config,
            events,
            generations,
        }
    }

    fn registry(&self) -> anyhow::Result<proteus_contracts::contracts::ToolRegistry> {
        ModuleCatalog::from_config(&self.config)?
            .build_tools_for_inspection(&self.config, self.dir.path())
    }

    fn tool(
        &self,
        registry: &proteus_contracts::contracts::ToolRegistry,
        name: &str,
    ) -> Arc<dyn Tool> {
        registry
            .get(&format!("fixture__{name}"))
            .unwrap_or_else(|| panic!("missing discovered fixture tool {name}"))
    }

    fn lines(&self, path: &Path) -> Vec<String> {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(ToOwned::to_owned)
            .collect()
    }

    fn event_lines(&self) -> Vec<String> {
        self.lines(&self.events)
    }

    fn generation_count(&self) -> usize {
        self.lines(&self.generations).len()
    }
}

fn server_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/mcp_client/server.py")
}

fn context(cancellation: CancellationToken, cwd: &Path) -> ToolContext {
    let mut context = ToolContext::new(
        cwd.to_path_buf(),
        ExecutionAttribution::detached(new_execution_id()),
    );
    context.cancellation = cancellation;
    context
}

fn call(name: &str, args: Value) -> ToolCall {
    ToolCall::new(new_call_id(), format!("fixture__{name}"), args)
}

fn assert_echo_output(result: &ToolResult, label: &str, generation: u64) {
    let output: Value =
        serde_json::from_str(&result.text_or_status()).expect("model-visible structured echo");
    assert_eq!(output["label"], label);
    assert_eq!(output["generation"], generation);
    assert_eq!(output, result.metadata["structured_content"]);
}

async fn wait_for_delayed_write(fixture: &Fixture) -> String {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some(id) = fixture.event_lines().iter().find_map(|line| {
                line.strip_prefix("1:call_started:")?
                    .strip_suffix(":delay_write")
            }) {
                break id.to_owned();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("first MCP generation did not start the delayed write")
}

#[tokio::test]
async fn image_results_keep_pixels_out_of_text_even_with_structured_content() {
    let fixture = Fixture::new(2_000, None);
    let registry = fixture.registry().expect("discover MCP tools");
    let tool = fixture.tool(&registry, "echo");
    for mode in ["image_only", "image_text", "image_structured"] {
        let result = tool
            .invoke(
                &call("echo", json!({"label":mode,"mode":mode})),
                context(CancellationToken::new(), fixture.dir.path()),
            )
            .await
            .expect("MCP image result");
        assert!(result.ok);
        assert_eq!(
            result.content,
            [ToolContent::Image {
                mime_type: "image/png".into(),
                data: "aW1hZ2U=".into(),
            }]
        );
        match mode {
            "image_only" => assert!(result.output.is_empty()),
            "image_text" => assert_eq!(result.output, "echo:image_text:generation:1"),
            _ => assert_echo_output(&result, mode, 1),
        }
    }
}

#[tokio::test]
async fn discovery_paginates_and_persistent_calls_preserve_content_error_and_environment() {
    let fixture = Fixture::new(2_000, None);
    let registry = fixture.registry().expect("discover fixture MCP tools");
    assert_eq!(
        registry
            .specs()
            .into_iter()
            .map(|spec| spec.name)
            .collect::<Vec<_>>(),
        vec![
            "fixture__delay_write",
            "fixture__echo",
            "fixture__fail",
            "fixture__oversize",
        ]
    );

    let echo = fixture.tool(&registry, "echo");
    assert_eq!(
        echo.spec().surface,
        ToolSurface::Function {
            strict: false,
            output_schema: Some(json!({
                "type": "object",
                "properties": {
                    "label": {"type": "string"},
                    "generation": {"type": "integer"},
                    "literal_env": {"type": ["string", "null"]},
                    "optional_note": {"type": ["string", "null"]},
                },
                "additionalProperties": true,
            })),
        },
        "preserve the exact declared output schema, including nullable optional properties",
    );
    for name in ["fail", "delay_write"] {
        assert_eq!(
            fixture.tool(&registry, name).spec().surface,
            ToolSurface::function(),
            "absent/null MCP outputSchema stays None",
        );
    }
    assert_eq!(
        fixture.tool(&registry, "oversize").spec().surface,
        ToolSurface::Function {
            strict: false,
            output_schema: Some(json!({})),
        },
        "an explicitly declared empty schema is not absence",
    );
    let result = echo
        .invoke(
            &call("echo", json!({"label":"Привет"})),
            context(CancellationToken::new(), fixture.dir.path()),
        )
        .await
        .expect("echo call");
    assert!(result.ok);
    assert_echo_output(&result, "Привет", 1);
    assert_eq!(result.metadata["structured_content"]["label"], "Привет");
    assert_eq!(result.metadata["structured_content"]["generation"], 1);
    assert_eq!(result.metadata["structured_content"]["path_present"], true);
    assert_eq!(result.metadata["structured_content"]["home_present"], false);
    assert_eq!(
        result.metadata["structured_content"]["literal_env"],
        "literal-value"
    );

    for mode in [
        "structured_only",
        "null_structured",
        "text_only",
        "empty_structured",
    ] {
        let result = echo
            .invoke(
                &call("echo", json!({"label": mode, "mode": mode})),
                context(CancellationToken::new(), fixture.dir.path()),
            )
            .await
            .expect("MCP content variant");
        assert!(result.ok);
        assert!(result.error.is_none());
        match mode {
            "structured_only" => assert_echo_output(&result, mode, 1),
            "empty_structured" => {
                assert_eq!(result.text_or_status(), "{}");
                assert_eq!(result.metadata["structured_content"], json!({}));
            }
            _ => {
                assert_eq!(result.text_or_status(), format!("echo:{mode}:generation:1"));
                assert!(result.metadata["structured_content"].is_null());
            }
        }
    }

    let rpc_error = echo
        .invoke(
            &call("echo", json!({"mode":"rpc_error"})),
            context(CancellationToken::new(), fixture.dir.path()),
        )
        .await
        .expect_err("ordinary JSON-RPC error remains a call error");
    assert!(rpc_error.to_string().contains("ordinary fixture RPC error"));
    let after_rpc_error = echo
        .invoke(
            &call("echo", json!({"label":"after-rpc-error"})),
            context(CancellationToken::new(), fixture.dir.path()),
        )
        .await
        .expect("ordinary RPC error must preserve the connection");
    assert_echo_output(&after_rpc_error, "after-rpc-error", 1);

    let failure = fixture
        .tool(&registry, "fail")
        .invoke(
            &call("fail", json!({})),
            context(CancellationToken::new(), fixture.dir.path()),
        )
        .await
        .expect("isError remains a canonical tool result");
    assert!(!failure.ok);
    assert_eq!(failure.output, r#"{"kind":"expected"}"#);
    assert_eq!(failure.error.as_deref(), Some(failure.output.as_str()));
    assert_eq!(failure.metadata["structured_content"]["kind"], "expected");
    assert_eq!(
        fixture.generation_count(),
        1,
        "calls reuse discovered server"
    );

    let events = fixture.event_lines();
    assert_eq!(
        &events[..4],
        &["1:spawn", "1:initialize", "1:initialized", "1:list:first"]
    );
    assert!(events.iter().any(|line| line == "1:list:page-2"));
}

#[tokio::test]
async fn concurrent_calls_are_correlated_to_their_own_responses() {
    let fixture = Fixture::new(2_000, None);
    let registry = fixture.registry().expect("discover fixture MCP tools");
    let tool = fixture.tool(&registry, "echo");
    let slow_call = call("echo", json!({"label":"slow","delay_ms":150}));
    let fast_call = call("echo", json!({"label":"fast","delay_ms":10}));
    let slow = tool.invoke(
        &slow_call,
        context(CancellationToken::new(), fixture.dir.path()),
    );
    let fast = tool.invoke(
        &fast_call,
        context(CancellationToken::new(), fixture.dir.path()),
    );
    let (slow, fast) = tokio::join!(slow, fast);
    assert_echo_output(&slow.expect("slow response"), "slow", 1);
    assert_echo_output(&fast.expect("fast response"), "fast", 1);
    assert_eq!(fixture.generation_count(), 1);
}

#[tokio::test]
async fn cancellation_prevents_late_side_effect_and_next_use_starts_a_new_generation() {
    let fixture = Fixture::new(5_000, None);
    let registry = fixture.registry().expect("discover fixture MCP tools");
    let delayed = fixture.tool(&registry, "delay_write");
    let marker = fixture.dir.path().join("cancelled-side-effect");
    let cancellation = CancellationToken::new();
    let cancel = cancellation.clone();
    let delayed_call = call("delay_write", json!({"marker":marker,"delay_ms":800}));
    let invoke = delayed.invoke(&delayed_call, context(cancellation, fixture.dir.path()));
    let (result, id) = tokio::join!(invoke, async {
        let id = wait_for_delayed_write(&fixture).await;
        cancel.cancel();
        id
    });
    let error = result.expect_err("cancelled MCP call must fail");
    assert!(
        error.to_string().to_lowercase().contains("cancel"),
        "{error:#}"
    );
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert!(
        !marker.exists(),
        "cancelled call performed a late side effect"
    );
    assert_eq!(
        fixture.generation_count(),
        1,
        "cancel must not replay the call"
    );
    // The client attempts notification before terminating the generation.
    // The peer can be killed before its reader handles the queued notification.
    for event in fixture.event_lines() {
        if let Some(observed_id) = event.strip_prefix("1:cancel_notification:") {
            assert_eq!(observed_id, id, "cancel must target the admitted request");
        }
    }

    let restarted = fixture
        .tool(&registry, "echo")
        .invoke(
            &call("echo", json!({"label":"restart"})),
            context(CancellationToken::new(), fixture.dir.path()),
        )
        .await
        .expect("next explicit invocation restarts MCP generation");
    assert_echo_output(&restarted, "restart", 2);
    assert_eq!(fixture.generation_count(), 2);
}

#[tokio::test]
async fn dropping_an_in_flight_call_stops_its_generation_without_a_late_side_effect() {
    let fixture = Fixture::new(5_000, None);
    let registry = fixture.registry().expect("discover fixture MCP tools");
    let delayed = fixture.tool(&registry, "delay_write");
    let marker = fixture.dir.path().join("dropped-side-effect");
    let cwd = fixture.dir.path().to_path_buf();
    let task = tokio::spawn(async move {
        delayed
            .invoke(
                &call("delay_write", json!({"marker":marker,"delay_ms":800})),
                context(CancellationToken::new(), &cwd),
            )
            .await
    });
    wait_for_delayed_write(&fixture).await;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert!(
        !fixture.dir.path().join("dropped-side-effect").exists(),
        "dropped call performed a late side effect"
    );
    assert_eq!(
        fixture.generation_count(),
        1,
        "drop must not replay the call"
    );

    let restarted = fixture
        .tool(&registry, "echo")
        .invoke(
            &call("echo", json!({"label":"after-drop"})),
            context(CancellationToken::new(), fixture.dir.path()),
        )
        .await
        .expect("drop invalidates the old generation");
    assert_echo_output(&restarted, "after-drop", 2);
}

#[tokio::test]
async fn timeout_and_bounded_response_invalidate_the_generation_without_replay() {
    // The same deadline covers Python startup/discovery; keep the delayed
    // side effect well beyond it even on a machine compiling other crates.
    let fixture = Fixture::new(1_000, Some(4_096));
    let registry = fixture.registry().expect("discover fixture MCP tools");
    let marker = fixture.dir.path().join("timed-out-side-effect");
    let error = fixture
        .tool(&registry, "delay_write")
        .invoke(
            &call("delay_write", json!({"marker":marker,"delay_ms":2_000})),
            context(CancellationToken::new(), fixture.dir.path()),
        )
        .await
        .expect_err("MCP call must honor configured timeout");
    assert!(error.to_string().contains("1000ms"), "{error:#}");
    tokio::time::sleep(Duration::from_millis(2_200)).await;
    assert!(
        !marker.exists(),
        "timed-out call was replayed or completed late"
    );

    let oversized = fixture
        .tool(&registry, "oversize")
        .invoke(
            &call("oversize", json!({})),
            context(CancellationToken::new(), fixture.dir.path()),
        )
        .await
        .expect_err("oversized MCP response must be rejected");
    assert!(
        oversized.to_string().to_lowercase().contains("limit")
            || oversized.to_string().to_lowercase().contains("large")
            || oversized.to_string().to_lowercase().contains("exceeded"),
        "{oversized:#}"
    );

    let recovered = fixture
        .tool(&registry, "echo")
        .invoke(
            &call("echo", json!({"label":"after-errors"})),
            context(CancellationToken::new(), fixture.dir.path()),
        )
        .await
        .expect("next explicit call restarts after transport errors");
    assert!(fixture.generation_count() >= 3);
    assert_echo_output(
        &recovered,
        "after-errors",
        fixture.generation_count() as u64,
    );
    assert_eq!(
        fixture
            .event_lines()
            .iter()
            .filter(|line| line.contains(":call_started:") && line.ends_with(":delay_write"))
            .count(),
        1,
        "timed-out mutating call must not be replayed"
    );
}

#[tokio::test]
async fn malformed_or_unsupported_initialize_is_reported_without_registering_tools() {
    for mode in ["malformed", "wrong_version"] {
        let fixture = Fixture::with_init_mode(1_000, None, mode);
        let mut config = fixture.config.clone();
        config.active_provider = None;
        config.providers.clear();
        let server = proteus_core::app_server::AgentAppServer::launch(
            config,
            fixture.dir.path().to_owned(),
            None,
        )
        .await
        .unwrap();
        let snapshot = server.addons_snapshot().await;
        let state = snapshot
            .mcp_servers
            .iter()
            .find(|server| server.name == "fixture")
            .unwrap();
        assert!(state.tools.is_empty());
        let error = state
            .error
            .as_ref()
            .expect("invalid handshake must be reported");
        let rendered = error.to_lowercase();
        assert!(
            rendered.contains("initialize")
                || rendered.contains("protocol")
                || rendered.contains("deserialize"),
            "{mode}: {error}"
        );
        server.shutdown().await;
    }
}

#[tokio::test]
async fn discovered_mcp_tool_preserves_approval_and_structured_result_in_cold_history() {
    use proteus_contracts::contracts::OperationOwner;
    use proteus_contracts::{contracts::ApprovalCacheScope, domain::ToolCallResolution};
    use proteus_core::{
        app_server::AgentAppServer,
        core::{
            JOURNAL_FILE, JournalEntry, SessionStore, ToolCallRecordPhase, TurnSettlementStatus,
        },
    };

    let fixture = Fixture::new(2_000, None);
    let mut config = test_model::config();
    config.components.insert(
        "runtime".into(),
        serde_json::from_value(json!({
            "command": test_model::reference_module(),
            "exports": {
                "workflow":{"coding.single_loop":{}},
                "context":{"simple":{}},
                "policy":{"ask_write":{}}
            }
        }))
        .unwrap(),
    );
    config.modules.workflow = Some("coding.single_loop".into());
    config.modules.context = Some("simple".into());
    config.modules.policy = Some("ask_write".into());
    config.agent_control.surface = proteus_core::core::AgentControlSurface::None;
    config.tools.enabled.clear();
    let mut discovered_server = fixture.config.tools.mcp_servers[0].clone();
    discovered_server.safety = ToolSafety::RunsCommands;
    discovered_server
        .environment
        .env
        .insert("MCP_LITERAL_ENV".into(), "runtime".into());
    discovered_server
        .environment
        .env
        .insert("MCP_FIXTURE_CONTENT_MODE".into(), "structured_only".into());
    config.tools.mcp_servers.push(discovered_server);
    config.components.insert("test-model".into(), serde_json::from_value(json!({
        "command": "python3",
        "args": ["-B", Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tool_roundtrip_model.py"),
                 "fixture__echo"],
        "exports": {"model": {"fake": {}}}
    })).unwrap());
    config.module_config.get_mut("model").unwrap().insert("fake".into(), json!({
        "descriptor": proteus_contracts::contracts::ProcessModelDescriptor {
            adapter_id: "mcp-roundtrip".into(),
            capabilities: proteus_contracts::model_standard::ModelCapabilities::basic_text_and_tools(),
            hosted_tools: vec![], session_options: vec![],
        }
    }));
    config.event_log.path = fixture.dir.path().join("runtime-events.jsonl");
    config.app_server.approval_timeout_ms = 0;
    let config_path = fixture.dir.path().join("runtime-config.json");
    std::fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();

    let server =
        AgentAppServer::launch(config, fixture.dir.path().to_path_buf(), Some(&config_path))
            .await
            .expect("launch runtime");
    server.start_session().await.expect("start session");
    let sender = server.clone();
    let turn = tokio::spawn(async move {
        sender
            .send_user_message("call discovered MCP echo".into())
            .await
    });
    let approval = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(request) = server.pending_requests().await.approvals.into_iter().next() {
                break request;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("MCP approval request");
    assert_eq!(approval.call.name, "fixture__echo");
    server
        .respond_approval(
            approval.approval_id.as_ref(),
            true,
            None,
            ApprovalCacheScope::None,
        )
        .await
        .expect("approve MCP call");
    let output = turn.await.expect("turn task").expect("runtime MCP turn");
    let expected = json!({
        "label": "",
        "generation": 1,
        "path_present": true,
        "home_present": false,
        "literal_env": "runtime"
    });
    let expected_output = serde_json::to_string(&expected).unwrap();
    assert!(output.text.ends_with(&expected_output), "{}", output.text);

    let session_dir = server
        .session_dir_path()
        .expect("runtime session directory");
    server.shutdown().await;
    drop(server);
    let journal = session_dir.join(JOURNAL_FILE);
    let original_bytes = std::fs::read(&journal).unwrap();
    let cold = SessionStore::open(
        session_storage_fixture::storage(std::path::Path::new(".")),
        session_dir,
    )
    .unwrap()
    .load_projection()
    .unwrap();
    assert!(cold.unsettled_turns.is_empty());
    assert!(cold.interrupted_model_exchanges.is_empty());
    assert!(cold.unresolved_tool_calls.is_empty());
    let records = &cold.records;
    let mut opened = records
        .iter()
        .filter(|record| matches!(&record.entry, JournalEntry::TurnOpened(_)));
    let opening = opened.next().expect("MCP turn");
    assert!(opened.next().is_none());
    let turn_id = opening.turn_id.expect("persisted turn");
    let execution_id = opening.execution_id.expect("persisted execution");
    let phases = records
        .iter()
        .filter_map(|record| match &record.entry {
            JournalEntry::ToolCallRecorded(call) => {
                assert_eq!(call.call, approval.call);
                assert_eq!(record.turn_id, Some(turn_id));
                assert_eq!(record.execution_id, Some(execution_id));
                Some((&call.phase, record.session_seq))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    let [
        (
            ToolCallRecordPhase::Requested {
                owner: OperationOwner::Workflow,
            },
            request_seq,
        ),
        (ToolCallRecordPhase::ApprovalRequested { .. }, approval_seq),
        (
            ToolCallRecordPhase::Resolved {
                resolution: ToolCallResolution::Approved,
            },
            resolved_seq,
        ),
    ] = phases.as_slice()
    else {
        panic!("unexpected MCP tool phases: {phases:?}")
    };
    assert!(request_seq < approval_seq && approval_seq < resolved_seq);
    let mut results = records.iter().filter_map(|record| match &record.entry {
        JournalEntry::ToolResultRecorded(result) => Some((record, &result.result)),
        _ => None,
    });
    let (record, result) = results.next().expect("one persisted MCP result");
    assert!(results.next().is_none());
    assert_eq!(record.turn_id, Some(turn_id));
    assert_eq!(record.execution_id, Some(execution_id));
    assert!(*resolved_seq < record.session_seq);
    assert_eq!(result.call_id, approval.call.id);
    assert!(result.ok);
    assert_eq!(result.output, expected_output);
    assert_eq!(result.metadata["structured_content"], expected);
    let mut settlements = records.iter().filter_map(|record| match &record.entry {
        JournalEntry::TurnSettled(settled) => Some((record, settled)),
        _ => None,
    });
    let (settlement, settled) = settlements.next().expect("MCP turn outcome");
    assert!(settlements.next().is_none());
    assert_eq!(settlement.turn_id, Some(turn_id));
    assert!(record.session_seq < settlement.session_seq);
    assert_eq!(settled.status, TurnSettlementStatus::Success);
    assert!(settled.error.is_none());
    assert_eq!(settled.output.as_ref(), Some(&output));
    assert!(
        records.iter().any(|record| match &record.entry {
            JournalEntry::ModelRequestRecorded(model) =>
                model.request.messages.iter().any(|message| {
                    message.parts.iter().any(|part| {
                        matches!(
                            &part.payload,
                            proteus_contracts::model_standard::ContentPart::ToolResult { result }
                                if result.call_id == approval.call.id && result.ok && result.text_or_status() == expected_output
                                    && result.metadata["structured_content"] == expected
                        )
                    })
                }),
            _ => false,
        }),
        "structured-only result must reach the next canonical model request"
    );
    assert!(
        cold.history.iter().any(|message| {
            message.parts.iter().any(|part| {
                matches!(
                    &part.payload,
                    proteus_contracts::model_standard::ContentPart::ToolResult { result }
                        if result.call_id == approval.call.id && result.ok && result.output == expected_output
                )
            })
        }),
        "structured-only result must survive cold history readback"
    );
    assert_eq!(
        fixture
            .event_lines()
            .iter()
            .filter(|line| line.contains(":call_started:") && line.ends_with(":echo"))
            .count(),
        1,
        "the approved MCP call must run once",
    );
    assert_eq!(std::fs::read(journal).unwrap(), original_bytes);
}

#[path = "support/model.rs"]
mod session_storage_fixture;
