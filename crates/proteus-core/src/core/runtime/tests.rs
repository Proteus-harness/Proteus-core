use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use anyhow::Result;
use async_trait::async_trait;
use tokio::time::Duration;

use super::turn::{TurnAbort, turn_settlement_status};
use super::*;
use crate::{
    contracts::{Workflow, WorkflowOutput},
    core::{ModuleCatalog, PreparedAssembly},
    domain::{AgentOutput, AgentTask, ExecutionId, HistoryCompactionReport},
    model_standard::{CanonicalMessage, CanonicalModelRequest, MessageRole},
};

mod admission_latency;
mod checkpoint_append;
mod clear_history;
mod config_snapshot;
mod execution;
mod interruption;
mod model_quota;
mod reasoning_reload;
mod resume_cache;
mod settlement;
mod snapshot_atomicity;
mod steering_integration;
mod tool_admission;

fn test_catalog() -> ModuleCatalog {
    crate::test_support::module_catalog()
}

fn add_probe_tool(config: &mut AppConfig, name: &str) {
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/process_probe_tool.py");
    config.tools.enabled.push(name.to_owned());
    config.components.insert(
        format!("{name}-component"),
        serde_json::from_value(serde_json::json!({
            "command": "python3", "args": ["-B", fixture],
            "exports": {"tool": {name: {"timeout_ms": 3_000}}}
        }))
        .expect("probe component config"),
    );
}

