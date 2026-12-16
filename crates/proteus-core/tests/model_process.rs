use futures_util::StreamExt;
use proteus_contracts::{
    contracts::{Model, ProcessModelDescriptor},
    domain::{ContextChunk, ContextRenderMode, ModelRef},
    model_standard::{
        CanonicalMessage, CanonicalModelRequest, CanonicalModelResponse, ContentPart, FinishReason,
        MessageRole, ModelCapabilities, ModelStreamEvent, TokenUsage,
    },
};
use proteus_core::core::{
    AppConfig, HeadlessApprovalTransport, ModelExecutionBinding, ModuleCatalog, RuntimeRegistry,
};
use serde_json::{Value, json};
use std::{path::Path, sync::Arc, time::Duration};
#[path = "model_process/features.rs"]
mod features;
#[path = "model_process/input_estimate.rs"]
mod input_estimate;
#[path = "model_process/quota.rs"]
mod quota;

fn request(id: &str) -> CanonicalModelRequest {
    CanonicalModelRequest::new(
        ModelRef::new(id, "fixture"),
        vec![CanonicalMessage::text(MessageRole::User, "hello")],
    )
}

fn response() -> CanonicalModelResponse {
    static RESPONSE: std::sync::OnceLock<CanonicalModelResponse> = std::sync::OnceLock::new();
    RESPONSE
        .get_or_init(|| {
            CanonicalModelResponse::new(
                CanonicalMessage::text(MessageRole::Assistant, "hello"),
                vec![],
                FinishReason::Stop,
            )
            .with_provider_metadata(json!({"opaque": {"id": "must-survive"}}))
        })
        .clone()
}

fn settings() -> Value {
    json!({
        "descriptor": ProcessModelDescriptor { adapter_id: "independent-model".into(),
            capabilities: ModelCapabilities::basic_text_and_tools().with_streaming(true), hosted_tools: vec![], session_options: vec![], },
        "events": [{"TextDelta": {"message_id": response().messages[0].id, "phase": null, "text": "hello"}}],
        "terminal": {"kind": "response", "response": response()}
    })
}

fn config(id: &str, settings: Value) -> AppConfig {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/process_model.py");
    serde_json::from_value(json!({
        "active_provider": "fixture", "providers": {"fixture": {"provider": id, "model": "fixture", "stream": true}},
        "components": {"independent": {"command": "python3", "args": ["-B", fixture],
            "exports": {"model": {id: {"timeout_ms": 10_000}}}}},
        "module_config": {"model": {id: settings}}
    })).unwrap()
}

fn model(config: &AppConfig, cwd: &Path) -> anyhow::Result<Arc<dyn Model>> {
    ModuleCatalog::from_config(config)?.build_model_adapter(&config.active_model_config()?, cwd)
}

#[tokio::test]
async fn arbitrary_model_exports_preserve_exact_canonical_request_stream_and_terminal() {
    let cwd = tempfile::tempdir().unwrap();
    for id in ["python_a", "unrelated_b"] {
        let usage = TokenUsage::new(10, 3);
        let events = vec![
            ModelStreamEvent::TextDelta {
                message_id: response().messages[0].id,
                phase: None,
                text: "hello".into(),
            },
            ModelStreamEvent::ReasoningDelta {
                message_id: response().messages[0].id,
                text: "readable reasoning".into(),
            },
            ModelStreamEvent::ReasoningSummaryDelta {
                text: "summary".into(),
            },
            ModelStreamEvent::Usage { usage },
            ModelStreamEvent::Done {
                finish_reason: FinishReason::Stop,
            },
        ];
        let mut settings = settings();
        let catalog = json!({"models": [{"id": format!("{id}-discovered"),
            "display_name": "External", "description": null, "hidden": true,
            "reasoning_efforts": ["high", "future"], "default_reasoning_effort": "future"}]});
        settings["catalog"] = catalog.clone();
        settings["events"] = json!(events);
        let mut input = request(id);
        input.messages.push(CanonicalMessage::new(
            MessageRole::User,
            vec![
                ContentPart::Context {
                    chunk: ContextChunk::new("external", "exact context\n")
                        .with_render_mode(ContextRenderMode::Verbatim),
                },
                ContentPart::Context {
                    chunk: ContextChunk::new("search", "annotated context"),
                },
            ],
        ));
        settings["expected_input"] = json!({"request": input, "stream": true});
        let adapter = model(&config(id, settings), cwd.path()).unwrap();
        assert_eq!(adapter.id(), "independent-model");
        assert_eq!(
            serde_json::to_value(adapter.catalog().await.unwrap().unwrap()).unwrap(),
            catalog
        );
        assert!(
            adapter
                .capabilities(&request(id).model)
                .unwrap()
                .supports_streaming
        );
        let mut stream = adapter.stream(input).await.unwrap();
        let mut actual = Vec::new();
        while let Some(event) = stream.next().await {
            actual.push(event.unwrap());
        }
        let mut expected = events;
        expected.push(ModelStreamEvent::Response {
            response: response(),
        });
        assert_eq!(actual, expected);
    }
}

