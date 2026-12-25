use super::*;
use crate::{
    contracts::{AgentAddress, AgentControlMessage, CancellationToken},
    core::{HeadlessApprovalTransport, HeadlessUserInputTransport, InMemoryEventStore},
    domain::{new_session_id, new_thread_id, new_turn_id},
};
use std::{os::unix::fs::PermissionsExt, path::Path};
use tokio::time::{sleep, timeout};

// The two batches are each the same size as a single allowed mailbox. The
// peer reads stdin continuously, but confirms requests only after the gate.
#[tokio::test]
async fn slow_peer_acknowledgements_bound_steering_without_losing_fifo_or_turn_result() {
    const WINDOW: usize = 32;
    let root = tempfile::tempdir().unwrap();
    let script = root.path().join("peer");
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/agent_peer_steering.py");
    std::fs::copy(fixture, &script).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();

    let session = new_session_id();
    let thread = new_thread_id();
    let turn = new_turn_id();
    let mut child = ChildProcess::spawn(
        &script,
        "fixture",
        &["--steering-count".to_owned(), (2 * WINDOW).to_string()],
        root.path(),
        session,
        0,
    )
    .unwrap();
    child
        .send_text("primary", "ordinary primary".into(), None)
        .await
        .unwrap();
    let mailbox = ChildMailbox::default();
    let message = |n| {
        AgentControlMessage::from_root(
            AgentAddress::child("worker").unwrap(),
            format!("next instruction {n}"),
        )
        .unwrap()
    };
    for n in 0..WINDOW {
        mailbox.enqueue(message(n)).unwrap();
    }
    let ctx = PeerTurnContext {
        inherited_mode: None,
        parent: AgentTurnAttribution::new(session, thread, turn),
        scope: ExecutionScope::fresh(CancellationToken::new()),
        events: Arc::new(EventEmitter::new(Arc::new(InMemoryEventStore::default()))),
        approval: Arc::new(HeadlessApprovalTransport),
        user_input: Arc::new(HeadlessUserInputTransport),
    };
    let forwarder = ChildEventForwarder {
        ctx: &ctx,
        child_thread_id: new_thread_id(),
        role: "worker".into(),
        source_attribution: ExecutionAttribution::for_turn(
            ctx.scope.execution_id,
            session,
            thread,
            turn,
        ),
    };
    let mut tracker = TurnTracker {
        active_send_id: Some("primary".into()),
        ..TurnTracker::default()
    };
    let log = root.path().join("received");
    let wait_for_received = async |count: usize| {
        while std::fs::read_to_string(&log)
            .map_or(0, |text| text.bytes().filter(|&byte| byte == b'\n').count())
            < count
        {
            sleep(Duration::from_millis(5)).await;
        }
    };
    let sender = async {
        timeout(Duration::from_secs(4), wait_for_received(WINDOW))
            .await
            .unwrap();
        for n in WINDOW..2 * WINDOW {
            mailbox.enqueue(message(n)).unwrap();
        }
        let before_ack = timeout(Duration::from_millis(450), wait_for_received(WINDOW + 1))
            .await
            .is_ok();
        std::fs::write(root.path().join("acknowledge_one"), []).unwrap();
        // A single receipt should allow exactly one more send, not require an
        // entire batch to settle or reopen the whole pipe to queued messages.
        let after_one_ack = timeout(Duration::from_secs(2), wait_for_received(WINDOW + 1))
            .await
            .is_ok();
        let before_next_ack = timeout(Duration::from_millis(250), wait_for_received(WINDOW + 2))
            .await
            .is_ok();
        // Always release the real pipe peer, including on the baseline.
        std::fs::write(root.path().join("acknowledge"), []).unwrap();
        [before_ack, after_one_ack, before_next_ack]
    };
    let (end, visibility) = timeout(Duration::from_secs(8), async {
        tokio::join!(
            drive_turn(&mut child, &forwarder, &mut tracker, &mailbox),
            sender
        )
    })
    .await
    .unwrap();
    assert!(matches!(end.unwrap(), TurnEnd::Completed(text) if text == "completed"));
    assert_eq!(tracker.delivered_messages, (2 * WINDOW) as u64);
    let received: Vec<String> = std::fs::read_to_string(log)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        received,
        (0..2 * WINDOW)
            .map(|n| message(n).model_text())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        visibility,
        [false, true, false],
        "one held receipt frees one send slot"
    );
}
