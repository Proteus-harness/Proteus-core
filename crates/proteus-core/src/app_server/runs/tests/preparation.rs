//! Admission remains responsive while strict cold execution state is prepared.
use super::*;
use crate::{
    core::SessionStore,
    domain::{Event, ImageAttachment, UserMessageInput, new_session_id, new_thread_id},
    model_standard::{CanonicalMessage, MessageRole},
};

async fn resumed_server(root: &std::path::Path, cwd: &std::path::Path) -> AppServerHandle {
    let store = SessionStore::new(
        crate::test_support::storage(std::path::Path::new(".")),
        root,
        cwd,
        new_session_id(),
    )
    .unwrap();
    store
        .append_history(
            new_thread_id(),
            None,
            &[CanonicalMessage::text(MessageRole::User, "saved history")],
        )
        .await
        .unwrap();
    let dir = store.session_dir().to_owned();
    drop(store);
    crate::app_server::AgentAppServer::launch_resumed(
        finalization_config(),
        cwd.into(),
        Some(&root.join("config.toml")),
        dir,
    )
    .await
    .unwrap()
}

async fn start(
    server: &AppServerHandle,
    id: &str,
    text: &str,
) -> oneshot::Receiver<Result<AgentOutput>> {
    let dispatch = bounded(server.dispatch_user_message(
        Some(id.into()),
        text.to_owned(),
        Default::default(),
        CancellationToken::new(),
    ))
    .await
    .unwrap();
    let SendDispatch::Started(result) = dispatch else {
        panic!("idle admission must start")
    };
    result
}

#[derive(Clone, Copy)]
enum PauseAt {
    Snapshot,
    CacheWrite,
    Conversation,
    Clear,
}

async fn paused_startup(
    root: &std::path::Path,
    cwd: &std::path::Path,
    step: PauseAt,
    messages: &[CanonicalMessage],
) -> (AppServerHandle, std::sync::mpsc::Sender<()>) {
    let (server, paused, resume) = pause_display(root, cwd, step, messages).await;
    bounded(paused).await.unwrap();
    (server, resume)
}

async fn pause_display(
    root: &std::path::Path,
    cwd: &std::path::Path,
    step: PauseAt,
    messages: &[CanonicalMessage],
) -> (
    AppServerHandle,
    oneshot::Receiver<()>,
    std::sync::mpsc::Sender<()>,
) {
    use crate::contracts::{
        SessionStorage, SessionStorageRequest as Request, SessionStorageResponse as Response,
    };
    use std::sync::{Arc, Mutex, mpsc};

    struct PausedDisplay {
        inner: crate::core::StorageService,
        step: PauseAt,
        gate: Mutex<Option<(oneshot::Sender<()>, mpsc::Receiver<()>)>>,
    }

    #[async_trait::async_trait]
    impl SessionStorage for PausedDisplay {
        fn supports_display_projection(&self) -> bool {
            self.inner.supports_display_projection()
        }

        fn supports_display_tail(&self) -> bool {
            self.inner.supports_display_tail()
        }

        async fn execute(&self, request: Request) -> Result<Response> {
            if let (PauseAt::Clear, Request::Commit { commit }) = (&self.step, &request)
                && let crate::core::JournalEntry::HistoryMutated(mutation) = &commit.entry
                && mutation.mutation == crate::core::HistoryMutationKind::Replace
                && mutation.messages.is_empty()
            {
                let gate = self.gate.lock().unwrap().take();
                if let Some((entered, resume)) = gate {
                    let _ = entered.send(());
                    tokio::task::spawn_blocking(move || {
                        resume.recv_timeout(Duration::from_secs(10))
                    })
                    .await??;
                }
            }
            self.inner.execute(request).await
        }

        fn execute_blocking(&self, request: Request) -> Result<Response> {
            let gate = match (&self.step, &request) {
                (PauseAt::Snapshot, Request::OpenDisplaySnapshot { .. })
                | (PauseAt::Conversation, Request::ReadConversation { .. })
                | (PauseAt::CacheWrite, Request::WriteCache { .. }) => {
                    self.gate.lock().unwrap().take()
                }
                _ => None,
            };
            let Some((entered, resume)) = gate else {
                return self.inner.execute_blocking(request);
            };
            // Freeze the old snapshot before handing it back for projection.
            // For cache publication, pause before the guarded write instead.
            if matches!(self.step, PauseAt::Snapshot | PauseAt::Conversation) {
                let response = self.inner.execute_blocking(request)?;
                entered.send(()).unwrap();
                resume.recv_timeout(Duration::from_secs(10))?;
                return Ok(response);
            }
            entered.send(()).unwrap();
            resume.recv_timeout(Duration::from_secs(10))?;
            self.inner.execute_blocking(request)
        }
    }

    let inner = crate::test_support::storage(cwd);
    let (entered, paused) = oneshot::channel();
    let (resume, gate) = mpsc::channel();
    let storage = Arc::new(PausedDisplay {
        inner,
        step,
        gate: Mutex::new(Some((entered, gate))),
    });
    let store = SessionStore::new(storage.clone(), root, cwd, new_session_id()).unwrap();
    store
        .append_history(new_thread_id(), None, messages)
        .await
        .unwrap();
    let dir = store.session_dir().to_owned();
    drop(store);

    let prepared = crate::core::PreparedSession::from_dir_for_http(storage.clone(), dir).unwrap();
    let server = crate::app_server::AgentAppServer::launch_prepared_with_storage(
        finalization_config().into(),
        cwd.into(),
        Some(&root.join("config.toml")),
        prepared,
        storage.clone(),
        None,
    )
    .await
    .unwrap();
    (server, paused, resume)
}

