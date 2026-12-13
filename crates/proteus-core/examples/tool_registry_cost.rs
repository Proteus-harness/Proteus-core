//! Synthetic in-process tool binding cost; no model, shell, journal I/O, or IPC.
//! See examples/performance/tool-registry/README.md for the measurement boundary.
use std::{
    alloc::{GlobalAlloc, Layout, System},
    hint::black_box,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Instant,
};

use anyhow::Result;
use async_trait::async_trait;
use proteus_contracts::{
    contracts::{
        ApprovalPolicy, CancellationToken, ExecutionPermissionGrants, ExecutionScope,
        PolicyContext, PolicyVisibilityContext, ProcessToolOwner, Tool, ToolContext, ToolRegistry,
        ToolSource,
    },
    domain::{PolicyDecision, ToolCall, ToolResult, ToolSafety, ToolSpec},
};
use proteus_core::core::{BoundTools, HeadlessApprovalTransport, ToolExecutionBinding};
use serde_json::json;

struct CountingAllocator;
static TRACK: AtomicBool = AtomicBool::new(false);
static ALLOCATIONS: AtomicU64 = AtomicU64::new(0);
static ALLOCATED_BYTES: AtomicU64 = AtomicU64::new(0);
#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if TRACK.load(Ordering::Relaxed) {
            ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
            ALLOCATED_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if TRACK.load(Ordering::Relaxed) {
            ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
            ALLOCATED_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        }
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if TRACK.load(Ordering::Relaxed) {
            ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
            ALLOCATED_BYTES.fetch_add(new_size as u64, Ordering::Relaxed);
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

fn begin_allocations() {
    ALLOCATIONS.store(0, Ordering::Relaxed);
    ALLOCATED_BYTES.store(0, Ordering::Relaxed);
    TRACK.store(true, Ordering::Relaxed);
}
fn end_allocations() -> (u64, u64) {
    TRACK.store(false, Ordering::Relaxed);
    (
        ALLOCATIONS.load(Ordering::Relaxed),
        ALLOCATED_BYTES.load(Ordering::Relaxed),
    )
}

struct ProbeTool {
    name: String,
    invocations: Arc<AtomicU64>,
}
#[async_trait]
impl Tool for ProbeTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec::new(
            &self.name,
            "Synthetic read-only tool",
            json!({
                "type": "object", "properties": {"value": {"type": "integer"}},
                "required": ["value"], "additionalProperties": false
            }),
            ToolSafety::ReadOnly,
        )
    }
    async fn invoke(&self, call: &ToolCall, ctx: ToolContext) -> Result<ToolResult> {
        anyhow::ensure!(!ctx.cancellation.is_cancelled(), "unexpected cancellation");
        self.invocations.fetch_add(1, Ordering::Relaxed);
        Ok(ToolResult::ok(
            call.id.clone(),
            call.args["value"].to_string(),
        ))
    }
}
struct Policy(AtomicU64);
impl ApprovalPolicy for Policy {
    fn evaluate(&self, _: &ToolCall, ctx: &PolicyContext) -> PolicyDecision {
        assert_eq!(ctx.tool_spec.as_ref().unwrap().safety, ToolSafety::ReadOnly);
        self.0.fetch_add(1, Ordering::Relaxed);
        PolicyDecision::Allow
    }
    fn evaluate_visibility(&self, _: &PolicyVisibilityContext) -> PolicyDecision {
        PolicyDecision::Allow
    }
}

fn registry(size: usize, invocations: Arc<AtomicU64>) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    for i in 0..size {
        registry
            .register_with_source(
                ToolSource::Process {
                    owner: ProcessToolOwner {
                        component_id: "synthetic-tool-component".into(),
                        module_id: "synthetic-tool-export".into(),
                    },
                },
                ProbeTool {
                    name: format!("probe_{i:04}"),
                    invocations: invocations.clone(),
                },
            )
            .unwrap();
    }
    registry
}

