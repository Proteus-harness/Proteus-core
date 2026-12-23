use super::events::AppEventPublisher;
use std::{collections::HashMap, path::PathBuf, sync::Arc, time::Duration};

use tokio::sync::{Mutex, mpsc, oneshot};

use super::approvals::PendingApprovalResponders;
use super::*;
use crate::{
    app_server::approval_preview::approval_preview_for,
    contracts::{
        ApprovalRequest, ApprovalResponse, UserInputQuestion, UserInputQuestionOption,
        UserInputRequest, UserInputResponse,
    },
    core::{PendingApproval, PendingUserInput, SessionStore},
    domain::{Event, ToolCall, ToolResult, new_call_id, new_session_id},
    model_standard::{CanonicalMessage, ContentPart, MessageRole},
};

fn test_catalog() -> ModuleCatalog {
    crate::test_support::module_catalog()
}

fn test_approval_request(approval_id: &str) -> AppApprovalRequest {
    AppApprovalRequest::new(
        approval_id.to_owned(),
        ToolCall::new(new_call_id(), "write_file", serde_json::json!({})),
        PathBuf::from("."),
        "test approval".to_owned(),
        None,
    )
}

/// Регистрирует pending approval так же, как это делает forwarder:
/// запись в map + watcher, владеющий responder-ом.
async fn register_test_approval(
    pending_approvals: &PendingApprovalResponders,
    events: &AppEventPublisher,
    approval_id: &str,
    responder: oneshot::Sender<ApprovalResponse>,
) {
    approvals::register_pending_approval(
        pending_approvals,
        events,
        test_approval_request(approval_id),
        responder,
        Duration::ZERO,
    )
    .await;
}

fn test_user_input_request(request_id: &str) -> UserInputRequest {
    UserInputRequest::new(request_id.to_owned(), PathBuf::from("."), Vec::new())
}

/// Регистрирует pending user input так же, как это делает forwarder:
/// запись в map + watcher, владеющий responder-ом.
async fn register_test_user_input(
    pending_user_inputs: &user_inputs::PendingUserInputResponders,
    events: &AppEventPublisher,
    request_id: &str,
    responder: oneshot::Sender<UserInputResponse>,
) {
    user_inputs::register_pending_user_input(
        pending_user_inputs,
        events,
        test_user_input_request(request_id),
        responder,
        std::time::Duration::ZERO,
    )
    .await;
}

#[test]
fn apply_patch_approval_preview_extracts_affected_files() {
    let mut call = ToolCall::new(
        new_call_id(),
        "apply_patch",
        serde_json::json!({
            "patch": "*** Begin Patch\n*** Update File: src/main.rs\n@@\n-old\n+new\n*** Add File: notes.txt\n+hello\n*** End Patch\n"
        }),
    );

    let preview =
        approval_preview_for(&call, Path::new("/workspace")).expect("apply_patch preview");

    assert_eq!(preview.kind, "patch");
    assert_eq!(preview.affected_files, vec!["notes.txt", "src/main.rs"]);
    assert_eq!(preview.metadata["cwd"], "/workspace");
    assert!(preview.summary.contains("2 files"));
    assert!(
        preview
            .body
            .unwrap()
            .contains("*** Update File: src/main.rs")
    );

    for workdir in ["subdir", "/workspace/subdir"] {
        call.args["workdir"] = serde_json::json!(workdir);
        let preview = approval_preview_for(&call, Path::new("/workspace"))
            .expect("patch preview in invocation workdir");
        assert_eq!(preview.metadata["cwd"], "/workspace/subdir");
        assert_eq!(preview.metadata["format"], "proteus_internal_patch");
        assert_eq!(
            preview.affected_files,
            vec!["subdir/notes.txt", "subdir/src/main.rs"]
        );
    }

    call.args["patch"] = serde_json::json!(
        "*** Begin Patch\n*** Update File: proof.txt\n@@\n-old\n+new\n*** End Patch\n"
    );
    let preview = approval_preview_for(&call, Path::new("/workspace")).unwrap();
    assert_eq!(preview.summary, "Patch subdir/proof.txt");
    assert_eq!(preview.affected_files, vec!["subdir/proof.txt"]);

    call.args["workdir"] = serde_json::json!(42);
    assert!(
        approval_preview_for(&call, Path::new("/workspace")).is_none(),
        "invalid workdir must not produce a misleading workspace-root preview"
    );
}

#[test]
fn apply_patch_approval_preview_accepts_freeform_input() {
    let call = ToolCall::new(
        new_call_id(),
        "apply_patch",
        serde_json::json!({
            "input": "*** Begin Patch\n*** Add File: codex.txt\n+hello\n*** End Patch\n"
        }),
    );

    let preview =
        approval_preview_for(&call, Path::new("/workspace")).expect("apply_patch preview");

    assert_eq!(preview.kind, "patch");
    assert_eq!(preview.affected_files, vec!["codex.txt"]);
    assert!(preview.body.unwrap().contains("*** Add File: codex.txt"));
}

