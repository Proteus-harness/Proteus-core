use super::*;
use proteus_core::core::{HistoryMutationKind, JournalEntry, SessionStore, TurnSettlementStatus};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_and_python_workflows_share_the_checkpoint_contract() {
    for workflow in [
        "coding.codex_loop",
        "coding.single_loop",
        "coding.plan_execute_review",
        "python_agent_loop",
    ] {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let config_path = root.path().join("config.json");
        let mut config = test_model::config();
        config.modules.workflow = Some(workflow.into());
        config.modules.context = Some("simple".into());
        config.modules.policy = Some("allow_all".into());
        let mut reference = json!({
            "command": test_model::reference_module(),
            "exports": {"context": {"simple": {}}, "policy": {"allow_all": {}}}
        });
        if workflow != "python_agent_loop" {
            reference["exports"]["workflow"] = json!({workflow: {}});
        } else {
            config.components.insert("python-workflow".into(), serde_json::from_value(json!({
                "command": "python3", "args": ["-B", workspace_file("examples/modules/agent-worker/agent.py")],
                "exports": {"workflow": {workflow: {}}}
            })).unwrap());
        }
        config.components.insert(
            "reference".into(),
            serde_json::from_value(reference).unwrap(),
        );
        let runtime = AgentRuntime::builder(config, workspace)
            .with_config_path(Some(&config_path))
            .build_async()
            .await
            .unwrap();
        let output = runtime.run("hello".into()).await.unwrap();
        let expected = runtime.history().await.unwrap();
        let session = runtime.session_dir().unwrap().to_owned();
        drop(runtime);
        let store =
            SessionStore::open(session_storage_fixture::storage(Path::new(".")), session).unwrap();
        let journal = std::fs::read(store.journal_path()).unwrap();
        let projection = store.load_projection().unwrap();
        assert_eq!(projection.history, expected, "{workflow}");
        assert!(projection.unsettled_turns.is_empty(), "{workflow}");
        let mut settlements =
            projection
                .records
                .iter()
                .enumerate()
                .filter_map(|(index, record)| match &record.entry {
                    JournalEntry::TurnSettled(settlement) => Some((index, record, settlement)),
                    _ => None,
                });
        let (index, record, settlement) = settlements.next().expect("settled turn");
        assert!(settlements.next().is_none(), "{workflow}");
        assert!(record.turn_id.is_some(), "{workflow}");
        assert_eq!(
            settlement.status,
            TurnSettlementStatus::Success,
            "{workflow}"
        );
        assert_eq!(
            settlement.output.as_ref().unwrap().text,
            output.text,
            "{workflow}"
        );
        assert!(
            projection.records[..index].iter().any(|checkpoint| {
                checkpoint.turn_id == record.turn_id
                    && matches!(&checkpoint.entry,
                JournalEntry::HistoryMutated(mutation)
                if mutation.mutation == HistoryMutationKind::Checkpoint)
            }),
            "{workflow}: checkpoint before settlement"
        );
        assert_eq!(std::fs::read(store.journal_path()).unwrap(), journal);
    }
}

fn preparation_probe_config() -> AppConfig {
    let mut config = test_model::config();
    config.modules.workflow = Some("checkpoint_probe".into());
    test_model::add_allow_all_policy(&mut config);
    config.components.insert("checkpoint-probe".into(),serde_json::from_value(json!({
        "command":"python3", "args":["-B",workspace_file("crates/proteus-core/tests/fixtures/preparation_checkpoint_workflow.py")],
        "exports":{"workflow":{"checkpoint_probe":{}}}
    })).unwrap());
    config.tools.enabled = vec!["checkpoint_probe".into()];
    config.components.insert("checkpoint-probe-tool".into(), serde_json::from_value(json!({
        "command": "python3", "args": ["-B", workspace_file("crates/proteus-core/tests/fixtures/process_probe_tool.py")],
        "exports": {"tool": {"checkpoint_probe": {}}}
    })).unwrap());
    config
}

#[tokio::test]
async fn long_plain_checkpoints_commit_only_the_new_messages_and_replay_exactly() {
    let workspace = tempfile::tempdir().unwrap();
    let config_path = workspace.path().join("config.toml");
    let runtime = AgentRuntime::builder(preparation_probe_config(), workspace.path().into())
        .with_config_path(Some(config_path.as_path()))
        .build_async()
        .await
        .unwrap();
    runtime.run("large_seed".into()).await.unwrap();
    runtime.run("repeat".into()).await.unwrap();
    let expected = runtime.history().await.unwrap();
    let session = runtime.session_dir().unwrap().to_owned();
    drop(runtime);
    let store =
        SessionStore::open(session_storage_fixture::storage(Path::new(".")), session).unwrap();
    let projection = store.load_projection().unwrap();
    assert_eq!(projection.history, expected);
    let latest = projection.records.last().unwrap().turn_id;
    let writes: Vec<_> = projection
        .records
        .iter()
        .filter(|row| row.turn_id == latest)
        .filter_map(|row| match &row.entry {
            JournalEntry::HistoryMutated(change) => Some((change.mutation, change.messages.len())),
            _ => None,
        })
        .collect();
    assert_eq!(writes, vec![(HistoryMutationKind::Append, 1); 3]);
}