struct Execution {
    policy: Arc<Policy>,
    approval: Arc<HeadlessApprovalTransport>,
    grants: Arc<ExecutionPermissionGrants>,
    binding: ToolExecutionBinding,
}
impl Execution {
    fn new() -> Self {
        Self {
            policy: Arc::new(Policy(AtomicU64::new(0))),
            approval: Arc::new(HeadlessApprovalTransport),
            grants: Arc::default(),
            binding: ToolExecutionBinding::detached(
                ExecutionScope::fresh(CancellationToken::new()),
            ),
        }
    }
    async fn invoke(&self, registry: &ToolRegistry, sequence: usize) -> Result<()> {
        // BoundTools::from_execution makes this registry clone for each call. The
        // actual BoundTools path makes another clone for its nested ToolHost.
        let tools = BoundTools::new(
            registry.clone(),
            self.policy.clone(),
            self.approval.clone(),
            self.grants.clone(),
            self.binding.clone(),
        );
        let call = ToolCall::new(
            format!("call-{sequence}"),
            "probe_0000",
            json!({"value": sequence}),
        );
        let result = tools.execute(".".into(), call).await?;
        anyhow::ensure!(
            result.ok && result.output == sequence.to_string(),
            "unexpected tool result"
        );
        anyhow::ensure!(
            result.call_id == format!("call-{sequence}"),
            "tool identity changed"
        );
        Ok(())
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let iterations: usize = args.next().as_deref().unwrap_or("2000").parse()?;
    let samples: usize = args.next().as_deref().unwrap_or("5").parse()?;
    anyhow::ensure!(
        iterations > 0 && samples > 0,
        "positive iterations and samples required"
    );
    println!(
        "{}",
        json!({"kind":"metadata", "iterations":iterations, "samples":samples,
        "boundary":"registry clone and real detached BoundTools execution; no IPC/storage/model",
        "allocation_measurement":"allocation/reallocation calls and requested bytes; not peak RSS",
        "timing_allocation_counters":false})
    );
    for size in [16, 64, 256, 1024] {
        let invocations = Arc::new(AtomicU64::new(0));
        let registry = registry(size, invocations.clone());
        let execution = Execution::new();
        for i in 0..20 {
            execution.invoke(&registry, i).await?;
        }

        begin_allocations();
        for _ in 0..100 {
            drop(black_box(registry.clone()));
        }
        let (allocations, bytes) = end_allocations();
        println!(
            "{}",
            json!({"kind":"allocations", "operation":"registry_clone", "tools":size,
            "iterations":100, "allocations":allocations, "allocated_bytes":bytes})
        );

        begin_allocations();
        for i in 0..100 {
            execution.invoke(&registry, i).await?;
        }
        let (allocations, bytes) = end_allocations();
        println!(
            "{}",
            json!({"kind":"allocations", "operation":"bound_tool", "tools":size,
            "iterations":100, "allocations":allocations, "allocated_bytes":bytes})
        );

        for sample in 0..samples {
            let start = Instant::now();
            for _ in 0..iterations {
                drop(black_box(registry.clone()));
            }
            println!(
                "{}",
                json!({"kind":"timing", "operation":"registry_clone", "tools":size,
                "sample":sample, "iterations":iterations, "nanoseconds":start.elapsed().as_nanos()})
            );

            let start = Instant::now();
            for i in 0..iterations {
                execution.invoke(&registry, i).await?;
            }
            println!(
                "{}",
                json!({"kind":"timing", "operation":"bound_tool", "tools":size,
                "sample":sample, "iterations":iterations, "nanoseconds":start.elapsed().as_nanos()})
            );
        }
        let expected = 20 + 100 + iterations * samples;
        assert_eq!(execution.policy.0.load(Ordering::Relaxed), expected as u64);
        assert_eq!(invocations.load(Ordering::Relaxed), expected as u64);
        println!(
            "{}",
            json!({"kind":"verified", "tools":size,
            "policy_checks":expected, "actual_invocations":expected, "all_results_exact":true})
        );
    }
    Ok(())
}
