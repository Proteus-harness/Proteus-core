use super::*;
use crate::contracts::{
    AgentWorkflowContext, ApprovalPolicy, CancellationToken, EventEmitter, ExecutionContext,
    ExecutionScope, PolicyContext, PolicyVisibilityContext, Tool, ToolContext, ToolRegistry,
    WorkflowExecutionContext,
};
use crate::domain::{
    PermissionMode, PolicyDecision, ToolSafety, new_session_id, new_thread_id, new_turn_id,
};
use async_trait::async_trait;
use serde_json::json;
use std::sync::{Arc, Mutex};

#[derive(Clone)]
struct Probe {
    spec: Arc<Mutex<ToolSpec>>,
    visible: bool,
    events: Arc<Mutex<Vec<String>>>,
}
#[async_trait]
impl Tool for Probe {
    fn spec(&self) -> ToolSpec {
        self.spec.lock().unwrap().clone()
    }
    fn model_visible(&self) -> bool {
        self.visible
    }
    async fn invoke(&self, call: &ToolCall, _: ToolContext) -> Result<ToolResult> {
        self.events
            .lock()
            .unwrap()
            .push(format!("start:{}", call.id));
        tokio::task::yield_now().await;
        self.events.lock().unwrap().push(format!("end:{}", call.id));
        Ok(ToolResult::ok(call.id.clone(), call.name.clone()))
    }
}

#[derive(Default)]
struct Policy {
    visibility: Mutex<Vec<ToolSpec>>,
    executions: Mutex<Vec<String>>,
    hidden: Mutex<Vec<String>>,
}
impl ApprovalPolicy for Policy {
    fn evaluate(&self, call: &ToolCall, _: &PolicyContext) -> PolicyDecision {
        self.executions.lock().unwrap().push(call.id.clone());
        PolicyDecision::Allow
    }
    fn evaluate_visibility(&self, ctx: &PolicyVisibilityContext) -> PolicyDecision {
        self.visibility.lock().unwrap().push(ctx.tool_spec.clone());
        if self.hidden.lock().unwrap().contains(&ctx.tool_spec.name) {
            PolicyDecision::Deny {
                reason: "hidden from model scheduling".into(),
            }
        } else {
            PolicyDecision::Allow
        }
    }
}

fn add_tool(
    registry: &mut ToolRegistry,
    events: &Arc<Mutex<Vec<String>>>,
    name: &str,
    visible: bool,
    parallel: bool,
) -> Arc<Mutex<ToolSpec>> {
    let mut spec = ToolSpec::new(
        name,
        "batch probe",
        json!({"type":"object"}),
        ToolSafety::ReadOnly,
    );
    spec.supports_parallel_tool_calls = parallel;
    let spec = Arc::new(Mutex::new(spec));
    registry
        .register(Probe {
            spec: spec.clone(),
            visible,
            events: events.clone(),
        })
        .unwrap();
    spec
}

fn host(registry: ToolRegistry, policy: Arc<dyn ApprovalPolicy>) -> WorkflowHostRuntime {
    let execution = ExecutionContext::new(
        ExecutionScope::fresh(CancellationToken::new()),
        0,
        None,
        registry,
        policy,
        Arc::new(crate::core::HeadlessApprovalTransport),
    );
    WorkflowHostRuntime::new(
        WorkflowInvocationContext::Execution(WorkflowExecutionContext {
            execution,
            context: Arc::new(crate::stubs::EmptyContextBuilder),
            model_ref: None,
            reasoning: Default::default(),
            instructions: vec![],
            context_timeout_ms: 1000,
            intent: None,
            permission_mode: PermissionMode::Normal,
        }),
        "/tmp".into(),
    )
}
fn with_agent(host: WorkflowHostRuntime) -> WorkflowHostRuntime {
    let context = AgentWorkflowContext::new(
        host.ctx.execution().clone(),
        new_session_id(),
        new_thread_id(),
        new_turn_id(),
        None,
        Default::default(),
        1000,
        Arc::new(EventEmitter::new(Arc::new(
            crate::core::event_store::FanoutEventSink::new(vec![]),
        ))),
        Arc::new(crate::stubs::EmptyContextBuilder),
        Arc::new(crate::core::HeadlessUserInputTransport),
        crate::test_model::no_context_preparation(),
        None,
    );
    WorkflowHostRuntime::new(context.into(), "/tmp".into())
}
fn call(id: &str, name: &str) -> ToolCall {
    ToolCall::new(id, name, json!({}))
}
fn task() -> AgentTask {
    AgentTask::new("batch probes", "/tmp".into())
}
fn visibility(policy: &Policy) -> Vec<String> {
    policy
        .visibility
        .lock()
        .unwrap()
        .iter()
        .map(|s| s.name.clone())
        .collect()
}
fn position(events: &[String], event: &str) -> usize {
    events
        .iter()
        .position(|value| value == event)
        .unwrap_or_else(|| panic!("missing {event}: {events:?}"))
}

