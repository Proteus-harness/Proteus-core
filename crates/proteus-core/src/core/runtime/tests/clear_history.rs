use super::*;
use crate::{
    contracts::{Model, ModelEventStream},
    model_standard::{
        CanonicalModelResponse, FinishReason, ModelCapabilities, ModelStreamEvent, TokenUsage,
    },
};

#[derive(Default)]
struct RecordingModel {
    requests: std::sync::Mutex<Vec<CanonicalModelRequest>>,
}
#[async_trait]
impl Model for RecordingModel {
    fn id(&self) -> std::borrow::Cow<'static, str> {
        "clear-probe".into()
    }
    fn capabilities(&self, _: &ModelRef) -> Result<ModelCapabilities> {
        Ok(ModelCapabilities::empty())
    }
    async fn stream(&self, request: CanonicalModelRequest) -> Result<ModelEventStream> {
        self.requests.lock().unwrap().push(request);
        let mut response = CanonicalModelResponse::from_messages(
            vec![CanonicalMessage::text(MessageRole::Assistant, "answer")],
            vec![],
            FinishReason::Stop,
        );
        response.usage = Some(TokenUsage::new(10, 3));
        Ok(Box::pin(futures_util::stream::iter([Ok(
            ModelStreamEvent::Response { response },
        )])))
    }
}

struct PausedStorage {
    inner: crate::core::StorageService,
    pause: std::sync::Mutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<bool>,
        )>,
    >,
}

