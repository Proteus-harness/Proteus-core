//! Round-trip тест process agent-а: реальный дочерний процесс
//! `proteus server stdio` (workspace binary или PROTEUS_TEST_BINARY) с минимальным
//! конфигом (fake model, workflow selection отсутствует), запуск роли, resume по task_id
//! и отдельные durable sessions свежих задач при переиспользовании процесса.

#[path = "support/model.rs"]
mod test_model;

#[path = "support/agent_context.rs"]
mod agent_context;

#[path = "process_agent_pool/admission.rs"]
mod admission;
#[path = "process_agent_pool/binding.rs"]
mod binding;
#[path = "process_agent_pool/collaboration.rs"]
mod collaboration;
#[cfg(unix)]
#[path = "process_agent_pool/fresh_reuse.rs"]
mod fresh_reuse;
#[path = "process_agent_pool/model_selection.rs"]
mod model_selection;
#[path = "process_agent_pool/rotation.rs"]
mod rotation;

use std::{path::PathBuf, sync::Arc};

use proteus_contracts::{
    contracts::{AgentControl, AgentControlRequest, AgentLifecycleStatus},
    domain::{AgentTask, Event, new_thread_id},
};
use proteus_core::core::{AgentControlConfig, AgentControlRuntime, InMemoryEventStore};
use serde_json::json;

struct ReadableBindingEvents(Arc<InMemoryEventStore>);

#[async_trait::async_trait]
impl proteus_contracts::contracts::EventSink for ReadableBindingEvents {
    async fn append(
        &self,
        envelope: proteus_contracts::domain::EventEnvelope,
    ) -> anyhow::Result<()> {
        if let Event::SubagentSessionBound {
            session_id,
            session_dir,
            ..
        } = &envelope.event
        {
            let store = proteus_core::core::SessionStore::open(
                session_storage_fixture::storage(std::path::Path::new(".")),
                session_dir.clone(),
            )
            .expect("binding must not expose an unmaterialized session");
            assert_eq!(store.session_id(), *session_id);
            store
                .load_messages()
                .expect("bound session is already readable");
        }
        proteus_contracts::contracts::EventSink::append(self.0.as_ref(), envelope).await
    }
}

use agent_context::test_runtime_context;

/// Конфиг ребёнка: fake model (без сети), workflow selection отсутствует
/// (мгновенный structural ответ), event log внутри tempdir.
fn write_child_config(config_home: &std::path::Path) -> PathBuf {
    let configs_dir = config_home.join("configs");
    std::fs::create_dir_all(&configs_dir).expect("create configs dir");
    let config_path = configs_dir.join("config.toml");
    std::fs::write(
        &config_path,
        String::from(concat!(
            "active_provider = \"fake\"\n\n",
            "[providers.fake]\n",
            "provider = \"fake\"\n",
            "model = \"fake-tool-model\"\n",
        )) + &test_model::toml_component(),
    )
    .expect("write child config");
    test_model::storage_config_file(&config_path);
    config_path
}

