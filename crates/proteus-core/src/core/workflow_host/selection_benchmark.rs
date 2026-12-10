//! Explicit warm workflow + policy process probe; excluded from normal tests.
use super::*;
use crate::{
    contracts::{
        ApprovalPolicy, CancellationToken, ExecutionContext, ExecutionScope,
        PROCESS_POLICY_CONTRACT_VERSION, PROCESS_WORKFLOW_CONTRACT_VERSION, PolicyContext,
        PolicyVisibilityContext, Tool, ToolContext, ToolRegistry, Workflow,
        WorkflowExecutionContext,
    },
    domain::{PermissionMode, PolicyDecision, ToolSafety},
    process_adapters::{
        ProcessApprovalPolicy, ProcessComponentConfig, ProcessComponentLauncher,
        ProcessWorkflowAdapter,
    },
};
use async_trait::async_trait;
use proteus_contracts::standard_process_authority::PROCESS_CONTRACT_AUTHORITIES;
use proteus_module_protocol::{ProcessComponentBinding, ProcessExportBinding};
use serde_json::json;
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};

struct CountedPolicy {
    inner: ProcessApprovalPolicy,
    visibility: AtomicUsize,
}

impl ApprovalPolicy for CountedPolicy {
    fn evaluate(&self, _: &ToolCall, _: &PolicyContext) -> PolicyDecision {
        panic!("selection probe must not authorize execution")
    }

    fn evaluate_visibility(&self, context: &PolicyVisibilityContext) -> PolicyDecision {
        self.visibility.fetch_add(1, Ordering::Relaxed);
        self.inner.evaluate_visibility(context)
    }
}

struct SchemaTool(ToolSpec);

#[async_trait]
impl Tool for SchemaTool {
    fn spec(&self) -> ToolSpec {
        self.0.clone()
    }

    async fn invoke(&self, _: &ToolCall, _: ToolContext) -> Result<ToolResult> {
        panic!("selection probe must not invoke tools")
    }
}

fn policy(workspace: &Path) -> Arc<CountedPolicy> {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/performance/tool-registry/policy.py");
    let config: ProcessComponentConfig = serde_json::from_value(json!({
        "command":"python3", "args":["-B",fixture], "handshake_timeout_ms":3000,
        "exports":{"policy":{"perf.policy":{"timeout_ms":3000}}}
    }))
    .unwrap();
    let binding = ProcessComponentBinding::new(
        "perf.policy",
        [ProcessExportBinding::new(
            "policy",
            "perf.policy",
            PROCESS_POLICY_CONTRACT_VERSION,
            json!({}),
        )
        .unwrap()],
        PROCESS_CONTRACT_AUTHORITIES,
    )
    .unwrap();
    let launcher = ProcessComponentLauncher::new(config, binding).unwrap();
    Arc::new(CountedPolicy {
        inner: ProcessApprovalPolicy::new(
            launcher.export("policy", "perf.policy").unwrap(),
            workspace,
        )
        .unwrap(),
        visibility: AtomicUsize::new(0),
    })
}

fn workflow(workspace: &Path, variant: &str) -> ProcessWorkflowAdapter {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/performance/tool-selection/workflow.py");
    let config: ProcessComponentConfig = serde_json::from_value(json!({
        "command":"python3", "args":["-B",fixture], "handshake_timeout_ms":3000,
        "exports":{"workflow":{"perf.selection":{"timeout_ms":30000}}}
    }))
    .unwrap();
    let binding = ProcessComponentBinding::new(
        "perf.selection",
        [ProcessExportBinding::new(
            "workflow",
            "perf.selection",
            PROCESS_WORKFLOW_CONTRACT_VERSION,
            json!({"variant":variant}),
        )
        .unwrap()],
        PROCESS_CONTRACT_AUTHORITIES,
    )
    .unwrap();
    let launcher = ProcessComponentLauncher::new(config, binding).unwrap();
    ProcessWorkflowAdapter::new(
        launcher.export("workflow", "perf.selection").unwrap(),
        workspace,
        30000,
    )
    .unwrap()
}