#[cfg(unix)]
#[tokio::test]
async fn admitted_clear_publishes_empty_snapshot_after_requester_disconnects() {
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let messages = [CanonicalMessage::text(MessageRole::User, "saved history")];
    let (server, paused, resume) =
        pause_display(root.path(), cwd.path(), PauseAt::Clear, &messages).await;
    bounded(server.wait_for_display_refresh()).await.unwrap();
    let before = server.events.session_snapshot().unwrap();
    assert_eq!(before.transcript.last().unwrap().text, "saved history");
    let store = server.runtime.session_store().unwrap().clone();
    let mut events = server.subscribe_session();
    let request = tokio::spawn({
        let server = server.clone();
        async move {
            server
                .dispatch_command(crate::app_server::StdioRequest::ClearHistory {
                    id: Some("clear-request".into()),
                })
                .await
        }
    });
    bounded(paused).await.unwrap();
    request.abort();
    assert!(bounded(request).await.unwrap_err().is_cancelled());
    let admission_still_owned = server.message_admission.try_lock().is_err();
    assert_eq!(store.load_messages().unwrap(), messages);
    resume.send(()).unwrap();

    // The transport has no response waiter now. The session's ordinary
    // subscriber must still receive the durable clear before later admission.
    let empty = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let AppServerEvent::SessionSnapshot { snapshot } = events.recv().await.unwrap()
                && snapshot.seq > before.seq
                && snapshot.transcript.is_empty()
            {
                break snapshot;
            }
        }
    })
    .await;
    assert!(
        store.load_messages().unwrap().is_empty(),
        "clear did commit"
    );
    let empty = empty.expect("an admitted clear must settle the live snapshot without its caller");
    assert!(admission_still_owned);
    assert_eq!(server.events.session_snapshot().unwrap().seq, empty.seq);

    let output = bounded(start(&server, "next", "new turn").await).await;
    output.unwrap().unwrap();
    let next = server.events.session_snapshot().unwrap();
    assert!(next.transcript.iter().any(|row| row.text == "new turn"));
    assert!(
        next.transcript
            .iter()
            .all(|row| row.text != "saved history")
    );
    let replacement = store.load_messages().unwrap();
    assert_eq!(replacement.len(), 2);
    assert_ne!(replacement[0], messages[0]);
    server.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn cold_scroll_recovers_during_a_live_turn_without_replaying_its_input() {
    for (step, earlier_turn) in [(PauseAt::Snapshot, false), (PauseAt::CacheWrite, true)] {
        let root = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let messages: Vec<_> = (0..125)
            .map(|n| CanonicalMessage::text(MessageRole::User, format!("archived {n}")))
            .collect();
        let (server, resume) = paused_startup(root.path(), cwd.path(), step, &messages).await;
        let preview = server.events.session_snapshot().unwrap();
        assert!(preview.history.is_none());
        assert_eq!(preview.transcript.len(), 100);
        assert_eq!(preview.transcript[0].text, "archived 25");
        if earlier_turn {
            bounded(start(&server, "previous", "short turn").await)
                .await
                .unwrap()
                .unwrap();
        }
        let mut events = server.subscribe();
        let result = start(&server, "live", "wait until canceled").await;
        bounded(async {
            loop {
                if matches!(events.recv().await.unwrap(), AppServerEvent::Runtime { envelope }
                    if matches!(envelope.event, Event::TurnStarted { .. }))
                {
                    break;
                }
            }
        })
        .await;
        resume.send(()).unwrap();
        bounded(server.wait_for_display_refresh()).await.unwrap();
        let snapshot = server.events.session_snapshot().unwrap();
        let cursor = snapshot
            .history
            .expect("live snapshot must expose older pages");
        assert_eq!(snapshot.execution.active.unwrap().run_id, "live");
        assert_eq!(cursor.before, 25);
        assert_eq!(snapshot.transcript[0].text, preview.transcript[0].text);
        let store = server.runtime.session_store().unwrap().clone();
        let mut rows = tokio::task::spawn_blocking(move || {
            let page = super::super::super::read_model::transcript_page(
                &store,
                crate::core::session_read_cache::TranscriptWindow::new(Some(cursor.before), 100)
                    .unwrap(),
                Some(&cursor.revision),
            )
            .unwrap();
            assert_eq!((page.start, page.total), (0, 125));
            page.messages
        })
        .await
        .unwrap();
        rows.extend(snapshot.transcript);
        let mut expected: Vec<_> = (0..125).map(|n| format!("archived {n}")).collect();
        if earlier_turn {
            expected.extend(["short turn".to_owned(), "completed".to_owned()]);
        }
        expected.push("wait until canceled".to_owned());
        if !earlier_turn {
            // Exactly the resident archive page is already in the named revision.
            // Preserve the live input, without counting or copying the page twice.
            assert_eq!(
                bounded(server.transcript_summary()).await.unwrap().0,
                expected.len()
            );
            let full = bounded(server.transcript()).await.unwrap();
            assert_eq!(
                full.iter().map(|row| &row.text).collect::<Vec<_>>(),
                expected.iter().collect::<Vec<_>>()
            );
        }
        assert_eq!(
            rows.iter().map(|row| &row.text).collect::<Vec<_>>(),
            expected.iter().collect::<Vec<_>>()
        );
        assert!(
            std::iter::from_fn(|| events.try_recv().ok()).any(|event| matches!(event,
            AppServerEvent::SessionSnapshot { snapshot } if snapshot.history.is_some()))
        );
        bounded(server.cancel_run("live")).await.unwrap();
        assert!(bounded(result).await.unwrap().is_err());
        server.shutdown().await;
    }
}

