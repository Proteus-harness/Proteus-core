#[path = "hook_runtime/js_ports.rs"]
mod js_ports;
#[path = "hook_runtime/review.rs"]
mod review;
#[path = "support/model.rs"]
mod test_model;
use proteus_contracts::contracts::HookEvent;
use proteus_core::core::{
    AgentRuntime, AppConfig, JOURNAL_FILE, JournalEntry, JournalRecord, SessionStore,
    TurnSettlementStatus,
};
use serde_json::json;
use std::path::{Path, PathBuf};
fn workspace_file(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(path)
}
async fn config() -> AppConfig {
    let mut config = AppConfig::load(Some(&workspace_file(
        "examples/configs/proteus.one-component.example.toml",
    )))
    .await
    .unwrap();
    config.components.remove("session-storage");
    test_model::storage_config(&mut config);
    let mut value =
        serde_json::to_value(config.components.get("reference-agent").unwrap()).unwrap();
    value["command"] = json!(test_model::reference_module());
    value["exports"]["hook"] = json!({"hook.instructions":{},"hook.output_budget":{}});
    config.components.insert(
        "reference-agent".into(),
        serde_json::from_value(value).unwrap(),
    );
    config.modules.hooks = vec!["hook.instructions".into(), "hook.output_budget".into()];
    config
        .module_config
        .entry("hook".into())
        .or_default()
        .insert(
            "hook.instructions".into(),
            json!({"text":"OWNER HOOK INSTRUCTION","placement":"append"}),
        );
    config
        .module_config
        .entry("hook".into())
        .or_default()
        .insert(
            "hook.output_budget".into(),
            json!({"max_bytes":8,"head_bytes":4}),
        );
    config
}
fn records(runtime: &AgentRuntime) -> Vec<proteus_core::core::JournalRecord> {
    SessionStore::open(
        session_storage_fixture::storage(std::path::Path::new(".")),
        runtime.session_dir().unwrap().to_path_buf(),
    )
    .unwrap()
    .load_projection()
    .unwrap()
    .records
}
#[tokio::test]
async fn independently_useful_process_hooks_change_actual_request_and_tool_result() {
    for filtered in [false, true] {
        assert_instruction_and_budget_hooks(filtered).await;
    }
}

async fn assert_instruction_and_budget_hooks(filtered: bool) {
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(
        workspace.path().join("probe.txt"),
        "HEAD middle output TAIL",
    )
    .unwrap();
    let mut config = config().await;
    if filtered {
        config.modules.hook_events = serde_json::from_value(json!({
            "hook.instructions": ["before_model"],
            "hook.output_budget": ["after_tool"],
        }))
        .unwrap();
    }
    let runtime = AgentRuntime::builder(config, workspace.path().into())
        .with_config_path(Some(&workspace.path().join("config.toml")))
        .build_async()
        .await
        .unwrap();
    let result = runtime.run("read_file probe.txt".into()).await;
    assert!(result.is_ok(), "{result:?}");
    let records = records(&runtime);
    assert!(records.iter().any(|record| {
        match &record.entry {
            JournalEntry::ModelRequestRecorded(model) => model
                .request
                .instructions
                .iter()
                .any(|instruction| instruction.text == "OWNER HOOK INSTRUCTION"),
            _ => false,
        }
    }));
    assert!(records.iter().any(|record| match &record.entry {
        JournalEntry::ToolResultRecorded(tool) =>
            tool.result.ok && tool.result.output == "HEADTAIL",
        _ => false,
    }));
    let events = records
        .iter()
        .filter_map(|record| match &record.entry {
            JournalEntry::HookInvoked(trace) => Some(trace),
            _ => None,
        })
        .collect::<Vec<_>>();
    use proteus_contracts::contracts::HookEventKind::*;
    for kind in [BeforeModel, AfterTool] {
        assert!(events.iter().any(|trace| trace.input.event.kind() == kind));
    }
    for kind in [TurnStarted, BeforeTool, BeforeStop, TurnSettled] {
        assert_eq!(
            events.iter().any(|trace| trace.input.event.kind() == kind),
            !filtered
        );
    }
    if filtered {
        for trace in events {
            match trace.input.event.kind() {
                BeforeModel => assert_eq!(trace.steps[0].module_id, "hook.instructions"),
                AfterTool => assert_eq!(trace.steps[0].module_id, "hook.output_budget"),
                BeforeToolSelection => {
                    assert!(trace.steps.is_empty());
                    assert!(trace.input.conversation.is_none());
                    continue;
                }
                other => panic!("unexpected subscribed event: {other:?}"),
            }
            assert_eq!(trace.steps.len(), 1);
        }
    }
    assert_committed_turn(runtime, &records, &[&result]).await;
}
#[tokio::test]
async fn process_block_prevents_file_effect_and_after_failure_keeps_actual_tool_result() {
    for mode in ["block", "after_error"] {
        let workspace = tempfile::tempdir().unwrap();
        let mut config = config().await;
        config.modules.hooks = vec!["fixture".into()];
        let fixture_component = json!({
            "command": "python3",
            "args": [
                workspace_file("crates/proteus-core/tests/fixtures/process_hook.py"),
                mode, "fixture", "hook-fixture"
            ],
            "exports": {"hook": {"fixture": {}}}
        });
        config.components.insert(
            "hook-fixture".into(),
            serde_json::from_value(fixture_component).unwrap(),
        );
        config.tools.enabled = vec!["apply_patch".into()];
        let runtime = AgentRuntime::builder(config, workspace.path().into())
            .with_config_path(Some(&workspace.path().join("config.toml")))
            .build_async()
            .await
            .unwrap();
        let result = runtime.run("apply_patch".into()).await;
        let records = records(&runtime);
        if mode == "block" {
            assert!(result.is_ok());
            assert!(!workspace.path().join("smoke.txt").exists());
            assert!(records.iter().any(|record| match &record.entry {
                JournalEntry::HookInvoked(trace) => matches!(
                    &trace.output,
                    Some(HookEvent::BeforeTool {
                        blocked: Some(_),
                        ..
                    })
                ),
                _ => false,
            }));
        } else {
            assert!(result.is_err());
            assert!(workspace.path().join("smoke.txt").exists());
            assert!(
                records
                    .iter()
                    .any(|r| matches!(&r.entry,JournalEntry::ToolResultRecorded(t) if t.result.ok))
            );
        }
        assert_committed_turn(runtime, &records, &[&result]).await;
    }
}