#[tokio::test]
async fn long_stream_is_not_limited_by_host_work_callback_budget() {
    let cwd = tempfile::tempdir().unwrap();
    let mut settings = settings();
    settings["repeat"] = json!(600); // exceeds the broker's 256 host-work callback budget
    let adapter = model(&config("long", settings), cwd.path()).unwrap();
    let mut stream = adapter.stream(request("long")).await.unwrap();
    let mut count = 0;
    while let Some(event) = stream.next().await {
        if matches!(event.unwrap(), ModelStreamEvent::TextDelta { .. }) {
            count += 1;
        }
    }
    assert_eq!(count, 600);
}

#[tokio::test]
async fn protocol_faults_crashes_and_provider_errors_are_not_success() {
    let cwd = tempfile::tempdir().unwrap();
    for mode in ["bad_sequence", "bad_count", "crash", "forbidden"] {
        let mut settings = settings();
        settings["mode"] = json!(mode);
        let adapter = model(&config(mode, settings), cwd.path()).unwrap();
        assert!(
            adapter.complete(request(mode)).await.is_err(),
            "mode {mode}"
        );
    }
    for kind in ["stream_error", "request_error"] {
        let mut settings = settings();
        let failure = proteus_contracts::model_standard::ModelFailure::new(
            proteus_contracts::model_standard::ModelFailureKind::StreamDisconnected,
            "provider-error",
        )
        .with_completed_messages(vec![CanonicalMessage::new(
            MessageRole::Assistant,
            vec![ContentPart::ToolCall {
                call: proteus_contracts::domain::ToolCall::new(
                    "external_call",
                    "external_tool",
                    json!({"value": 1}),
                ),
            }],
        )]);
        settings["terminal"] = json!({"kind": kind, "failure": failure});
        let adapter = model(&config(kind, settings), cwd.path()).unwrap();
        let mut stream = adapter.stream(request(kind)).await.unwrap();
        assert!(matches!(
            stream.next().await.unwrap().unwrap(),
            ModelStreamEvent::TextDelta { .. }
        ));
        let event = stream.next().await.unwrap();
        if kind == "stream_error" {
            assert_eq!(event.unwrap(), ModelStreamEvent::Error { failure });
        } else {
            let error = event.unwrap_err();
            assert_eq!(error.to_string(), "provider-error");
            assert_eq!(
                error
                    .downcast_ref::<proteus_contracts::model_standard::ModelFailure>()
                    .unwrap(),
                &failure
            );
        }
    }
}

#[tokio::test]
async fn invalid_descriptors_and_response_shapes_fail_at_the_host_boundary() {
    let cwd = tempfile::tempdir().unwrap();
    let mut invalid = settings();
    invalid["descriptor"]["adapter_id"] = json!("");
    assert!(model(&config("bad", invalid), cwd.path()).is_err());
    let mut invalid = settings();
    invalid["descriptor"]["unknown"] = json!(true);
    assert!(model(&config("bad", invalid), cwd.path()).is_err());
    let mut invalid = settings();
    invalid["terminal"]["response"]["messages"] = json!([]);
    let registry =
        RuntimeRegistry::from_config(&config("bad", invalid), cwd.path().to_path_buf()).unwrap();
    let execution = registry
        .execution_context(
            ModelExecutionBinding::detached(proteus_contracts::contracts::ExecutionScope::fresh(
                Default::default(),
            )),
            Arc::new(HeadlessApprovalTransport),
            proteus_contracts::domain::PermissionMode::Normal,
        )
        .unwrap();
    assert!(
        execution
            .require_model()
            .unwrap()
            .complete(request("bad"))
            .await
            .unwrap_err()
            .to_string()
            .contains("model protocol error")
    );
}

