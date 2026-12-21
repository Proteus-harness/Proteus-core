use super::*;
use crate::{
    app_server::read_model::project_completed_transcript,
    contracts::{
        EventEmitter, ExecutionAttribution, OperationOwner, SessionStorage,
        SessionStorageRequest as Request, SessionStorageResponse as Response,
    },
    core::{
        AgentRuntime, JournalEntry, StorageService, ToolCallRecordPhase, ToolCallRecorded,
        ToolResultRecorded, TurnOpened, TurnSettled, TurnSettlementStatus,
    },
    domain::{
        AgentOutput, AgentTask, Event, EventContext, SubagentSessionBinding, ToolCall,
        ToolCallResolution, ToolResult, new_execution_id, new_session_id, new_thread_id,
        new_turn_id,
    },
    model_standard::{CanonicalMessage, MessageRole},
};
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

struct CountingDisplay {
    inner: StorageService,
    opens: AtomicUsize,
}

#[async_trait::async_trait]
impl SessionStorage for CountingDisplay {
    fn supports_display_projection(&self) -> bool {
        self.inner.supports_display_projection()
    }

    fn supports_display_tail(&self) -> bool {
        self.inner.supports_display_tail()
    }

    async fn execute(&self, request: Request) -> anyhow::Result<Response> {
        self.inner.execute(request).await
    }

    fn execute_blocking(&self, request: Request) -> anyhow::Result<Response> {
        if matches!(request, Request::OpenDisplaySnapshot { .. }) {
            self.opens.fetch_add(1, Ordering::SeqCst);
        }
        self.inner.execute_blocking(request)
    }
}

#[tokio::test]
async fn late_subagent_links_reuse_only_the_current_completed_archive() {
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(CountingDisplay {
        inner: crate::test_support::storage(root.path()),
        opens: AtomicUsize::new(0),
    });
    assert!(storage.supports_display_projection());
    let sink = Arc::new(super::super::RuntimeEventSink::default());
    let runtime = Arc::new(
        AgentRuntime::builder(crate::test_model::config(), root.path().into())
            .with_config_path(Some(&root.path().join("profile.toml")))
            .with_session_storage(storage.clone())
            .with_event_sink(sink.clone())
            .build_async()
            .await
            .unwrap(),
    );
    let store = runtime.session_store().unwrap();
    let thread = new_thread_id();
    let turn = new_turn_id();
    let attribution =
        ExecutionAttribution::for_turn(new_execution_id(), store.session_id(), thread, turn);
    store
        .append_execution_journal_entry(
            attribution,
            JournalEntry::TurnOpened(TurnOpened {
                task: AgentTask::new("inspect two child chats", root.path().to_path_buf()),
                intent: None,
                base_history_revision: 0,
                module_epoch: 0,
                config_snapshot: json!({}),
            }),
        )
        .await
        .unwrap();
    let rows: Vec<_> = (0..4_096)
        .map(|row| CanonicalMessage::text(MessageRole::User, format!("history row {row}")))
        .collect();
    store
        .append_history(thread, Some(turn), &rows)
        .await
        .unwrap();
    drop(rows);
    let calls = ["first-link", "second-link"];
    for id in calls {
        let call = ToolCall::new(id, "fixture_subagent", json!({}));
        for entry in [
            JournalEntry::ToolCallRecorded(ToolCallRecorded {
                call: call.clone(),
                phase: ToolCallRecordPhase::Requested {
                    owner: OperationOwner::Workflow,
                },
            }),
            JournalEntry::ToolCallRecorded(ToolCallRecorded {
                call,
                phase: ToolCallRecordPhase::Resolved {
                    resolution: ToolCallResolution::Allowed,
                },
            }),
            JournalEntry::ToolResultRecorded(ToolResultRecorded {
                result: ToolResult::ok(id.into(), "child started"),
            }),
        ] {
            store
                .append_execution_journal_entry(attribution, entry)
                .await
                .unwrap();
        }
    }
    store
        .append_journal_entry(
            thread,
            Some(turn),
            JournalEntry::TurnSettled(TurnSettled {
                status: TurnSettlementStatus::Success,
                output: Some(AgentOutput::text("parent settled")),
                error: None,
            }),
        )
        .await
        .unwrap();

    let build = || project_completed_transcript(store).unwrap();
    let events = AppEventPublisher::new(8, store.session_id(), None);
    events.attach_runtime(&runtime, build());
    assert!(sink.0.set(events.clone()).is_ok());
    let emitter = EventEmitter::new(sink);
    let mut replays = Vec::new();
    for (source_call_id, current) in calls.into_iter().zip([false, true]) {
        let binding = SubagentSessionBinding {
            source_call_id: source_call_id.to_owned(),
            child_thread_id: new_thread_id(),
            session_id: new_session_id(),
            session_dir: root.path().join(source_call_id),
        };
        store
            .append_execution_journal_entry(
                attribution,
                JournalEntry::SubagentSessionBoundRecorded(binding.clone()),
            )
            .await
            .unwrap();
        // Another legitimate reader may already have projected the same
        // acknowledged binding before this idle notification is consumed.
        let published_cursor = current.then(|| build().cursor.unwrap());
        let before = storage.opens.load(Ordering::SeqCst);
        let journal = std::fs::read(store.journal_path()).unwrap();
        emitter
            .emit(
                EventContext::new(store.session_id(), binding.child_thread_id, Some(turn)),
                Event::SubagentSessionBound {
                    child_thread_id: binding.child_thread_id,
                    session_id: binding.session_id,
                    session_dir: binding.session_dir.clone(),
                },
            )
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while events.lock_binding_refresh().running {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        replays.push(storage.opens.load(Ordering::SeqCst) - before);
        let view = events.completed_history().unwrap();
        let cursor = view.cursor.as_ref().unwrap();
        assert!(
            cursor.before > 4_000,
            "only a bounded tail should be resident"
        );
        if let Some(saved) = published_cursor {
            assert_eq!(cursor.revision, saved.revision);
        }
        assert!(
            view.messages
                .iter()
                .any(|row| row.tool.as_ref().is_some_and(|tool| {
                    tool.call_id == source_call_id
                        && tool.metadata["subagent_session"]
                            == json!({
                                "session_id": binding.session_id,
                                "session_dir": binding.session_dir,
                            })
                })),
            "{source_call_id} must be visible in the completed transcript"
        );
        assert_eq!(std::fs::read(store.journal_path()).unwrap(), journal);
    }
    assert_eq!(
        replays,
        [1, 0],
        "only a stale archive needs a full display fold"
    );
}
