use serde_json::Value;
use std::collections::BTreeMap;

use super::*;

#[tokio::test]
async fn process_peer_starts_on_its_writer_without_a_display_projection() {
    let workspace = tempfile::tempdir().unwrap();
    let (writer, mut output) = mpsc::channel(8);
    let child = StdioChild {
        parent: new_session_id(),
        peer_output: Some(&writer),
    };
    let server = AgentAppServer::launch_fresh(
        AppConfig {
            active_provider: None,
            ..AppConfig::default()
        }
        .into(),
        workspace.path().into(),
        None,
        Some(&child),
    )
    .await
    .unwrap();
    assert!(!server.events.projects_transcript());
    assert!(server.display_refresh.is_none());
    server.start_session().await.unwrap();
    let stdio::WriterOutput::Owned(StdioOutput::Event { event }) = output.try_recv().unwrap()
    else {
        panic!("expected the peer startup event");
    };
    assert!(matches!(*event, AppServerEvent::Runtime { envelope }
        if matches!(envelope.event, Event::SessionStarted { session_id, .. } if session_id == server.session_id())));
    server.shutdown().await;
}

#[tokio::test]
async fn baseline_profile_is_shared_with_the_runtime_across_publication() {
    let workspace = tempfile::tempdir().unwrap();
    let config = AppConfig {
        active_provider: None,
        ..AppConfig::default()
    };
    let server = AgentAppServer::launch(config, workspace.path().into(), None)
        .await
        .unwrap();
    let baseline = server.authored_profile().await;
    let previous = server.runtime.snapshot().await;
    assert!(std::ptr::eq(
        baseline.as_ref(),
        previous.assembly_plan.config()
    ));

    let mut next = baseline.as_ref().clone();
    next.profile.name = "updated profile".into();
    next.modes.insert(
        "alternate".into(),
        crate::domain::BehaviorModeDefinition {
            instructions: Some("Use alternate instructions".into()),
            permission_mode: Some(crate::domain::PermissionMode::Plan),
            ..Default::default()
        },
    );
    let assembly = server.prepare_assembly(next.into()).await.unwrap();
    server
        .publish_profile(assembly, None, || async { Ok(()) })
        .await
        .unwrap();

    let active = server.runtime.snapshot().await;
    let published = server.authored_profile().await;
    assert!(std::ptr::eq(
        published.as_ref(),
        active.assembly_plan.config()
    ));
    assert_eq!(published.profile.name, "updated profile");
    assert!(Arc::ptr_eq(
        previous.assembly_plan.authored_config(),
        &baseline
    ));
    assert!(Arc::ptr_eq(
        active.assembly_plan.authored_config(),
        &published
    ));
    assert_eq!(
        previous.assembly_plan.config().profile.name,
        baseline.profile.name
    );
    assert_ne!(
        previous.assembly_plan.config().profile.name,
        published.profile.name
    );
    server.set_behavior_mode("alternate".into()).await.unwrap();
    let overlay = server.runtime.snapshot().await;
    assert_eq!(overlay.assembly_plan.config().instructions.len(), 1);
    assert!(published.instructions.is_empty());
    assert_eq!(
        overlay.assembly_plan.config().permissions.mode,
        crate::domain::PermissionMode::Plan
    );
    assert_eq!(
        server.config_builder_snapshot().await.permission_mode,
        published.permissions.mode.as_str()
    );
    let projection = serde_json::to_value(&overlay.assembly_plan).unwrap();
    assert!(projection.get("authored").is_none());
    assert!(Arc::ptr_eq(
        overlay.assembly_plan.authored_config(),
        &published
    ));

    server
        .set_behavior_mode(session_behavior::DEFAULT.into())
        .await
        .unwrap();
    let restored = server.runtime.snapshot().await;
    assert!(Arc::ptr_eq(
        restored.assembly_plan.authored_config(),
        &published
    ));
    assert!(std::ptr::eq(
        published.as_ref(),
        restored.assembly_plan.config()
    ));
    server.shutdown().await;
}

