use super::*;
use crate::{
    contracts::ConversationSnapshot,
    core::SessionStore,
    domain::{new_session_id, new_thread_id},
};

struct CaptureHistory(Arc<std::sync::Mutex<Vec<Vec<CanonicalMessage>>>>);
#[async_trait]
impl Workflow for CaptureHistory {
    async fn run(
        &self,
        task: AgentTask,
        history: Vec<CanonicalMessage>,
        _: crate::contracts::WorkflowInvocationContext,
    ) -> Result<WorkflowOutput> {
        self.0.lock().unwrap().push(history.clone());
        Ok(successful_messages(history, task, "finished"))
    }
}

#[tokio::test]
async fn display_resume_and_settled_turns_do_not_retain_decoded_history() {
    let root = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let store = cold_store(root.path(), workspace.path()).await;
    let runtime = AgentRuntime::builder(AppConfig::default(), workspace.path().to_owned())
        .with_config_path(Some(&root.path().join("config.toml")))
        .with_module_catalog(test_catalog())
        .resume_from_session_view(store.clone(), 1, 1, new_thread_id())
        .build()
        .unwrap();
    let unloaded = || {
        !runtime
            .session
            .history_resident
            .load(std::sync::atomic::Ordering::SeqCst)
    };
    assert!(unloaded());
    assert!(runtime.session.history.lock().await.is_empty());
    assert_eq!(runtime.history_len().await, 1);
    let journal = std::fs::read(store.journal_path()).unwrap();
    assert_eq!(runtime.history().await.unwrap().len(), 1);
    assert!(
        unloaded(),
        "explicit reads must not pin the complete history"
    );
    assert_eq!(std::fs::read(store.journal_path()).unwrap(), journal);
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    replace_workflow_for_test(&runtime, Arc::new(CaptureHistory(seen.clone()))).await;
    for (index, input) in ["first continuation", "second continuation"]
        .into_iter()
        .enumerate()
    {
        runtime.run(input.into()).await.unwrap();
        assert!(unloaded());
        assert!(runtime.session.history.lock().await.is_empty());
        // SessionStore handles in one process share a writer. A fresh OS
        // handle must still be excluded after its decoded state is hibernated.
        // The persistent ownership inode is outside the removable session
        // directory. Derive its canonical parent/name independently of the
        // owner implementation, then probe with a separately opened File.
        let session_dir = store.session_dir();
        let parent = std::fs::canonicalize(session_dir.parent().unwrap()).unwrap();
        let mut lock_name = std::ffi::OsString::from(".");
        lock_name.push(session_dir.file_name().unwrap());
        lock_name.push(".write.lock");
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(parent.join(lock_name))
            .unwrap();
        assert!(matches!(
            lock.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        assert_eq!(runtime.history_len().await, 3 + index * 2);
        assert_eq!(
            runtime.history().await.unwrap(),
            store.load_messages().unwrap()
        );
        assert_eq!(
            message_text_for_test(seen.lock().unwrap()[index].last().unwrap()),
            input
        );
    }
}

#[tokio::test]
async fn canceling_idle_release_before_context_lock_preserves_resident_history() {
    use std::{
        future::{Future, poll_fn},
        task::Poll,
    };

    let root = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let store = cold_store(root.path(), workspace.path()).await;
    let runtime = AgentRuntime::builder(AppConfig::default(), workspace.path().to_owned())
        .with_config_path(Some(&root.path().join("config.toml")))
        .with_module_catalog(test_catalog())
        .resume_from_session_view(store, 1, 1, new_thread_id())
        .build()
        .unwrap();
    runtime.validate_cached_resume().await.unwrap();
    let saved = runtime.history().await.unwrap();
    assert_eq!(saved.len(), 1);

    let context = runtime.session.model_context.lock().await;
    let mut release = Box::pin(runtime.session.release_history());
    assert!(
        poll_fn(|cx| Poll::Ready(release.as_mut().poll(cx)))
            .await
            .is_pending()
    );
    assert!(runtime.session.history.try_lock().is_err());
    drop(release);
    drop(context);

    assert!(runtime.session.history_resident.load(Ordering::SeqCst));
    assert_eq!(runtime.history().await.unwrap(), saved);
    // A later uninterrupted cleanup can still retire the persisted history.
    runtime.session.release_history().await;
    assert!(!runtime.session.history_resident.load(Ordering::SeqCst));
    assert_eq!(runtime.history().await.unwrap(), saved);
}

type HibernateAck = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

struct PausedHibernateAck {
    inner: crate::core::StorageService,
    pause: std::sync::Mutex<Option<HibernateAck>>,
}

#[async_trait]
impl crate::contracts::SessionStorage for PausedHibernateAck {
    async fn execute(
        &self,
        request: crate::contracts::SessionStorageRequest,
    ) -> Result<crate::contracts::SessionStorageResponse> {
        let hibernate = matches!(
            request,
            crate::contracts::SessionStorageRequest::HibernateWriter { .. }
        );
        let response = self.inner.execute(request).await?;
        if hibernate {
            let pause = self.pause.lock().unwrap().take();
            if let Some((entered, resume)) = pause {
                entered.send(()).unwrap();
                resume.await?;
            }
        }
        Ok(response)
    }

    fn execute_blocking(
        &self,
        request: crate::contracts::SessionStorageRequest,
    ) -> Result<crate::contracts::SessionStorageResponse> {
        self.inner.execute_blocking(request)
    }
}

#[tokio::test]
async fn cold_reads_do_not_wait_for_idle_writer_hibernation_ack() {
    let root = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let (entered, wait) = tokio::sync::oneshot::channel();
    let (release, resume) = tokio::sync::oneshot::channel();
    let storage = Arc::new(PausedHibernateAck {
        inner: crate::test_support::storage(std::path::Path::new(".")),
        pause: std::sync::Mutex::new(Some((entered, resume))),
    });
    let store =
        SessionStore::new(storage, root.path(), workspace.path(), new_session_id()).unwrap();
    let thread = new_thread_id();
    store
        .append_history(
            thread,
            None,
            &[CanonicalMessage::text(MessageRole::User, "previous input")],
        )
        .await
        .unwrap();
    let expected = store.conversation_snapshot().unwrap();
    let journal = std::fs::read(store.journal_path()).unwrap();
    let runtime = Arc::new(
        AgentRuntime::builder(AppConfig::default(), workspace.path().to_owned())
            .with_config_path(Some(&root.path().join("config.toml")))
            .with_module_catalog(test_catalog())
            .resume_from_session_view(store.clone(), expected.revision, 1, thread)
            .build()
            .unwrap(),
    );
    runtime.validate_cached_resume().await.unwrap();
    assert!(runtime.session.history_resident.load(Ordering::SeqCst));
    let cleanup = tokio::spawn({
        let runtime = runtime.clone();
        async move { runtime.release_idle_component_workers().await }
    });
    tokio::time::timeout(Duration::from_secs(5), wait)
        .await
        .expect("writer hibernates before its acknowledgement is paused")
        .unwrap();
    assert!(!runtime.session.history_resident.load(Ordering::SeqCst));
    let reads = tokio::time::timeout(Duration::from_secs(1), async {
        tokio::try_join!(runtime.history(), runtime.conversation_snapshot())
    })
    .await;
    let cleanup_still_pending = !cleanup.is_finished();
    let write_admission_still_held = runtime.session.run_lock.try_lock().is_err();
    release.send(()).unwrap();
    cleanup.await.unwrap().unwrap();

    let (history, snapshot) = reads
        .expect("read-only history must not wait for a writer hibernation acknowledgement")
        .unwrap();
    assert!(cleanup_still_pending && write_admission_still_held);
    assert_eq!(history, expected.messages);
    assert_eq!(snapshot, expected);
    assert_eq!(std::fs::read(store.journal_path()).unwrap(), journal);

    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    replace_workflow_for_test(&runtime, Arc::new(CaptureHistory(seen.clone()))).await;
    runtime.run("continue".into()).await.unwrap();
    assert_eq!(
        seen.lock().unwrap()[0]
            .iter()
            .map(message_text_for_test)
            .collect::<Vec<_>>(),
        ["previous input", "continue"]
    );
    assert_eq!(
        runtime.history().await.unwrap(),
        store.load_messages().unwrap()
    );
}

async fn cold_store(root: &std::path::Path, workspace: &std::path::Path) -> SessionStore {
    let fixture = tempfile::tempdir().unwrap();
    let source = SessionStore::new(
        crate::test_support::storage(std::path::Path::new(".")),
        fixture.path(),
        workspace,
        new_session_id(),
    )
    .unwrap();
    source
        .append_history(
            new_thread_id(),
            None,
            &[CanonicalMessage::text(
                MessageRole::User,
                "canonical source",
            )],
        )
        .await
        .unwrap();
    let target = root
        .join("sessions")
        .join(crate::core::encode_workspace_path(workspace).unwrap())
        .join(source.session_dir().file_name().unwrap());
    std::fs::create_dir_all(&target).unwrap();
    for file in ["session.json", "journal.jsonl"] {
        std::fs::copy(source.session_dir().join(file), target.join(file)).unwrap();
    }
    SessionStore::open(
        crate::test_support::storage(std::path::Path::new(".")),
        target,
    )
    .unwrap()
}

async fn cached_runtime(store: SessionStore, config: &std::path::Path) -> AgentRuntime {
    let runtime = AgentRuntime::builder(AppConfig::default(), store.workspace_path().unwrap())
        .with_config_path(Some(config))
        .with_module_catalog(test_catalog())
        .resume_from_session_view(store, 900, 1, new_thread_id())
        .build()
        .unwrap();
    // Only this fixture has stale decoded messages alongside the display metadata.
    let stale = CanonicalMessage::text(MessageRole::User, "incorrect cached context");
    Arc::make_mut(&mut *runtime.session.history.lock().await).push(stale);
    runtime
        .session
        .history_resident
        .store(true, Ordering::SeqCst);
    runtime
}

#[tokio::test]
async fn cached_context_is_reconciled_before_the_first_workflow_and_writer_lease_is_retained() {
    let root = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let store = cold_store(root.path(), workspace.path()).await;
    let runtime = cached_runtime(store.clone(), &root.path().join("config.toml")).await;
    assert_eq!(
        message_text_for_test(&runtime.history().await.unwrap()[0]),
        "incorrect cached context"
    );
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    replace_workflow_for_test(&runtime, Arc::new(CaptureHistory(seen.clone()))).await;
    runtime.run("continue".into()).await.unwrap();
    let calls = seen.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(message_text_for_test(&calls[0][0]), "canonical source");
    assert_eq!(message_text_for_test(calls[0].last().unwrap()), "continue");
    assert!(!*runtime.session.deferred_resume_validation.lock().await);
    assert_eq!(
        runtime.history().await.unwrap(),
        store.load_messages().unwrap()
    );
}

#[tokio::test]
async fn corrupt_source_blocks_cached_continuation_before_workflow_or_canonical_writes() {
    let root = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let store = cold_store(root.path(), workspace.path()).await;
    let runtime = cached_runtime(store.clone(), &root.path().join("config.toml")).await;
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    replace_workflow_for_test(&runtime, Arc::new(CaptureHistory(seen.clone()))).await;
    std::fs::write(store.journal_path(), b"{broken complete record}\n").unwrap();
    let before = std::fs::read(store.journal_path()).unwrap();
    assert!(runtime.run("must fail".into()).await.is_err());
    assert!(
        runtime
            .execute_user_command("irrelevant", "", crate::contracts::CancellationToken::new())
            .await
            .is_err()
    );
    assert!(seen.lock().unwrap().is_empty());
    assert!(*runtime.session.deferred_resume_validation.lock().await);
    assert_eq!(std::fs::read(store.journal_path()).unwrap(), before);
}

type HistoryReadPause = (
    tokio::sync::oneshot::Sender<()>,
    std::sync::mpsc::Receiver<()>,
);

struct PausedHistoryRead {
    inner: crate::core::StorageService,
    pause: std::sync::Mutex<Option<HistoryReadPause>>,
}

#[async_trait]
impl crate::contracts::SessionStorage for PausedHistoryRead {
    async fn execute(
        &self,
        request: crate::contracts::SessionStorageRequest,
    ) -> Result<crate::contracts::SessionStorageResponse> {
        self.inner.execute(request).await
    }

    fn execute_blocking(
        &self,
        request: crate::contracts::SessionStorageRequest,
    ) -> Result<crate::contracts::SessionStorageResponse> {
        if matches!(
            request,
            crate::contracts::SessionStorageRequest::ReadConversation { .. }
        ) {
            let pause = self.pause.lock().unwrap().take();
            if let Some((entered, resume)) = pause {
                entered.send(()).unwrap();
                resume.recv_timeout(Duration::from_secs(5))?;
            }
        }
        self.inner.execute_blocking(request)
    }
}

async fn cold_read_and_next_turn(include_model_context: bool) {
    let root = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let mut store = cold_store(root.path(), workspace.path()).await;
    let original = store.conversation_snapshot().unwrap();
    let storage = Arc::new(PausedHistoryRead {
        inner: store.service.clone(),
        pause: Default::default(),
    });
    store.service = storage.clone();
    let runtime = Arc::new(
        AgentRuntime::builder(AppConfig::default(), workspace.path().into())
            .with_config_path(Some(&root.path().join("config.toml")))
            .with_module_catalog(test_catalog())
            .resume_from_session_view(
                store.clone(),
                original.revision,
                original.messages.len(),
                new_thread_id(),
            )
            .build()
            .unwrap(),
    );
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    replace_workflow_for_test(&runtime, Arc::new(CaptureHistory(seen.clone()))).await;
    assert!(!runtime.session.history_resident.load(Ordering::SeqCst));

    let (entered, wait) = tokio::sync::oneshot::channel();
    let (release, resume) = std::sync::mpsc::channel();
    *storage.pause.lock().unwrap() = Some((entered, resume));
    let reader = tokio::spawn({
        let runtime = runtime.clone();
        async move {
            if include_model_context {
                runtime.conversation_snapshot().await
            } else {
                Ok(ConversationSnapshot {
                    messages: runtime.history().await?,
                    revision: 0,
                    model_context: vec![],
                })
            }
        }
    });
    // The reader already opened its immutable store snapshot. Pause at
    // ReadConversation itself, before any rows or context have been read.
    tokio::time::timeout(Duration::from_secs(3), wait)
        .await
        .expect("cold reader must reach storage")
        .unwrap();

    // A second lookup of either kind still waits behind the admitted
    // cold decode. Cancel only that waiter before exercising the turn.
    let other_completed = if include_model_context {
        tokio::time::timeout(Duration::from_millis(100), runtime.history())
            .await
            .is_ok()
    } else {
        tokio::time::timeout(Duration::from_millis(100), runtime.conversation_snapshot())
            .await
            .is_ok()
    };
    assert!(
        !other_completed,
        "only one full cold decode should be admitted"
    );

    let mut next = tokio::spawn({
        let runtime = runtime.clone();
        async move { runtime.run("next message".into()).await }
    });
    let early = tokio::time::timeout(Duration::from_secs(1), &mut next).await;
    release.send(()).unwrap();
    let snapshot = reader.await.unwrap().unwrap();
    assert_eq!(snapshot.messages, original.messages);
    if include_model_context {
        assert_eq!(snapshot, original);
    }
    let was_early = early.is_ok();
    let result = match early {
        Ok(join) => join,
        Err(_) => tokio::time::timeout(Duration::from_secs(3), next)
            .await
            .expect("turn must finish once the reader is released"),
    };
    result.unwrap().unwrap();
    let calls = seen.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(message_text_for_test(&calls[0][0]), "canonical source");
    assert_eq!(
        message_text_for_test(calls[0].last().unwrap()),
        "next message"
    );
    let after = store.conversation_snapshot().unwrap();
    assert!(after.revision > original.revision);
    assert_eq!(
        after
            .messages
            .iter()
            .map(message_text_for_test)
            .collect::<Vec<_>>(),
        ["canonical source", "next message", "finished"]
    );
    assert!(was_early, "a pinned cold read must not block the next turn");
}

#[tokio::test]
async fn cold_reader_does_not_block_the_next_turn_from_history() {
    cold_read_and_next_turn(false).await;
}

#[tokio::test]
async fn cold_reader_does_not_block_the_next_turn_from_conversation() {
    cold_read_and_next_turn(true).await;
}

#[tokio::test]
async fn cold_history_count_is_available_while_snapshot_is_pending() {
    use futures_util::FutureExt as _;

    let root = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let mut store = cold_store(root.path(), workspace.path()).await;
    let original = store.conversation_snapshot().unwrap();
    let journal = std::fs::read(store.journal_path()).unwrap();
    let storage = Arc::new(PausedHistoryRead {
        inner: store.service.clone(),
        pause: Default::default(),
    });
    store.service = storage.clone();
    let runtime = Arc::new(
        AgentRuntime::builder(AppConfig::default(), workspace.path().to_owned())
            .with_config_path(Some(&root.path().join("config.toml")))
            .with_module_catalog(test_catalog())
            .resume_from_session_view(
                store.clone(),
                original.revision,
                original.messages.len(),
                new_thread_id(),
            )
            .build()
            .unwrap(),
    );

    for include_model_context in [false, true] {
        let (entered, wait) = tokio::sync::oneshot::channel();
        let (release, resume) = std::sync::mpsc::channel();
        *storage.pause.lock().unwrap() = Some((entered, resume));
        let read = tokio::spawn({
            let runtime = runtime.clone();
            async move {
                if include_model_context {
                    runtime.conversation_snapshot().await
                } else {
                    Ok(ConversationSnapshot {
                        messages: runtime.history().await?,
                        revision: 0,
                        model_context: vec![],
                    })
                }
            }
        });
        tokio::time::timeout(Duration::from_secs(5), wait)
            .await
            .expect("read reaches storage")
            .unwrap();
        let available_count = runtime.history_len().now_or_never();
        release.send(()).unwrap();
        let result = read.await.unwrap().unwrap();

        assert_eq!(available_count, Some(original.messages.len()));
        assert_eq!(result.messages, original.messages);
        if include_model_context {
            assert_eq!(result, original);
        }
        assert!(!runtime.session.history_resident.load(Ordering::SeqCst));
        assert_eq!(std::fs::read(store.journal_path()).unwrap(), journal);
    }
}

struct FailsOneHibernate {
    inner: crate::core::StorageService,
    attempts: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl crate::contracts::SessionStorage for FailsOneHibernate {
    async fn execute(
        &self,
        request: crate::contracts::SessionStorageRequest,
    ) -> Result<crate::contracts::SessionStorageResponse> {
        if matches!(
            request,
            crate::contracts::SessionStorageRequest::HibernateWriter { .. }
        ) && self.attempts.fetch_add(1, Ordering::SeqCst) == 0
        {
            anyhow::bail!("temporary storage cleanup refusal");
        }
        self.inner.execute(request).await
    }

    fn execute_blocking(
        &self,
        request: crate::contracts::SessionStorageRequest,
    ) -> Result<crate::contracts::SessionStorageResponse> {
        self.inner.execute_blocking(request)
    }
}

#[tokio::test]
async fn failed_writer_hibernation_is_retried_only_on_the_next_idle_cleanup() {
    let root = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let storage = Arc::new(FailsOneHibernate {
        inner: crate::test_support::storage(std::path::Path::new(".")),
        attempts: Default::default(),
    });
    let store = SessionStore::new(
        storage.clone(),
        root.path(),
        workspace.path(),
        new_session_id(),
    )
    .unwrap();
    let thread = new_thread_id();
    store
        .append_history(
            thread,
            None,
            &[CanonicalMessage::text(MessageRole::User, "seed")],
        )
        .await
        .unwrap();
    let runtime = AgentRuntime::builder(AppConfig::default(), workspace.path().to_owned())
        .with_config_path(Some(&root.path().join("config.toml")))
        .with_module_catalog(test_catalog())
        .resume_from_session_view(store.clone(), 1, 1, thread)
        .build()
        .unwrap();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    replace_workflow_for_test(&runtime, Arc::new(CaptureHistory(seen.clone()))).await;

    runtime.run("first".into()).await.unwrap();
    let journal = std::fs::read(store.journal_path()).unwrap();
    assert!(!runtime.session.history_resident.load(Ordering::SeqCst));
    assert_eq!(
        storage.attempts.load(Ordering::SeqCst),
        1,
        "no immediate retry"
    );
    {
        let _active = runtime.session.run_lock.lock().await;
        runtime.release_idle_component_workers().await.unwrap();
        assert_eq!(storage.attempts.load(Ordering::SeqCst), 1);
    }
    runtime.release_idle_component_workers().await.unwrap();
    assert_eq!(
        storage.attempts.load(Ordering::SeqCst),
        2,
        "the already cold runtime must not forget the failed writer cleanup"
    );
    runtime.release_idle_component_workers().await.unwrap();
    assert_eq!(
        storage.attempts.load(Ordering::SeqCst),
        2,
        "the acknowledgement clears pending cleanup"
    );
    assert_eq!(std::fs::read(store.journal_path()).unwrap(), journal);

    runtime.run("continue".into()).await.unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(
        seen[1]
            .iter()
            .map(message_text_for_test)
            .collect::<Vec<_>>(),
        vec!["seed", "first", "finished", "continue"]
    );
    assert_eq!(runtime.session.session_id, store.session_id());
}