fn write_tool_surface_child_config(
    config_home: &std::path::Path,
    name: &str,
    enabled_tools: &[&str],
) -> PathBuf {
    let configs_dir = config_home.join("configs");
    std::fs::create_dir_all(&configs_dir).expect("create configs dir");
    let config_path = configs_dir.join(format!("{name}.toml"));
    let worker = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/modules/agent-worker/agent.py")
        .canonicalize()
        .expect("canonical agent worker path");
    let worker = serde_json::to_string(&worker.to_string_lossy()).expect("quote worker path");
    let policy_worker = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/process_allow_all_policy.py")
        .canonicalize()
        .expect("canonical policy worker path");
    let policy_worker =
        serde_json::to_string(&policy_worker.to_string_lossy()).expect("quote policy worker path");
    let memory_component = if enabled_tools.contains(&"remember_fact") {
        format!(
            "\n[components.fixture-memory]\ncommand = {}\n[components.fixture-memory.exports.tool.jsonl_memory]\n",
            serde_json::to_string(&test_model::reference_module()).expect("quote memory worker")
        )
    } else {
        String::new()
    };
    let enabled_tools = serde_json::to_string(enabled_tools).expect("serialize enabled tools");
    std::fs::write(
        &config_path,
        format!(
            r#"active_provider = "fake"

[providers.fake]
provider = "fake"
model = "fake-tool-model"

[modules]
workflow = "python_agent_loop"
policy = "fixture_allow_all"

[components.python-agent]
command = "python3"
args = ["-B", {worker}]
handshake_timeout_ms = 30000

[components.python-agent.exports.workflow.python_agent_loop]

[components.fixture-policy]
command = "python3"
args = ["-B", {policy_worker}]
handshake_timeout_ms = 30000

[components.fixture-policy.exports.policy.fixture_allow_all]

[module_config.workflow.python_agent_loop]
max_tool_rounds = 2
system_instructions = "Report only from this peer's configured tool surface."

[tools]
enabled = {enabled_tools}
"#
        ) + &test_model::toml_component()
            + &memory_component,
    )
    .expect("write tool-surface child config");
    test_model::storage_config_file(&config_path);
    config_path
}

fn proteus_binary() -> PathBuf {
    std::env::var_os("PROTEUS_TEST_BINARY")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_proteus")))
}

fn runner_from_json(value: serde_json::Value) -> Arc<dyn AgentControl> {
    let config: AgentControlConfig = serde_json::from_value(value).expect("agent control config");
    AgentControlRuntime::from_config(&config)
        .expect("build agent control runtime")
        .service()
        .expect("configured agent control service")
}

fn process_runner(config_path: &std::path::Path) -> Arc<dyn AgentControl> {
    process_runner_with_idle_cap(config_path, 8)
}

fn process_runner_with_idle_cap(
    config_path: &std::path::Path,
    max_idle_processes: usize,
) -> Arc<dyn AgentControl> {
    runner_from_json(json!({
        "binary": proteus_binary(),
        "max_idle_processes": max_idle_processes,
        "roles": [
            {
                "name": "helper",
                "description": "Stub helper child",
                "config": config_path.to_string_lossy(),
                "timeout_ms": 60000
            }
        ]
    }))
}

async fn inline_process_runner(
    config_home: &std::path::Path,
    children: &[(&str, &std::path::Path)],
) -> Arc<dyn AgentControl> {
    let roles = children
        .iter()
        .map(|(name, path)| {
            let source = std::fs::read_to_string(path).expect("child source");
            let child: toml::Value = toml::from_str(&source).expect("child TOML");
            json!({
                "name": name,
                "description": "Explicit inline process peer",
                "timeout_ms": 60000,
                "config": child,
            })
        })
        .collect::<Vec<_>>();
    let path = config_home.join("configs/agent.json");
    std::fs::write(
        &path,
        serde_json::to_vec_pretty(&json!({
            "agent_control": {"binary": proteus_binary(), "roles": roles}
        }))
        .unwrap(),
    )
    .unwrap();
    // The source is genuinely self-contained: no child file remains to load.
    for (_, child) in children {
        std::fs::remove_file(child).unwrap();
    }
    let config = proteus_core::core::AppConfig::load(Some(&path))
        .await
        .expect("load the one-file assembly");
    AgentControlRuntime::from_config(&config.agent_control)
        .expect("inline process runner")
        .service()
        .unwrap()
}