#[test]
fn write_file_approval_preview_shows_overwrite_diff() {
    let cwd = tempfile::tempdir().expect("cwd");
    std::fs::write(cwd.path().join("sample.txt"), "one\ntwo\n").expect("sample file");
    let call = ToolCall::new(
        new_call_id(),
        "write_file",
        serde_json::json!({
            "path": "sample.txt",
            "content": "one\nthree\n"
        }),
    );

    let preview = approval_preview_for(&call, cwd.path()).expect("write_file preview");

    assert_eq!(preview.kind, "write_file");
    assert_eq!(preview.affected_files, vec!["sample.txt"]);
    assert!(preview.summary.contains("Overwrite sample.txt"));
    let body = preview.body.unwrap();
    assert!(body.contains("-two"));
    assert!(body.contains("+three"));
}

#[test]
fn write_file_approval_preview_shows_create_body() {
    let cwd = tempfile::tempdir().expect("cwd");
    let call = ToolCall::new(
        new_call_id(),
        "write_file",
        serde_json::json!({
            "path": "new.txt",
            "content": "hello\n"
        }),
    );

    let preview = approval_preview_for(&call, cwd.path()).expect("write_file preview");

    assert_eq!(preview.kind, "write_file");
    assert_eq!(preview.affected_files, vec!["new.txt"]);
    assert!(preview.summary.contains("Create new.txt"));
    assert_eq!(preview.language.as_deref(), Some("text"));
    assert_eq!(preview.body.as_deref(), Some("hello\n"));
    assert_eq!(preview.metadata["operation"], "create");
}

#[test]
fn write_file_approval_preview_does_not_read_outside_workspace() {
    let cwd = tempfile::tempdir().expect("cwd");
    let outside = tempfile::NamedTempFile::new().expect("outside file");
    std::fs::write(outside.path(), "secret outside content\n").expect("outside content");
    let outside_path = outside.path().display().to_string();
    let call = ToolCall::new(
        new_call_id(),
        "write_file",
        serde_json::json!({
            "path": outside_path,
            "content": "replacement\n"
        }),
    );

    let preview = approval_preview_for(&call, cwd.path()).expect("write_file preview");

    assert_eq!(preview.kind, "write_file");
    assert_eq!(preview.language.as_deref(), Some("text"));
    assert_eq!(preview.body.as_deref(), Some("replacement\n"));
    assert_eq!(preview.metadata["operation"], "write");
    assert_eq!(preview.metadata["workspace_scoped"], false);
}

#[test]
fn shell_approval_preview_uses_exact_command_metadata() {
    let call = ToolCall::new(
        new_call_id(),
        "shell",
        serde_json::json!({ "command": "cargo test" }),
    );

    let preview = approval_preview_for(&call, Path::new("/workspace")).expect("shell preview");

    assert_eq!(preview.kind, "command");
    assert_eq!(preview.language.as_deref(), Some("shell"));
    assert_eq!(preview.body.as_deref(), Some("cargo test"));
    assert_eq!(preview.metadata["cache_scope"], "exact_command");
}

#[tokio::test]
async fn approval_forwarder_keeps_request_when_no_client_can_receive_event() {
    let (approval_tx, approval_rx) = mpsc::channel(1);
    let (events, _) = super::events::test_event_channel(1);
    let pending_approvals = Arc::new(Mutex::new(HashMap::new()));
    approvals::spawn_approval_forwarder(
        approval_rx,
        events.clone(),
        pending_approvals.clone(),
        Duration::from_secs(60),
    );

    let (responder, mut response_rx) = oneshot::channel();
    approval_tx
        .send(PendingApproval {
            request: ApprovalRequest::new(
                ToolCall::new(new_call_id(), "write_file", serde_json::json!({})),
                PathBuf::from("."),
                "test approval",
                None,
            ),
            responder,
        })
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(30)).await;

    assert_eq!(pending_approvals.lock().await.len(), 1);
    assert!(response_rx.try_recv().is_err());
}