async fn marker_is(marker: &Path, expected: &str) {
    marker_is_one_of(marker, &[expected]).await;
}

async fn marker_is_one_of(marker: &Path, expected: &[&str]) {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if std::fs::read_to_string(marker)
                .ok()
                .as_deref()
                .is_some_and(|text| expected.contains(&text))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "worker marker {:?}, expected {expected:?}",
            std::fs::read_to_string(marker)
        )
    });
}

#[tokio::test]
async fn dropped_unpolled_stream_cancels_without_killing_sibling_export() {
    drop_stream_while_provider_waits(false).await;
}

#[tokio::test]
async fn dropped_polled_stream_cancels_without_killing_sibling_export() {
    drop_stream_while_provider_waits(true).await;
}

async fn drop_stream_while_provider_waits(poll_stream: bool) {
    let cwd = tempfile::tempdir().unwrap();
    let marker = cwd.path().join("cancel");
    let mut pending = settings();
    pending["mode"] = json!("wait");
    pending["marker"] = json!(marker);
    let pid_marker = cwd.path().join("pid");
    pending["pid_marker"] = json!(pid_marker);
    pending["events"] = json!([]);
    let mut cfg = config("pending", pending);
    let mut component = serde_json::to_value(cfg.components.get("independent").unwrap()).unwrap();
    component["exports"]["model"]["sibling"] = json!({});
    cfg.components.insert(
        "independent".into(),
        serde_json::from_value(component).unwrap(),
    );
    cfg.module_config
        .get_mut("model")
        .unwrap()
        .insert("sibling".into(), settings());
    let catalog = ModuleCatalog::from_config(&cfg).unwrap();
    let adapter = catalog
        .build_model_adapter(&cfg.active_model_config().unwrap(), cwd.path())
        .unwrap();
    let mut sibling_config = cfg.active_model_config().unwrap();
    sibling_config.provider = "sibling".into();
    let sibling = catalog
        .build_model_adapter(&sibling_config, cwd.path())
        .unwrap();
    let mut stream = adapter.stream(request("pending")).await.unwrap();
    marker_is(&marker, "started").await;
    if poll_stream {
        // No events and no terminal until cancel. Polling next must also
        // poll handle.result(), which moves the receiver into its future.
        let mut next = Box::pin(stream.next());
        assert!(futures_util::poll!(&mut next).is_pending());
    }
    drop(stream);
    marker_is(&marker, "canceled").await;
    assert_eq!(
        sibling.complete(request("sibling")).await.unwrap(),
        response()
    );
    assert_eq!(
        std::fs::read_to_string(pid_marker).unwrap().lines().count(),
        1
    );
}

#[tokio::test]
async fn slow_consumer_is_backpressured_and_drop_releases_callback() {
    let cwd = tempfile::tempdir().unwrap();
    let marker = cwd.path().join("backpressure");
    let mut settings = settings();
    settings["repeat"] = json!(100);
    settings["marker"] = json!(marker);
    let adapter = model(&config("slow", settings), cwd.path()).unwrap();
    let mut stream = adapter.stream(request("slow")).await.unwrap();
    assert!(stream.next().await.unwrap().is_ok());
    let marker_text = || {
        std::fs::read_to_string(&marker)
            .unwrap_or_else(|error| panic!("cannot read backpressure marker {marker:?}: {error}"))
    };
    let acknowledged_count = |text: &str| {
        assert!(
            !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()),
            "expected numeric acknowledgement marker before stream drop, got {text:?}"
        );
        let count = text
            .parse::<usize>()
            .unwrap_or_else(|error| panic!("invalid acknowledgement count {text:?}: {error}"));
        assert!(
            count > 0,
            "acknowledgement count must be positive, got {text:?}"
        );
        count
    };
    // Receiving the first event does not prove host.model.emit has returned in the worker.
    // Wait only for that acknowledgement; terminal or malformed states must fail.
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let text = marker_text();
            if text != "started" {
                acknowledged_count(&text);
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "worker did not publish an acknowledgement within 3 seconds; marker {:?}",
            marker_text()
        )
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    // Observe the current count, not the first acknowledged value.
    let count = acknowledged_count(&marker_text());
    assert!(
        count <= 2,
        "unbounded streaming: {count} acknowledged events"
    );
    drop(stream);
    // The callback can receive cancellation/consumer closure before the worker
    // reader processes $/cancelRequest. Both paths stop the invocation.
    marker_is_one_of(&marker, &["canceled", "consumer_closed"]).await;
}