fn with_conversation(mut config: AppConfig) -> AppConfig {
    config.modules.session_storage = Some("conversation".into());
    config.components.remove("test-session-storage");
    config.components.insert(
        "checkpoint-storage".into(),
        serde_json::from_value(json!({
            "command": std::env::var("PROTEUS_TEST_SESSION_STORAGE_MODULE").unwrap(),
            "exports": {"session_storage": {"conversation": {}}}
        }))
        .unwrap(),
    );
    config
}

#[tokio::test]
async fn doubling_tool_steps_keeps_logical_journal_growth_linear() {
    let workspace = tempfile::tempdir().unwrap();
    let config = with_conversation(preparation_probe_config());
    let path = workspace.path().join("config.toml");
    let runtime = AgentRuntime::builder(config.clone(), workspace.path().into())
        .with_config_path(Some(&path))
        .build_async()
        .await
        .unwrap();
    runtime.run("large_seed".into()).await.unwrap();
    runtime.run("growth_tools".into()).await.unwrap();
    let session = runtime.session_dir().unwrap().to_owned();
    let expected = runtime.history().await.unwrap();
    drop(runtime);
    let service =
        proteus_core::core::configured_session_storage(&config, workspace.path()).unwrap();
    let store = SessionStore::open(service, session).unwrap();
    let projection = store.load_projection().unwrap();
    assert_eq!(projection.history, expected);
    // Count expanded records. SQLite shares blocks even when a checkpoint
    // accidentally serializes the entire growing conversation on every step.
    let turn = projection.records.last().unwrap().turn_id;
    let mut bytes = 0;
    let mut checkpoints = Vec::new();
    for row in projection.records.iter().filter(|row| row.turn_id == turn) {
        bytes += serde_json::to_vec(&row.entry).unwrap().len();
        if let JournalEntry::HistoryMutated(change) = &row.entry
            && !change.tool_results.is_empty()
        {
            checkpoints.push(bytes);
        }
    }
    assert_eq!(checkpoints.len(), 12);
    let (half, all) = (checkpoints[5], checkpoints[11]);
    eprintln!("logical journal: 6 steps {half} bytes, 12 steps {all} bytes");
    assert!(
        all * 2 < half * 5,
        "6 steps: {half} logical bytes, 12 steps: {all}"
    );
}

#[tokio::test]
async fn bound_checkpoints_write_only_the_following_rows_and_replay_exactly() {
    let workspace = tempfile::tempdir().unwrap();
    let config_path = workspace.path().join("config.toml");
    let config = with_conversation(preparation_probe_config());
    let runtime = AgentRuntime::builder(config.clone(), workspace.path().into())
        .with_config_path(Some(config_path.as_path()))
        .build_async()
        .await
        .unwrap();
    runtime.run("large_seed".into()).await.unwrap();
    let session = runtime.session_dir().unwrap().to_owned();
    drop(runtime);
    let runtime = AgentRuntime::builder(config.clone(), workspace.path().into())
        .with_config_path(Some(config_path.as_path()))
        .resume_from_session_dir(&session, proteus_contracts::domain::new_thread_id())
        .unwrap()
        .build_async()
        .await
        .unwrap();
    assert_eq!(
        runtime.run("bound_tools".into()).await.unwrap().text,
        "accepted"
    );
    let expected = runtime.history().await.unwrap();
    drop(runtime);

    let service =
        proteus_core::core::configured_session_storage(&config, workspace.path()).unwrap();
    assert!(service.supports_checkpoint_suffix());
    let store = SessionStore::open(service, session).unwrap();
    let projection = store.load_projection().unwrap();
    assert_eq!(projection.history, expected);
    let suffixes: Vec<_> = projection
        .records
        .iter()
        .filter_map(|record| {
            let JournalEntry::HistoryMutated(mutation) = &record.entry else {
                return None;
            };
            let HistoryMutationKind::CheckpointSuffix { prefix_len } = mutation.mutation else {
                return None;
            };
            Some((
                prefix_len,
                mutation.messages.as_slice(),
                mutation.tool_results.len(),
            ))
        })
        .collect();
    let [first, second, terminal] = suffixes.as_slice() else {
        panic!("expected a checkpoint suffix before each tool call and after both results");
    };
    assert!(first.0 >= 40);
    assert_eq!((first.1.len(), first.2), (1, 1));
    assert_eq!(first.1, &expected[first.0..first.0 + 1]);
    assert_eq!((second.0, second.1.len(), second.2), (first.0 + 1, 2, 1));
    assert_eq!(
        (terminal.0, terminal.1.len(), terminal.2),
        (second.0 + 2, 2, 0)
    );
    for suffix in [second, terminal] {
        assert_eq!(suffix.1[0].role, MessageRole::Tool);
        assert_eq!(suffix.1, &expected[suffix.0..suffix.0 + 2]);
    }
}