#[tokio::test]
async fn batch_queries_only_distinct_called_tools_and_still_authorizes_each_call() {
    for agent in [false, true] {
        let events = Arc::new(Mutex::new(vec![]));
        let mut registry = ToolRegistry::new();
        for index in 0..64 {
            add_tool(
                &mut registry,
                &events,
                &format!("probe_{index:02}"),
                true,
                true,
            );
        }
        add_tool(&mut registry, &events, "private", false, true);
        let policy = Arc::new(Policy::default());
        let host = host(registry, policy.clone());
        let host = if agent { with_agent(host) } else { host };
        let calls = vec![
            call("a", "probe_63"),
            call("b", "probe_00"),
            call("c", "probe_63"),
            call("d", "private"),
            call("e", "unknown"),
        ];
        let results = host.execute_tools(task(), calls).await.unwrap();
        assert_eq!(visibility(&policy), ["probe_00", "probe_63"]);
        assert_eq!(*policy.executions.lock().unwrap(), ["a", "b", "c", "d"]);
        assert_eq!(
            results
                .iter()
                .map(|r| r.call_id.as_str())
                .collect::<Vec<_>>(),
            ["a", "b", "c", "d", "e"]
        );
        assert!(results[..4].iter().all(|r| r.ok));
        assert!(!results[4].ok);
        assert!(results[4].error.as_ref().unwrap().contains("unknown tool"));
    }
}

#[tokio::test]
async fn private_hidden_unknown_and_serial_tools_keep_parallel_group_barriers() {
    for barrier in ["private", "hidden", "unknown", "dangerous"] {
        let events = Arc::new(Mutex::new(vec![]));
        let mut registry = ToolRegistry::new();
        for name in ["before_a", "before_b", "after_a", "after_b"] {
            add_tool(&mut registry, &events, name, true, true);
        }
        if barrier != "unknown" {
            let spec = add_tool(
                &mut registry,
                &events,
                barrier,
                barrier != "private",
                barrier != "dangerous",
            );
            if barrier == "dangerous" {
                spec.lock().unwrap().safety = ToolSafety::Dangerous;
            }
        }
        let policy = Arc::new(Policy::default());
        policy.hidden.lock().unwrap().push("hidden".into());
        let host = host(registry, policy);
        let results = host
            .execute_tools(
                task(),
                vec![
                    call("before_a", "before_a"),
                    call("before_b", "before_b"),
                    call("barrier", barrier),
                    call("after_a", "after_a"),
                    call("after_b", "after_b"),
                ],
            )
            .await
            .unwrap();
        assert_eq!(results.len(), 5);
        assert_eq!(results[2].ok, barrier != "unknown");
        let events = events.lock().unwrap();
        assert!(
            position(&events, "start:before_b") < position(&events, "end:before_a"),
            "{barrier}: {events:?}"
        );
        assert!(
            position(&events, "start:after_b") < position(&events, "end:after_a"),
            "{barrier}: {events:?}"
        );
        for before in ["end:before_a", "end:before_b"] {
            for after in ["start:after_a", "start:after_b"] {
                assert!(
                    position(&events, before) < position(&events, after),
                    "{barrier}: {events:?}"
                );
            }
        }
        if barrier != "unknown" {
            assert!(
                position(&events, "end:before_b") < position(&events, "start:barrier"),
                "{barrier}: {events:?}"
            );
            assert!(
                position(&events, "end:barrier") < position(&events, "start:after_a"),
                "{barrier}: {events:?}"
            );
        }
    }
}