#[tokio::test]
async fn process_agent_pool_round_trips_turn_resume_and_fresh_task() {
    let config_home = tempfile::tempdir().expect("config home");
    let workspace = tempfile::tempdir().expect("workspace");
    let config_path = write_child_config(config_home.path());
    let runner = inline_process_runner(config_home.path(), &[("helper", &config_path)]).await;

    let events = Arc::new(InMemoryEventStore::new());
    let mut ctx = test_runtime_context(events.clone());
    ctx.events = Arc::new(proteus_contracts::contracts::EventEmitter::new(Arc::new(
        ReadableBindingEvents(events.clone()),
    )));
    let parent_thread_id = ctx.thread_id;
    let task = AgentTask::new("delegate", workspace.path().to_path_buf());

    // Первый прогон: полный round-trip через дочерний процесс.
    let first = runner
        .run(
            AgentControlRequest::new("helper", "first task", task.clone())
                .with_description("first delegation"),
            ctx.clone(),
        )
        .await
        .expect("first child turn");

    assert_eq!(first.status, AgentLifecycleStatus::Completed);
    assert!(
        first.summary.contains("no workflow module is selected"),
        "summary: {}",
        first.summary
    );
    assert_eq!(first.metadata["resumable"], json!(true));
    let summaries = proteus_core::core::list_workspace_session_summaries(
        session_storage_fixture::storage(std::path::Path::new(".")),
        config_home.path(),
        workspace.path(),
    )
    .unwrap();
    assert_eq!(summaries.len(), 1);
    let physical_child = summaries[0].session_id;
    assert_eq!(summaries[0].parent_session_id, Some(ctx.session_id));
    let first_session: proteus_contracts::app_protocol::AppSubagentSession =
        serde_json::from_value(first.metadata["subagent_session"].clone()).unwrap();
    assert_eq!(first_session.session_id, physical_child);
    assert_eq!(first_session.session_dir, summaries[0].session_dir);
    let child_thread_id = first.child_thread_id.expect("child thread id");
    assert_ne!(child_thread_id, parent_thread_id);

    let envelopes = events.envelopes().await;
    let started = envelopes
        .iter()
        .find(|envelope| matches!(envelope.event, Event::SubagentStarted { .. }))
        .expect("SubagentStarted");
    assert_eq!(started.thread_id, parent_thread_id);
    let finished = envelopes
        .iter()
        .find_map(|envelope| match &envelope.event {
            Event::SubagentFinished { status, .. } => Some(status.clone()),
            _ => None,
        })
        .expect("SubagentFinished");
    assert_eq!(finished, "completed");
    assert!(envelopes.iter().any(|envelope| matches!(&envelope.event,
        Event::SubagentSessionBound { child_thread_id: id, session_id, session_dir }
            if *id == child_thread_id && *session_id == physical_child && *session_dir == first_session.session_dir)));

    // Resume по task_id: тот же процесс, тот же child_thread_id.
    let resumed = runner
        .run(
            AgentControlRequest::new("helper", "continue the task", task.clone())
                .with_metadata(json!({ "task_id": child_thread_id.to_string() })),
            ctx.clone(),
        )
        .await
        .expect("resumed child turn");
    assert_eq!(resumed.status, AgentLifecycleStatus::Completed);
    assert_eq!(resumed.child_thread_id, Some(child_thread_id));
    assert_eq!(
        resumed.metadata["subagent_session"],
        first.metadata["subagent_session"]
    );
    let first_journal = first_session.session_dir.join("journal.jsonl");
    let first_history = std::fs::read(&first_journal).unwrap();

    // Свежая задача (без task_id): та же роль, но новый child thread —
    // durable session меняется, предыдущая история остаётся доступна.
    let fresh = runner
        .run(
            AgentControlRequest::new("helper", "brand new task", task.clone()),
            ctx.clone(),
        )
        .await
        .expect("fresh child turn");
    assert_eq!(fresh.status, AgentLifecycleStatus::Completed);
    assert_ne!(fresh.child_thread_id, Some(child_thread_id));
    let summaries = proteus_core::core::list_workspace_session_summaries(
        session_storage_fixture::storage(std::path::Path::new(".")),
        config_home.path(),
        workspace.path(),
    )
    .unwrap();
    assert_eq!(
        summaries.len(),
        2,
        "fresh tasks retain separate durable sessions"
    );
    let fresh_session: proteus_contracts::app_protocol::AppSubagentSession =
        serde_json::from_value(fresh.metadata["subagent_session"].clone()).unwrap();
    assert_ne!(fresh_session.session_id, physical_child);
    assert_ne!(fresh_session.session_dir, first_session.session_dir);
    assert_eq!(
        std::fs::read(&first_journal).unwrap(),
        first_history,
        "a fresh task must not mutate the previous task's history"
    );
    assert!(
        summaries
            .iter()
            .all(|row| row.parent_session_id == Some(ctx.session_id))
    );
    // A nested caller's actual durable identity is the immediate parent.
    let mut nested_ctx = ctx;
    nested_ctx.session_id = physical_child;
    runner
        .run(
            AgentControlRequest::new("helper", "nested task", task),
            nested_ctx,
        )
        .await
        .unwrap();
    let summaries = proteus_core::core::list_workspace_session_summaries(
        session_storage_fixture::storage(std::path::Path::new(".")),
        config_home.path(),
        workspace.path(),
    )
    .unwrap();
    assert_eq!(
        summaries.len(),
        3,
        "another parent must not reuse the root's child"
    );
    assert!(
        summaries
            .iter()
            .any(|row| row.parent_session_id == Some(physical_child))
    );
}