#[test]
fn model_requires_explicit_export_and_old_profile_settings_are_rejected() {
    let catalog = ModuleCatalog::new();
    assert!(
        catalog
            .build_model_adapter(&Default::default(), Path::new("."))
            .is_err()
    );
    let error = serde_json::from_value::<AppConfig>(json!({
        "active_provider": "fake", "providers": {"fake": {"provider_config": {}}}
    }))
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("unknown field `provider_config`")
    );
}

#[tokio::test]
async fn model_export_deadline_cancels_the_worker_invocation() {
    let cwd = tempfile::tempdir().unwrap();
    let marker = cwd.path().join("timeout");
    let mut pending = settings();
    pending["mode"] = json!("wait");
    pending["events"] = json!([]);
    pending["marker"] = json!(marker);
    let mut cfg = config("timeout", pending);
    let mut component = serde_json::to_value(cfg.components.get("independent").unwrap()).unwrap();
    component["exports"]["model"]["timeout"]["timeout_ms"] = json!(150);
    cfg.components.insert(
        "independent".into(),
        serde_json::from_value(component).unwrap(),
    );
    let adapter = model(&cfg, cwd.path()).unwrap();
    let error = adapter.complete(request("timeout")).await.unwrap_err();
    assert!(format!("{error:#}").contains("timed out"), "{error:#}");
    marker_is(&marker, "canceled").await;
}

#[tokio::test]
async fn external_catalog_drives_selection_and_rejects_invalid_metadata() {
    use proteus_core::app_server::AgentAppServer;
    let cwd = tempfile::tempdir().unwrap();
    let catalog = json!({"models": [
        {"id": "first", "display_name": "First", "description": null, "hidden": false,
            "reasoning_efforts": ["high", "ultra"], "default_reasoning_effort": "high"},
        {"id": "second", "display_name": "Second", "description": null, "hidden": true,
            "reasoning_efforts": ["none", "low"], "default_reasoning_effort": "low"}
    ]});
    let mut settings = settings();
    settings["catalog"] = catalog.clone();
    settings["descriptor"]["capabilities"]["supports_reasoning_config"] = json!(true);
    let mut config = config("arbitrary", settings.clone());
    config.providers.get_mut("fixture").unwrap().model = "first".into();
    let server = AgentAppServer::launch(config, cwd.path().to_path_buf(), None)
        .await
        .unwrap();
    server
        .set_reasoning_effort(Some("ultra".into()))
        .await
        .unwrap();
    let summary = server.config_summary().await;
    assert_eq!(summary["model_options"].as_array().unwrap().len(), 2);
    assert_eq!(
        summary["reasoning"]["effort_options"],
        json!(["high", "ultra"])
    );
    assert!(summary["model_catalog_error"].is_null());
    server.set_model_name("second".into()).await.unwrap();
    let summary = server.config_summary().await;
    assert_eq!(summary["model"]["name"], "second");
    assert_eq!(summary["reasoning"]["effort"], "low");
    assert_eq!(
        summary["reasoning"]["effort_options"],
        json!(["none", "low"])
    );
    assert!(
        server
            .set_reasoning_effort(Some("ultra".into()))
            .await
            .is_err()
    );
    assert!(server.set_model_name("invented".into()).await.is_err());
    server
        .set_reasoning_effort(Some("none".into()))
        .await
        .unwrap();
    let summary = server.config_summary().await;
    assert_eq!(summary["reasoning"]["effort"], "none");
    assert_eq!(summary["reasoning"]["enabled"], false);
    server.shutdown().await;

    for malformed in [json!({"models": [{"id": "missing-fields"}]}), {
        let mut duplicate = catalog.clone();
        duplicate["models"][1]["id"] = json!("first");
        duplicate
    }] {
        settings["catalog"] = malformed;
        let adapter = model(&self::config("invalid", settings.clone()), cwd.path()).unwrap();
        assert!(adapter.catalog().await.is_err());
    }
}

