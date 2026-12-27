use super::*;
use crate::domain::{HostedToolConfig, ToolSafety, ToolSurface, WebSearchHostedToolConfig};

#[test]
fn truncate_utf8_adds_visible_notice_within_limit() {
    // The second truncation of an already bounded tool result must retain its
    // final diagnostic, including under the real Core output budget.
    for (middle_bytes, limit) in [(112, 80), (250_000, DEFAULT_MAX_OUTPUT_BYTES)] {
        let original = format!("HEAD{}TAIL", "a".repeat(middle_bytes));
        let expected_bytes = original.len();
        let (output, truncated, original_bytes) = truncate_utf8(original, limit, "output");
        assert!(truncated);
        assert_eq!(original_bytes, expected_bytes);
        assert!(output.len() <= limit);
        assert!(output.starts_with("HEAD"), "{output}");
        assert!(output.ends_with("TAIL"));
        assert!(output.contains("[tool output truncated:"));
        assert!(output.contains(&format!("of {expected_bytes} bytes")));
    }
}

#[test]
fn truncate_utf8_preserves_character_boundaries() {
    let original = format!("🙂HEAD{}TAIL🙂", "й".repeat(80));
    for limit in [0, 1, 32, 96, 97] {
        let (output, truncated, original_bytes) = truncate_utf8(original.clone(), limit, "error");
        assert!(truncated);
        assert_eq!(original_bytes, original.len());
        assert!(output.len() <= limit);
        if limit >= 96 {
            assert!(output.starts_with("🙂HEAD"));
            assert!(output.ends_with("TAIL🙂"));
            assert!(output.contains("[tool error truncated:"));
        }
    }
}

#[test]
fn normalized_output_and_error_keep_exact_notices_and_compact_capacity() {
    let output = format!("first {} last", "a".repeat(400_000));
    let error = format!("first {} last", "🦀a".repeat(80_000));
    let mut result = ToolResult::error("tool".into(), error.clone());
    result.output = output.clone();
    result.metadata = json!({"fixture":"retain"});
    let result = BoundTools::truncate_result(result);

    fn check(text: &str, original: &str, kind: &str, omitted: usize, head: usize, tail: usize) {
        assert_eq!(
            text,
            format!(
                "{}\n[tool {kind} truncated: omitted {omitted} of {} bytes]\n{}",
                &original[..head],
                original.len(),
                &original[original.len() - tail..],
            )
        );
        assert!(text.len() <= DEFAULT_MAX_OUTPUT_BYTES);
    }
    check(&result.output, &output, "output", 200_068, 99_971, 99_972);
    let shortened_error = result.error.as_ref().unwrap();
    check(shortened_error, &error, "error", 200_069, 99_971, 99_971);
    assert_eq!(result.output.len(), result.output.capacity());
    assert_eq!(shortened_error.len(), shortened_error.capacity());
    assert_eq!(
        result.metadata,
        json!({
            "fixture":"retain",
            "output_truncated":true,"output_original_bytes":output.len(),
            "error_truncated":true,"error_original_bytes":error.len(),
            "max_output_bytes":DEFAULT_MAX_OUTPUT_BYTES,
        })
    );
    let exact = serde_json::to_vec(&result).unwrap();
    assert_eq!(
        serde_json::to_vec(&BoundTools::truncate_result(result)).unwrap(),
        exact
    );
}

#[test]
fn interactive_ask_keeps_local_tool_visible_but_hides_provider_hosted_tool() {
    let local = ToolSpec::new(
        "shell",
        "Run a command",
        json!({ "type": "object" }),
        ToolSafety::RunsCommands,
    );
    let hosted = ToolSpec::new(
        "web_search",
        "Search the web",
        json!({ "type": "object" }),
        ToolSafety::Network,
    )
    .with_surface(ToolSurface::provider_hosted(HostedToolConfig::WebSearch {
        config: WebSearchHostedToolConfig::default(),
    }));
    let ask = || PolicyDecision::Ask {
        reason: "approval required".to_owned(),
    };
    assert!(visibility_decision_allows(&local, ask(), true));
    assert!(!visibility_decision_allows(&hosted, ask(), true));
    assert!(visibility_decision_allows(
        &hosted,
        PolicyDecision::Allow,
        false
    ));
}