async fn saved_startup_store(root: &Path, workspace: &Path, text: &str) -> SessionStore {
    let store = SessionStore::new(
        crate::test_support::storage(std::path::Path::new(".")),
        root,
        workspace,
        new_session_id(),
    )
    .unwrap();
    store
        .append_history(
            new_thread_id(),
            None,
            &[CanonicalMessage::text(MessageRole::User, text)],
        )
        .await
        .unwrap();
    store
}

#[cfg(unix)]
#[tokio::test]
async fn first_session_snapshot_contains_the_latest_saved_turn_without_a_send() {
    let root = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let config = root.path().join("config.toml");
    let store = saved_startup_store(root.path(), workspace.path(), "old display").await;
    let first = AgentAppServer::launch_resumed_with_storage(
        crate::test_model::config().into(),
        workspace.path().into(),
        Some(&config),
        store.session_dir().into(),
        store.storage_service(),
    )
    .await
    .unwrap();
    first.shutdown().await;
    store
        .append_history(
            new_thread_id(),
            None,
            &[CanonicalMessage::text(MessageRole::User, "external update")],
        )
        .await
        .unwrap();
    let before = std::fs::read(store.journal_path()).unwrap();
    let reopened = AgentAppServer::launch_resumed_with_storage(
        crate::test_model::config().into(),
        workspace.path().into(),
        Some(&config),
        store.session_dir().into(),
        store.storage_service(),
    )
    .await
    .unwrap();
    let mut stream = reopened.subscribe_session();
    let snapshot = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let AppServerEvent::SessionSnapshot { snapshot } = stream.recv().await.unwrap() {
                break snapshot;
            }
        }
    })
    .await
    .expect("startup publishes a snapshot");
    assert_eq!(snapshot.transcript.last().unwrap().text, "external update");
    assert_eq!(
        reopened.runtime.history().await.unwrap(),
        store.load_messages().unwrap()
    );
    assert_eq!(std::fs::read(store.journal_path()).unwrap(), before);
    reopened.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn clear_persists_empty_view_but_external_append_makes_it_a_resume_candidate() {
    let root = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let config = root.path().join("config.toml");
    let store = saved_startup_store(root.path(), workspace.path(), "before clear").await;
    let handle = AgentAppServer::launch_resumed_with_storage(
        crate::test_model::config().into(),
        workspace.path().into(),
        Some(&config),
        store.session_dir().into(),
        store.storage_service(),
    )
    .await
    .unwrap();
    handle.clear_history().await.unwrap();
    let (_, view, cached_source) =
        crate::core::PreparedSession::from_dir(store.storage_service(), store.session_dir().into())
            .unwrap()
            .into_display_view(|_, _| panic!("clear must persist the empty view"))
            .unwrap();
    assert!(cached_source.is_some());
    assert_eq!(view.summary.message_count, 0);
    assert!(view.transcript.is_empty());
    assert!(
        crate::core::prepare_latest_workspace_session(
            crate::test_support::storage(std::path::Path::new(".")),
            root.path(),
            workspace.path(),
            false,
        )
        .unwrap()
        .is_none()
    );
    handle.shutdown().await;
    store
        .append_history(
            new_thread_id(),
            None,
            &[CanonicalMessage::text(
                MessageRole::User,
                "external after clear",
            )],
        )
        .await
        .unwrap();
    let prepared = crate::core::prepare_latest_workspace_session(
        crate::test_support::storage(std::path::Path::new(".")),
        root.path(),
        workspace.path(),
        false,
    )
    .unwrap()
    .unwrap();
    assert_eq!(prepared.session_dir(), store.session_dir());
    let (_, view, _) = prepared
        .into_display_view(journal_transcript_from_source)
        .unwrap();
    assert_eq!(view.summary.message_count, 1);
    let reopened = AgentAppServer::launch_or_resume_latest_with_storage(
        crate::test_model::config().into(),
        workspace.path().into(),
        Some(&config),
        Some(store.storage_service()),
        false,
    )
    .await
    .unwrap();
    assert_eq!(reopened.runtime.session_id(), store.session_id());
    let mut stream = reopened.subscribe_session();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let AppServerEvent::SessionSnapshot { snapshot } = stream.recv().await.unwrap()
                && snapshot
                    .transcript
                    .iter()
                    .any(|message| message.text == "external after clear")
            {
                break;
            }
        }
    })
    .await
    .expect("externally populated session opens without a turn");
    reopened.shutdown().await;
}