#[tokio::test]
async fn one_export_describes_and_shapes_distinct_models_and_hosted_tools() {
    use proteus_contracts::domain::{
        HostedToolConfig, HostedToolKind, ToolSafety, ToolSpec, ToolSurface,
        WebSearchHostedToolConfig,
    };
    let cwd = tempfile::tempdir().unwrap();
    let hosted = ToolSpec::new("web_search", "search", json!({}), ToolSafety::Network)
        .with_surface(ToolSurface::provider_hosted(HostedToolConfig::WebSearch {
            config: WebSearchHostedToolConfig::default(),
        }));
    let small = ModelRef::new("multi", "small");
    let large = ModelRef::new("multi", "large");
    let small_caps = ModelCapabilities::empty().with_max_input_tokens(Some(128));
    let large_caps = ModelCapabilities::basic_text_and_tools()
        .with_max_input_tokens(Some(4096))
        .with_provider_hosted_tools(vec![HostedToolKind::WebSearch]);
    let mut setup = settings();
    setup["descriptors"] = json!({
        "fixture": setup["descriptor"].clone(),
        "small": ProcessModelDescriptor {adapter_id:"independent-model".into(), capabilities: small_caps.clone(), hosted_tools:vec![], session_options: vec![],},
        "large": ProcessModelDescriptor {adapter_id:"independent-model".into(), capabilities: large_caps.clone(), hosted_tools:vec![hosted.clone()], session_options: vec![],},
    });
    let mut small_request = request("multi");
    small_request.model = small.clone();
    let mut large_request = small_request.clone();
    large_request.model = large.clone();
    let mut expected_small = small_request.clone();
    expected_small.tools.clear();
    expected_small.tool_choice = proteus_contracts::domain::ToolChoice::None;
    expected_small.limits.max_input_tokens = Some(128);
    let mut expected_large = large_request.clone();
    expected_large.limits.max_input_tokens = Some(4096);
    expected_large.limits.max_output_tokens = Some(2048);
    setup["expected_inputs"] = json!({"small":{"request":expected_small,"stream":true}, "large":{"request":expected_large,"stream":true}});
    let cfg = config("multi", setup);
    let adapter = model(&cfg, cwd.path()).unwrap();
    assert_eq!(adapter.capabilities(&small).unwrap(), small_caps);
    assert_eq!(adapter.capabilities(&large).unwrap(), large_caps);
    assert!(
        adapter
            .capabilities(&ModelRef::new("multi", "unknown"))
            .is_err()
    );

    let registry = RuntimeRegistry::from_config(&cfg, cwd.path().into()).unwrap();
    for input in [small_request, large_request] {
        let ctx = registry
            .execution_context_for_model(
                ModelExecutionBinding::detached(
                    proteus_contracts::contracts::ExecutionScope::fresh(
                        proteus_contracts::contracts::CancellationToken::new(),
                    ),
                ),
                Arc::new(HeadlessApprovalTransport),
                proteus_contracts::domain::PermissionMode::Normal,
                Some(&input.model),
            )
            .unwrap();
        ctx.require_model().unwrap().complete(input).await.unwrap();
    }
    for (selected, has_hosted) in [(&small, false), (&large, true), (&small, false)] {
        let ctx = registry
            .execution_context_for_model(
                ModelExecutionBinding::detached(
                    proteus_contracts::contracts::ExecutionScope::fresh(
                        proteus_contracts::contracts::CancellationToken::new(),
                    ),
                ),
                Arc::new(HeadlessApprovalTransport),
                proteus_contracts::domain::PermissionMode::Normal,
                Some(selected),
            )
            .unwrap();
        assert_eq!(ctx.tools.get("web_search").is_some(), has_hosted);
    }
    let runtime = proteus_core::core::AgentRuntime::builder(cfg, cwd.path().into())
        .build_async()
        .await
        .unwrap();
    for (name, has_hosted) in [("small", false), ("large", true), ("small", false)] {
        runtime.set_model_name(name.into()).await.unwrap();
        assert_eq!(
            runtime
                .tool_entries()
                .await
                .iter()
                .any(|(_, spec)| spec.name == "web_search"),
            has_hosted
        );
    }
    assert!(runtime.set_model_name("unknown".into()).await.is_err());
    assert_eq!(runtime.model_ref().await.unwrap(), small);
    assert!(runtime.tool_entries().await.is_empty());
}