/// Two independent inline configs in one source retain separate tool authority.
/// The parent has no configured tools and no external child files survive.
#[tokio::test]
async fn process_peers_derive_distinct_tool_surfaces_from_child_configs() {
    let config_home = tempfile::tempdir().expect("config home");
    let workspace = tempfile::tempdir().expect("workspace");
    let empty_config = write_tool_surface_child_config(config_home.path(), "empty", &[]);
    let memory_config =
        write_tool_surface_child_config(config_home.path(), "memory", &["remember_fact"]);
    let runner = inline_process_runner(
        config_home.path(),
        &[("empty", &empty_config), ("memory", &memory_config)],
    )
    .await;

    assert!(
        runner
            .profiles()
            .iter()
            .all(|role| role.name == "empty" || role.name == "memory"),
        "control profiles expose only configured agent identities"
    );

    let ctx = test_runtime_context(Arc::new(InMemoryEventStore::new()));
    let task = AgentTask::new("report surface", workspace.path().to_path_buf());
    let empty = runner
        .run(
            AgentControlRequest::new("empty", "report configured surface", task.clone()),
            ctx.clone(),
        )
        .await
        .expect("empty peer turn");
    let memory = runner
        .run(
            AgentControlRequest::new("memory", "report configured surface", task),
            ctx,
        )
        .await
        .expect("memory peer turn");

    assert!(empty.summary.contains("tools=0"), "{}", empty.summary);
    assert!(memory.summary.contains("tools=1"), "{}", memory.summary);
}

#[tokio::test]
async fn process_agent_pool_rejects_unknown_task_id_and_foreign_role() {
    let config_home = tempfile::tempdir().expect("config home");
    let workspace = tempfile::tempdir().expect("workspace");
    let config_path = write_child_config(config_home.path());
    let runner = process_runner(&config_path);

    let events = Arc::new(InMemoryEventStore::new());
    let ctx = test_runtime_context(events);
    let task = AgentTask::new("delegate", workspace.path().to_path_buf());

    let unknown = runner
        .run(
            AgentControlRequest::new("helper", "resume nothing", task.clone())
                .with_metadata(json!({ "task_id": new_thread_id().to_string() })),
            ctx.clone(),
        )
        .await
        .expect_err("unknown task_id must fail");
    assert!(
        unknown.to_string().contains("unknown task_id"),
        "{unknown:#}"
    );

    let missing_role = runner
        .run(AgentControlRequest::new("mystery", "who", task), ctx)
        .await
        .expect_err("unknown role must fail");
    assert!(
        missing_role
            .to_string()
            .contains("unknown agent profile: mystery"),
        "{missing_role:#}"
    );
}

