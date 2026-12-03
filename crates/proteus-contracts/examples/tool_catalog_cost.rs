//! Current ToolRegistry::specs discovery; no policy, invocation, journal or IPC.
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
    contracts::{ProcessToolOwner, Tool, ToolContext, ToolRegistry, ToolSource},
    domain::{ToolCall, ToolResult, ToolSafety, ToolSpec},
};
use serde_json::{Map, json};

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

struct ProbeTool {
    spec: ToolSpec,
    collide: Arc<AtomicBool>,
}

#[async_trait]
impl Tool for ProbeTool {
    fn spec(&self) -> ToolSpec {
        let mut spec = self.spec.clone();
        if self.collide.load(Ordering::Relaxed) {
            spec.name = "shared-current-name".into();
        }
        spec
    }

    async fn invoke(&self, _: &ToolCall, _: ToolContext) -> Result<ToolResult> {
        unreachable!("this probe discovers current specs without invoking tools")
    }
}

fn registry(size: usize, properties: usize) -> (ToolRegistry, Arc<AtomicBool>) {
    let mut fields = Map::new();
    for index in 0..properties {
        fields.insert(
            format!("field_{index:04}"),
            json!({
                "type": "string", "description": "Optional fixture field"
            }),
        );
    }
    let schema = json!({"type": "object", "properties": fields, "additionalProperties": false});
    let collide = Arc::new(AtomicBool::new(false));
    let mut registry = ToolRegistry::new();
    for index in 0..size {
        registry
            .register_with_source(
                ToolSource::Process {
                    owner: ProcessToolOwner {
                        component_id: "catalog-fixture-component".into(),
                        module_id: format!("tool-export-{index:04}"),
                    },
                },
                ProbeTool {
                    spec: ToolSpec::new(
                        format!("tool_{index:04}"),
                        format!("Fixture tool {index:04}"),
                        schema.clone(),
                        ToolSafety::ReadOnly,
                    ),
                    collide: Arc::clone(&collide),
                },
            )
            .unwrap();
    }
    (registry, collide)
}

fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let allocations_only = args.iter().any(|arg| arg == "--allocations-only");
    let counts: Vec<_> = args.iter().filter(|arg| !arg.starts_with("--")).collect();
    let operations = counts
        .first()
        .map_or(40_000, |value| value.parse::<usize>().unwrap());
    let samples = counts
        .get(1)
        .map_or(5, |value| value.parse::<usize>().unwrap());
    assert!((1..=1_000_000).contains(&operations));
    assert!((1..=50).contains(&samples));

    for properties in [0, 16] {
        for size in [16, 64, 256, 1024] {
            let (registry, collide) = registry(size, properties);
            for collision in [false, true] {
                collide.store(collision, Ordering::Relaxed);
                // entries() has the same public order contract but independent
                // source ownership. Verify the entire result outside timing.
                let expected: Vec<_> = registry
                    .entries()
                    .into_iter()
                    .map(|(_, spec)| spec)
                    .collect();
                for _ in 0..4 {
                    assert_eq!(registry.specs(), expected);
                }
                let iterations = (operations / size).max(1);
                let allocation_iterations = 20;
                ALLOCATIONS.store(0, Ordering::Relaxed);
                ALLOCATED_BYTES.store(0, Ordering::Relaxed);
                TRACK.store(true, Ordering::Relaxed);
                for _ in 0..allocation_iterations {
                    assert_eq!(black_box(registry.specs()).len(), size);
                }
                TRACK.store(false, Ordering::Relaxed);
                println!(
                    "CATALOG_SPECS_BENCH {}",
                    json!({
                        "kind": "allocations", "tools": size, "schema_properties": properties,
                        "collision": collision, "iterations": allocation_iterations,
                        "allocations": ALLOCATIONS.load(Ordering::Relaxed),
                        "allocated_bytes": ALLOCATED_BYTES.load(Ordering::Relaxed),
                        "full_result_verified": true,
                    })
                );
                if !allocations_only {
                    for sample in 0..samples {
                        let start = Instant::now();
                        for _ in 0..iterations {
                            assert_eq!(black_box(registry.specs()).len(), size);
                        }
                        let nanoseconds = start.elapsed().as_nanos();
                        println!(
                            "CATALOG_SPECS_BENCH {}",
                            json!({
                                "kind": "timing", "tools": size, "schema_properties": properties,
                                "collision": collision, "sample": sample,
                                "iterations": iterations, "nanoseconds": nanoseconds,
                                "full_result_verified": true,
                                "boundary": "current ToolRegistry::specs; no policy/invocation/model/process/storage/UI",
                            })
                        );
                    }
                }
                assert_eq!(registry.specs(), expected);
            }
        }
    }
}