// Inspect the original run after dropping its runtime, without restarting any
// hook or tool process. The on-disk records must still describe that same turn.
async fn assert_committed_turn(
    runtime: AgentRuntime,
    live_records: &[JournalRecord],
    results: &[&anyhow::Result<proteus_contracts::domain::AgentOutput>],
) {
    let live_history = runtime.history().await.unwrap();
    let session_dir = runtime.session_dir().unwrap().to_owned();
    drop(runtime);
    let journal = session_dir.join(JOURNAL_FILE);
    let original_bytes = std::fs::read(&journal).unwrap();
    let cold = SessionStore::open(
        session_storage_fixture::storage(Path::new(".")),
        session_dir,
    )
    .unwrap()
    .load_projection()
    .unwrap();
    assert_eq!(cold.records, live_records);
    assert_eq!(cold.history, live_history);
    assert!(cold.unsettled_turns.is_empty());

    let openings = cold
        .records
        .iter()
        .filter(|record| matches!(record.entry, JournalEntry::TurnOpened(_)))
        .collect::<Vec<_>>();
    let settlements = cold
        .records
        .iter()
        .filter_map(|record| {
            if let JournalEntry::TurnSettled(settled) = &record.entry {
                Some((record, settled))
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    assert_eq!(openings.len(), results.len());
    assert_eq!(settlements.len(), results.len());
    for ((opened, (record, settled)), result) in openings.into_iter().zip(settlements).zip(results)
    {
        assert!(opened.turn_id.is_some());
        assert_eq!(record.turn_id, opened.turn_id);
        assert!(record.session_seq > opened.session_seq);
        match result {
            Ok(output) => {
                assert_eq!(settled.status, TurnSettlementStatus::Success);
                assert_eq!(settled.output.as_ref(), Some(output));
                assert!(settled.error.is_none());
            }
            Err(error) => {
                assert_eq!(settled.status, TurnSettlementStatus::Error);
                assert!(settled.output.is_none());
                assert_eq!(
                    settled.error.as_deref(),
                    Some(format!("{error:#}").as_str())
                );
            }
        }
    }
    assert_eq!(std::fs::read(journal).unwrap(), original_bytes);
}

#[tokio::test]
async fn canceled_and_timed_out_turns_deliver_cleanup_notification_to_real_process_hooks() {
    use proteus_contracts::contracts::{CancellationToken, HookTurnStatus};
    use std::{sync::Arc, time::Duration};
    for expected in [HookTurnStatus::Canceled, HookTurnStatus::Timeout] {
        let workspace = tempfile::tempdir().unwrap();
        let mut config = config().await;
        config.module_config.get_mut("model").unwrap().insert(
            "fake".into(),
            json!({"implementation":"fake","stream_delay_ms":1000}),
        );
        config.runtime.model_timeout_ms = 10000;
        config.runtime.workflow_timeout_ms = if expected == HookTurnStatus::Timeout {
            50
        } else {
            3000
        };
        let runtime = Arc::new(
            AgentRuntime::builder(config, workspace.path().into())
                .with_config_path(Some(&workspace.path().join("config.toml")))
                .build_async()
                .await
                .unwrap(),
        );
        let cancellation = CancellationToken::new();
        let running = tokio::spawn({
            let runtime = runtime.clone();
            let cancellation = cancellation.clone();
            async move {
                runtime
                    .run_with_cancellation("explain context".into(), cancellation)
                    .await
            }
        });
        if expected == HookTurnStatus::Canceled {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancellation.cancel();
        }
        assert!(
            tokio::time::timeout(Duration::from_secs(5), running)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
        let traces = records(&runtime);
        assert!(traces.iter().any(|record| match &record.entry {
            JournalEntry::HookInvoked(trace) => matches!(&trace.output, Some(HookEvent::TurnSettled { status, .. }) if *status == expected),
            _ => false,
        }), "missing real process cleanup for {expected:?}");
    }
}

#[tokio::test]
async fn interruption_during_after_hook_preserves_already_completed_effect() {
    use proteus_contracts::contracts::{CancellationToken, HookTurnStatus};
    use std::{sync::Arc, time::Duration};
    for expected in [HookTurnStatus::Canceled, HookTurnStatus::Timeout] {
        for persist in [false, true] {
            let workspace = tempfile::tempdir().unwrap();
            let marker = workspace.path().join("after-hook-entered");
            let mut config = config().await;
            config.modules.hooks = vec!["fixture".into()];
            config.components.insert("hook-fixture".into(), serde_json::from_value(json!({
            "command":"python3",
            "args":[workspace_file("crates/proteus-core/tests/fixtures/process_hook.py"),"after_wait","fixture","hook-fixture",marker],
            "exports":{"hook":{"fixture":{"timeout_ms":5000}}}
        })).unwrap());
            config.tools.enabled = vec!["apply_patch".into()];
            config.runtime.workflow_timeout_ms = if expected == HookTurnStatus::Timeout {
                // Also applies to the successful follow-up turn below: leave
                // room for debug builds while the after-hook keeps waiting.
                2000
            } else {
                5000
            };
            let config_path = workspace.path().join("config.toml");
            let runtime = Arc::new(
                AgentRuntime::builder(config, workspace.path().into())
                    .with_config_path(persist.then_some(config_path.as_path()))
                    .build_async()
                    .await
                    .unwrap(),
            );
            let cancellation = CancellationToken::new();
            let running = tokio::spawn({
                let runtime = runtime.clone();
                let cancellation = cancellation.clone();
                async move {
                    runtime
                        .run_with_cancellation("apply_patch".into(), cancellation)
                        .await
                }
            });
            tokio::time::timeout(Duration::from_secs(3), async {
                while !marker.exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("tool must finish before interruption");
            assert!(workspace.path().join("smoke.txt").exists());
            if expected == HookTurnStatus::Canceled {
                cancellation.cancel();
            }
            assert!(
                tokio::time::timeout(Duration::from_secs(6), running)
                    .await
                    .unwrap()
                    .unwrap()
                    .is_err()
            );
            if let Some(session_dir) = runtime.session_dir() {
                let projection = SessionStore::open(
                    session_storage_fixture::storage(std::path::Path::new(".")),
                    session_dir.to_path_buf(),
                )
                .unwrap()
                .load_projection()
                .unwrap();
                assert!(projection.history.iter().flat_map(|message| &message.parts).any(|part| matches!(&part.payload, proteus_contracts::model_standard::ContentPart::ToolResult { result } if result.ok)));
                assert!(projection.records.iter().any(|record| match &record.entry {
                    JournalEntry::ToolEffectRecorded(effect) => effect.result.ok,
                    _ => false,
                }));
                assert!(projection.records.iter().any(|record| match &record.entry {
            JournalEntry::HookInvoked(trace) => matches!(&trace.output, Some(HookEvent::TurnSettled { status, .. }) if *status == expected),
            _ => false,
        }));
            }
            runtime
                .run("continue without tools".into())
                .await
                .unwrap_or_else(|error| {
                    panic!("follow-up {expected:?}, persist={persist}: {error:#}")
                });
            let next_history = if runtime.session_dir().is_some() {
                let next_request = records(&runtime)
                    .into_iter()
                    .rev()
                    .find_map(|record| match record.entry {
                        JournalEntry::ModelRequestRecorded(model) => Some(model.request),
                        _ => None,
                    })
                    .expect("follow-up turn must reach the model");
                next_request.messages
            } else {
                runtime.history().await.unwrap()
            };
            assert!(next_history.iter().flat_map(|message| &message.parts).any(|part| matches!(&part.payload, proteus_contracts::model_standard::ContentPart::ToolResult { result } if result.ok)), "next live turn must retain the completed tool result (persist={persist})");
        }
    }
}

#[path = "support/model.rs"]
mod session_storage_fixture;