/// Параллельный запуск двух детей одной parallel_safe-роли через
/// spawn/wait: оба turn-а завершаются, дети живут на разных child thread.
/// Resume по task_id второго ребёнка продолжает его process-session
/// (resumable-учёт по process id, а не по слоту роли).
#[tokio::test]
async fn process_agent_pool_spawns_parallel_children_and_resumes_by_task_id() {
    let config_home = tempfile::tempdir().expect("config home");
    let workspace = tempfile::tempdir().expect("workspace");
    let config_path = write_child_config(config_home.path());
    let runner = runner_from_json(json!({
        "binary": proteus_binary(),
        "roles": [
            {
                "name": "helper",
                "description": "Stub helper child",
                "config": config_path.to_string_lossy(),
                "parallel_safe": true,
                "max_processes": 2,
                "timeout_ms": 60000
            }
        ]
    }));

    let events = Arc::new(InMemoryEventStore::new());
    let ctx = test_runtime_context(events.clone());
    let task = AgentTask::new("delegate", workspace.path().to_path_buf());

    assert!(
        runner.profiles()[0].parallel_safe,
        "role spec must carry parallel_safe"
    );

    let first = runner
        .spawn(
            AgentControlRequest::new("helper", "branch one", task.clone()),
            ctx.clone(),
        )
        .await
        .expect("spawn first child");
    let second = runner
        .spawn(
            AgentControlRequest::new("helper", "branch two", task.clone()),
            ctx.clone(),
        )
        .await
        .expect("spawn second child");
    assert_ne!(first.spawn_id, second.spawn_id);
    assert_ne!(first.child_thread_id, second.child_thread_id);

    // Оба Started уже в event stream — до первого wait.
    let started = events
        .envelopes()
        .await
        .iter()
        .filter(|envelope| matches!(envelope.event, Event::SubagentStarted { .. }))
        .count();
    assert_eq!(started, 2);

    let first_result = runner.wait(&first).await.expect("first child result");
    let second_result = runner.wait(&second).await.expect("second child result");
    assert_eq!(first_result.status, AgentLifecycleStatus::Completed);
    assert_eq!(second_result.status, AgentLifecycleStatus::Completed);

    // Resume второго ребёнка: его процесс в пуле, session-история жива.
    // (Первый resume-ить нельзя без гонки: если дети успели пройти через
    // один процесс, NewSession свежей задачи хоронит старые task_id-ы.)
    let resumed = runner
        .run(
            AgentControlRequest::new("helper", "continue branch two", task)
                .with_metadata(json!({ "task_id": second.child_thread_id.to_string() })),
            ctx,
        )
        .await
        .expect("resume second child");
    assert_eq!(resumed.status, AgentLifecycleStatus::Completed);
    assert_eq!(resumed.child_thread_id, Some(second.child_thread_id));
}

/// История, очищенная под свежую задачу, хоронит старые task_id-ы того же
/// процесса: resume по ним честно отклоняется, а не продолжает пустую
/// session.
#[tokio::test]
async fn process_agent_pool_fresh_task_invalidates_prior_task_ids_of_reused_process() {
    let config_home = tempfile::tempdir().expect("config home");
    let workspace = tempfile::tempdir().expect("workspace");
    let config_path = write_child_config(config_home.path());
    collaboration::fresh_task_expires_facade_history(&config_path, workspace.path()).await;
}

/// Fresh-задача с другим cwd не реюзает idle-процесс (его `--cwd`
/// зафиксирован при спавне): роль получает новый процесс, а session-история
/// первого не очищается — его task_id остаётся resumable. Без cwd-проверки
/// реюз ломал бы worktree-изоляцию пишущих детей.
#[tokio::test]
async fn process_agent_pool_fresh_task_with_different_cwd_spawns_new_process() {
    let config_home = tempfile::tempdir().expect("config home");
    let workspace_a = tempfile::tempdir().expect("workspace a");
    let workspace_b = tempfile::tempdir().expect("workspace b");
    let config_path = write_child_config(config_home.path());
    let runner = process_runner(&config_path);

    let events = Arc::new(InMemoryEventStore::new());
    let ctx = test_runtime_context(events);

    let task_a = AgentTask::new("delegate", workspace_a.path().to_path_buf());
    let first = runner
        .run(
            AgentControlRequest::new("helper", "first task", task_a.clone()),
            ctx.clone(),
        )
        .await
        .expect("first child turn");
    let first_task_id = first.child_thread_id.expect("child thread id");

    // Fresh-задача в другом cwd: должен подняться новый процесс, а не
    // NewSession на процессе из workspace_a.
    let task_b = AgentTask::new("delegate", workspace_b.path().to_path_buf());
    runner
        .run(
            AgentControlRequest::new("helper", "other workspace task", task_b),
            ctx.clone(),
        )
        .await
        .expect("fresh child turn in another cwd");

    // Первый ребёнок не тронут — resume по его task_id продолжает работать.
    let resumed = runner
        .run(
            AgentControlRequest::new("helper", "continue first", task_a)
                .with_metadata(json!({ "task_id": first_task_id.to_string() })),
            ctx,
        )
        .await
        .expect("resume of first child must survive foreign-cwd fresh task");
    assert_eq!(resumed.child_thread_id, Some(first_task_id));
}