#[tokio::test]
async fn cold_turns_complete_while_the_initial_display_is_blocked() {
    for step in [PauseAt::Snapshot, PauseAt::CacheWrite] {
        let root = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let (server, resume) = paused_startup(
            root.path(),
            cwd.path(),
            step,
            &[CanonicalMessage::text(MessageRole::User, "old user input")],
        )
        .await;
        for (id, input) in [
            ("first", "first input after reopening"),
            ("next", "second input after reopening"),
        ] {
            bounded(start(&server, id, input).await)
                .await
                .unwrap()
                .unwrap();
        }
        assert!(server.display_refresh.as_ref().unwrap().borrow().is_none());
        let committed = server.events.completed_history().unwrap();
        let visible = |history: &super::super::super::read_model::CompletedTranscript| {
            history
                .messages
                .iter()
                .map(|row| row.text.clone())
                .collect::<Vec<_>>()
        };
        let expected = [
            "old user input",
            "first input after reopening",
            "completed",
            "second input after reopening",
            "completed",
        ];
        assert_eq!(visible(&committed), expected);
        resume.send(()).unwrap();
        bounded(server.wait_for_display_refresh()).await.unwrap();
        // Even when a reader retains the old window, the newest ticket
        // must eventually publish a complete view with both sends, once.
        bounded(async {
            while server.events.history_is_provisional() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        let current = server.events.completed_history().unwrap();
        assert_eq!(visible(&current), expected);
        assert_eq!(server.runtime.history_len().await, 5);
        let rows = server.transcript().await.unwrap();
        assert_eq!(
            rows.iter().map(|row| row.text.as_str()).collect::<Vec<_>>(),
            [
                "old user input",
                "first input after reopening",
                "completed",
                "second input after reopening",
                "completed"
            ]
        );
        server.shutdown().await;
    }
}

#[tokio::test]
async fn blocked_warm_display_read_allows_execution_cancel_and_retains_the_queued_draft() {
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let messages: Vec<_> = (0..125)
        .map(|n| CanonicalMessage::text(MessageRole::User, format!("archived {n}")))
        .collect();
    let (server, paused, resume) =
        pause_display(root.path(), cwd.path(), PauseAt::Conversation, &messages).await;
    let _idle = server.watch_worker_idle().await;
    bounded(server.wait_for_display_refresh()).await.unwrap();
    let first = start(&server, "previous", "first input").await;
    bounded(paused).await.unwrap();
    let mut events = server.subscribe();
    let second = start(&server, "second", "wait until canceled").await;
    bounded(async {
        loop {
            if matches!(events.recv().await.unwrap(), AppServerEvent::Runtime { envelope }
                if matches!(envelope.event, Event::TurnStarted { .. }))
            {
                break;
            }
        }
    })
    .await;
    let snapshot = server.events.session_snapshot().unwrap();
    #[cfg(unix)]
    {
        assert_eq!(snapshot.history.unwrap().before, 25);
        assert_eq!(snapshot.transcript.len(), 103);
        assert_eq!(snapshot.transcript[99].text, "archived 124");
    }
    assert_eq!(
        snapshot
            .transcript
            .iter()
            .rev()
            .take(3)
            .map(|row| row.text.as_str())
            .collect::<Vec<_>>(),
        ["wait until canceled", "completed", "first input"]
    );
    let SendDispatch::Queued(draft) = bounded(server.dispatch_user_message(
        Some("draft".into()),
        "additional input".to_owned(),
        Default::default(),
        CancellationToken::new(),
    ))
    .await
    .unwrap() else {
        panic!("a running turn must accept steering");
    };
    bounded(server.cancel_run("second")).await.unwrap();
    bounded(async {
        loop {
            if matches!(events.recv().await.unwrap(), AppServerEvent::ExecutionUpdated { execution }
                if execution.active.is_none() && execution.last.as_ref().is_some_and(|run|
                    run.run_id == "second" && run.status == AppRunStatus::Canceled))
            {
                break;
            }
        }
    })
    .await;
    let pending = server.events.pending_snapshot().queued_user_messages;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].message_id, draft.message_id);
    assert!(pending[0].retained);
    resume.send(()).unwrap();
    bounded(first).await.unwrap().unwrap();
    assert!(bounded(second).await.unwrap().is_err());
    let rows = bounded(server.transcript()).await.unwrap();
    assert_eq!(
        rows.iter().filter(|row| row.text == "first input").count(),
        1
    );
    assert_eq!(
        rows.iter()
            .filter(|row| row.text == "wait until canceled")
            .count(),
        1
    );
    assert!(!rows.iter().any(|row| row.text == "additional input"));
    assert_eq!(
        server.events.pending_snapshot().queued_user_messages,
        pending
    );
    server.shutdown().await;
}