#[tokio::test]
async fn streamed_checkpoints_never_resend_the_prefix_after_early_results() {
    let workspace = tempfile::tempdir().unwrap();
    let config = with_conversation(preparation_probe_config());
    let path = workspace.path().join("config.toml");
    let runtime = AgentRuntime::builder(config.clone(), workspace.path().into())
        .with_config_path(Some(&path))
        .build_async()
        .await
        .unwrap();
    runtime.run("large_seed".into()).await.unwrap();
    runtime.run("streamed_tools".into()).await.unwrap();
    let session = runtime.session_dir().unwrap().to_owned();
    let expected = runtime.history().await.unwrap();
    drop(runtime);
    let service =
        proteus_core::core::configured_session_storage(&config, workspace.path()).unwrap();
    assert!(service.supports_checkpoint_rebase());
    let projection = SessionStore::open(service, session)
        .unwrap()
        .load_projection()
        .unwrap();
    assert_eq!(projection.history, expected);
    let turn = projection.records.last().unwrap().turn_id;
    let mut rebases = vec![];
    for row in projection.records.iter().filter(|row| row.turn_id == turn) {
        if let JournalEntry::HistoryMutated(change) = &row.entry {
            assert!(!change.mutation.is_full_history());
            if let HistoryMutationKind::CheckpointRebase { prefix_len } = change.mutation {
                assert_eq!(change.messages, expected[prefix_len..prefix_len + 1]);
                rebases.push((prefix_len, change.tool_results.len()));
            }
        }
    }
    assert_eq!(rebases.len(), 2);
    assert_eq!(rebases[0].1, 2);
    assert_eq!(rebases[1], (rebases[0].0 + 1, 3));
}

#[tokio::test]
async fn terminal_repeat_preserves_revision_until_history_changes() {
    let workspace = tempfile::tempdir().unwrap();
    let config_path = workspace.path().join("config.toml");
    let runtime = AgentRuntime::builder(preparation_probe_config(), workspace.path().into())
        .with_config_path(Some(config_path.as_path()))
        .build_async()
        .await
        .unwrap();
    assert_eq!(runtime.run("repeat".into()).await.unwrap().text, "accepted");
    let history = runtime.history().await.unwrap();
    let session = runtime.session_dir().unwrap().to_owned();
    drop(runtime);
    let store =
        SessionStore::open(session_storage_fixture::storage(Path::new(".")), session).unwrap();
    assert_eq!(store.load_messages().unwrap(), history);
}

#[tokio::test]
async fn preparation_checkpoint_rejects_stale_revision_and_unbound_tool_does_not_advance_it() {
    for persist in [false, true] {
        let workspace = tempfile::tempdir().unwrap();
        let config_path = workspace.path().join("config.toml");
        let runtime = AgentRuntime::builder(preparation_probe_config(), workspace.path().into())
            .with_config_path(persist.then_some(config_path.as_path()))
            .build_async()
            .await
            .unwrap();
        runtime.run("seed".into()).await.unwrap();
        assert_eq!(
            runtime.run("unbound_tool".into()).await.unwrap().text,
            "unbound tool preserved revision"
        );
        assert!(
            runtime
                .history()
                .await
                .unwrap()
                .iter()
                .all(|message| message.tool_call_id.is_none())
        );
        assert_eq!(
            runtime.run("stale".into()).await.unwrap().text,
            "stale rejected"
        );
        let error = runtime.run("stale_terminal".into()).await.unwrap_err();
        assert!(
            format!("{error:#}")
                .contains("success after rejecting a context preparation checkpoint"),
            "{error:#}"
        );
        assert!(
            runtime
                .history()
                .await
                .unwrap()
                .iter()
                .all(|message| message.display_text() != "REJECTED CANDIDATE")
        );
    }
}