#[tokio::test]
async fn process_agent_pool_idle_cap_zero_disables_resume_retention() {
    let config_home = tempfile::tempdir().expect("config home");
    let workspace = tempfile::tempdir().expect("workspace");
    let config_path = write_child_config(config_home.path());
    let runner = process_runner_with_idle_cap(&config_path, 0);
    let ctx = test_runtime_context(Arc::new(InMemoryEventStore::new()));
    let task = AgentTask::new("delegate", workspace.path().to_path_buf());

    let result = runner
        .run(
            AgentControlRequest::new("helper", "one shot", task.clone()),
            ctx.clone(),
        )
        .await
        .expect("child turn");
    assert_eq!(result.metadata["resumable"], json!(false));
    let task_id = result.child_thread_id.expect("child thread id");

    let error = runner
        .run(
            AgentControlRequest::new("helper", "continue", task)
                .with_metadata(json!({ "task_id": task_id.to_string() })),
            ctx,
        )
        .await
        .expect_err("cap zero must expire task id");
    assert!(error.to_string().contains("unknown task_id"), "{error:#}");
}

#[tokio::test]
async fn process_agent_pool_global_idle_cap_evicts_oldest_workspace() {
    let config_home = tempfile::tempdir().expect("config home");
    let workspace_a = tempfile::tempdir().expect("workspace a");
    let workspace_b = tempfile::tempdir().expect("workspace b");
    let config_path = write_child_config(config_home.path());
    let runner = process_runner_with_idle_cap(&config_path, 1);
    let ctx = test_runtime_context(Arc::new(InMemoryEventStore::new()));
    let task_a = AgentTask::new("delegate", workspace_a.path().to_path_buf());
    let task_b = AgentTask::new("delegate", workspace_b.path().to_path_buf());

    let first = runner
        .run(
            AgentControlRequest::new("helper", "workspace a", task_a.clone()),
            ctx.clone(),
        )
        .await
        .expect("first child");
    let first_id = first.child_thread_id.expect("first task id");
    let second = runner
        .run(
            AgentControlRequest::new("helper", "workspace b", task_b.clone()),
            ctx.clone(),
        )
        .await
        .expect("second child");
    let second_id = second.child_thread_id.expect("second task id");

    let expired = runner
        .run(
            AgentControlRequest::new("helper", "continue a", task_a)
                .with_metadata(json!({ "task_id": first_id.to_string() })),
            ctx.clone(),
        )
        .await
        .expect_err("oldest idle process must be evicted");
    assert!(expired.to_string().contains("unknown task_id"));

    let resumed = runner
        .run(
            AgentControlRequest::new("helper", "continue b", task_b)
                .with_metadata(json!({ "task_id": second_id.to_string() })),
            ctx,
        )
        .await
        .expect("newest idle process must remain resumable");
    assert_eq!(resumed.child_thread_id, Some(second_id));
}