#[tokio::test]
async fn next_turn_finishes_while_the_previous_display_is_still_saving() {
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let server = resumed_server(root.path(), cwd.path()).await;
    let _idle = server.watch_worker_idle().await;
    let (resume, pause) = oneshot::channel();
    server.runs.lock().await.pause_display_cleanup = Some(pause);
    let mut events = server.subscribe();
    let previous = start(&server, "previous", "previous input").await;
    bounded(async {
        loop {
            if matches!(
                events.recv().await.unwrap(),
                AppServerEvent::ExecutionUpdated { execution }
                    if execution.active.is_none()
                        && execution.last.as_ref().is_some_and(|run|
                            run.run_id == "previous" && run.status == AppRunStatus::Success)
            ) {
                break;
            }
        }
    })
    .await;

    let old_window = server.events.completed_history().unwrap();
    let next = start(&server, "next", "next input").await;
    let output = bounded(next).await.unwrap().unwrap();
    assert_eq!(output.text, "completed");
    assert!(std::iter::from_fn(|| events.try_recv().ok()).any(|event| matches!(event,
        AppServerEvent::Runtime { envelope } if matches!(envelope.event, Event::TurnStarted { .. }))));
    let latest = server.events.completed_history().unwrap();
    assert!(!std::sync::Arc::ptr_eq(&old_window, &latest));
    resume.send(()).unwrap();
    bounded(previous).await.unwrap().unwrap();
    assert!(std::sync::Arc::ptr_eq(
        &latest,
        &server.events.completed_history().unwrap()
    ));
    let snapshot = server.events.session_snapshot().unwrap();
    let inputs: Vec<_> = snapshot
        .transcript
        .iter()
        .filter(|row| row.role == "user")
        .map(|row| row.text.as_str())
        .collect();
    assert_eq!(inputs, ["saved history", "previous input", "next input"]);
    assert_eq!(
        snapshot
            .transcript
            .iter()
            .filter(|row| row.text == "completed")
            .count(),
        2
    );
    assert_eq!(snapshot.execution.last.unwrap().run_id, "next");
    server.shutdown().await;
}