async fn timed_approval_drops_projection_on_settlement(approve: bool) {
    let (input, requests) = mpsc::channel(1);
    let (events, mut stream) = super::events::test_event_channel(8);
    let AppEventPublisher::Session(publisher) = &events else {
        panic!("expected a session publisher");
    };
    let owner = Arc::downgrade(publisher);
    let pending = PendingApprovalResponders::default();
    let queue = Arc::downgrade(&pending);
    approvals::spawn_approval_forwarder(
        requests,
        events.clone(),
        pending.clone(),
        Duration::from_secs(600),
    );

    let (responder, reply) = oneshot::channel();
    input
        .send(PendingApproval {
            request: ApprovalRequest::new(
                ToolCall::new(new_call_id(), "write_file", serde_json::json!({})),
                PathBuf::from("."),
                "test approval",
                None,
            ),
            responder,
        })
        .await
        .unwrap();
    let AppServerEvent::ApprovalRequested { request } =
        tokio::time::timeout(Duration::from_secs(1), stream.recv())
            .await
            .unwrap()
            .unwrap()
    else {
        panic!("expected an approval request");
    };
    let id = request.approval_id;
    if approve {
        approvals::resolve_pending_approval(&pending, &events, &id, ApprovalResponse::approve())
            .await
            .unwrap();
        assert!(reply.await.unwrap().approved);
    } else {
        drop(reply);
    }
    let settled = tokio::time::timeout(Duration::from_secs(1), stream.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        settled,
        AppServerEvent::ApprovalResolved {
            approval_id,
            approved,
        } if approval_id == id && approved == approve
    ));
    assert!(pending.lock().await.is_empty());

    // Close the normal forwarding source and relinquish the session. A timer
    // for a request already settled must not keep any projection or queue alive.
    drop(input);
    drop(stream);
    drop(events);
    drop(pending);
    tokio::time::timeout(Duration::from_secs(1), async {
        while owner.strong_count() != 0 || queue.strong_count() != 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("settled approval must not retain session state until its deadline");
}

#[tokio::test]
async fn timed_approval_releases_session_after_response() {
    timed_approval_drops_projection_on_settlement(true).await;
}

#[tokio::test]
async fn timed_approval_releases_session_when_requester_leaves() {
    timed_approval_drops_projection_on_settlement(false).await;
}

#[tokio::test]
async fn approval_forwarder_denies_when_client_does_not_answer_before_timeout() {
    let (approval_tx, approval_rx) = mpsc::channel(1);
    let (events, _) = super::events::test_event_channel(8);
    let mut event_rx = events.subscribe();
    let pending_approvals = Arc::new(Mutex::new(HashMap::new()));
    approvals::spawn_approval_forwarder(
        approval_rx,
        events.clone(),
        pending_approvals.clone(),
        Duration::from_millis(20),
    );

    let (responder, response_rx) = oneshot::channel();
    approval_tx
        .send(PendingApproval {
            request: ApprovalRequest::new(
                ToolCall::new(new_call_id(), "write_file", serde_json::json!({})),
                PathBuf::from("."),
                "test approval",
                None,
            ),
            responder,
        })
        .await
        .unwrap();

    let request_event = tokio::time::timeout(Duration::from_secs(1), event_rx.recv())
        .await
        .expect("approval request event should arrive")
        .expect("event stream should stay open");
    let approval_id = match request_event {
        AppServerEvent::ApprovalRequested { request } => request.approval_id,
        other => panic!("expected approval request, got {other:?}"),
    };

    let response = tokio::time::timeout(Duration::from_secs(1), response_rx)
        .await
        .expect("approval response should not hang")
        .expect("approval responder should send denial");

    assert!(!response.approved);
    assert!(
        response
            .note
            .as_deref()
            .is_some_and(|note| note.contains("timed out"))
    );
    assert!(pending_approvals.lock().await.is_empty());

    let resolved_event = tokio::time::timeout(Duration::from_secs(1), event_rx.recv())
        .await
        .expect("approval resolved event should arrive")
        .expect("event stream should stay open");
    assert!(matches!(
        resolved_event,
        AppServerEvent::ApprovalResolved {
            approval_id: id,
            approved: false,
        } if id == approval_id
    ));
}

#[tokio::test]
async fn approval_forwarder_waits_without_timeout_when_timeout_is_zero() {
    let (approval_tx, approval_rx) = mpsc::channel(1);
    let (events, _) = super::events::test_event_channel(8);
    let mut event_rx = events.subscribe();
    let pending_approvals = Arc::new(Mutex::new(HashMap::new()));
    approvals::spawn_approval_forwarder(
        approval_rx,
        events.clone(),
        pending_approvals.clone(),
        Duration::ZERO,
    );

    let (responder, mut response_rx) = oneshot::channel();
    approval_tx
        .send(PendingApproval {
            request: ApprovalRequest::new(
                ToolCall::new(new_call_id(), "write_file", serde_json::json!({})),
                PathBuf::from("."),
                "test approval",
                None,
            ),
            responder,
        })
        .await
        .unwrap();

    let request_event = tokio::time::timeout(Duration::from_secs(1), event_rx.recv())
        .await
        .expect("approval request event should arrive")
        .expect("event stream should stay open");
    let approval_id = match request_event {
        AppServerEvent::ApprovalRequested { request } => request.approval_id,
        other => panic!("expected approval request, got {other:?}"),
    };

    tokio::time::sleep(Duration::from_millis(30)).await;

    assert!(pending_approvals.lock().await.contains_key(&approval_id));
    assert!(response_rx.try_recv().is_err());
}

#[tokio::test]
async fn user_input_forwarder_waits_without_timeout_when_timeout_is_zero() {
    let (user_input_tx, user_input_rx) = mpsc::channel(1);
    let (events, _) = super::events::test_event_channel(8);
    let mut event_rx = events.subscribe();
    let pending_user_inputs = Arc::new(Mutex::new(HashMap::new()));
    user_inputs::spawn_user_input_forwarder(
        user_input_rx,
        events.clone(),
        pending_user_inputs.clone(),
        Duration::ZERO,
    );

    let request_id = "question-1".to_owned();
    let (responder, mut response_rx) = oneshot::channel();
    user_input_tx
        .send(PendingUserInput {
            request: UserInputRequest::new(
                request_id.clone(),
                PathBuf::from("."),
                vec![UserInputQuestion::new(
                    "scope",
                    "Scope",
                    "Which scope?",
                    vec![UserInputQuestionOption::new("Small", "Small scope")],
                )],
            ),
            responder,
        })
        .await
        .unwrap();

    let request_event = tokio::time::timeout(Duration::from_secs(1), event_rx.recv())
        .await
        .expect("user input request event should arrive")
        .expect("event stream should stay open");
    let request_id = match request_event {
        AppServerEvent::UserInputRequested { request } => {
            assert_ne!(
                request.request_id, request_id,
                "app-server owns queue identity"
            );
            request.request_id
        }
        other => panic!("expected user input request, got {other:?}"),
    };

    tokio::time::sleep(Duration::from_millis(30)).await;

    assert!(pending_user_inputs.lock().await.contains_key(&request_id));
    assert!(response_rx.try_recv().is_err());
}

#[tokio::test]
async fn shutdown_denies_pending_approvals() {
    let (events, _) = super::events::test_event_channel(8);
    let pending_approvals: PendingApprovalResponders = Arc::new(Mutex::new(HashMap::new()));
    let (responder, response_rx) = oneshot::channel();
    let approval_id = "approval-1".to_owned();
    register_test_approval(&pending_approvals, &events, &approval_id, responder).await;
    // Подписка после регистрации: первым событием интересует resolved.
    let mut event_rx = events.subscribe();

    approvals::deny_pending_approvals(
        pending_approvals.clone(),
        &events,
        "app-server shutting down".to_owned(),
    )
    .await;

    let response = response_rx
        .await
        .expect("shutdown should send approval response");
    assert!(!response.approved);
    assert_eq!(response.note.as_deref(), Some("app-server shutting down"));
    assert!(pending_approvals.lock().await.is_empty());

    let resolved_event = tokio::time::timeout(Duration::from_secs(1), event_rx.recv())
        .await
        .expect("approval resolved event should arrive")
        .expect("event stream should stay open");
    assert!(matches!(
        resolved_event,
        AppServerEvent::ApprovalResolved {
            approval_id: id,
            approved: false,
        } if id == approval_id
    ));
}

#[tokio::test]
async fn shutdown_resolves_pending_user_inputs() {
    let (events, _) = super::events::test_event_channel(8);
    let pending_user_inputs: user_inputs::PendingUserInputResponders =
        Arc::new(Mutex::new(HashMap::new()));
    let (responder, response_rx) = oneshot::channel();
    let request_id = "input-1".to_owned();
    register_test_user_input(&pending_user_inputs, &events, &request_id, responder).await;
    // Подписка после регистрации: первым событием интересует resolved.
    let mut event_rx = events.subscribe();

    user_inputs::resolve_pending_user_inputs_empty(pending_user_inputs.clone(), &events).await;

    let response = response_rx
        .await
        .expect("shutdown should send user input response");
    assert!(response.answers.is_empty());
    assert!(pending_user_inputs.lock().await.is_empty());

    let resolved_event = tokio::time::timeout(Duration::from_secs(1), event_rx.recv())
        .await
        .expect("user input resolved event should arrive")
        .expect("event stream should stay open");
    assert!(matches!(
        resolved_event,
        AppServerEvent::UserInputResolved { request_id: id } if id == request_id
    ));
}

/// Ключевое поведение очереди: если запросивший (orchestrator при отмене
/// turn-а, субагент при timeout) дропает свой approval future, watcher
/// убирает осиротевшую запись и сообщает клиентам resolved=false —
/// без blanket-deny остальных pending approvals.
#[tokio::test]
async fn dropped_requester_removes_pending_approval_and_resolves_it() {
    let (events, _) = super::events::test_event_channel(8);
    let pending_approvals: PendingApprovalResponders = Arc::new(Mutex::new(HashMap::new()));

    let (cancelled_responder, cancelled_rx) = oneshot::channel();
    let (survivor_responder, mut survivor_rx) = oneshot::channel();
    register_test_approval(
        &pending_approvals,
        &events,
        "approval-cancelled",
        cancelled_responder,
    )
    .await;
    register_test_approval(
        &pending_approvals,
        &events,
        "approval-survivor",
        survivor_responder,
    )
    .await;
    let mut event_rx = events.subscribe();

    // Отмена turn-а: orchestrator дропает свой future -> receiver закрыт.
    drop(cancelled_rx);

    let resolved_event = tokio::time::timeout(Duration::from_secs(1), event_rx.recv())
        .await
        .expect("approval resolved event should arrive")
        .expect("event stream should stay open");
    assert!(matches!(
        resolved_event,
        AppServerEvent::ApprovalResolved {
            approval_id: id,
            approved: false,
        } if id == "approval-cancelled"
    ));

    // Второй pending approval не задет.
    let pending = pending_approvals.lock().await;
    assert!(!pending.contains_key("approval-cancelled"));
    assert!(pending.contains_key("approval-survivor"));
    drop(pending);
    assert!(survivor_rx.try_recv().is_err());
}

/// Ответ клиента удаляет свой запрос и публикует новую pending revision до ack.
#[tokio::test]
async fn resolve_pending_approval_forwards_response_and_emits_event() {
    let (events, _) = super::events::test_event_channel(8);
    let pending_approvals: PendingApprovalResponders = Arc::new(Mutex::new(HashMap::new()));
    let (responder, response_rx) = oneshot::channel();
    let approval_id = "approval-resolve".to_owned();
    register_test_approval(&pending_approvals, &events, &approval_id, responder).await;
    let mut event_rx = events.subscribe();

    approvals::resolve_pending_approval(
        &pending_approvals,
        &events,
        &approval_id,
        ApprovalResponse::approve(),
    )
    .await
    .expect("resolve should succeed");

    let response = tokio::time::timeout(Duration::from_secs(1), response_rx)
        .await
        .expect("approval response should not hang")
        .expect("approval responder should receive answer");
    assert!(response.approved);
    assert!(pending_approvals.lock().await.is_empty());

    let resolved_event = tokio::time::timeout(Duration::from_secs(1), event_rx.recv())
        .await
        .expect("approval resolved event should arrive")
        .expect("event stream should stay open");
    assert!(matches!(
        resolved_event,
        AppServerEvent::ApprovalResolved {
            approval_id: id,
            approved: true,
        } if id == approval_id
    ));

    let unknown = approvals::resolve_pending_approval(
        &pending_approvals,
        &events,
        &approval_id,
        ApprovalResponse::approve(),
    )
    .await;
    assert!(unknown.is_err(), "second resolve must report unknown id");
}

/// Ключевое поведение очереди user inputs (зеркало approvals): если
/// запросивший (tool при отмене turn-а) дропает свой future, watcher убирает
/// осиротевшую запись и сообщает клиентам resolved — без blanket-resolve
/// остальных pending user inputs.
#[tokio::test]
async fn dropped_requester_removes_pending_user_input_and_resolves_it() {
    let (events, _) = super::events::test_event_channel(8);
    let pending_user_inputs: user_inputs::PendingUserInputResponders =
        Arc::new(Mutex::new(HashMap::new()));

    let (cancelled_responder, cancelled_rx) = oneshot::channel();
    let (survivor_responder, mut survivor_rx) = oneshot::channel();
    register_test_user_input(
        &pending_user_inputs,
        &events,
        "input-cancelled",
        cancelled_responder,
    )
    .await;
    register_test_user_input(
        &pending_user_inputs,
        &events,
        "input-survivor",
        survivor_responder,
    )
    .await;
    let mut event_rx = events.subscribe();

    // Отмена turn-а: orchestrator дропает tool future -> receiver закрыт.
    drop(cancelled_rx);

    let resolved_event = tokio::time::timeout(Duration::from_secs(1), event_rx.recv())
        .await
        .expect("user input resolved event should arrive")
        .expect("event stream should stay open");
    assert!(matches!(
        resolved_event,
        AppServerEvent::UserInputResolved { request_id: id } if id == "input-cancelled"
    ));

    // Второй pending user input не задет.
    let pending = pending_user_inputs.lock().await;
    assert!(!pending.contains_key("input-cancelled"));
    assert!(pending.contains_key("input-survivor"));
    drop(pending);
    assert!(survivor_rx.try_recv().is_err());
}

/// Ответ клиента удаляет свой запрос и публикует новую pending revision до ack.
#[tokio::test]
async fn resolve_pending_user_input_forwards_response_and_emits_event() {
    let (events, _) = super::events::test_event_channel(8);
    let pending_user_inputs: user_inputs::PendingUserInputResponders =
        Arc::new(Mutex::new(HashMap::new()));
    let (responder, response_rx) = oneshot::channel();
    let request_id = "input-resolve".to_owned();
    register_test_user_input(&pending_user_inputs, &events, &request_id, responder).await;
    let mut event_rx = events.subscribe();

    user_inputs::resolve_pending_user_input(
        &pending_user_inputs,
        &events,
        &request_id,
        UserInputResponse::empty(),
    )
    .await
    .expect("resolve should succeed");

    let response = tokio::time::timeout(Duration::from_secs(1), response_rx)
        .await
        .expect("user input response should not hang")
        .expect("user input responder should receive answer");
    assert!(response.answers.is_empty());
    assert!(pending_user_inputs.lock().await.is_empty());

    let resolved_event = tokio::time::timeout(Duration::from_secs(1), event_rx.recv())
        .await
        .expect("user input resolved event should arrive")
        .expect("event stream should stay open");
    assert!(matches!(
        resolved_event,
        AppServerEvent::UserInputResolved { request_id: id } if id == request_id
    ));

    let unknown = user_inputs::resolve_pending_user_input(
        &pending_user_inputs,
        &events,
        &request_id,
        UserInputResponse::empty(),
    )
    .await;
    assert!(unknown.is_err(), "second resolve must report unknown id");
}

#[tokio::test]
async fn zero_timeout_pending_user_input_resolves_on_shutdown() {
    let (user_input_tx, user_input_rx) = mpsc::channel(1);
    let (events, _) = super::events::test_event_channel(8);
    let mut event_rx = events.subscribe();
    let pending_user_inputs = Arc::new(Mutex::new(HashMap::new()));
    user_inputs::spawn_user_input_forwarder(
        user_input_rx,
        events.clone(),
        pending_user_inputs.clone(),
        Duration::ZERO,
    );

    let request_id = "question-shutdown".to_owned();
    let (responder, response_rx) = oneshot::channel();
    user_input_tx
        .send(PendingUserInput {
            request: UserInputRequest::new(
                request_id.clone(),
                PathBuf::from("."),
                vec![UserInputQuestion::new(
                    "scope",
                    "Scope",
                    "Which scope?",
                    vec![UserInputQuestionOption::new("Small", "Small scope")],
                )],
            ),
            responder,
        })
        .await
        .unwrap();

    let request_event = tokio::time::timeout(Duration::from_secs(1), event_rx.recv())
        .await
        .expect("user input request event should arrive")
        .expect("event stream should stay open");
    assert!(matches!(
        request_event,
        AppServerEvent::UserInputRequested { request } if request.request_id != request_id
    ));

    user_inputs::resolve_pending_user_inputs_empty(pending_user_inputs.clone(), &events).await;

    let response = tokio::time::timeout(Duration::from_secs(1), response_rx)
        .await
        .expect("user input response should not hang")
        .expect("user input responder should send empty response");
    assert!(response.answers.is_empty());
    assert!(pending_user_inputs.lock().await.is_empty());
}

#[tokio::test]
async fn app_server_forwards_streaming_text_deltas_before_turn_output() {
    let cwd = tempfile::tempdir().expect("cwd");
    let mut config = crate::test_model::config();
    crate::test_support::select_test_modules(&mut config, "coding.plan_execute_review");
    config
        .module_config
        .entry("model".into())
        .or_default()
        .insert(
            "fake".into(),
            serde_json::json!({ "implementation": "fake", "stream_delay_ms": 1 }),
        );

    let handle = AgentAppServer::launch_with_module_catalog(
        config,
        cwd.path().to_path_buf(),
        None,
        test_catalog(),
    )
    .await
    .expect("app server");
    let mut event_rx = handle.subscribe();
    let send_handle = handle.clone();
    let turn = tokio::spawn(async move {
        send_handle
            .send_user_message("stream this".to_owned())
            .await
            .expect("turn output")
    });

    let mut saw_delta = false;
    loop {
        let event = tokio::time::timeout(Duration::from_secs(2), event_rx.recv())
            .await
            .expect("event should arrive")
            .expect("event stream should stay open");
        match event {
            AppServerEvent::Runtime { envelope } => {
                if matches!(envelope.event, Event::AssistantTextDelta { .. }) {
                    saw_delta = true;
                }
            }
            AppServerEvent::TurnOutput { .. } => break,
            AppServerEvent::Error { message } => {
                panic!("unexpected app-server error: {message}")
            }
            _ => {}
        }
    }

    let output = turn.await.expect("turn task");
    assert!(
        saw_delta,
        "expected at least one text delta before TurnOutput"
    );
    assert!(output.text.contains("Fake final answer"));
    handle.shutdown().await;
}

#[tokio::test]
async fn transcript_projects_runtime_history_for_resume_ui() {
    let cwd = tempfile::tempdir().expect("cwd");
    let mut config = crate::test_model::config();
    crate::test_support::select_test_modules(&mut config, "coding.plan_execute_review");

    let handle = AgentAppServer::launch_with_module_catalog(
        config,
        cwd.path().to_path_buf(),
        None,
        test_catalog(),
    )
    .await
    .expect("app server");

    handle
        .send_user_message("restore this chat".to_owned())
        .await
        .expect("turn output");

    let transcript = handle.transcript().await.expect("transcript");
    assert!(
        transcript
            .iter()
            .any(|message| message.role == "user" && message.text == "restore this chat")
    );
    assert!(transcript.iter().any(|message| {
        message.role == "assistant" && message.text.contains("Fake final answer")
    }));

    handle.shutdown().await;
}

#[test]
fn transcript_projects_tool_calls_as_restorable_tool_cards() {
    let call = ToolCall::new(
        "call-1",
        "read_file",
        serde_json::json!({"path": "src/lib.rs"}),
    );
    let result = ToolResult::ok("call-1".to_owned(), "line 1\nline 2");
    let transcript = transcript_messages(&[
        CanonicalMessage::new(MessageRole::Assistant, vec![ContentPart::ToolCall { call }]),
        CanonicalMessage::new(MessageRole::Tool, vec![ContentPart::ToolResult { result }]),
    ]);

    assert_eq!(transcript.len(), 1);
    let tool = transcript[0].tool.as_ref().expect("tool transcript");
    assert_eq!(tool.call_id, "call-1");
    assert_eq!(tool.name, "read_file");
    assert_eq!(tool.args, serde_json::json!({"path": "src/lib.rs"}));
    assert_eq!(tool.status, "done");
    assert_eq!(tool.result.as_deref(), Some("line 1\nline 2"));
}

#[tokio::test]
async fn reload_tools_rebuilds_registry_from_config_path_and_emits_event() {
    let cwd = tempfile::tempdir().expect("cwd");
    let config_dir = tempfile::tempdir().expect("config dir");
    let config_path = config_dir.path().join("config.toml");
    // ReloadTools changes the selected tool surface of the current profile;
    // component declarations are fixed until a full profile publication.
    let probe_component = format!(
        "\n[components.reload-probe]\ncommand = \"python3\"\nargs = [\"-B\", {}]\n[components.reload-probe.exports.tool.reload_probe]\n",
        serde_json::to_string(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/process_probe_tool.py")
        )
        .unwrap()
    );
    std::fs::write(
        &config_path,
        r#"
active_provider = "fake"

[providers.fake]

[tools]
enabled = []
"#
        .to_owned()
            + &crate::test_model::toml_component()
            + &probe_component,
    )
    .expect("initial config");
    let config = AppConfig::load(Some(&config_path))
        .await
        .expect("load initial config");
    let handle = AgentAppServer::launch(config, cwd.path().to_path_buf(), Some(&config_path))
        .await
        .expect("app server");
    let initial_summary = handle.config_summary().await;
    assert_eq!(
        initial_summary["config_files"],
        serde_json::json!([config_path])
    );
    assert_eq!(initial_summary["module_epoch"].as_u64(), Some(0));
    assert!(
        initial_summary["registered_tools"]
            .as_array()
            .expect("registered tools")
            .iter()
            .all(|tool| tool["name"].as_str() != Some("reload_probe")),
        "discovering a component must not enable its tool before reload"
    );
    let mut event_rx = handle.subscribe();

    std::fs::write(
        &config_path,
        r#"
active_provider = "fake"

[providers.fake]

[modules]
workflow = "missing_after_reload"

[tools]
enabled = ["reload_probe"]

"#
        .to_owned()
            + &crate::test_model::toml_component()
            + &probe_component,
    )
    .expect("updated config");

    let report = handle.reload_tools().await.expect("reload tools");
    assert_eq!(report.old_epoch, 0);
    assert_eq!(report.new_epoch, 1);
    assert!(report.tool_names.iter().any(|name| name == "reload_probe"));

    let reload_event = tokio::time::timeout(Duration::from_secs(1), event_rx.recv())
        .await
        .expect("reload event should arrive")
        .expect("event stream should stay open");
    assert!(matches!(
        reload_event,
        AppServerEvent::ModulesReloaded {
            old_epoch: 0,
            new_epoch: 1,
            ref tool_names,
        } if tool_names.iter().any(|name| name == "reload_probe")
    ));

    let summary = handle.config_summary().await;
    assert_eq!(summary["module_epoch"].as_u64(), Some(1));
    assert!(
        summary["modules"].as_array().expect("modules").is_empty(),
        "reload_tools must preserve structural absence instead of selecting a module"
    );
    assert!(
        summary["registered_tools"]
            .as_array()
            .expect("registered tools")
            .iter()
            .any(|tool| tool["name"].as_str() == Some("reload_probe"))
    );

    handle.shutdown().await;
}

#[tokio::test]
async fn app_server_remember_uses_a_process_tool_without_a_turn() {
    use crate::process_adapters::ProcessComponentConfig;

    let workspace = tempfile::tempdir().expect("workspace");
    let state = tempfile::tempdir().expect("state");
    let record_path = state.path().join("app-server-memory.jsonl");
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/process_phase8_memory.py");
    let component: ProcessComponentConfig = serde_json::from_value(serde_json::json!({
        "command": "python3",
        "args": ["-B", fixture],
        "handshake_timeout_ms": 3_000,
        "exports": {
            "tool": {"phase8-memory": {"timeout_ms": 3_000}},
        },
    }))
    .expect("memory component config");
    let mut config = crate::test_model::config();
    config.tools.enabled = vec!["remember_fact".to_owned()];
    crate::test_model::add_allow_all_policy(&mut config);
    config.module_config.insert(
        "tool".to_owned(),
        [(
            "phase8-memory".to_owned(),
            serde_json::json!({"record_path": record_path}),
        )]
        .into_iter()
        .collect(),
    );
    config
        .components
        .insert("phase8-memory-component".to_owned(), component);

    let handle = AgentAppServer::launch(config.clone(), workspace.path().to_path_buf(), None)
        .await
        .expect("app-server");
    let root_cancellation = CancellationToken::new();
    handle
        .register_test_run("root", root_cancellation.clone())
        .await;
    let content = "  preserve protocol authority\n";
    let result = handle
        .dispatch_command(StdioRequest::Remember {
            id: Some("memory".into()),
            kind: "preference".into(),
            content: content.into(),
        })
        .await
        .expect("protocol remember");
    assert_eq!(
        result,
        Some(serde_json::json!({"kind": "preference", "content": content}))
    );
    // A completed request ID can be reused. The slash form has its own
    // display response but must invoke the same detached tool exactly once.
    let display = handle
        .dispatch_command(StdioRequest::ExecuteCommand {
            id: Some("memory".into()),
            text: "/remember fact second value".into(),
        })
        .await
        .expect("slash remember");
    assert_eq!(
        display,
        Some(serde_json::json!({"kind": "display", "text": "stored (fact): second value"}))
    );
    assert_eq!(handle.history_summary().await.messages, 0);
    assert_eq!(handle.running_run_ids().await, vec!["root"]);
    assert!(!root_cancellation.is_cancelled());
    handle
        .cancel_run("root")
        .await
        .expect("root remains addressable");
    assert!(root_cancellation.is_cancelled());
    assert_eq!(
        handle.config_summary().await["registered_tools"]
            .as_array()
            .expect("registered tools")
            .len(),
        1
    );
    let record = std::fs::read_to_string(&record_path).expect("memory invocation record");
    let calls: Vec<serde_json::Value> = record
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0]["item"], result.unwrap());
    assert_eq!(
        calls[1]["item"],
        serde_json::json!({"kind": "fact", "content": "second value"})
    );
    assert!(
        calls
            .iter()
            .all(|call| call["attribution"]["agent"].is_null())
    );
    assert_ne!(
        calls[0]["attribution"]["execution_id"],
        calls[1]["attribution"]["execution_id"]
    );

    let invalid = handle
        .dispatch_command(StdioRequest::Remember {
            id: None,
            kind: "invalid".into(),
            content: "must not reach storage".into(),
        })
        .await
        .expect_err("invalid memory kind must fail");
    assert!(invalid.to_string().contains("kind"), "{invalid:#}");
    assert_eq!(std::fs::read_to_string(&record_path).unwrap(), record);

    handle.shutdown().await;

    config.permissions.mode = crate::domain::PermissionMode::Plan;
    let denied = AgentAppServer::launch(config, workspace.path().to_path_buf(), None)
        .await
        .expect("read-only app-server");
    for request in [
        StdioRequest::Remember {
            id: None,
            kind: "fact".into(),
            content: "must not bypass policy".into(),
        },
        StdioRequest::ExecuteCommand {
            id: None,
            text: "/remember fact must not bypass policy".into(),
        },
    ] {
        assert!(denied.dispatch_command(request).await.is_err());
    }
    assert_eq!(
        std::fs::read_to_string(record_path).unwrap(),
        record,
        "denied /remember must not reach the process implementation"
    );
    assert_eq!(denied.history_summary().await.messages, 0);
    denied.shutdown().await;
}