#[tokio::test]
async fn each_batch_recaptures_current_specs_and_visibility() {
    let events = Arc::new(Mutex::new(vec![]));
    let mut registry = ToolRegistry::new();
    let changing = add_tool(&mut registry, &events, "changing", true, true);
    add_tool(&mut registry, &events, "stable", true, true);
    let policy = Arc::new(Policy::default());
    let host = host(registry, policy.clone());
    for (parallel, hidden) in [(true, false), (false, false), (true, true), (true, false)] {
        changing.lock().unwrap().supports_parallel_tool_calls = parallel;
        *policy.hidden.lock().unwrap() = if hidden {
            vec!["changing".into()]
        } else {
            vec![]
        };
        events.lock().unwrap().clear();
        policy.visibility.lock().unwrap().clear();
        let results = host
            .execute_tools(task(), vec![call("c", "changing"), call("s", "stable")])
            .await
            .unwrap();
        assert!(results.iter().all(|r| r.ok));
        assert_eq!(visibility(&policy), ["changing", "stable"]);
        assert_eq!(
            policy.visibility.lock().unwrap()[0].supports_parallel_tool_calls,
            parallel
        );
        let events = events.lock().unwrap();
        assert_eq!(
            position(&events, "start:s") < position(&events, "end:c"),
            parallel && !hidden,
            "{events:?}"
        );
    }
}

#[tokio::test]
async fn empty_and_canceled_batches_do_not_query_unrelated_policy() {
    let events = Arc::new(Mutex::new(vec![]));
    let mut registry = ToolRegistry::new();
    add_tool(&mut registry, &events, "probe", true, true);
    let policy = Arc::new(Policy::default());
    let host = host(registry, policy.clone());
    assert!(host.execute_tools(task(), vec![]).await.unwrap().is_empty());
    assert!(visibility(&policy).is_empty());
    host.ctx.execution().scope.cancellation.cancel();
    assert!(
        host.execute_tools(task(), vec![call("a", "probe")])
            .await
            .is_err()
    );
    assert!(visibility(&policy).is_empty());
    assert!(events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn task_groups_still_require_agent_role_eligibility() {
    let events = Arc::new(Mutex::new(vec![]));
    let mut registry = ToolRegistry::new();
    add_tool(&mut registry, &events, TASK_TOOL, true, true);
    let host = host(registry, Arc::new(Policy::default()));
    let results = host
        .execute_tools(task(), vec![call("a", TASK_TOOL), call("b", TASK_TOOL)])
        .await
        .unwrap();
    assert!(results.iter().all(|r| r.ok));
    assert_eq!(
        *events.lock().unwrap(),
        ["start:a", "end:a", "start:b", "end:b"]
    );
}

#[tokio::test]
async fn task_calls_between_ordinary_parallel_groups_keep_the_role_fence() {
    let events = Arc::new(Mutex::new(vec![]));
    let mut registry = ToolRegistry::new();
    add_tool(&mut registry, &events, "probe", true, true);
    add_tool(&mut registry, &events, TASK_TOOL, true, true);
    let policy = Arc::new(Policy::default());
    let host = host(registry, policy.clone());
    let results = host
        .execute_tools(
            task(),
            vec![
                call("before-a", "probe"),
                call("before-b", "probe"),
                call("task-a", TASK_TOOL),
                call("task-b", TASK_TOOL),
                call("after-a", "probe"),
                call("after-b", "probe"),
            ],
        )
        .await
        .unwrap();
    let ids = [
        "before-a", "before-b", "task-a", "task-b", "after-a", "after-b",
    ];
    assert!(results.iter().all(|r| r.ok));
    assert_eq!(
        results
            .iter()
            .map(|r| r.call_id.as_str())
            .collect::<Vec<_>>(),
        ids
    );
    assert_eq!(*policy.executions.lock().unwrap(), ids);
    let events = events.lock().unwrap();
    assert!(position(&events, "start:before-b") < position(&events, "end:before-a"));
    assert!(position(&events, "start:after-b") < position(&events, "end:after-a"));
    for before in ["end:before-a", "end:before-b"] {
        assert!(
            position(&events, before) < position(&events, "start:task-a"),
            "{events:?}"
        );
    }
    assert!(position(&events, "end:task-a") < position(&events, "start:task-b"));
    assert!(position(&events, "end:task-b") < position(&events, "start:after-a"));
}

#[path = "batch_benchmark.rs"]
mod benchmark;