#[tokio::test]
async fn canceled_run_is_terminal_and_accepts_the_next_send_during_display_cleanup() {
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let server = resumed_server(root.path(), cwd.path()).await;
    let (resume, pause) = oneshot::channel();
    server.runs.lock().await.pause_display_cleanup = Some(pause);
    let mut events = server.subscribe();
    let result = start(&server, "stop-me", "wait until canceled").await;
    bounded(async {
        loop {
            if matches!(
                events.recv().await.unwrap(),
                AppServerEvent::Runtime { envelope }
                    if matches!(envelope.event, Event::TurnStarted { .. })
            ) {
                break;
            }
        }
    })
    .await;
    bounded(server.cancel_run("stop-me")).await.unwrap();
    bounded(async {
        loop {
            if matches!(
                events.recv().await.unwrap(),
                AppServerEvent::ExecutionUpdated { execution }
                    if execution.active.is_none()
                        && execution.last.as_ref().is_some_and(|run|
                            run.run_id == "stop-me" && run.status == AppRunStatus::Canceled)
            ) {
                break;
            }
        }
    })
    .await;
    assert!(server.running_run_ids().await.is_empty());
    let journal = server.runtime.session_store().unwrap().journal_path();
    assert!(
        std::fs::read_to_string(journal)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .any(|row| row["kind"] == "turn_settled"
                && row["payload"]["value"]["status"] == "canceled")
    );
    bounded(server.cancel_run("stop-me")).await.unwrap();
    assert!(
        server
            .events
            .session_snapshot()
            .unwrap()
            .execution
            .active
            .is_none()
    );

    // A synchronous sender must see the terminal error even if rendering
    // the saved journal cannot proceed. Cleanup is still registered.
    assert!(bounded(result).await.unwrap().is_err());
    assert!(!server.runs.lock().await.cleanup.is_empty());
    let next_result = start(&server, "next", "after cancellation").await;
    assert!(bounded(next_result).await.unwrap().is_ok());
    resume.send(()).unwrap();
    let snapshot = server.events.session_snapshot().unwrap();
    assert!(
        snapshot
            .transcript
            .iter()
            .any(|row| row.text.contains("AppServer canceled"))
    );
    assert!(
        snapshot
            .transcript
            .iter()
            .any(|row| row.text == "after cancellation")
    );
    assert!(
        snapshot
            .transcript
            .iter()
            .any(|row| row.text == "completed")
    );
    server.shutdown().await;
}