fn change_startup_metadata(store: &SessionStore, key: &str, version: u32) {
    let path = store.session_dir().join("session.json");
    let mut metadata: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    metadata[key] = serde_json::json!(version);
    std::fs::write(path, serde_json::to_vec(&metadata).unwrap()).unwrap();
}

fn saved_bytes(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            files.extend(saved_bytes(&entry.path()));
        } else {
            files.insert(entry.path(), std::fs::read(entry.path()).unwrap());
        }
    }
    files
}

#[tokio::test]
async fn launch_or_resume_latest_uses_last_non_empty_workspace_session() {
    let cwd = tempfile::tempdir().expect("cwd");
    let config_dir = tempfile::tempdir().expect("config dir");
    let config_path = config_dir.path().join("config.toml");
    let saved_session_id = new_session_id();
    let saved_store = SessionStore::new(
        crate::test_support::storage(std::path::Path::new(".")),
        config_dir.path(),
        cwd.path(),
        saved_session_id,
    )
    .expect("session store");
    saved_store
        .append_history(
            crate::domain::new_thread_id(),
            None,
            &[CanonicalMessage::text(
                MessageRole::User,
                "restore saved chat",
            )],
        )
        .await
        .expect("append saved messages");

    let empty_store = SessionStore::new(
        crate::test_support::storage(std::path::Path::new(".")),
        config_dir.path(),
        cwd.path(),
        new_session_id(),
    )
    .expect("empty session store");
    let empty_thread = crate::domain::new_thread_id();
    empty_store
        .append_history(
            empty_thread,
            None,
            &[CanonicalMessage::text(MessageRole::User, "temporary")],
        )
        .await
        .expect("materialize empty session");
    empty_store
        .clear_history(empty_thread)
        .await
        .expect("clear empty session");

    let incompatible = saved_startup_store(config_dir.path(), cwd.path(), "newer old chat").await;
    change_startup_metadata(
        &incompatible,
        "journal_schema_version",
        crate::core::JOURNAL_SCHEMA_VERSION - 1,
    );
    // It would be the latest non-empty entry if compatibility filtering failed.
    std::fs::File::open(incompatible.journal_path())
        .unwrap()
        .set_modified(std::time::SystemTime::now() + Duration::from_secs(60))
        .unwrap();
    let preserved = saved_bytes(incompatible.session_dir());

    let handle = AgentAppServer::launch_or_resume_latest_with_storage(
        crate::test_model::config().into(),
        cwd.path().to_path_buf(),
        Some(&config_path),
        Some(saved_store.storage_service()),
        false,
    )
    .await
    .expect("app server");

    assert_eq!(
        handle.runtime.session_dir(),
        Some(saved_store.session_dir())
    );
    assert_eq!(handle.runtime.history().await.unwrap().len(), 1);
    assert_eq!(
        handle.transcript().await.expect("transcript")[0].text,
        "restore saved chat".to_owned()
    );
    assert_eq!(saved_bytes(incompatible.session_dir()), preserved);
    handle.shutdown().await;
}

