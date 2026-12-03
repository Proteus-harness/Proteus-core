//! Warm ToolRegistry argument validation; no model, invocation, journal or IPC.
use std::{
    alloc::{GlobalAlloc, Layout, System},
    hint::black_box,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::Instant,
};

use anyhow::Result;
use async_trait::async_trait;
use proteus_contracts::{
    contracts::{Tool, ToolContext, ToolRegistry},
    domain::{ToolCall, ToolResult, ToolSafety, ToolSpec},
};
use serde_json::{Map, Value, json};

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

struct ProbeTool(ToolSpec);

#[async_trait]
impl Tool for ProbeTool {
    fn spec(&self) -> ToolSpec {
        self.0.clone()
    }

    async fn invoke(&self, _: &ToolCall, _: ToolContext) -> Result<ToolResult> {
        unreachable!("this probe validates arguments without invoking a tool")
    }
}

fn schema(kind: &str, properties: usize) -> Value {
    let mut fields = Map::new();
    for index in 0..properties {
        let field = match kind {
            "integer" => json!({
                "type": "integer", "minimum": -(index as i64),
                "maximum": index + 100, "multipleOf": 2
            }),
            "float" => json!({
                "type": "number", "minimum": -(index as f64),
                "maximum": index as f64 + 100.5, "multipleOf": 0.5
            }),
            "no_numbers" => json!({
                "type": "string", "description": "optional field",
                "readOnly": true, "deprecated": false
            }),
            _ => unreachable!(),
        };
        fields.insert(format!("field_{index:04}"), field);
    }
    json!({"type": "object", "properties": fields, "additionalProperties": false})
}

fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let iterations = args
        .first()
        .map_or(20_000, |value| value.parse::<usize>().unwrap());
    let samples = args
        .get(1)
        .map_or(5, |value| value.parse::<usize>().unwrap());
    assert!((1..=1_000_000).contains(&iterations));
    assert!((1..=50).contains(&samples));

    for properties in [4, 32, 128] {
        for kind in ["no_numbers", "integer", "float"] {
            let schema = schema(kind, properties);
            let schema_bytes = schema.to_string().len();
            let mut registry = ToolRegistry::new();
            registry
                .register(ProbeTool(ToolSpec::new(
                    "probe",
                    "Warm schema cache probe",
                    schema,
                    ToolSafety::ReadOnly,
                )))
                .unwrap();
            // Capture once, as the execution path does before validation.
            // Cloning specs and compiling schemas are outside this boundary.
            let spec = registry.spec("probe").unwrap();
            let call = ToolCall::new("probe-call", "probe", json!({}));
            for _ in 0..64 {
                assert!(registry.validate_call_args(&call, &spec).is_none());
            }

            let allocation_iterations = 100;
            ALLOCATIONS.store(0, Ordering::Relaxed);
            ALLOCATED_BYTES.store(0, Ordering::Relaxed);
            TRACK.store(true, Ordering::Relaxed);
            for _ in 0..allocation_iterations {
                assert!(
                    registry
                        .validate_call_args(black_box(&call), black_box(&spec))
                        .is_none()
                );
            }
            TRACK.store(false, Ordering::Relaxed);
            let allocations = ALLOCATIONS.load(Ordering::Relaxed);
            let allocated_bytes = ALLOCATED_BYTES.load(Ordering::Relaxed);

            for sample in 0..samples {
                let start = Instant::now();
                for _ in 0..iterations {
                    assert!(
                        registry
                            .validate_call_args(black_box(&call), black_box(&spec))
                            .is_none()
                    );
                }
                let nanoseconds = start.elapsed().as_nanos();
                println!(
                    "SCHEMA_CACHE_BENCH {}",
                    json!({
                        "kind": kind, "properties": properties,
                        "numeric_nodes": if kind == "no_numbers" { 0 } else { 3 * properties },
                        "schema_bytes": schema_bytes, "sample": sample,
                        "iterations": iterations, "nanoseconds": nanoseconds,
                        "allocation_iterations": allocation_iterations,
                        "allocations": allocations, "allocated_bytes": allocated_bytes,
                        "results_exact": true,
                        "boundary": "warm ToolRegistry::validate_call_args; captured spec; no raw parse/invocation/model/process/storage/UI"
                    })
                );
            }
        }
    }
}