mod context_resume;
mod startup;

#[tokio::test]
async fn nonempty_resident_transcript_projects_off_the_async_worker() {
    let cwd = tempfile::tempdir().expect("cwd");
    let mut config = crate::test_model::config();
    crate::test_support::select_test_modules(&mut config, "coding.plan_execute_review");
    let handle = AgentAppServer::launch_with_module_catalog(
        config,
        cwd.path().to_path_buf(),
        None,
        test_catalog(),
    )
    .await
    .expect("app server");
    let async_thread = std::thread::current().id();
    let empty_thread = handle
        .project_transcript(
            |parts| {
                assert!(parts.rows().next().is_none());
                std::thread::current().id()
            },
            |_, _, _| unreachable!("fresh chat is resident"),
        )
        .await
        .unwrap();
    assert_eq!(empty_thread, async_thread);

    let payload = "abc".repeat(512 * 1024);
    handle
        .events
        .finish_progress(Ok(read_model::CompletedTranscript::from(vec![
            transcript::message_row("assistant", payload.clone(), None),
        ])));
    let (worker, rows) = handle
        .project_transcript(
            |parts| (std::thread::current().id(), parts.into_rows()),
            |_, _, _| unreachable!("explicitly resident transcript"),
        )
        .await
        .unwrap();
    assert_ne!(worker, async_thread);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].text, payload);
    handle.shutdown().await;
}