fn parameter(name: &str, default: usize) -> usize {
    let value = std::env::var(name).map_or(default, |value| value.parse().unwrap());
    assert!(value > 0 && value <= 10000);
    value
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "explicit timing probe; real workflow and policy RPC, no model/storage/UI"]
async fn selection_process_policy_cost() {
    let variant = std::env::var("PROTEUS_SELECTION_VARIANT").unwrap();
    let baseline = match variant.as_str() {
        "baseline" => true,
        "candidate" => false,
        _ => panic!("unknown benchmark variant"),
    };
    let iterations = parameter("PROTEUS_SELECTION_ITERATIONS", 5);
    let samples = parameter("PROTEUS_SELECTION_SAMPLES", 3);
    for size in [16, 64, 256] {
        let workspace = tempfile::tempdir().unwrap();
        let policy = policy(workspace.path());
        let workflow = workflow(workspace.path(), &variant);
        let mut registry = ToolRegistry::new();
        for i in 0..size {
            registry.register(SchemaTool(ToolSpec::new(
                format!("probe_{i:04}"),
                "representative schema ".repeat(16),
                json!({"type":"object","properties":{"query":{"type":"string","description":"query ".repeat(32)}},"required":["query"],"additionalProperties":false}),
                ToolSafety::ReadOnly,
            ))).unwrap();
        }
        let ctx = WorkflowInvocationContext::Execution(WorkflowExecutionContext {
            execution: ExecutionContext::new(
                ExecutionScope::fresh(CancellationToken::new()),
                0,
                None,
                registry,
                policy.clone(),
                Arc::new(crate::core::HeadlessApprovalTransport),
            ),
            context: Arc::new(crate::stubs::EmptyContextBuilder),
            model_ref: None,
            reasoning: Default::default(),
            instructions: vec![],
            context_timeout_ms: 1000,
            intent: None,
            permission_mode: PermissionMode::Normal,
        });
        let task = AgentTask::new(size.to_string(), workspace.path().to_owned());
        let warm = workflow
            .run(task.clone(), vec![], ctx.clone())
            .await
            .unwrap();
        let expected = warm.output.metadata.clone();
        assert_eq!(expected["selected"], size);
        assert_eq!(expected["candidates"], size);
        assert_eq!(expected["has_hidden"], false);
        assert_eq!(expected["selection_callbacks"], 1);
        assert_eq!(expected["visibility_callbacks"], usize::from(baseline));
        for sample in 0..samples {
            let before = policy.visibility.load(Ordering::Relaxed);
            let started = Instant::now();
            for _ in 0..iterations {
                let output = workflow
                    .run(task.clone(), vec![], ctx.clone())
                    .await
                    .unwrap();
                assert_eq!(output.output.text, "selection completed");
                assert_eq!(output.output.metadata, expected);
                assert!(output.new_messages.is_empty());
            }
            let elapsed = started.elapsed().as_nanos();
            let visibility = policy.visibility.load(Ordering::Relaxed) - before;
            assert_eq!(visibility, iterations * size * if baseline { 2 } else { 1 });
            println!(
                "SELECTION_POLICY_BENCH {}",
                json!({
                    "variant":variant, "tools":size, "sample":sample, "iterations":iterations,
                    "nanoseconds":elapsed, "visibility_rpc":visibility,
                    "selection_callbacks":iterations,
                    "extra_visibility_callbacks":iterations * usize::from(baseline),
                    "response_body_bytes_per_invocation":expected["response_body_bytes"],
                    "semantics_exact":true,
                    "boundary":"warm Python workflow and policy v3 RPC; real Core dispatcher and selection; no model, tool invoke, journal or UI"
                })
            );
        }
    }
}