#[tokio::test]
async fn process_tool_failures_keep_a_bounded_classification_in_the_result() {
    use crate::{
        contracts::{CancellationToken, PolicyVisibilityContext, Tool},
        core::HeadlessApprovalTransport,
        process_adapters::{ProcessInvocationError, ProcessInvocationFailure},
    };
    use proteus_module_protocol::{ProcessModuleRpcError, v1::ComponentFailure};

    struct Fixture;
    #[async_trait::async_trait]
    impl Tool for Fixture {
        fn spec(&self) -> ToolSpec {
            ToolSpec::new(
                "report_failure",
                "Report a fixture outcome",
                json!({ "type": "object" }),
                ToolSafety::ReadOnly,
            )
        }

        async fn invoke(&self, call: &ToolCall, _: ToolContext) -> Result<ToolResult> {
            use ProcessInvocationFailure as Failure;
            let failure = match call.args["case"].as_str().unwrap() {
                "module_error" => Failure::Module(
                    ProcessModuleRpcError::new(-32_000, "fixture refused")
                        .with_data(json!({ "internal_detail": "stay before result boundary" })),
                ),
                "component_lost" => Failure::ComponentLost(ComponentFailure::ProcessExit),
                "frame_too_large" => Failure::FrameTooLarge {
                    bytes: 101,
                    max_frame_bytes: 100,
                },
                "timed_out" => Failure::TimedOut,
                "canceled" => Failure::Canceled,
                "ordinary_error" => anyhow::bail!("ordinary tool error"),
                "tool_result" => {
                    return Ok(ToolResult::error(call.id.clone(), "fixture command failed")
                        .with_metadata(json!({ "exit_code": 2 })));
                }
                _ => unreachable!(),
            };
            Err(ProcessInvocationError::new("fixture", "invoke", failure).into())
        }
    }

    struct Allow;
    impl ApprovalPolicy for Allow {
        fn evaluate(&self, _: &ToolCall, _: &PolicyContext) -> PolicyDecision {
            PolicyDecision::Allow
        }

        fn evaluate_visibility(&self, _: &PolicyVisibilityContext) -> PolicyDecision {
            PolicyDecision::Allow
        }
    }

    let workspace = tempfile::tempdir().unwrap();
    let mut registry = ToolRegistry::new();
    registry.register(Fixture).unwrap();
    let tools = BoundTools::new(
        registry,
        Arc::new(Allow),
        Arc::new(HeadlessApprovalTransport),
        Arc::default(),
        ToolExecutionBinding::detached(ExecutionScope::fresh(CancellationToken::new())),
    );
    for (outcome, expected, error_text) in [
        (
            "module_error",
            json!({ "kind": "module_error", "rpc_code": -32_000 }),
            "JSON-RPC error -32000: fixture refused",
        ),
        (
            "component_lost",
            json!({ "kind": "component_lost" }),
            "lost its component: ProcessExit",
        ),
        (
            "frame_too_large",
            json!({ "kind": "frame_too_large", "bytes": 101, "max_frame_bytes": 100 }),
            "request of 101 bytes",
        ),
        ("timed_out", json!({ "kind": "timed_out" }), "timed out"),
        ("canceled", json!({ "kind": "canceled" }), "was canceled"),
        ("ordinary_error", Value::Null, "ordinary tool error"),
        ("tool_result", Value::Null, "fixture command failed"),
    ] {
        let result = tools
            .execute(
                workspace.path().to_path_buf(),
                ToolCall::new(outcome, "report_failure", json!({ "case": outcome })),
            )
            .await
            .unwrap();
        assert!(!result.ok);
        assert!(result.error.as_deref().unwrap().contains(error_text));
        assert_eq!(result.metadata["process_failure"], expected, "{outcome}");
        assert_eq!(
            result.metadata["exit_code"].as_i64(),
            (outcome == "tool_result").then_some(2)
        );
        assert!(!result.metadata.to_string().contains("internal_detail"));
    }
}