#[tokio::test]
async fn cancellation_reaches_the_active_run_while_an_attachment_waits_for_storage() {
    use std::{future::Future, task::Poll};

    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let server = resumed_server(root.path(), cwd.path()).await;
    let cancellation = CancellationToken::new();
    server
        .register_test_run("active", cancellation.clone())
        .await;
    let store = server.runtime.session_store().unwrap();
    let writes = store.pause_writes_for_test().await;
    let input = UserMessageInput {
        text: String::new(),
        images: vec![
            ImageAttachment::from_bytes("sample.png".into(), b"\x89PNG\r\n\x1a\n").unwrap(),
        ],
    };
    let mut send = std::pin::pin!(server.dispatch_user_message(
        Some("attachment".into()),
        input,
        Default::default(),
        CancellationToken::new(),
    ));
    std::future::poll_fn(|cx| {
        assert!(send.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;

    bounded(server.cancel_run("active")).await.unwrap();
    assert!(cancellation.is_cancelled());
    drop(writes);
    assert!(matches!(
        bounded(send).await,
        Err(error) if error.to_string().contains("still stopping")
    ));
    server.shutdown().await;
}

#[tokio::test]
async fn failed_cold_preparation_is_accepted_then_errors_without_writes_and_releases_queue() {
    for corruption in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let server = resumed_server(root.path(), cwd.path()).await;
        let store = server.runtime.session_store().unwrap();
        let original = std::fs::read(store.journal_path()).unwrap();
        let lock = if corruption {
            std::fs::write(store.journal_path(), b"{broken complete record}\n").unwrap();
            None
        } else {
            let dir = store.session_dir();
            let lock = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(dir.parent().unwrap().join(format!(
                    ".{}.write.lock",
                    dir.file_name().unwrap().to_str().unwrap()
                )))
                .unwrap();
            lock.try_lock()
                .expect("display resume must not acquire the writer lease");
            Some(lock)
        };
        let before = std::fs::read(store.journal_path()).unwrap();
        let gate = server.runtime.lock_resume_validation_for_test().await;
        let mut events = server.subscribe();
        let result = start(&server, "blocked", "accepted before preparation").await;
        let queued = bounded(server.dispatch_user_message(
            Some("queued".into()),
            "queued behind preparation".to_owned(),
            Default::default(),
            CancellationToken::new(),
        ))
        .await
        .unwrap();
        let SendDispatch::Queued(queued) = queued else {
            panic!("preparing root must queue")
        };
        bounded(server.edit_queued_user_message(queued.message_id, "edited queued input".into()))
            .await
            .unwrap();
        let removed = bounded(server.dispatch_user_message(
            Some("removed".into()),
            "removed queued input".to_owned(),
            Default::default(),
            CancellationToken::new(),
        ))
        .await
        .unwrap();
        let SendDispatch::Queued(removed) = removed else {
            panic!("preparing root must queue")
        };
        bounded(server.delete_queued_user_message(removed.message_id))
            .await
            .unwrap();
        let tail = bounded(server.dispatch_user_message(
            Some("tail".into()),
            "last queued input".to_owned(),
            Default::default(),
            CancellationToken::new(),
        ))
        .await
        .unwrap();
        let SendDispatch::Queued(tail) = tail else {
            panic!("preparing root must queue")
        };
        assert_eq!(
            server
                .events
                .session_snapshot()
                .unwrap()
                .transcript
                .iter()
                .map(|m| m.text.as_str())
                .collect::<Vec<_>>(),
            ["saved history", "accepted before preparation"]
        );
        drop(gate);
        assert!(bounded(result).await.unwrap().is_err());
        assert_eq!(std::fs::read(store.journal_path()).unwrap(), before);
        let snapshot = server.events.session_snapshot().unwrap();
        assert!(snapshot.execution.active.is_none());
        assert_eq!(snapshot.execution.last.unwrap().status, AppRunStatus::Error);
        assert_eq!(
            snapshot
                .transcript
                .iter()
                .map(|m| m.text.as_str())
                .collect::<Vec<_>>(),
            ["saved history", "accepted before preparation"],
        );
        assert!(server.runtime.queued_user_messages().await.is_empty());
        let pending = server.events.pending_snapshot().queued_user_messages;
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].message_id, queued.message_id);
        assert_eq!(pending[0].text, "edited queued input");
        assert_eq!(pending[1].message_id, tail.message_id);
        assert!(pending.iter().all(|row| row.retained));
        bounded(server.edit_queued_user_message(queued.message_id, "edited draft".into()))
            .await
            .unwrap();
        bounded(server.delete_queued_user_message(tail.message_id))
            .await
            .unwrap();
        let mut saw_echo = false;
        let mut saw_error = false;
        while let Ok(event) = events.try_recv() {
            match event {
                AppServerEvent::UserMessageSubmitted { .. } => saw_echo = true,
                AppServerEvent::Error { .. } => {
                    assert!(saw_echo);
                    saw_error = true;
                }
                AppServerEvent::Runtime { envelope } => assert!(!matches!(
                    envelope.event,
                    Event::TurnStarted { .. } | Event::TaskReceived { .. }
                )),
                _ => {}
            }
        }
        assert!(saw_error);
        drop(lock);
        std::fs::write(store.journal_path(), original).unwrap();
        bounded(start(&server, "repaired", "works after repair").await)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            server
                .events
                .session_snapshot()
                .unwrap()
                .transcript
                .iter()
                .map(|m| m.text.as_str())
                .collect::<Vec<_>>(),
            ["saved history", "works after repair", "completed"]
        );
        assert_eq!(
            server.events.pending_snapshot().queued_user_messages.len(),
            1
        );
        let SendDispatch::Started(resent) =
            bounded(server.admit_retained_user_message("resend".into(), queued.message_id))
                .await
                .unwrap()
        else {
            panic!("draft resubmission must start an idle turn");
        };
        bounded(resent).await.unwrap().unwrap();
        assert!(
            server
                .events
                .pending_snapshot()
                .queued_user_messages
                .is_empty()
        );
        assert_eq!(
            server
                .events
                .session_snapshot()
                .unwrap()
                .transcript
                .iter()
                .filter(
                    |row| row.text == "edited draft" && row.message_id == Some(queued.message_id)
                )
                .count(),
            1
        );
        server.shutdown().await;
    }
}