#[tokio::test]
async fn latest_http_confirms_empty_preview_before_skipping_a_session() {
    let root = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let store = SessionStore::new(
        crate::test_support::storage(workspace.path()),
        root.path(),
        workspace.path(),
        new_session_id(),
    )
    .unwrap();
    let thread = new_thread_id();
    // One canonical mutation larger than the display tail's byte budget.
    let rows: Vec<_> = (0..512)
        .map(|_| CanonicalMessage::text(MessageRole::User, "x".repeat(8192)))
        .collect();
    store.append_history(thread, None, &rows).await.unwrap();
    let latest = || {
        crate::core::prepare_latest_workspace_session(
            store.storage_service(),
            root.path(),
            workspace.path(),
            true,
        )
        .unwrap()
    };
    let prepared = latest().expect("missing preview is not an empty chat");
    assert_eq!(prepared.session_dir(), store.session_dir());
    assert_eq!(prepared.message_count(), rows.len());
    drop(prepared);

    store.clear_history(thread).await.unwrap();
    assert!(latest().is_none());
}

#[tokio::test]
async fn latest_http_releases_a_verified_empty_chat_without_reading_its_display_pages() {
    use crate::contracts::{
        SessionStorage, SessionStorageRequest as Request, SessionStorageResponse as Response,
    };
    use std::sync::Mutex;

    struct Observed {
        inner: crate::core::StorageService,
        reads: Mutex<Vec<&'static str>>,
    }

    #[async_trait::async_trait]
    impl SessionStorage for Observed {
        fn supports_display_tail(&self) -> bool {
            true
        }

        fn supports_display_projection(&self) -> bool {
            true
        }

        async fn execute(&self, request: Request) -> Result<Response> {
            self.inner.execute(request).await
        }

        fn execute_blocking(&self, request: Request) -> Result<Response> {
            let step = match &request {
                Request::ReadDisplayTail { .. } => "tail",
                Request::OpenDisplaySnapshot { .. } => "verify",
                Request::ReleaseSnapshot { .. } => "release",
                Request::ReadDisplayRecords { .. }
                | Request::OpenSnapshot { .. }
                | Request::ReadRecords { .. }
                | Request::AcquireWriter { .. } => panic!("unexpected work for a cleared chat"),
                _ => return self.inner.execute_blocking(request),
            };
            let response = self.inner.execute_blocking(request)?;
            self.reads.lock().unwrap().push(step);
            Ok(response)
        }
    }

    let root = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let store = saved_startup_store(root.path(), workspace.path(), "before clear").await;
    store.clear_history(new_thread_id()).await.unwrap();
    let service = Arc::new(Observed {
        inner: store.storage_service(),
        reads: Mutex::default(),
    });
    let latest = crate::core::prepare_latest_workspace_session(
        service.clone(),
        root.path(),
        workspace.path(),
        true,
    )
    .unwrap();
    assert!(latest.is_none());
    assert_eq!(
        *service.reads.lock().unwrap(),
        ["tail", "verify", "release"]
    );
}

#[tokio::test]
async fn http_resume_exposes_preview_while_strict_history_is_blocked() {
    preview_recovery(0).await;
}

#[tokio::test]
async fn provisional_history_recovers_from_a_temporary_storage_error() {
    preview_recovery(1).await;
}

#[tokio::test]
async fn reopening_retries_a_failed_preview_once_after_the_retry_budget() {
    preview_recovery(3).await;
}

