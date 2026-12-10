//! Explicit synthetic timing probe, excluded from normal tests.
use super::*;
use crate::{
    contracts::PROCESS_POLICY_CONTRACT_VERSION,
    process_adapters::{ProcessApprovalPolicy, ProcessComponentConfig, ProcessComponentLauncher},
};
use proteus_contracts::standard_process_authority::PROCESS_CONTRACT_AUTHORITIES;
use proteus_module_protocol::{ProcessComponentBinding, ProcessExportBinding};
use std::{
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
    time::Instant,
};

struct RpcPolicy {
    inner: ProcessApprovalPolicy,
    visibility: AtomicUsize,
    execution: AtomicUsize,
}
impl ApprovalPolicy for RpcPolicy {
    fn evaluate(&self, call: &ToolCall, context: &PolicyContext) -> PolicyDecision {
        self.execution.fetch_add(1, Ordering::Relaxed);
        self.inner.evaluate(call, context)
    }
    fn evaluate_visibility(&self, context: &PolicyVisibilityContext) -> PolicyDecision {
        self.visibility.fetch_add(1, Ordering::Relaxed);
        self.inner.evaluate_visibility(context)
    }
}
fn policy(workspace: &Path) -> Arc<RpcPolicy> {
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
    Arc::new(RpcPolicy {
        inner: ProcessApprovalPolicy::new(
            launcher.export("policy", "perf.policy").unwrap(),
            workspace,
        )
        .unwrap(),
        visibility: AtomicUsize::new(0),
        execution: AtomicUsize::new(0),
    })
}

struct EmptyTool {
    name: String,
    calls: Arc<AtomicUsize>,
}
#[async_trait]
impl Tool for EmptyTool {
    fn spec(&self) -> ToolSpec {
        let mut spec = ToolSpec::new(
            &self.name,
            "synthetic empty tool",
            json!({"type":"object"}),
            ToolSafety::ReadOnly,
        );
        spec.supports_parallel_tool_calls = true;
        spec
    }
    async fn invoke(&self, call: &ToolCall, _: ToolContext) -> Result<ToolResult> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        Ok(ToolResult::ok(call.id.clone(), "done"))
    }
}

fn parameter(name: &str, default: usize) -> usize {
    let value = std::env::var(name).map_or(default, |value| {
        value.parse().expect("integer benchmark setting")
    });
    assert!(value > 0 && value <= 10_000);
    value
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "explicit timing probe; real process policy, no model or storage"]
async fn batch_process_policy_cost() {
    let iterations = parameter("PROTEUS_BENCH_BATCH_ITERATIONS", 10);
    let samples = parameter("PROTEUS_BENCH_BATCH_SAMPLES", 3);
    for size in [16, 64, 256] {
        let workspace = tempfile::tempdir().unwrap();
        let policy = policy(workspace.path());
        let invocations = Arc::new(AtomicUsize::new(0));
        let mut registry = ToolRegistry::new();
        for i in 0..size {
            registry
                .register(EmptyTool {
                    name: format!("probe_{i:04}"),
                    calls: invocations.clone(),
                })
                .unwrap();
        }
        let host = host(registry, policy.clone());
        let task = AgentTask::new("policy IPC timing", workspace.path().to_owned());
        let first = "probe_0000";
        let last = format!("probe_{:04}", size - 1);
        let calls = || vec![call("first", first), call("last", &last)];
        let warm = host.execute_tools(task.clone(), calls()).await.unwrap();
        assert!(warm.iter().all(|r| r.ok && r.output == "done"));
        for sample in 0..samples {
            let before_visibility = policy.visibility.load(Ordering::Relaxed);
            let before_execution = policy.execution.load(Ordering::Relaxed);
            let before_invocations = invocations.load(Ordering::Relaxed);
            let start = Instant::now();
            for _ in 0..iterations {
                let results = host.execute_tools(task.clone(), calls()).await.unwrap();
                assert_eq!(
                    results
                        .iter()
                        .map(|r| r.call_id.as_str())
                        .collect::<Vec<_>>(),
                    ["first", "last"]
                );
                assert!(results.iter().all(|r| r.ok && r.output == "done"));
            }
            let nanoseconds = start.elapsed().as_nanos();
            let visibility = policy.visibility.load(Ordering::Relaxed) - before_visibility;
            let execution = policy.execution.load(Ordering::Relaxed) - before_execution;
            let actual_invocations = invocations.load(Ordering::Relaxed) - before_invocations;
            assert_eq!(execution, iterations * 2);
            assert_eq!(actual_invocations, iterations * 2);
            println!(
                "BATCH_POLICY_BENCH {}",
                json!({
                    "tools":size, "sample":sample, "iterations":iterations,
                    "nanoseconds":nanoseconds, "visibility_rpc":visibility,
                    "execution_policy_rpc":execution, "tool_invocations":actual_invocations,
                    "results_exact":true,
                    "boundary":"warm v3 Python policy IPC and real WorkflowHostRuntime batch; noop tools/recorders; no model/storage/UI"
                })
            );
        }
    }
}