#[tokio::test]
async fn cancel_remains_responsive_during_blocked_cold_preparation() {
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let server = resumed_server(root.path(), cwd.path()).await;
    let store = server.runtime.session_store().unwrap();
    let before = std::fs::read(store.journal_path()).unwrap();
    let gate = server.runtime.lock_resume_validation_for_test().await;
    let result = start(&server, "preparing", "cancel before execution").await;
    assert!(matches!(
        bounded(server.dispatch_user_message(
            Some("queued-before-cancel".into()),
            "queued before cancel".to_owned(),
            Default::default(),
            CancellationToken::new(),
        ))
        .await
        .unwrap(),
        SendDispatch::Queued(_)
    ));
    bounded(server.cancel_run("preparing")).await.unwrap();
    assert_eq!(
        server.runs.lock().await.snapshot().active.unwrap().status,
        AppRunStatus::CancelRequested
    );
    let during_cancel = bounded(server.dispatch_user_message(
        Some("rejected-during-cancel".into()),
        "retry after cancel".to_owned(),
        Default::default(),
        CancellationToken::new(),
    ))
    .await;
    assert!(
        matches!(during_cancel, Err(error) if error.to_string().contains("still stopping")),
        "a send during cancellation must be refused before touching the queue"
    );
    // The phone must see a terminal state even while recovery is still blocked.
    assert!(bounded(result).await.unwrap().is_err());
    assert!(server.runs.lock().await.cleanup.is_empty());
    drop(gate);
    assert_eq!(std::fs::read(store.journal_path()).unwrap(), before);
    assert_eq!(
        server.runs.lock().await.snapshot().last.unwrap().status,
        AppRunStatus::Canceled
    );
    assert_eq!(
        server
            .events
            .session_snapshot()
            .unwrap()
            .transcript
            .iter()
            .map(|m| m.text.as_str())
            .collect::<Vec<_>>(),
        ["saved history", "cancel before execution"]
    );
    let pending = server.events.pending_snapshot().queued_user_messages;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].text, "queued before cancel");
    assert!(pending[0].retained);
    bounded(start(&server, "after-cancel", "works after cancel").await)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        server.events.pending_snapshot().queued_user_messages,
        pending
    );
    server.shutdown().await;
}

