use super::*;
use proteus_contracts::storage::journal::ModelResponseOutcome;
use proteus_contracts::{
    contracts::{
        AttachmentOwner, AttachmentRetention, AttachmentRoot, ProcessModelDescriptor, RetentionHold,
    },
    domain::{ImageAttachment, UserMessageInput, new_session_id, new_thread_id},
    model_standard::{
        CanonicalMessage, CanonicalModelRequest, CanonicalModelResponse, ContentPart, FinishReason,
        MessageRole, ModelCapabilities,
    },
};
use proteus_core::core::{TurnSettlementStatus, configured_session_storage};

const PNG: &[u8] = include_bytes!("../fixtures/pixel.png");

fn config(images_supported: bool, capture: &Path) -> AppConfig {
    let response = CanonicalModelResponse::new(
        CanonicalMessage::text(MessageRole::Assistant, "fixture"),
        vec![],
        FinishReason::Stop,
    );
    let mut config = serde_json::from_value(json!({
        "active_provider":"vision", "providers":{"vision":{"provider":"vision","model":"fixture","stream":true}},
        "modules":{"workflow":"coding.single_loop", "policy":"allow_all"},
        "components":{
            "workflow":{"command":test_model::reference_module(),"exports":{"workflow":{"coding.single_loop":{}}, "policy":{"allow_all":{}}}},
            "vision":{"command":"python3","args":["-B",workspace_file("crates/proteus-core/tests/fixtures/process_model.py")],"exports":{"model":{"vision":{}}}}
        },
        "module_config":{"model":{"vision":{
            "descriptor":ProcessModelDescriptor {adapter_id:"vision-probe".into(), capabilities:ModelCapabilities::basic_text_and_tools().with_streaming(true).with_image_input(images_supported), hosted_tools:vec![], session_options: vec![],},
            "mode":"image_probe", "capture_path":capture, "terminal":{"kind":"response","response":response}
        }}}
    })).unwrap();
    test_model::storage_config(&mut config);
    config
}

fn input(text: &str) -> UserMessageInput {
    UserMessageInput {
        text: text.into(),
        images: vec![ImageAttachment::from_bytes("board.png".into(), PNG).unwrap()],
    }
}

