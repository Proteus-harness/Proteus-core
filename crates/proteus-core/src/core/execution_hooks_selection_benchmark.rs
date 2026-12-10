//! Explicit timing probe of the hook boundary and its actual durable recorder.
use super::*;
use crate::{
    contracts::{
        ExecutionAttribution, HookResponse, ToolSelectionInput, ToolSelectionOutput,
        ToolSelectionRequest,
    },
    core::{JournalEntry, SessionExecutionRecorder, SessionStore},
    domain::{AgentTask, ToolSafety, ToolSpec, new_session_id},
};
use serde_json::json;
use std::{
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
    time::Instant,
};

struct ContinueHandler(Arc<AtomicUsize>);
#[async_trait]
impl HookHandler for ContinueHandler {
    async fn invoke(
        &self,
        _: HookInput,
        _: Arc<dyn crate::contracts::HookHost>,
    ) -> Result<HookResponse> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(HookResponse::Continue)
    }
}

fn parameter(name: &str, default: usize) -> usize {
    let value = std::env::var(name).map_or(default, |value| {
        value.parse().expect("integer benchmark setting")
    });
    assert!(value > 0 && value <= 1_000);
    value
}

fn selection_input(scope: &ExecutionScope, cwd: &Path, size: usize) -> HookInput {
    let candidates: Vec<_> = (0..size)
        .map(|index| {
            ToolSpec::new(
                format!("selection_{index:04}"),
                "Selection boundary benchmark",
                json!({
                    "type": "object",
                    "properties": {"path": {"type": "string", "description": "x".repeat(1024)}},
                    "required": ["path"],
                    "additionalProperties": false
                }),
                ToolSafety::ReadOnly,
            )
        })
        .collect();
    HookInput {
        attribution: ExecutionAttribution::detached(scope.execution_id),
        cwd: cwd.to_path_buf(),
        conversation: None,
        event: HookEvent::BeforeToolSelection {
            input: ToolSelectionInput::new(
                ToolSelectionRequest::new(AgentTask::new("selection timing", cwd.to_path_buf())),
                candidates.clone(),
            ),
            output: ToolSelectionOutput::new(candidates),
        },
    }
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "explicit timing probe; real SessionStore and session-storage process, no model/UI"]
async fn selection_hook_durable_cost() {
    let iterations = parameter("PROTEUS_BENCH_SELECTION_ITERATIONS", 5);
    let samples = parameter("PROTEUS_BENCH_SELECTION_SAMPLES", 3);
    let config = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let storage = crate::test_support::storage(Path::new("."));
    for size in [16, 64, 256] {
        for mode in ["empty", "unsubscribed", "subscribed"] {
            let store = SessionStore::new(
                storage.clone(),
                config.path(),
                workspace.path(),
                new_session_id(),
            )
            .unwrap();
            let scope = ExecutionScope::fresh(CancellationToken::new());
            let invoked = Arc::new(AtomicUsize::new(0));
            let handlers = if mode == "empty" {
                vec![]
            } else {
                vec![(
                    "probe".into(),
                    Arc::new(ContinueHandler(invoked.clone())) as Arc<dyn HookHandler>,
                )]
            };
            let mut chain = RuntimeHookChain::new(
                handlers,
                scope.clone(),
                Arc::new(SessionExecutionRecorder::detached(
                    store.clone(),
                    scope.execution_id,
                )),
                None,
            );
            if mode == "unsubscribed" {
                chain = chain.with_subscriptions(Arc::new(
                    serde_json::from_value(json!({"probe": ["before_context"]})).unwrap(),
                ));
            }
            let input = selection_input(&scope, workspace.path(), size);
            let expected = serde_json::to_vec(&input.event).unwrap();
            let warm = chain.apply(input.clone()).await.unwrap();
            assert_eq!(serde_json::to_vec(&warm).unwrap(), expected);
            // The probe runs unchanged against old and new implementations.
            // The baseline writes one empty trace; the candidate writes none.
            let records_per_call = store.load_records().unwrap().len();
            assert!(records_per_call <= 1);
            if mode == "subscribed" {
                assert_eq!(records_per_call, 1);
            }
            for sample in 0..samples {
                let before_invocations = invoked.load(Ordering::Relaxed);
                let mut outputs = Vec::with_capacity(iterations);
                let start = Instant::now();
                for _ in 0..iterations {
                    outputs.push(chain.apply(input.clone()).await.unwrap());
                }
                let nanoseconds = start.elapsed().as_nanos();
                for output in &outputs {
                    assert_eq!(serde_json::to_vec(output).unwrap(), expected);
                }
                let handler_invocations = invoked.load(Ordering::Relaxed) - before_invocations;
                assert_eq!(
                    handler_invocations,
                    if mode == "subscribed" { iterations } else { 0 }
                );
                let records = store.load_records().unwrap();
                assert_eq!(
                    records.len(),
                    (1 + (sample + 1) * iterations) * records_per_call
                );
                for record in &records {
                    let JournalEntry::HookInvoked(trace) = &record.entry else {
                        panic!("unexpected journal entry")
                    };
                    assert_eq!(trace.input, input);
                    // Storage can canonicalize JSON object key order. The
                    // persisted event must keep the complete typed value;
                    // live outputs are compared byte-for-byte above.
                    assert_eq!(trace.output.as_ref(), Some(&input.event));
                    assert_eq!(trace.steps.len(), usize::from(mode == "subscribed"));
                }
                println!(
                    "SELECTION_HOOK_BENCH {}",
                    json!({
                        "tools": size, "mode": mode, "sample": sample, "iterations": iterations,
                        "nanoseconds": nanoseconds, "handler_invocations": handler_invocations,
                        "journal_records_added": iterations * records_per_call,
                        "journal_records_total": records.len(),
                        "event_bytes": expected.len(), "results_exact": true, "cold_journal_semantics_exact": true,
                        "boundary": "warm RuntimeHookChain plus input clone and real SessionExecutionRecorder/session-storage commit; no visibility/model/tool/UI"
                    })
                );
            }
        }
    }
}