#[tokio::test]
async fn cancellation_releases_the_phone_while_storage_is_busy() {
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let server = resumed_server(root.path(), cwd.path()).await;
    let store = server.runtime.session_store().unwrap();
    let before = std::fs::read(store.journal_path()).unwrap();
    let writes = store.pause_writes_for_test().await;
    let result = start(&server, "phone-1", "cancel during recovery").await;
    tokio::task::yield_now().await;
    bounded(server.cancel_run("phone-1")).await.unwrap();
    assert!(bounded(result).await.unwrap().is_err());
    let snapshot = server.events.session_snapshot().unwrap();
    assert!(snapshot.execution.active.is_none());
    let last = snapshot.execution.last.unwrap();
    assert_eq!(last.run_id, "phone-1");
    assert_eq!(last.status, AppRunStatus::Canceled);
    assert!(server.runs.lock().await.is_idle());
    assert_eq!(std::fs::read(store.journal_path()).unwrap(), before);
    let retry = start(&server, "phone-2", "send again").await;
    drop(writes);
    bounded(retry).await.unwrap().unwrap();
    server.shutdown().await;
}

#[cfg(unix)]
async fn stopped_startup_display_case(step: PauseAt, keep_handle: bool) {
    let root = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let messages: Vec<_> = (0..125)
        .map(|n| CanonicalMessage::text(MessageRole::User, format!("archived {n}")))
        .collect();
    let (server, resume) = paused_startup(root.path(), cwd.path(), step, &messages).await;
    let owner = std::sync::Arc::downgrade(&server.inner);
    let mut events = server.subscribe();
    let mut ready = server
        .display_refresh
        .as_ref()
        .expect("preview refresh")
        .subscribe();
    let journal = server
        .runtime
        .session_store()
        .unwrap()
        .journal_path()
        .to_owned();
    let original = std::fs::read(&journal).unwrap();

    bounded(server.shutdown()).await;
    bounded(async {
        loop {
            if matches!(events.recv().await.unwrap(), AppServerEvent::Shutdown) {
                break;
            }
        }
    })
    .await;
    let server = Some(server).filter(|_| keep_handle);
    let released_while_reader_blocked = owner.upgrade().is_none();
    resume.send(()).unwrap();
    {
        let _ = bounded(ready.wait_for(Option::is_some)).await.unwrap();
    }
    assert_eq!(std::fs::read(journal).unwrap(), original);
    if !keep_handle {
        assert!(
            released_while_reader_blocked,
            "a cold history read must not retain its closed app server"
        );
    } else {
        let mut late_snapshot = false;
        while let Ok(event) = events.try_recv() {
            late_snapshot |= matches!(event, AppServerEvent::SessionSnapshot { .. });
        }
        assert!(
            !late_snapshot,
            "startup projection published after Shutdown"
        );
        assert!(server.unwrap().events.history_is_provisional());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn stopped_startup_display_releases_app_owner_during_snapshot_read() {
    stopped_startup_display_case(PauseAt::Snapshot, false).await;
}

#[cfg(unix)]
#[tokio::test]
async fn stopped_startup_display_never_publishes_after_shutdown() {
    stopped_startup_display_case(PauseAt::CacheWrite, true).await;
}
