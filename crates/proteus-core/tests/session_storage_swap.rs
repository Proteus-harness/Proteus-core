//! One runtime scenario over two independently selected process-storage exports.
#[path = "support/model.rs"]
mod test_model;

use proteus_contracts::domain::{new_session_id, new_thread_id};
use proteus_core::core::{
    AgentControlSurface, AgentRuntime, AppConfig, JournalEntry, ModelResponseOutcome, SessionStore,
    TurnSettlementStatus, configured_session_storage,
};
use serde_json::json;

fn config(backend: &str) -> AppConfig {
    let mut config = test_model::config();
    config.modules.session_storage = Some(backend.into());
    config.module_config.remove("session_storage");
    let storage = config.components.get_mut("test-session-storage").unwrap();
    let mut value = serde_json::to_value(&*storage).unwrap();
    value["exports"]["session_storage"] = json!({"jsonl": {}, "sqlite": {}});
    *storage = serde_json::from_value(value).unwrap();
    config.modules.workflow = Some("coding.single_loop".into());
    config.modules.context = Some("simple".into());
    config.modules.policy = Some("allow_all".into());
    config.agent_control.surface = AgentControlSurface::None;
    config.tools.enabled.clear();
    config.components.insert(
        "reference-workflow".into(),
        serde_json::from_value(json!({
            "command": test_model::reference_module(),
            "exports": {
                "workflow": {"coding.single_loop": {}},
                "context": {"simple": {}},
                "policy": {"allow_all": {}}
            }
        }))
        .unwrap(),
    );
    config
}

async fn durable_resume_and_verify(backend: &str) {
    const FIRST: &str = "Remember this first conversation turn";
    const SECOND: &str = "Continue the same conversation after cold resume";
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let config_path = root.path().join("config.toml");
    let config = config(backend);
    let session_id = new_session_id();
    let thread_id = new_thread_id();

    let runtime = AgentRuntime::builder(config.clone(), workspace.clone())
        .with_config_path(Some(&config_path))
        .with_session_ids(session_id, thread_id)
        .build_async()
        .await
        .unwrap();
    let first_output = runtime.run(FIRST.into()).await.unwrap();
    assert!(first_output.text.contains(FIRST));
    let first_history = runtime.history().await.unwrap();
    assert_eq!(first_history.len(), 2);
    let session = runtime.session_dir().unwrap().to_owned();
    drop(runtime);

    // Build a new service, rather than reading from the previous runtime's cache.
    let storage = configured_session_storage(&config, &workspace).unwrap();
    let cold = SessionStore::open(storage, session.clone()).unwrap();
    assert_eq!(cold.session_id(), session_id);
    assert_eq!(cold.load_messages().unwrap(), first_history);
    let first_snapshot = cold.journal_snapshot().unwrap();
    drop(cold);

    let resumed = AgentRuntime::builder(config.clone(), workspace.clone())
        .with_config_path(Some(&config_path))
        .resume_from_session_dir(session.clone(), thread_id)
        .unwrap()
        .build_async()
        .await
        .unwrap();
    assert_eq!(resumed.session_id(), session_id);
    assert_eq!(resumed.history().await.unwrap(), first_history);
    let second_output = resumed.run(SECOND.into()).await.unwrap();
    assert!(second_output.text.contains(SECOND));
    let history = resumed.history().await.unwrap();
    assert_eq!(history.len(), 4);
    assert_eq!(&history[..first_history.len()], first_history.as_slice());
    drop(resumed);

    let storage = configured_session_storage(&config, &workspace).unwrap();
    let cold = SessionStore::open(storage, session.clone()).unwrap();
    let (projection, before) = cold.load_projection_with_snapshot().unwrap();
    assert_eq!(projection.history, history);
    assert!(before.revision.session_seq > first_snapshot.revision.session_seq);
    assert!(before.revision.history_revision > first_snapshot.revision.history_revision);
    assert!(projection.interrupted_turns.is_empty());
    let mut lifecycle = projection.records.iter().filter(|record| {
        matches!(
            record.entry,
            JournalEntry::TurnOpened(_)
                | JournalEntry::ModelRequestRecorded(_)
                | JournalEntry::ModelResponseRecorded(_)
                | JournalEntry::TurnSettled(_)
        )
    });
    let mut previous_turn = None;
    let mut previous_exchange = None;
    for (input, output) in [(FIRST, &first_output), (SECOND, &second_output)] {
        let opened = lifecycle.next().expect("one durable opening per turn");
        let request_record = lifecycle
            .next()
            .expect("one durable model request per turn");
        let response_record = lifecycle
            .next()
            .expect("one durable model response per turn");
        let settled = lifecycle.next().expect("one durable settlement per turn");
        assert!(
            matches!(opened.entry, JournalEntry::TurnOpened(_)),
            "{backend}"
        );
        let turn_id = opened.turn_id.expect("opening has a turn ID");
        assert_ne!(Some(turn_id), previous_turn);
        previous_turn = Some(turn_id);
        for record in [opened, request_record, response_record, settled] {
            assert_eq!(record.session_id, session_id);
            assert_eq!(record.thread_id, Some(thread_id));
            assert_eq!(record.turn_id, Some(turn_id));
        }
        let JournalEntry::ModelRequestRecorded(request) = &request_record.entry else {
            panic!("{backend}: expected durable model request");
        };
        let JournalEntry::ModelResponseRecorded(response) = &response_record.entry else {
            panic!("{backend}: expected durable model response");
        };
        assert_eq!(request.exchange_id, response.exchange_id);
        assert_ne!(Some(request.exchange_id), previous_exchange);
        previous_exchange = Some(request.exchange_id);
        let ModelResponseOutcome::Response { response } = &response.outcome else {
            panic!("{backend}: expected successful model response");
        };
        assert_eq!(
            response.messages.last().unwrap().display_text(),
            output.text
        );
        let JournalEntry::TurnSettled(settlement) = &settled.entry else {
            panic!("{backend}: expected durable settlement");
        };
        assert_eq!(settlement.status, TurnSettlementStatus::Success);
        assert!(settlement.error.is_none());
        assert_eq!(settlement.output.as_ref().unwrap().text, output.text);
        let messages = &request.request.messages;
        assert_eq!(messages.last().unwrap().display_text(), input);
        if input == SECOND {
            let prefix = &messages[..messages.len() - 1];
            for text in [FIRST, first_output.text.as_str()] {
                assert!(
                    prefix.iter().any(|message| message.display_text() == text),
                    "{backend}: resumed model request lost conversation message {text:?}"
                );
            }
        }
    }
    assert!(
        lifecycle.next().is_none(),
        "{backend}: unexpected model or turn record"
    );
    let after = cold.journal_snapshot().unwrap();
    assert_eq!(before.session, after.session);
    assert_eq!(before.revision, after.revision);
    assert_eq!(before.content_sha256, after.content_sha256);
    assert_eq!(cold.load_messages().unwrap(), history);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn jsonl_persists_cold_resumes_and_reads_without_mutation() {
    durable_resume_and_verify("jsonl").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_persists_cold_resumes_and_reads_without_mutation() {
    durable_resume_and_verify("sqlite").await;
}