#[tokio::test]
async fn image_input_survives_process_workflow_cold_resume() {
    let workspace = tempfile::tempdir().unwrap();
    let capture = workspace.path().join("requests.jsonl");
    let config = config(true, &capture);
    let thread = new_thread_id();
    let config_path = workspace.path().join("config.toml");
    let runtime = AgentRuntime::builder(config.clone(), workspace.path().into())
        .with_config_path(Some(&config_path))
        .with_session_ids(new_session_id(), thread)
        .build_async()
        .await
        .unwrap();
    let mut invalid = input("Invalid MIME");
    invalid.images[0].mime_type = "image/jpeg".into();
    let error = runtime
        .run_input(invalid, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("invalid image format or MIME type"));
    assert!(
        runtime.history().await.unwrap().is_empty(),
        "invalid attachment must fail before opening a turn"
    );
    assert!(!capture.exists());
    assert_eq!(
        runtime
            .run_input(input("Describe this board"), CancellationToken::new())
            .await
            .unwrap()
            .text,
        "Images received: 1"
    );
    let history = runtime.history().await.unwrap();
    let image = history[0]
        .parts
        .iter()
        .find_map(|part| match &part.payload {
            ContentPart::Image { image } => Some(image.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(std::fs::read(&image.path).unwrap(), PNG);
    assert_eq!(runtime.image_bytes(&image.id).unwrap().0, PNG);
    let session_dir = runtime.session_dir().unwrap().to_path_buf();
    drop(runtime);
    let runtime = AgentRuntime::builder(config.clone(), workspace.path().into())
        .resume_from_session_dir(&session_dir, thread)
        .unwrap()
        .build_async()
        .await
        .unwrap();
    assert_eq!(
        runtime
            .run("What else do you see?".into())
            .await
            .unwrap()
            .text,
        "Images received: 1"
    );
    let history = runtime.history().await.unwrap();
    assert!(history[0].parts.iter().any(
        |part| matches!(&part.payload, ContentPart::Image { image: restored } if restored == &image)
    ));
    drop(runtime);
    let cold = SessionStore::open(
        session_storage_fixture::storage(Path::new(".")),
        session_dir,
    )
    .unwrap();
    let journal = std::fs::read(cold.journal_path()).unwrap();
    assert_eq!(cold.load_messages().unwrap(), history);
    let requests = assert_recorded_vision_exchanges(&cold, &capture, 2);
    for request in &requests {
        let images = request
            .messages
            .iter()
            .flat_map(|message| &message.parts)
            .filter_map(|part| match &part.payload {
                ContentPart::Image { image } => Some(image),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(images, [&image]);
    }
    assert_eq!(std::fs::read(cold.journal_path()).unwrap(), journal);
}

#[tokio::test]
async fn text_only_model_rejects_image_before_provider_invocation() {
    let workspace = tempfile::tempdir().unwrap();
    let capture = workspace.path().join("requests.jsonl");
    let config = config(false, &capture);
    let config_path = workspace.path().join("config.toml");
    let runtime = AgentRuntime::builder(config.clone(), workspace.path().into())
        .with_config_path(Some(&config_path))
        .build_async()
        .await
        .unwrap();
    let error = runtime
        .run_input(input("Describe"), CancellationToken::new())
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("does not support image input"));
    assert!(!capture.exists());
    let session_dir = runtime.session_dir().unwrap().to_owned();
    drop(runtime);
    let cold = SessionStore::open(
        session_storage_fixture::storage(std::path::Path::new(".")),
        session_dir,
    )
    .unwrap();
    assert!(cold.load_records().unwrap().iter().any(|record| matches!(&record.entry, JournalEntry::TurnSettled(settlement) if settlement.status == TurnSettlementStatus::Error)));
    assert!(
        cold.load_messages().unwrap()[0]
            .parts
            .iter()
            .any(|part| matches!(part.payload, ContentPart::Image { .. }))
    );
    assert!(!capture.exists());
}

#[tokio::test]
async fn jsonl_compaction_keeps_original_image_through_cold_resume() {
    verify_cold_compacted_image("jsonl", StorageProfile::Ordinary).await;
}

#[tokio::test]
async fn sqlite_compaction_keeps_original_image_through_cold_resume() {
    verify_cold_compacted_image("sqlite", StorageProfile::Ordinary).await;
}

#[derive(Clone, Copy)]
enum StorageProfile {
    Ordinary,
    Previous,
    Conversation,
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires PROTEUS_TEST_LEGACY_SESSION_STORAGE_MODULE and the current Conversation module"]
async fn attachment_retention_negotiates_old_and_conversation_processes() {
    for backend in ["jsonl", "sqlite"] {
        verify_cold_compacted_image(backend, StorageProfile::Previous).await;
        verify_cold_compacted_image(backend, StorageProfile::Conversation).await;
    }
}

async fn verify_cold_compacted_image(backend: &str, profile: StorageProfile) {
    let workspace = tempfile::tempdir().unwrap();
    let capture = workspace.path().join("compaction-requests.jsonl");
    let mut value = serde_json::to_value(config(true, &capture)).unwrap();
    value["modules"]["workflow"] = json!("coding.codex_loop");
    value["modules"]["hooks"] = json!(["codex_compact"]);
    value["modules"]["session_storage"] = json!(backend);
    value["components"]["test-session-storage"]["exports"]["session_storage"] =
        json!({(backend): {}});
    value["components"]["workflow"]["exports"]["workflow"] = json!({"coding.codex_loop":{}});
    value["components"]["workflow"]["exports"]["hook"] = json!({"codex_compact":{}});
    value["module_config"]["hook"] = json!({"codex_compact":{"trigger_tokens":1}});
    value["module_config"]
        .as_object_mut()
        .unwrap()
        .remove("session_storage");
    let upgraded = matches!(profile, StorageProfile::Previous)
        .then(|| serde_json::from_value::<AppConfig>(value.clone()).unwrap());
    match profile {
        StorageProfile::Ordinary => {
            #[cfg(unix)]
            {
                value["module_config"]["session_storage"] =
                    json!({(backend):{"new_conversations":false}});
            }
        }
        StorageProfile::Previous => {
            value["components"]["test-session-storage"]["command"] =
                json!(std::env::var("PROTEUS_TEST_LEGACY_SESSION_STORAGE_MODULE").unwrap());
        }
        StorageProfile::Conversation => {}
    }
    let config: AppConfig = serde_json::from_value(value).unwrap();
    let thread = new_thread_id();
    let config_path = workspace.path().join("config.toml");
    let runtime = AgentRuntime::builder(config.clone(), workspace.path().into())
        .with_config_path(Some(&config_path))
        .with_session_ids(new_session_id(), thread)
        .build_async()
        .await
        .unwrap();
    assert_eq!(
        runtime
            .run_input(input(""), CancellationToken::new())
            .await
            .unwrap()
            .text,
        "Images received: 1"
    );
    let original = runtime.history().await.unwrap()[0].clone();
    let image = original
        .parts
        .iter()
        .find_map(|part| match &part.payload {
            ContentPart::Image { image } => Some(image.clone()),
            _ => None,
        })
        .unwrap();
    // Incoming image is excluded from pre-turn compaction and still reaches the
    // first ordinary model call, while the historical image is summarized.
    assert_eq!(
        runtime
            .run_input(input("New board"), CancellationToken::new())
            .await
            .unwrap()
            .text,
        "Images received: 1"
    );
    assert_eq!(
        runtime.run("Text follow-up".into()).await.unwrap().text,
        "Images received: 0"
    );
    let working = runtime.history().await.unwrap();
    assert!(
        working
            .iter()
            .flat_map(|message| &message.parts)
            .all(|part| !matches!(part.payload, ContentPart::Image { .. }))
    );
    assert_eq!(runtime.image_bytes(&image.id).unwrap().0, PNG);
    let session_dir = runtime.session_dir().unwrap().to_path_buf();
    drop(runtime);
    if upgraded.is_some() {
        let previous = configured_session_storage(&config, workspace.path()).unwrap();
        assert!(!previous.supports_attachment_retention());
        let old = SessionStore::open(previous, session_dir.clone()).unwrap();
        assert_eq!(
            old.attachment_retention().await,
            AttachmentRetention::RetainAll {
                reason: RetentionHold::Unsupported
            }
        );
        assert_eq!(old.load_messages().unwrap(), working);
    }
    // Inspect sessions created by a previous worker with the new one. The
    // original worker must still be able to resume the very same chat below.
    let storage =
        configured_session_storage(upgraded.as_ref().unwrap_or(&config), workspace.path()).unwrap();
    let cold = SessionStore::open(storage.clone(), session_dir.clone()).unwrap();
    let retention = cold.attachment_retention().await;
    let journal = cold.journal_snapshot().unwrap();
    if !matches!(profile, StorageProfile::Ordinary) {
        assert!(storage.supports_attachment_retention());
    }
    if storage.supports_attachment_retention() {
        let AttachmentRetention::Inspected {
            session,
            revision,
            owner,
            images,
        } = &retention
        else {
            panic!("{retention:?}")
        };
        assert_eq!(session, &journal.session);
        assert_eq!(*revision, journal.revision);
        assert_eq!(
            *owner,
            if matches!(profile, StorageProfile::Conversation) {
                AttachmentOwner::Conversation
            } else {
                AttachmentOwner::Session
            }
        );
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].image.sha256, image.id);
        assert_eq!(images[0].image.bytes, PNG.len() as u64);
        assert_eq!(
            images[0].roots,
            [
                AttachmentRoot::HistoryRecord,
                AttachmentRoot::ModelRequest,
                AttachmentRoot::HookTrace,
                AttachmentRoot::UploadReceipt
            ]
        );
    } else {
        assert_eq!(
            retention,
            AttachmentRetention::RetainAll {
                reason: RetentionHold::Unsupported
            }
        );
    }
    assert_eq!(cold.load_messages().unwrap(), working);
    let records = cold.load_records().unwrap();
    assert!(records.iter().any(|record| matches!(&record.entry,
        JournalEntry::HistoryMutated(mutation) if mutation.messages.iter().any(|message| message == &original))));
    assert_eq!(std::fs::read(&image.path).unwrap(), PNG);
    let requests = assert_recorded_vision_exchanges(&cold, &capture, 5);
    let image_counts = requests
        .iter()
        .map(|request| {
            request
                .messages
                .iter()
                .flat_map(|message| &message.parts)
                .filter(|part| matches!(part.payload, ContentPart::Image { .. }))
                .count()
        })
        .collect::<Vec<_>>();
    assert_eq!(image_counts, [1, 1, 1, 1, 0]);
    drop(cold);
    drop(storage);

    let resumed = AgentRuntime::builder(config.clone(), workspace.path().into())
        .resume_from_session_dir(&session_dir, thread)
        .unwrap()
        .build_async()
        .await
        .unwrap();
    assert_eq!(resumed.history().await.unwrap(), working);
    let (bytes, mime) = resumed.image_bytes(&image.id).unwrap();
    assert_eq!(bytes, PNG);
    assert_eq!(mime, "image/png");
    drop(resumed);

    let storage = configured_session_storage(&config, workspace.path()).unwrap();
    let after = SessionStore::open(storage, session_dir)
        .unwrap()
        .journal_snapshot()
        .unwrap();
    assert_eq!(after.session, journal.session);
    assert_eq!(after.revision, journal.revision);
    assert_eq!(after.content_sha256, journal.content_sha256);
}

fn assert_recorded_vision_exchanges(
    store: &SessionStore,
    capture: &Path,
    expected: usize,
) -> Vec<CanonicalModelRequest> {
    let requests: Vec<CanonicalModelRequest> = std::fs::read_to_string(capture)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let records = store.load_records().unwrap();
    let sent: Vec<_> = records
        .iter()
        .enumerate()
        .filter_map(|(index, record)| match &record.entry {
            JournalEntry::ModelRequestRecorded(request) => Some((index, record, request)),
            _ => None,
        })
        .collect();
    let received: Vec<_> = records
        .iter()
        .enumerate()
        .filter_map(|(index, record)| match &record.entry {
            JournalEntry::ModelResponseRecorded(response) => Some((index, record, response)),
            _ => None,
        })
        .collect();
    assert_eq!(requests.len(), expected);
    assert_eq!(sent.len(), expected);
    assert_eq!(received.len(), expected);
    for ((sent, received), captured) in sent.iter().zip(&received).zip(&requests) {
        let (sent_index, sent_record, request) = sent;
        let (received_index, received_record, response) = received;
        assert!(sent_index < received_index);
        assert_eq!(request.exchange_id, response.exchange_id);
        assert!(sent_record.turn_id.is_some());
        assert_eq!(sent_record.turn_id, received_record.turn_id);
        assert!(matches!(
            response.outcome,
            ModelResponseOutcome::Response { .. }
        ));
        assert_eq!(&request.request.messages, &captured.messages);
    }
    requests
}

#[path = "../support/model.rs"]
mod session_storage_fixture;
