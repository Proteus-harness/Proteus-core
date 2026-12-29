//! Unit-тесты process-runner-а: фильтр форвардинга и трекер turn-а.
//! Round-trip с реальным дочерним процессом живёт в
//! `crates/proteus-core/tests/process_agent_pool.rs`.

use serde_json::json;

use super::child::ChildProcess;
use super::*;
use crate::{
    domain::{AgentOutput, ModelRef, ToolCall, ToolResult},
    model_standard::FinishReason,
};

#[test]
fn explicit_child_launcher_is_not_replaced() {
    let binary = PathBuf::from("custom-agent");
    assert_eq!(child_executable(Some(binary.clone())).unwrap(), binary);
}

#[cfg(target_os = "linux")]
#[test]
fn child_image_survives_replacement_of_the_public_path() {
    // Isolate the rename in a private copy, never touch the test runner itself.
    use std::{env, fs, process::Command};
    const STAGE: &str = "PROTEUS_TEST_EXEC_GENERATION";
    let launch = |path: &std::path::Path, stage: &str| {
        let output = Command::new(path)
            .args(["--exact", std::thread::current().name().unwrap()])
            .env(STAGE, stage)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    };
    match env::var(STAGE).as_deref() {
        Ok("parent") => {
            let exe = env::current_exe().unwrap();
            let target = child_executable(None).unwrap();
            let dir = exe.parent().unwrap();
            assert_eq!(exe.file_name().unwrap(), "proteus-test-generation");
            fs::rename(&exe, dir.join("retired")).unwrap();
            fs::write(&exe, b"replacement").unwrap();
            launch(&target, "child");
        }
        Ok("child") => assert_eq!(env::current_exe().unwrap().file_name().unwrap(), "retired"),
        _ => {
            let tmp = tempfile::tempdir().unwrap();
            let copy = tmp.path().join("proteus-test-generation");
            fs::copy(env::current_exe().unwrap(), &copy).unwrap();
            launch(&copy, "parent");
        }
    }
}

#[test]
fn forward_filter_passes_tool_lifecycle_and_drops_child_telemetry() {
    assert!(should_forward_child_event(&Event::ToolCallRequested {
        parent_call_id: None,
        call: ToolCall::new("call-1", "shell", json!({})),
    }));
    assert!(should_forward_child_event(&Event::ToolFinished {
        result: ToolResult::ok("call-1".to_owned(), "done"),
    }));
    assert!(should_forward_child_event(&Event::Error {
        message: "boom".to_owned(),
    }));

    assert!(!should_forward_child_event(&Event::ModelRequestPrepared {
        model: ModelRef::new("fake", "fake-model"),
    }));
    assert!(!should_forward_child_event(&Event::AssistantTextDelta {
        offset: 0,
        message_id: proteus_contracts::domain::new_message_id(),
        phase: None,
        text: "chunk".to_owned(),
    }));
    assert!(!should_forward_child_event(&Event::TurnFinished {
        output: AgentOutput::text("final"),
    }));
}

#[test]
fn turn_tracker_counts_iterations_and_collects_partial_text() {
    let mut tracker = TurnTracker::default();

    tracker.observe(&Event::ModelRequestPrepared {
        model: ModelRef::new("fake", "fake-model"),
    });
    tracker.observe(&Event::AssistantTextDelta {
        offset: 0,
        message_id: proteus_contracts::domain::new_message_id(),
        phase: None,
        text: "first ".to_owned(),
    });
    tracker.observe(&Event::AssistantTextDelta {
        offset: 0,
        message_id: proteus_contracts::domain::new_message_id(),
        phase: None,
        text: "answer".to_owned(),
    });
    tracker.observe(&Event::ModelResponseReceived {
        finish_reason: FinishReason::Stop,
    });

    assert_eq!(tracker.iterations, 1);
    assert_eq!(tracker.take_partial_text(), "first answer");

    // Вторая итерация прервана посреди стрима: хвост стрима приоритетнее
    // последнего завершённого текста.
    tracker.observe(&Event::ModelRequestPrepared {
        model: ModelRef::new("fake", "fake-model"),
    });
    tracker.observe(&Event::AssistantTextDelta {
        offset: 0,
        message_id: proteus_contracts::domain::new_message_id(),
        phase: None,
        text: "partial tail".to_owned(),
    });
    assert_eq!(tracker.iterations, 2);
    assert_eq!(tracker.take_partial_text(), "partial tail");
}

#[tokio::test]
async fn reserved_and_leased_children_are_never_idle_eviction_victims() {
    let workspace = tempfile::tempdir().expect("workspace");
    let cwd = std::fs::canonicalize(workspace.path()).expect("canonical cwd");
    let session_id = crate::domain::new_session_id();
    let mut pool = ProcessPool::new(1);
    let first_task_id = crate::domain::new_thread_id().to_string();

    let first = PooledChild {
        id: 1,
        child: ChildProcess::test_fixture(),
        cwd: cwd.clone(),
        parent_session_id: session_id,
        role: "helper".to_owned(),
        used: true,
    };
    let first_release = pool.release(
        first,
        true,
        session_id,
        first_task_id.clone(),
        HistoryRetention::new(),
    );
    assert!(first_release.retained);
    assert!(first_release.evicted.is_empty());

    let reservation = pool
        .reserve_resume(&first_task_id, session_id, "helper", &cwd)
        .expect("reserve first child");
    let second = PooledChild {
        id: 2,
        child: ChildProcess::test_fixture(),
        cwd: cwd.clone(),
        parent_session_id: session_id,
        role: "helper".to_owned(),
        used: true,
    };
    let second_release = pool.release(
        second,
        true,
        session_id,
        crate::domain::new_thread_id().to_string(),
        HistoryRetention::new(),
    );
    assert!(second_release.retained);
    assert!(
        second_release.evicted.is_empty(),
        "reserved first child is outside the idle cap"
    );

    let mut leased = pool
        .lease_reserved(&reservation)
        .expect("lease reserved first child");
    assert_eq!(leased.id, 1);
    let third = PooledChild {
        id: 3,
        child: ChildProcess::test_fixture(),
        cwd,
        parent_session_id: session_id,
        role: "helper".to_owned(),
        used: true,
    };
    let mut third_release = pool.release(
        third,
        true,
        session_id,
        crate::domain::new_thread_id().to_string(),
        HistoryRetention::new(),
    );
    assert_eq!(third_release.evicted.len(), 1);
    assert_eq!(third_release.evicted[0].id, 2);
    leased.child.kill().await;
    for child in &mut third_release.evicted {
        child.child.kill().await;
    }
}