#[tokio::test]
async fn process_agent_pool_resume_touch_updates_global_lru_order() {
    let config_home = tempfile::tempdir().expect("config home");
    let workspace_a = tempfile::tempdir().expect("workspace a");
    let workspace_b = tempfile::tempdir().expect("workspace b");
    let workspace_c = tempfile::tempdir().expect("workspace c");
    let config_path = write_child_config(config_home.path());
    let runner = process_runner_with_idle_cap(&config_path, 2);
    let ctx = test_runtime_context(Arc::new(InMemoryEventStore::new()));
    let task_a = AgentTask::new("delegate", workspace_a.path().to_path_buf());
    let task_b = AgentTask::new("delegate", workspace_b.path().to_path_buf());
    let task_c = AgentTask::new("delegate", workspace_c.path().to_path_buf());

    let first = runner
        .run(
            AgentControlRequest::new("helper", "workspace a", task_a.clone()),
            ctx.clone(),
        )
        .await
        .expect("first child");
    let first_id = first.child_thread_id.expect("first task id");
    let second = runner
        .run(
            AgentControlRequest::new("helper", "workspace b", task_b.clone()),
            ctx.clone(),
        )
        .await
        .expect("second child");
    let second_id = second.child_thread_id.expect("second task id");

    runner
        .run(
            AgentControlRequest::new("helper", "touch a", task_a.clone())
                .with_metadata(json!({ "task_id": first_id.to_string() })),
            ctx.clone(),
        )
        .await
        .expect("resume a");
    runner
        .run(
            AgentControlRequest::new("helper", "workspace c", task_c),
            ctx.clone(),
        )
        .await
        .expect("third child");

    let expired = runner
        .run(
            AgentControlRequest::new("helper", "continue b", task_b)
                .with_metadata(json!({ "task_id": second_id.to_string() })),
            ctx.clone(),
        )
        .await
        .expect_err("untouched b must be the LRU victim");
    assert!(expired.to_string().contains("unknown task_id"));
    runner
        .run(
            AgentControlRequest::new("helper", "continue a again", task_a)
                .with_metadata(json!({ "task_id": first_id.to_string() })),
            ctx,
        )
        .await
        .expect("recently resumed a must remain");
}

#[tokio::test]
async fn process_agent_pool_resume_is_bound_to_session_and_cwd() {
    let config_home = tempfile::tempdir().expect("config home");
    let workspace_a = tempfile::tempdir().expect("workspace a");
    let workspace_b = tempfile::tempdir().expect("workspace b");
    let config_path = write_child_config(config_home.path());
    let runner = process_runner(&config_path);
    let events = Arc::new(InMemoryEventStore::new());
    let ctx_a = test_runtime_context(events.clone());
    let ctx_b = test_runtime_context(events);
    let task_a = AgentTask::new("delegate", workspace_a.path().to_path_buf());
    let task_b = AgentTask::new("delegate", workspace_b.path().to_path_buf());

    let first = runner
        .run(
            AgentControlRequest::new("helper", "workspace a", task_a.clone()),
            ctx_a.clone(),
        )
        .await
        .expect("first child");
    let task_id = first.child_thread_id.expect("task id");

    let foreign_session = runner
        .run(
            AgentControlRequest::new("helper", "steal", task_a.clone())
                .with_metadata(json!({ "task_id": task_id.to_string() })),
            ctx_b,
        )
        .await
        .expect_err("foreign session must not resume child");
    assert!(foreign_session.to_string().contains("another session"));

    let foreign_cwd = runner
        .run(
            AgentControlRequest::new("helper", "wrong cwd", task_b)
                .with_metadata(json!({ "task_id": task_id.to_string() })),
            ctx_a.clone(),
        )
        .await
        .expect_err("foreign cwd must not resume child");
    assert!(foreign_cwd.to_string().contains("different workspace"));

    let resumed = runner
        .run(
            AgentControlRequest::new("helper", "correct owner", task_a)
                .with_metadata(json!({ "task_id": task_id.to_string() })),
            ctx_a,
        )
        .await
        .expect("owner must still resume child after rejected probes");
    assert_eq!(resumed.child_thread_id, Some(task_id));
}

#[path = "support/model.rs"]
mod session_storage_fixture;
