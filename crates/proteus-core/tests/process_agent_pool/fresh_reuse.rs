use super::*;
use proteus_contracts::{
    app_protocol::AppSubagentSession,
    contracts::{AgentControlResult, EventEmitter, EventSink},
    domain::EventEnvelope,
};
use std::{os::unix::fs::PermissionsExt, time::Duration};
use tokio::{sync::Notify, task::JoinHandle};

#[derive(Default)]
struct HoldBinding {
    entered: Notify,
    release: Notify,
}

#[async_trait::async_trait]
impl EventSink for HoldBinding {
    async fn append(&self, envelope: EventEnvelope) -> anyhow::Result<()> {
        if matches!(envelope.event, Event::SubagentSessionBound { .. }) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok(())
    }
}

fn session(result: &AgentControlResult) -> AppSubagentSession {
    serde_json::from_value(result.metadata["subagent_session"].clone()).unwrap()
}

async fn settle(
    gate: Arc<HoldBinding>,
    turn: JoinHandle<anyhow::Result<AgentControlResult>>,
) -> AgentControlResult {
    gate.release.notify_one();
    let result = turn.await.unwrap().unwrap();
    assert_eq!(result.status, AgentLifecycleStatus::Completed);
    assert_eq!(result.metadata["resumable"], true);
    result
}

#[tokio::test]
async fn fresh_peer_recycles_oldest_eligible_history_after_resume() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let config = write_child_config(home.path());
    let wrapper = home.path().join("record-peer-pid.sh");
    let pid_log = home.path().join("peer-pids");
    let quote =
        |path: &std::path::Path| format!("'{}'", path.to_str().unwrap().replace('\'', "'\\''"));
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$$\" >> {}\nexec {} \"$@\"\n",
            quote(&pid_log),
            quote(&proteus_binary()),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
    let runner = runner_from_json(json!({
        "binary":wrapper,"max_parallel":3,"max_idle_processes":4,
        "roles":[{"name":"helper","description":"fixture","config":config,"timeout_ms":60000,"max_processes":3}],
    }));
    let ctx = test_runtime_context(Arc::new(InMemoryEventStore::new()));
    let task = AgentTask::new("parent", workspace.path().into());

    // Hold each independently leased real process before terminal settlement,
    // then settle A, B, C in a known order. No scheduler timing assumptions.
    let mut pending = Vec::new();
    for label in ["first-history", "oldest-history", "third-history"] {
        let gate = Arc::new(HoldBinding::default());
        let runner = runner.clone();
        let mut child_ctx = ctx.clone();
        child_ctx.events = Arc::new(EventEmitter::new(gate.clone()));
        let request = AgentControlRequest::new("helper", label, task.clone());
        let turn = tokio::spawn(async move { runner.run(request, child_ctx).await });
        tokio::time::timeout(Duration::from_secs(20), gate.entered.notified())
            .await
            .expect("distinct real peers reach durable session binding");
        pending.push((gate, turn));
    }
    let mut results = Vec::new();
    for (gate, turn) in pending {
        results.push(settle(gate, turn).await);
    }
    let [a, b, c] = results.try_into().unwrap();
    let resume = |previous: &AgentControlResult| {
        AgentControlRequest::new("helper", "resume", task.clone())
            .with_metadata(json!({"task_id":previous.child_thread_id.unwrap().to_string()}))
    };
    let first_resume = runner.run(resume(&a), ctx.clone()).await.unwrap();
    assert_eq!(first_resume.child_thread_id, a.child_thread_id);
    assert_eq!(session(&first_resume), session(&a));
    // The resume removed A with swap_remove and appended it again. The
    // resulting order is C/B/A, but B remains the least recently used.
    let pids_before = std::fs::read_to_string(&pid_log).unwrap();
    assert_eq!(
        pids_before
            .lines()
            .collect::<std::collections::HashSet<_>>()
            .len(),
        3
    );
    let b_session = session(&b);
    let b_journal = b_session.session_dir.join("journal.jsonl");
    let b_before = std::fs::read(&b_journal).unwrap();
    let d = runner
        .run(
            AgentControlRequest::new("helper", "fresh-history", task.clone()),
            ctx.clone(),
        )
        .await
        .unwrap();
    assert_eq!(d.status, AgentLifecycleStatus::Completed);
    assert_eq!(d.metadata["resumable"], true);
    assert_ne!(d.child_thread_id, b.child_thread_id);
    assert_ne!(session(&d).session_id, b_session.session_id);
    assert_eq!(std::fs::read_to_string(&pid_log).unwrap(), pids_before);
    assert_eq!(std::fs::read(&b_journal).unwrap(), b_before);
    let expired = runner.run(resume(&b), ctx.clone()).await;
    assert!(
        expired
            .as_ref()
            .is_err_and(|error| error.to_string().contains("unknown task_id")),
        "the fresh task should expire B, not newer C: {expired:?}"
    );
    for previous in [&a, &c, &d] {
        let resumed = runner.run(resume(previous), ctx.clone()).await.unwrap();
        assert_eq!(resumed.status, AgentLifecycleStatus::Completed);
        assert_eq!(resumed.child_thread_id, previous.child_thread_id);
        assert_eq!(session(&resumed), session(previous));
    }
}