fn message_text_for_test(message: &CanonicalMessage) -> String {
    message
        .parts
        .iter()
        .filter_map(|part| match &part.payload {
            crate::model_standard::ContentPart::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn settlement_status_uses_typed_runtime_causes_not_error_text() {
    let misleading = anyhow::anyhow!("provider rejected field named cancellation_timeout");
    assert_eq!(
        turn_settlement_status(&misleading, false),
        crate::core::TurnSettlementStatus::Error
    );

    let timeout = anyhow::Error::new(TurnAbort::WorkflowTimeout { timeout_ms: 10 });
    assert_eq!(
        turn_settlement_status(&timeout, true),
        crate::core::TurnSettlementStatus::Timeout
    );

    let settlement_failed = anyhow::anyhow!("storage acknowledgement was lost")
        .context(TurnAbort::SettlementNotPersisted);
    assert_eq!(
        turn_settlement_status(&settlement_failed, true),
        crate::core::TurnSettlementStatus::Error
    );

    assert_eq!(
        turn_settlement_status(&misleading, true),
        crate::core::TurnSettlementStatus::Canceled
    );
}

fn successful_messages(
    history: Vec<CanonicalMessage>,
    task: AgentTask,
    answer: impl Into<String>,
) -> WorkflowOutput {
    let current_user = history.last().expect("persisted current user message");
    assert_eq!(current_user.role, MessageRole::User);
    assert_eq!(message_text_for_test(current_user), task.text);
    let assistant = CanonicalMessage::text(MessageRole::Assistant, answer.into());
    WorkflowOutput::new(AgentOutput::text("done"), vec![assistant])
}

struct ShortHistoryWorkflow;
struct CompactingWorkflow;
struct HangingWorkflow;
struct DelayedWorkflow;
struct ModelCallingWorkflow;
struct ExecutionScopeProbeWorkflow {
    seen: Arc<std::sync::Mutex<Vec<ExecutionId>>>,
}
struct SnapshotProbeWorkflow {
    wait_once: Arc<AtomicBool>,
    started: Arc<tokio::sync::Notify>,
    proceed: Arc<tokio::sync::Notify>,
}
async fn replace_workflow_for_test(runtime: &AgentRuntime, workflow: Arc<dyn Workflow>) {
    let mut state = runtime.services.execution_state.write().await;
    state.registry_mut().workflow = workflow;
}

#[async_trait]
impl Workflow for ShortHistoryWorkflow {
    async fn run(
        &self,
        _task: AgentTask,
        _history: Vec<CanonicalMessage>,
        _ctx: crate::contracts::WorkflowInvocationContext,
    ) -> Result<WorkflowOutput> {
        Ok(WorkflowOutput::new(
            AgentOutput::text("bad workflow"),
            Vec::new(),
        ))
    }
}

#[async_trait]
impl Workflow for CompactingWorkflow {
    async fn run(
        &self,
        task: AgentTask,
        history: Vec<CanonicalMessage>,
        _ctx: crate::contracts::WorkflowInvocationContext,
    ) -> Result<WorkflowOutput> {
        assert_eq!(history.len(), 3);
        let summary = CanonicalMessage::text(MessageRole::User, "compacted summary");
        let current = history.last().expect("current user").clone();
        assert_eq!(message_text_for_test(&current), task.text);
        let answer = CanonicalMessage::text(MessageRole::Assistant, "done after compact");
        let mut report =
            HistoryCompactionReport::unchanged(history.len(), Some("test_compaction".to_owned()));
        report.changed = true;
        report.output_messages = 3;
        report.original_token_estimate = Some(500);
        report.output_token_estimate = Some(50);
        report.trigger_tokens = Some(100);
        report.summary_source = Some("test".to_owned());
        report.summary = Some("compacted summary".to_owned());
        report.metadata = serde_json::json!({"test": true});
        Ok(WorkflowOutput::new(AgentOutput::text("done"), vec![answer])
            .with_history_replacement(vec![summary, current])
            .with_compactions(vec![report]))
    }
}

#[async_trait]
impl Workflow for HangingWorkflow {
    async fn run(
        &self,
        _task: AgentTask,
        _history: Vec<CanonicalMessage>,
        _ctx: crate::contracts::WorkflowInvocationContext,
    ) -> Result<WorkflowOutput> {
        tokio::time::sleep(Duration::from_secs(30)).await;
        Ok(WorkflowOutput::new(
            AgentOutput::text("too late"),
            Vec::new(),
        ))
    }
}

#[async_trait]
impl Workflow for DelayedWorkflow {
    async fn run(
        &self,
        task: AgentTask,
        history: Vec<CanonicalMessage>,
        _ctx: crate::contracts::WorkflowInvocationContext,
    ) -> Result<WorkflowOutput> {
        tokio::time::sleep(Duration::from_millis(20)).await;
        Ok(successful_messages(history, task, "done"))
    }
}

#[async_trait]
impl Workflow for ModelCallingWorkflow {
    async fn run(
        &self,
        task: AgentTask,
        history: Vec<CanonicalMessage>,
        ctx: crate::contracts::WorkflowInvocationContext,
    ) -> Result<WorkflowOutput> {
        let ctx = ctx.into_agent()?;
        let current_user = history.last().expect("persisted current user message");
        assert_eq!(message_text_for_test(current_user), task.text);
        let request =
            CanonicalModelRequest::new(ctx.model_ref.clone().expect("model selection"), history)
                .with_instructions(ctx.instructions.clone())
                .with_tools(ctx.execution.tools.specs())
                .with_reasoning(ctx.reasoning.clone());
        let response = ctx.execution.require_model()?.complete(request).await?;
        Ok(WorkflowOutput::new(
            AgentOutput::text("done"),
            response.messages,
        ))
    }
}

#[async_trait]
impl Workflow for ExecutionScopeProbeWorkflow {
    async fn run(
        &self,
        task: AgentTask,
        history: Vec<CanonicalMessage>,
        ctx: crate::contracts::WorkflowInvocationContext,
    ) -> Result<WorkflowOutput> {
        let ctx = ctx.into_agent()?;
        self.seen
            .lock()
            .expect("execution scope observations")
            .push(ctx.execution.scope.execution_id);
        Ok(successful_messages(history, task, "done"))
    }
}

#[async_trait]
impl Workflow for SnapshotProbeWorkflow {
    async fn run(
        &self,
        task: AgentTask,
        history: Vec<CanonicalMessage>,
        ctx: crate::contracts::WorkflowInvocationContext,
    ) -> Result<WorkflowOutput> {
        let ctx = ctx.into_agent()?;
        if self.wait_once.swap(false, Ordering::SeqCst) {
            self.started.notify_one();
            self.proceed.notified().await;
        }
        let has_late_tool = ctx.execution.tools.spec("late_tool").is_ok();
        let output = AgentOutput::text(format!("has_late_tool={has_late_tool}"));
        let current_user = history.last().expect("persisted current user message");
        assert_eq!(message_text_for_test(current_user), task.text);
        let assistant = CanonicalMessage::text(MessageRole::Assistant, output.text.clone());
        Ok(WorkflowOutput::new(output, vec![assistant]))
    }
}

#[tokio::test]
async fn idle_retirement_respects_the_run_lock_and_reclaims_rebuilt_validators() {
    let cwd = tempfile::tempdir().unwrap();
    let mut config = AppConfig::default();
    config.active_provider = None;
    config.tools.enabled = vec!["request_user_input".to_owned()];
    let runtime = AgentRuntime::builder(config, cwd.path().to_owned())
        .with_module_catalog(ModuleCatalog::default())
        .build()
        .unwrap();
    let snapshot = runtime.snapshot().await;
    let registry = &snapshot.registry;
    let run = runtime.session.run_lock.lock().await;
    assert_eq!(runtime.release_idle_component_workers().await.unwrap(), 0);
    assert!(registry.tools.release_idle_validators() > 0);
    drop(run);

    for _ in 0..2 {
        let selected = registry.tools_for_model(None).unwrap();
        assert!(selected.get("request_user_input").is_some());
        drop(selected);
        // The public result still counts workers only.
        assert_eq!(runtime.release_idle_component_workers().await.unwrap(), 0);
        assert_eq!(registry.tools.release_idle_validators(), 0);
    }
}

#[tokio::test]
async fn turn_creates_unique_execution_scope() {
    let cwd = tempfile::tempdir().expect("temp dir");
    let runtime = AgentRuntime::builder(AppConfig::default(), cwd.path().to_path_buf())
        .with_module_catalog(test_catalog())
        .build()
        .expect("runtime");
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    replace_workflow_for_test(
        &runtime,
        Arc::new(ExecutionScopeProbeWorkflow { seen: seen.clone() }),
    )
    .await;

    runtime.run("first".to_owned()).await.expect("first turn");
    runtime.run("second".to_owned()).await.expect("second turn");

    let seen = seen.lock().expect("execution scope observations");
    assert_eq!(seen.len(), 2);
    assert_ne!(seen[0], seen[1]);
}

#[tokio::test]
async fn run_errors_when_workflow_returns_no_turn_messages() {
    let cwd = tempfile::tempdir().expect("temp dir");
    let config = AppConfig::default();
    let runtime = AgentRuntime::builder(config, cwd.path().to_path_buf())
        .with_module_catalog(test_catalog())
        .build()
        .expect("runtime");

    replace_workflow_for_test(&runtime, Arc::new(ShortHistoryWorkflow)).await;
    Arc::make_mut(&mut *runtime.session.history.lock().await)
        .push(CanonicalMessage::text(MessageRole::User, "previous"));

    let error = runtime
        .run("current".to_owned())
        .await
        .expect_err("empty workflow turn must error");

    assert!(
        error
            .to_string()
            .contains("workflow returned no new persistent turn messages")
    );
}

#[tokio::test]
async fn failed_turn_keeps_user_message_in_runtime_and_session_store() {
    let config_root = tempfile::tempdir().expect("config root");
    let workspace = tempfile::tempdir().expect("workspace");
    let config_path = config_root.path().join("configs").join("config.toml");
    let config = AppConfig::default();
    let runtime = AgentRuntime::builder(config, workspace.path().to_path_buf())
        .with_session_storage(crate::test_support::storage(std::path::Path::new(".")))
        .with_config_path(Some(&config_path))
        .with_module_catalog(test_catalog())
        .build()
        .expect("runtime");
    replace_workflow_for_test(&runtime, Arc::new(ShortHistoryWorkflow)).await;

    let error = runtime
        .run("current request".to_owned())
        .await
        .expect_err("bad workflow must fail");

    assert!(
        error
            .to_string()
            .contains("workflow returned no new persistent turn messages")
    );
    let history = runtime.history().await.unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].role, MessageRole::User);
    assert_eq!(message_text_for_test(&history[0]), "current request");
    let stored = runtime
        .session
        .session_store
        .as_ref()
        .expect("session store")
        .load_messages()
        .expect("load messages");
    assert_eq!(stored, history);
}

#[tokio::test]
async fn compaction_replaces_runtime_and_session_history() {
    let config_root = tempfile::tempdir().expect("config root");
    let workspace = tempfile::tempdir().expect("workspace");
    let config_path = config_root.path().join("configs").join("config.toml");
    let config = AppConfig::default();
    let runtime = AgentRuntime::builder(config, workspace.path().to_path_buf())
        .with_session_storage(crate::test_support::storage(std::path::Path::new(".")))
        .with_config_path(Some(&config_path))
        .with_module_catalog(test_catalog())
        .build()
        .expect("runtime");

    replace_workflow_for_test(&runtime, Arc::new(CompactingWorkflow)).await;
    {
        let mut history = runtime.session.history.lock().await;
        let history = Arc::make_mut(&mut *history);
        history.push(CanonicalMessage::text(MessageRole::User, "old request"));
        history.push(CanonicalMessage::text(MessageRole::Assistant, "old answer"));
    }
    let seed_history = runtime.session.history.lock().await.clone();
    runtime
        .session
        .session_store
        .as_ref()
        .expect("session store")
        .append_history(runtime.session.thread_id, None, &seed_history)
        .await
        .expect("seed session store");

    runtime.run("current request".to_owned()).await.unwrap();

    let history = runtime.history().await.unwrap();
    assert_eq!(history.len(), 3);
    assert_eq!(history[0].role, MessageRole::User);
    assert!(message_text_for_test(&history[0]).contains("compacted summary"));
    assert!(message_text_for_test(&history[1]).contains("current request"));
    assert!(message_text_for_test(&history[2]).contains("done after compact"));

    let stored = runtime
        .session
        .session_store
        .as_ref()
        .expect("session store")
        .load_messages()
        .expect("load replaced messages");
    assert_eq!(stored, history);
    let snapshot = runtime.conversation_snapshot().await.unwrap();
    assert_eq!(snapshot.messages, history);
    assert_eq!(
        snapshot.model_context,
        vec![crate::contracts::ModelContextObservation::HistoryCompacted]
    );
    assert_eq!(
        snapshot,
        runtime
            .session
            .session_store
            .as_ref()
            .unwrap()
            .conversation_snapshot()
            .unwrap()
    );
}

#[tokio::test]
async fn model_exchange_is_recorded_in_session_journal() {
    let config_root = tempfile::tempdir().expect("config root");
    let workspace = tempfile::tempdir().expect("workspace");
    let config_path = config_root.path().join("configs").join("config.toml");
    let config = AppConfig::default();
    let runtime = AgentRuntime::builder(config, workspace.path().to_path_buf())
        .with_session_storage(crate::test_support::storage(std::path::Path::new(".")))
        .with_config_path(Some(&config_path))
        .with_module_catalog(test_catalog())
        .build()
        .expect("runtime");
    replace_workflow_for_test(&runtime, Arc::new(ModelCallingWorkflow)).await;

    runtime.run("record exchange".to_owned()).await.unwrap();

    let records = runtime
        .session
        .session_store
        .as_ref()
        .expect("session store")
        .load_records()
        .expect("journal records");
    assert!(records.iter().any(|record| matches!(
        record.entry,
        crate::core::JournalEntry::ModelRequestRecorded(_)
    )));
    assert!(records.iter().any(|record| matches!(
        record.entry,
        crate::core::JournalEntry::ModelResponseRecorded(_)
    )));
}

#[tokio::test]
async fn runtime_writes_config_snapshot_when_session_is_persisted() {
    let config_root = tempfile::tempdir().expect("config root");
    let workspace = tempfile::tempdir().expect("workspace");
    let config_path = config_root.path().join("configs").join("config.toml");
    let mut config = AppConfig::default();
    config.profile.name = "snapshot-profile".to_owned();
    config.permissions.mode = PermissionMode::Auto;
    crate::test_support::select_test_modules(&mut config, "coding.plan_execute_review");
    let runtime = AgentRuntime::builder(config, workspace.path().to_path_buf())
        .with_session_storage(crate::test_support::storage(std::path::Path::new(".")))
        .with_config_path(Some(&config_path))
        .with_module_catalog(test_catalog())
        .build()
        .expect("runtime");
    runtime.start_session().await.expect("start session");
    assert!(!runtime.session_dir().expect("session dir").exists());
    replace_workflow_for_test(&runtime, Arc::new(DelayedWorkflow)).await;
    runtime.run("persist session".to_owned()).await.unwrap();

    let store = runtime.session_store().unwrap();
    let read_snapshot = || async {
        store
            .read_metadata_document(crate::core::CONFIG_SNAPSHOT_FILE)
            .await
            .unwrap()
            .unwrap()
    };
    let first = read_snapshot().await;
    runtime.run("same config".to_owned()).await.unwrap();
    assert_eq!(read_snapshot().await.etag, first.etag);
    let value = first.value;

    assert_eq!(
        value["schema_version"],
        crate::core::SessionConfigSnapshot::SCHEMA_VERSION
    );
    assert_eq!(value["active_provider"], "fake");
    assert_eq!(value["profile_name"], "snapshot-profile");
    assert_eq!(value["modules"]["workflow"], "coding.plan_execute_review");
    assert_eq!(value["modules"]["context"], "simple");
    assert_eq!(value["modules"]["policy"], "ask_write");
    assert!(value["modules"].get("compactor").is_none());
    assert!(value["modules"].get("tool_exposure").is_none());
    assert_eq!(value["agent_control_surface"], "task");
    assert!(value.get("subagent_surface").is_none());
    assert_eq!(value["permission_mode_default"], "auto");
    assert_eq!(value["approval_available"], false);
    assert!(value["tools"].as_array().is_some());

    let mut reloaded_config = AppConfig::default();
    reloaded_config.profile.name = "reloaded-profile".to_owned();
    let mut reloaded_assembly = PreparedAssembly::from_catalog(
        reloaded_config.clone(),
        workspace.path().to_path_buf(),
        None,
        test_catalog(),
    )
    .expect("reloaded assembly");
    reloaded_assembly.registry_mut().workflow = Arc::new(DelayedWorkflow);
    let reloaded_snapshot = SessionConfigSnapshot::from_runtime_config(
        &reloaded_config,
        reloaded_assembly.registry(),
        PermissionMode::Normal,
        runtime.approval_available(),
    );
    runtime
        .reload_assembly(reloaded_assembly, Some(reloaded_snapshot))
        .await
        .expect("reload registry");
    runtime
        .set_model_name("runtime-model-override".to_owned())
        .await
        .unwrap();
    runtime
        .set_reasoning_effort(Some("high".to_owned()))
        .await
        .unwrap();
    runtime
        .set_permission_mode(PermissionMode::FullAccess)
        .await;
    runtime.run("after reload".to_owned()).await.unwrap();

    let records = runtime
        .session
        .session_store
        .as_ref()
        .expect("session store")
        .load_records()
        .expect("journal records");
    let (opened, module_epoch) = records
        .iter()
        .rev()
        .find_map(|record| match &record.entry {
            crate::core::JournalEntry::TurnOpened(opened) => Some((opened, opened.module_epoch)),
            _ => None,
        })
        .expect("latest turn_opened");
    let refreshed = read_snapshot().await;
    assert_ne!(refreshed.etag, first.etag);
    assert_eq!(refreshed.value, opened.config_snapshot);
    let snapshots: Vec<_> = records
        .iter()
        .filter_map(|record| match &record.entry {
            crate::core::JournalEntry::TurnOpened(turn) => Some(&turn.config_snapshot),
            _ => None,
        })
        .collect();
    assert_eq!(snapshots, [&value, &value, &refreshed.value]);
    let turn_snapshot: SessionConfigSnapshot =
        serde_json::from_value(opened.config_snapshot.clone()).expect("turn config snapshot");
    assert_eq!(module_epoch, 1);
    assert_eq!(turn_snapshot.profile_name, "reloaded-profile");
    assert_eq!(turn_snapshot.model.unwrap().model, "runtime-model-override");
    assert_eq!(turn_snapshot.reasoning.effort.as_deref(), Some("high"));
    assert_eq!(
        turn_snapshot.permission_mode_default,
        PermissionMode::FullAccess
    );
}

#[tokio::test]
async fn run_errors_when_workflow_timeout_is_reached() {
    let cwd = tempfile::tempdir().expect("temp dir");
    let mut config = AppConfig::default();
    config.runtime.workflow_timeout_ms = 50;
    let runtime = AgentRuntime::builder(config, cwd.path().to_path_buf())
        .with_module_catalog(test_catalog())
        .build()
        .expect("runtime");
    replace_workflow_for_test(&runtime, Arc::new(HangingWorkflow)).await;

    let error = runtime
        .run("current".to_owned())
        .await
        .expect_err("hung workflow must time out");

    assert!(error.to_string().contains("workflow timed out after 50ms"));
}

#[tokio::test]
async fn workflow_timeout_zero_disables_runtime_timeout() {
    let cwd = tempfile::tempdir().expect("temp dir");
    let mut config = AppConfig::default();
    config.runtime.workflow_timeout_ms = 0;
    let runtime = AgentRuntime::builder(config, cwd.path().to_path_buf())
        .with_module_catalog(test_catalog())
        .build()
        .expect("runtime");
    replace_workflow_for_test(&runtime, Arc::new(DelayedWorkflow)).await;

    let output = runtime.run("current".to_owned()).await.unwrap();

    assert_eq!(output.text, "done");
}

#[tokio::test]
async fn reload_assembly_publishes_matching_plan_without_mutating_running_turn() {
    let cwd = tempfile::tempdir().expect("temp dir");
    let mut config = AppConfig::default();
    crate::test_support::storage_config(&mut config);
    let runtime = Arc::new(
        AgentRuntime::builder(config, cwd.path().to_path_buf())
            .with_module_catalog(test_catalog())
            .build()
            .expect("runtime"),
    );
    let workflow = Arc::new(SnapshotProbeWorkflow {
        wait_once: Arc::new(AtomicBool::new(true)),
        started: Arc::new(tokio::sync::Notify::new()),
        proceed: Arc::new(tokio::sync::Notify::new()),
    });
    replace_workflow_for_test(&runtime, workflow.clone()).await;

    let running_runtime = runtime.clone();
    let running = tokio::spawn(async move { running_runtime.run("probe".to_owned()).await });
    workflow.started.notified().await;

    let mut next_config = crate::test_model::config();
    add_probe_tool(&mut next_config, "late_tool");
    let next_catalog = crate::test_support::module_catalog_for(&next_config);
    let next_assembly =
        PreparedAssembly::from_catalog(next_config, cwd.path().to_path_buf(), None, next_catalog)
            .expect("next assembly");
    let report = runtime
        .reload_assembly(next_assembly, None)
        .await
        .expect("reload registry");
    assert_eq!(report.old_epoch, 0);
    assert_eq!(report.new_epoch, 1);
    assert!(report.tool_names.iter().any(|name| name == "late_tool"));
    let active_plan = runtime.assembly_plan().await;
    assert!(
        active_plan
            .tools
            .requested
            .iter()
            .any(|name| name == "late_tool")
    );

    workflow.proceed.notify_one();
    let running_output = running
        .await
        .expect("running task")
        .expect("running output");
    assert_eq!(running_output.text, "has_late_tool=false");

    replace_workflow_for_test(&runtime, workflow).await;
    let next_output = runtime.run("probe after reload".to_owned()).await.unwrap();
    assert_eq!(next_output.text, "has_late_tool=true");
}