async fn preview_recovery(failures: usize) {
    use crate::contracts::{
        SessionStorage, SessionStorageRequest as Request, SessionStorageResponse as Response,
    };
    use crate::core::HistoryMutated;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Mutex, mpsc};

    struct BlockingProjection {
        storage: crate::core::StorageService,
        gate: Mutex<mpsc::Receiver<()>>,
        reads: AtomicUsize,
        failures: usize,
    }
    #[async_trait::async_trait]
    impl SessionStorage for BlockingProjection {
        fn supports_display_projection(&self) -> bool {
            true
        }
        fn supports_display_tail(&self) -> bool {
            true
        }

        async fn execute(&self, request: Request) -> Result<Response> {
            self.storage.execute(request).await
        }

        fn execute_blocking(&self, request: Request) -> Result<Response> {
            match request {
                Request::ReadDisplayTail { session, .. } => Ok(Response::DisplayTail {
                    source_matches: false,
                    records: vec![crate::core::JournalRecord {
                        schema_version: crate::core::JOURNAL_SCHEMA_VERSION,
                        record_id: crate::domain::new_record_id(),
                        session_seq: 1,
                        timestamp_ms: 1,
                        session_id: session.session_id,
                        execution_id: None,
                        thread_id: Some(new_thread_id()),
                        turn_id: None,
                        entry: crate::core::JournalEntry::HistoryMutated(HistoryMutated {
                            previous_revision: 0,
                            new_revision: 1,
                            mutation: crate::core::HistoryMutationKind::Append,
                            messages: vec![CanonicalMessage::text(MessageRole::User, "preview")],
                            compaction: None,
                            tool_results: vec![],
                        }),
                    }],
                }),
                Request::OpenDisplaySnapshot { .. } => {
                    self.gate
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(10))?;
                    if self.reads.fetch_add(1, Ordering::SeqCst) < self.failures {
                        return Err(std::io::Error::from(std::io::ErrorKind::StorageFull).into());
                    }
                    self.storage.execute_blocking(request)
                }
                _ => self.storage.execute_blocking(request),
            }
        }
    }

    let root = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let config = root.path().join("config.toml");
    let store = saved_startup_store(root.path(), workspace.path(), "verified").await;
    let (release, gate) = mpsc::channel();
    let service = Arc::new(BlockingProjection {
        storage: store.storage_service(),
        gate: Mutex::new(gate),
        failures,
        reads: AtomicUsize::new(0),
    });
    let handle = tokio::time::timeout(
        Duration::from_secs(5),
        AgentAppServer::launch_resumed_with_preview(
            crate::test_model::config().into(),
            workspace.path().into(),
            Some(&config),
            store.session_dir().into(),
            service.clone(),
            None,
            true,
        ),
    )
    .await
    .expect("opening the chat must not wait for strict history")
    .unwrap();
    let history = handle.events.completed_history().unwrap();
    assert!(history.provisional);
    assert!(history.cursor.is_none());
    assert_eq!(history.messages[0].text, "preview");
    let context = tokio::time::timeout(Duration::from_secs(1), handle.context_map_snapshot(None))
        .await
        .expect("the context widget must not wait for strict history")
        .unwrap();
    assert_eq!(context.history, Default::default());
    let usage = tokio::time::timeout(Duration::from_secs(1), handle.context_usage_snapshot())
        .await
        .expect("the context indicator must not wait for strict history")
        .unwrap();
    assert_eq!(usage, None);
    for _ in 0..failures {
        release.send(()).unwrap();
    }
    if failures == 3 {
        assert!(handle.wait_for_display_refresh().await.is_err());
        assert!(handle.events.history_is_provisional());
        assert_eq!(service.reads.load(Ordering::SeqCst), 3);
        super::super::read_model::retry_failed_preview(&handle);
        super::super::read_model::retry_failed_preview(&handle);
    }
    release.send(()).unwrap();
    assert_eq!(handle.transcript().await.unwrap()[0].text, "verified");
    assert!(!handle.events.completed_history().unwrap().provisional);
    assert_eq!(service.reads.load(Ordering::SeqCst), failures + 1);
    handle.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn resumed_pages_extend_a_saved_prefix_without_reading_its_records_again() {
    use crate::contracts::{
        SessionStorage, SessionStorageRequest as Request, SessionStorageResponse as Response,
    };
    struct SuffixReader(crate::core::StorageService);
    #[async_trait::async_trait]
    impl SessionStorage for SuffixReader {
        fn supports_display_tail(&self) -> bool {
            true
        }
        fn supports_display_projection(&self) -> bool {
            true
        }
        async fn execute(&self, request: Request) -> Result<Response> {
            self.0.execute(request).await
        }
        fn execute_blocking(&self, request: Request) -> Result<Response> {
            match &request {
                Request::OpenDisplaySnapshot { .. } | Request::ReadRecords { after_seq: 0, .. } => {
                    panic!("replayed archived records instead of resuming the saved page")
                }
                _ => self.0.execute_blocking(request),
            }
        }
    }
    let root = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let store = saved_startup_store(root.path(), workspace.path(), "first").await;
    let messages = (1..130)
        .map(|i| CanonicalMessage::text(MessageRole::User, format!("saved {i}")))
        .collect::<Vec<_>>();
    store
        .append_history(new_thread_id(), None, &messages)
        .await
        .unwrap();
    let projected = store.clone();
    let before =
        tokio::task::spawn_blocking(move || read_model::project_completed_transcript(&projected))
            .await
            .unwrap()
            .unwrap()
            .cursor
            .unwrap();
    store
        .append_history(
            new_thread_id(),
            None,
            &[CanonicalMessage::text(MessageRole::User, "unfinished")],
        )
        .await
        .unwrap();
    let handle = AgentAppServer::launch_resumed_with_preview(
        crate::test_model::config().into(),
        workspace.path().into(),
        Some(&root.path().join("config.toml")),
        store.session_dir().into(),
        Arc::new(SuffixReader(store.storage_service())),
        None,
        true,
    )
    .await
    .unwrap();
    handle.wait_for_display_refresh().await.unwrap();
    let snapshot = handle.events.session_snapshot().unwrap();
    let cursor = snapshot.history.unwrap();
    assert_eq!(cursor.before, 81);
    assert_eq!(cursor.base.unwrap().revision, before.revision);
    assert_eq!(snapshot.transcript.last().unwrap().text, "unfinished");
    let rows = handle.transcript().await.unwrap();
    assert_eq!(rows.len(), 131);
    assert_eq!(rows[0].text, "first");
    assert_eq!(rows[129].text, "saved 129");
    assert_eq!(rows[130].text, "unfinished");
    handle.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn unconfirmed_preview_reuses_only_a_snapshot_checked_display() {
    use crate::contracts::{
        SessionStorage, SessionStorageRequest as Request, SessionStorageResponse as Response,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Observed {
        storage: crate::core::StorageService,
        comparisons: AtomicUsize,
        records: AtomicUsize,
    }
    #[async_trait::async_trait]
    impl SessionStorage for Observed {
        fn supports_display_tail(&self) -> bool {
            true
        }

        async fn execute(&self, request: Request) -> Result<Response> {
            self.execute_blocking(request)
        }

        fn execute_blocking(&self, request: Request) -> Result<Response> {
            match &request {
                Request::ReadDisplayTail { source, .. } => {
                    assert!(source.is_some());
                    return Ok(Response::DisplayTail {
                        records: vec![],
                        source_matches: false,
                    });
                }
                Request::OpenSnapshot { .. } => {
                    self.comparisons.fetch_add(1, Ordering::Relaxed);
                }
                Request::ReadRecords { .. } => {
                    self.records.fetch_add(1, Ordering::Relaxed);
                }
                _ => {}
            }
            self.storage.execute_blocking(request)
        }
    }

    let root = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let config = root.path().join("config.toml");
    let store = saved_startup_store(root.path(), workspace.path(), "first").await;
    let projected = store.clone();
    tokio::task::spawn_blocking(move || read_model::project_completed_transcript(&projected))
        .await
        .unwrap()
        .unwrap();
    for changed in [false, true] {
        if changed {
            store
                .append_history(
                    new_thread_id(),
                    None,
                    &[CanonicalMessage::text(MessageRole::User, "next")],
                )
                .await
                .unwrap();
        }
        let service = Arc::new(Observed {
            storage: store.storage_service(),
            comparisons: AtomicUsize::new(0),
            records: AtomicUsize::new(0),
        });
        let handle = AgentAppServer::launch_resumed_with_preview(
            crate::test_model::config().into(),
            workspace.path().into(),
            Some(&config),
            store.session_dir().into(),
            service.clone(),
            None,
            true,
        )
        .await
        .unwrap();
        let rows = handle.transcript().await.unwrap();
        assert_eq!(rows.len(), 1 + usize::from(changed));
        assert_eq!(
            rows.last().unwrap().text,
            if changed { "next" } else { "first" }
        );
        assert!(!handle.events.completed_history().unwrap().provisional);
        assert!(service.comparisons.load(Ordering::Relaxed) > 0);
        assert_eq!(service.records.load(Ordering::Relaxed) > 0, changed);
        handle.shutdown().await;
    }
}

#[tokio::test]
async fn launch_or_resume_latest_starts_fresh_when_all_persisted_sessions_are_unusable() {
    let cwd = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let config_path = root.path().join("config.toml");
    let old_metadata = saved_startup_store(root.path(), cwd.path(), "old metadata").await;
    change_startup_metadata(&old_metadata, "schema_version", 3);
    let old_journal_tag = saved_startup_store(root.path(), cwd.path(), "old journal tag").await;
    change_startup_metadata(
        &old_journal_tag,
        "journal_schema_version",
        crate::core::JOURNAL_SCHEMA_VERSION - 1,
    );
    let old_journal = saved_startup_store(root.path(), cwd.path(), "old journal").await;
    std::fs::write(
        old_journal.journal_path(),
        format!(
            "{{\"schema_version\":{},\"old_shape\":true}}\n",
            crate::core::JOURNAL_SCHEMA_VERSION - 1
        ),
    )
    .unwrap();
    let uuid_dir = old_metadata
        .session_dir()
        .parent()
        .unwrap()
        .join(new_session_id().to_string());
    std::fs::create_dir(&uuid_dir).unwrap();
    std::fs::write(uuid_dir.join("messages.jsonl"), b"old uuid history\n").unwrap();
    let before = saved_bytes(&root.path().join("sessions"));
    assert!(
        SessionStore::open(
            old_metadata.storage_service(),
            old_metadata.session_dir().to_path_buf(),
        )
        .is_err()
    );
    assert!(
        AgentAppServer::launch_resumed_with_storage(
            crate::test_model::config().into(),
            cwd.path().to_path_buf(),
            Some(&config_path),
            old_metadata.session_dir().to_path_buf(),
            old_metadata.storage_service(),
        )
        .await
        .is_err()
    );

    let handle = AgentAppServer::launch_or_resume_latest(
        crate::test_model::config(),
        cwd.path().to_path_buf(),
        Some(&config_path),
    )
    .await
    .unwrap();
    assert!(handle.runtime.history().await.unwrap().is_empty());
    assert!(handle.transcript().await.unwrap().is_empty());
    assert!(handle.workspace_session_summaries().unwrap().is_empty());
    assert_ne!(handle.session_id(), old_metadata.session_id());
    assert_eq!(saved_bytes(&root.path().join("sessions")), before);
    // Persisting the fresh chat must work alongside the hidden sessions.
    handle
        .send_user_message("fresh chat".to_owned())
        .await
        .unwrap();
    let summaries = handle.workspace_session_summaries().unwrap();
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].session_id, handle.session_id());
    for dir in [
        old_metadata.session_dir(),
        old_journal_tag.session_dir(),
        old_journal.session_dir(),
        uuid_dir.as_path(),
    ] {
        let expected: BTreeMap<_, _> = before
            .iter()
            .filter(|(path, _)| path.starts_with(dir))
            .map(|(path, bytes)| (path.clone(), bytes.clone()))
            .collect();
        assert_eq!(saved_bytes(dir), expected);
    }
    handle.shutdown().await;
}

#[tokio::test]
async fn launch_or_resume_latest_does_not_hide_storage_root_errors() {
    let cwd = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("sessions"), b"not a directory").unwrap();
    assert!(
        AgentAppServer::launch_or_resume_latest(
            crate::test_model::config(),
            cwd.path().to_path_buf(),
            Some(&root.path().join("config.toml"))
        )
        .await
        .is_err()
    );
}