#[tokio::test]
async fn lost_preparation_acknowledgement_cannot_roll_back_committed_history() {
    for persist in [false, true] {
        let workspace = tempfile::tempdir().unwrap();
        let config_path = workspace.path().join("config.toml");
        let runtime = AgentRuntime::builder(preparation_probe_config(), workspace.path().into())
            .with_config_path(persist.then_some(config_path.as_path()))
            .build_async()
            .await
            .unwrap();
        runtime.run("seed".into()).await.unwrap();
        let error = runtime.run("lost_ack".into()).await.unwrap_err();
        assert!(
            format!("{error:#}").contains("lost preparation acknowledgement"),
            "{error:#}"
        );
        let history = runtime.history().await.unwrap();
        assert!(
            history
                .iter()
                .any(|message| message.display_text() == "COMMITTED PREPARATION")
        );
        assert!(
            history
                .iter()
                .all(|message| message.display_text() != "OLD ASSISTANT")
        );
        assert_eq!(history.last().unwrap().display_text(), "lost_ack");
        if let Some(dir) = runtime.session_dir() {
            assert_eq!(
                SessionStore::open(
                    session_storage_fixture::storage(std::path::Path::new(".")),
                    dir.to_owned()
                )
                .unwrap()
                .load_messages()
                .unwrap(),
                history
            );
        }
    }
}

#[path = "../support/model.rs"]
mod session_storage_fixture;

#[tokio::test]
async fn working_context_does_not_journal_a_second_copy_of_the_prompt() {
    let workspace = tempfile::tempdir().unwrap();
    let path = workspace.path().join("config.toml");
    let mut config = with_conversation(test_model::config());
    test_model::add_allow_all_policy(&mut config);
    config.modules.workflow = Some("coding.codex_loop".into());
    config.modules.context = Some("simple".into());
    config.modules.hooks = vec!["working_context".into()];
    config
        .module_config
        .entry("hook".into())
        .or_default()
        .insert("working_context".into(), json!({"target_tokens": 73000}));
    config.modules.hook_events = serde_json::from_value(json!({
        "working_context": ["before_context", "before_model"]
    }))
    .unwrap();
    config.components.insert(
        "loop".into(),
        serde_json::from_value(json!({
            "command": test_model::reference_module(),
            "exports": {"context": {"simple": {}}, "workflow": {"coding.codex_loop": {}}}
        }))
        .unwrap(),
    );
    let binaries: std::collections::BTreeMap<String, PathBuf> = serde_json::from_str(
        &std::env::var("PROTEUS_TEST_MODULE_BINARIES").expect("run scripts/test.py"),
    )
    .unwrap();
    let home = workspace.path().join("working");
    config.components.insert(
        "working".into(),
        serde_json::from_value(json!({
            "command": binaries["codex-context-preparation"],
            "env": {"PROTEUS_HOME": home},
            "exports": {"hook": {"working_context": {}}}
        }))
        .unwrap(),
    );
    let runtime = AgentRuntime::builder(config.clone(), workspace.path().into())
        .with_config_path(Some(&path))
        .build_async()
        .await
        .unwrap();
    runtime.run("probe ".repeat(128)).await.unwrap();
    // Exercise the real two-marker projection as well as a fresh session.
    let project = std::fs::read_dir(home.join("working-context"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let working = project.join(runtime.session_id().to_string());
    let meter: serde_json::Value =
        serde_json::from_slice(&std::fs::read(working.join("meter.json")).unwrap()).unwrap();
    assert_eq!(meter["targetTokens"], 73000);
    let draft = working.join("work/memory.json");
    let mut memory: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&draft).unwrap()).unwrap();
    memory["notes"] = json!("transient-projection-test-4242");
    std::fs::write(&draft, serde_json::to_vec(&memory).unwrap()).unwrap();
    runtime.run("probe with notes".into()).await.unwrap();
    let session = runtime.session_dir().unwrap().to_owned();
    drop(runtime);
    assert!(home.is_dir(), "working_context must have run");
    let service =
        proteus_core::core::configured_session_storage(&config, workspace.path()).unwrap();
    let store = SessionStore::open(service, session).unwrap();
    let projection = store.load_projection().unwrap();
    assert!(
        projection
            .records
            .iter()
            .any(|r| matches!(&r.entry, JournalEntry::ModelRequestRecorded(model)
                   if serde_json::to_string(&model.request).unwrap().contains("transient-projection-test-4242")))
    );
    for row in &projection.records {
        if let JournalEntry::ModelRequestRecorded(model) = &row.entry {
            assert!(
                serde_json::to_string(&model.request.messages)
                    .unwrap()
                    .contains("73000 input tokens")
            );
            assert_ne!(model.request.limits.max_input_tokens, Some(73000));
            assert!(
                model
                    .request
                    .metadata
                    .get("proteus/unbound_terminals_v1")
                    .is_none()
            );
            assert!(
                !serde_json::to_string(&model.request.messages)
                    .unwrap()
                    .contains("$PROTEUS_CONTEXT/meter.json")
            );
        }
    }
    let duplicated = projection.records.iter().any(|row| {
        matches!(&row.entry, JournalEntry::HookInvoked(hook)
            if matches!(hook.input.event, HookEvent::BeforeModel { .. }))
    });
    assert!(
        !duplicated,
        "check the working_context binary and hook.request_projection.v1 negotiation"
    );
}