#[async_trait]
impl crate::contracts::SessionStorage for PausedStorage {
    async fn execute(
        &self,
        request: crate::contracts::SessionStorageRequest,
    ) -> Result<crate::contracts::SessionStorageResponse> {
        if let crate::contracts::SessionStorageRequest::Commit { ref commit } = request
            && let crate::core::JournalEntry::HistoryMutated(mutation) = &commit.entry
            && mutation.mutation == crate::core::HistoryMutationKind::Replace
            && mutation.messages.is_empty()
        {
            let pause = self.pause.lock().unwrap().take();
            if let Some((started, release)) = pause {
                let _ = started.send(());
                anyhow::ensure!(!release.await?, "injected storage commit failure");
            }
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

async fn clear_transaction_case(cancel_caller: bool, fail: bool) {
    let root = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let config_path = root.path().join("config.toml");
    let storage = Arc::new(PausedStorage {
        inner: crate::test_support::storage(workspace.path()),
        pause: Default::default(),
    });
    let runtime = Arc::new(
        AgentRuntime::builder(AppConfig::default(), workspace.path().into())
            .with_config_path(Some(&config_path))
            .with_session_storage(storage.clone())
            .with_module_catalog(test_catalog())
            .build()
            .unwrap(),
    );
    replace_workflow_for_test(&runtime, Arc::new(ModelCallingWorkflow)).await;
    let model = Arc::new(RecordingModel::default());
    runtime
        .services
        .execution_state
        .write()
        .await
        .registry_mut()
        .replace_model_for_test(model.clone());
    runtime.run("existing history".into()).await.unwrap();
    let before = runtime.history().await.unwrap();
    let context_before = runtime.conversation_snapshot().await.unwrap().model_context;
    assert!(!context_before.is_empty());
    let store = runtime.session.session_store.as_ref().unwrap().clone();
    let (begin, started) = tokio::sync::oneshot::channel();
    let (release, wait) = tokio::sync::oneshot::channel();
    *storage.pause.lock().unwrap() = Some((begin, wait));
    let caller = tokio::spawn({
        let runtime = runtime.clone();
        async move { runtime.clear_history().await }
    });
    tokio::time::timeout(Duration::from_secs(5), started)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        runtime.history().await.unwrap(),
        before,
        "warm history stays intact until durable clear settles"
    );
    assert_eq!(
        runtime.session.model_context.lock().await.snapshot(),
        context_before
    );
    if cancel_caller {
        caller.abort();
    }
    let next = async {
        let guard = runtime.session.run_lock.lock().await;
        let warm = runtime.history().await.unwrap();
        let cold = store.load_messages().unwrap();
        let context = runtime.conversation_snapshot().await.unwrap().model_context;
        drop(guard);
        runtime.run("next".into()).await?;
        Ok::<_, anyhow::Error>((warm, cold, context))
    };
    tokio::pin!(next);
    assert!(
        tokio::time::timeout(Duration::from_millis(25), &mut next)
            .await
            .is_err()
    );
    release.send(fail).unwrap();
    if cancel_caller {
        assert!(caller.await.unwrap_err().is_cancelled());
    } else {
        let error = caller.await.unwrap().unwrap_err();
        assert!(format!("{error:#}").contains("injected storage commit failure"));
    }
    // The waiting run observes both representations only after the owner settles.
    let (warm, cold, context) = tokio::time::timeout(Duration::from_secs(5), &mut next)
        .await
        .unwrap()
        .unwrap();
    let expected = if fail { before.clone() } else { Vec::new() };
    assert_eq!(warm, expected);
    assert_eq!(cold, expected);
    assert_eq!(context, if fail { context_before } else { Vec::new() });
    let requests = model.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    if fail {
        assert!(requests[1].messages.starts_with(&before));
    } else {
        assert_eq!(requests[1].messages.len(), 1);
    }
}

#[tokio::test]
async fn failed_durable_clear_preserves_live_history_context_and_next_request() {
    clear_transaction_case(false, true).await;
}

#[tokio::test]
async fn canceled_clear_caller_keeps_operation_owner_until_warm_and_cold_settle() {
    clear_transaction_case(true, false).await;
    clear_transaction_case(true, true).await;
}

#[tokio::test]
async fn in_memory_clear_publishes_a_new_revision_with_the_empty_conversation() {
    let workspace = tempfile::tempdir().unwrap();
    let runtime = AgentRuntime::builder(AppConfig::default(), workspace.path().into())
        .with_module_catalog(test_catalog())
        .build()
        .unwrap();
    assert!(runtime.session.session_store.is_none());
    replace_workflow_for_test(&runtime, Arc::new(ModelCallingWorkflow)).await;
    runtime
        .services
        .execution_state
        .write()
        .await
        .registry_mut()
        .replace_model_for_test(Arc::new(RecordingModel::default()));
    runtime.run("existing history".into()).await.unwrap();

    let before = runtime.conversation_snapshot().await.unwrap();
    assert!(!before.messages.is_empty());
    assert!(!before.model_context.is_empty());
    runtime.clear_history().await.unwrap();
    let after = runtime.conversation_snapshot().await.unwrap();
    assert!(after.messages.is_empty());
    assert!(after.model_context.is_empty());
    assert_eq!(after.revision, before.revision + 1);
}

#[tokio::test]
async fn clearing_resident_rows_waits_for_the_turn_boundary() {
    let session_id = crate::domain::new_session_id();
    let turn_id = crate::domain::new_turn_id();
    let state = SessionState::new(
        session_id,
        crate::domain::new_thread_id(),
        None,
        vec![CanonicalMessage::text(MessageRole::User, "before clear")],
        false,
    );
    *state.history_turn.lock().await = Some(turn_id);
    let turn = state.history_turn.lock().await;
    let mut clear = std::pin::pin!(state.clear_live_conversation());
    std::future::poll_fn(|context| {
        assert!(clear.as_mut().poll(context).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    assert!(state.history.try_lock().is_err());
    assert_eq!(*turn, Some(turn_id));
    assert_eq!(state.history_revision.load(Ordering::SeqCst), 0);
    drop(turn);

    clear.await;
    assert!(state.history.lock().await.is_empty());
    assert!(state.history_turn.lock().await.is_none());
    assert_eq!(state.history_revision.load(Ordering::SeqCst), 1);
}
