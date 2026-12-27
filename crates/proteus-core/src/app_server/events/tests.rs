use super::*;

#[tokio::test]
async fn snapshot_without_readers_advances_the_baseline_for_later_subscribers() {
    let publisher = AppEventPublisher::new(4, crate::domain::new_session_id(), None);
    let text = "typed note 🦀".repeat(16_384);
    let _ = publisher.send(AppServerEvent::UserMessageSubmitted {
        text: text.clone(),
        images: Vec::new(),
    });
    drop(publisher.subscribe());
    let prior = publisher.lock_view().seq;
    publisher.publish_snapshot().unwrap();
    assert_eq!(publisher.lock_view().seq, prior + 1);
    assert!(publisher.session().raw_events.lock().unwrap().is_none());

    let mut late = publisher.subscribe_session();
    assert!(matches!(
        late.recv().await.unwrap(),
        AppServerEvent::PendingRequestsUpdated { .. }
    ));
    let AppServerEvent::SessionSnapshot { snapshot } = late.recv().await.unwrap() else {
        panic!("expected current baseline");
    };
    assert_eq!(snapshot.seq, prior + 1);
    assert_eq!(snapshot.transcript.last().unwrap().text, text);

    let mut raw = publisher.subscribe();
    let mut ordered = publisher.subscribe_events();
    publisher.publish_snapshot().unwrap();
    let AppServerEvent::SessionSnapshot { snapshot: direct } = raw.try_recv().unwrap() else {
        panic!("expected the published snapshot for the raw observer");
    };
    let shared = ordered.try_recv().unwrap();
    assert_eq!(shared.seq, prior + 2);
    assert_eq!(
        serde_json::to_vec(&AppServerEvent::SessionSnapshot { snapshot: direct }).unwrap(),
        serde_json::to_vec(&*shared.event).unwrap()
    );
}

#[test]
fn unobserved_snapshot_still_reports_failed_history_without_advancing() {
    let publisher = AppEventPublisher::new(4, crate::domain::new_session_id(), None);
    let prior = {
        let mut view = publisher.lock_view();
        view.history = Err(Arc::new("archive read failed".to_owned()));
        view.seq
    };
    assert_eq!(
        publisher.publish_snapshot().unwrap_err().to_string(),
        "archive read failed"
    );
    assert_eq!(publisher.lock_view().seq, prior);
}

#[tokio::test]
async fn pending_queue_refresh_reaches_new_and_existing_subscribers() {
    let (queue, receiver) = watch::channel(QueuedMessagesSnapshot::default());
    let publisher = AppEventPublisher::new(4, crate::domain::new_session_id(), Some(receiver));
    let mut first = publisher.subscribe_pending();
    let id = crate::domain::new_message_id();
    queue.send_replace(QueuedMessagesSnapshot {
        revision: 1,
        queued: 1,
        rows: vec![(id, Arc::new("queued".into()), 2)],
    });

    // No yield yet: the late subscription must synchronize the queue itself.
    let mut late = publisher.subscribe_pending();
    assert!(matches!(
        &**first.borrow_and_update(),
        AppServerEvent::PendingRequestsUpdated { snapshot } if snapshot.seq == 1
    ));
    {
        let event = late.borrow_and_update();
        let AppServerEvent::PendingRequestsUpdated { snapshot } = &**event else {
            panic!("expected pending requests update");
        };
        let row = &snapshot.queued_user_messages[0];
        assert_eq!(
            (row.message_id, row.text.as_str(), row.image_count),
            (id, "queued", 2)
        );
    }

    queue.send_replace(QueuedMessagesSnapshot {
        revision: 2,
        queued: 0,
        rows: vec![(id, Arc::new("queued".into()), 2)],
    });
    // No snapshot read: the background task must still publish the new state.
    tokio::time::timeout(std::time::Duration::from_secs(1), first.changed())
        .await
        .unwrap()
        .unwrap();
    let snapshot = publisher.pending_snapshot();
    assert_eq!(snapshot.seq, 2);
    assert_eq!(snapshot.queued_user_messages.len(), 1);
    assert_eq!(snapshot.queued_user_messages[0].message_id, id);
    assert!(snapshot.queued_user_messages[0].retained);

    // A request-only publication with no subscribers must keep the draft.
    drop(first);
    drop(late);
    let _ = publisher.send(AppServerEvent::UserInputRequested {
        request: Box::new(crate::contracts::UserInputRequest::new(
            "tool",
            "/workspace".into(),
            Vec::new(),
        )),
    });
    let resumed = publisher.pending_snapshot();
    assert_eq!(resumed.seq, 3);
    assert_eq!(resumed.user_inputs.len(), 1);
    assert_eq!(resumed.queued_user_messages, snapshot.queued_user_messages);
}

#[tokio::test]
async fn raw_event_subscribers_do_not_pin_an_extra_channel_to_every_session() {
    let publisher = AppEventPublisher::new(4, crate::domain::new_session_id(), None);
    let raw_events = &publisher.session().raw_events;
    let mut observer = publisher.subscribe_events();
    publisher
        .send(AppServerEvent::Error {
            message: "first".into(),
        })
        .unwrap();
    assert!(raw_events.lock().unwrap().is_none());
    let first = observer.recv().await.unwrap();
    assert_eq!(first.seq, 1);

    let mut raw = publisher.subscribe();
    assert!(matches!(
        raw.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));
    publisher
        .send(AppServerEvent::Error {
            message: "second".into(),
        })
        .unwrap();
    let second = observer.recv().await.unwrap();
    assert_eq!(second.seq, 2);
    assert!(matches!(&*second.event, AppServerEvent::Error { message } if message == "second"));
    assert!(
        matches!(raw.recv().await.unwrap(), AppServerEvent::Error { message } if message == "second")
    );
    drop(raw);

    publisher.send(AppServerEvent::Shutdown).unwrap();
    assert!(raw_events.lock().unwrap().is_none());
    assert!(matches!(
        &*observer.recv().await.unwrap().event,
        AppServerEvent::Shutdown
    ));
}
use crate::{
    contracts::EventSink,
    domain::{Event, EventContext, EventEnvelope, new_message_id, new_thread_id, new_turn_id},
};

#[cfg(unix)]
mod active_followup;

#[tokio::test]
async fn process_peer_interactions_wait_for_the_writer_and_cannot_cross_rotation() {
    let (writer, mut stdout) = mpsc::channel(1);
    let session_id = crate::domain::new_session_id();
    let events = AppEventPublisher::for_process_peer(&writer);
    assert!(!events.projects_transcript());
    let sink = RuntimeEventSink::default();
    assert!(sink.0.set(events.clone()).is_ok());
    let context = EventContext::new(session_id, new_thread_id(), Some(new_turn_id()));
    sink.append(EventEnvelope::new(
        context.clone(),
        1,
        Event::TurnStarted {
            session_id: context.session_id,
            thread_id: context.thread_id,
            turn_id: context.turn_id.unwrap(),
        },
    ))
    .await
    .unwrap();
    events.publish_snapshot().unwrap();

    let requested = || AppServerEvent::UserInputRequested {
        request: Box::new(crate::contracts::UserInputRequest::new(
            "tool",
            "/workspace".into(),
            Vec::new(),
        )),
    };
    let input = events.send_required(requested());
    tokio::pin!(input);
    assert!(futures_util::poll!(&mut input).is_pending());
    assert!(matches!(
        stdout.recv().await,
        Some(WriterOutput::Owned(StdioOutput::Event { event }))
            if matches!(event.as_ref(), AppServerEvent::Runtime { envelope }
                if matches!(&envelope.event, Event::TurnStarted { .. }))
    ));
    input.await.unwrap();

    let retired = events.send_required(requested());
    tokio::pin!(retired);
    assert!(futures_util::poll!(&mut retired).is_pending());
    events.detach_process_peer();
    assert!(matches!(
        stdout.recv().await,
        Some(WriterOutput::Owned(StdioOutput::Event { event })) if matches!(*event, AppServerEvent::UserInputRequested { .. })
    ));
    retired.await.unwrap();
    assert!(matches!(
        stdout.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn failed_prestart_keeps_validated_prefix_and_ephemeral_input_until_retry_or_clear() {
    use proteus_contracts::app_protocol::{AppExecutionState, AppRun, AppRunStatus};

    for projection_failed in [true, false] {
        let (events, _) = test_event_channel(8);
        let saved = crate::app_server::transcript_messages(&[
            crate::model_standard::CanonicalMessage::text(
                crate::model_standard::MessageRole::User,
                "saved history",
            ),
        ]);
        events.finish_progress(Ok(saved.into()));
        let prefix = events.completed_history().unwrap();
        let _ = events.send(AppServerEvent::UserMessageSubmitted {
            text: "accepted before preparation".into(),
            images: vec![crate::domain::ImageRef {
                id: "accepted-image".into(),
                name: "synthetic.png".into(),
                mime_type: "image/png".into(),
                path: "images/synthetic.png".into(),
            }],
        });
        let before = events.session_snapshot().unwrap();
        assert!(events.has_unstarted_input());
        events.finish_run_progress(if projection_failed {
            Err(anyhow::anyhow!("synthetic corrupt journal"))
        } else {
            // A canceled or locked execution may still allow a valid read.
            Ok(Vec::new().into())
        });
        let _ = events.send(AppServerEvent::ExecutionUpdated {
            execution: AppExecutionState {
                active: None,
                last: Some(AppRun {
                    run_id: "preparation".into(),
                    options: Default::default(),
                    status: AppRunStatus::Error,
                    error: Some("preparation failed before execution".into()),
                }),
            },
        });
        events.publish_snapshot().unwrap();
        let mut reopened = events.subscribe_session();
        assert!(matches!(
            reopened.recv().await.unwrap(),
            AppServerEvent::PendingRequestsUpdated { .. }
        ));
        let AppServerEvent::SessionSnapshot { snapshot } = reopened.recv().await.unwrap() else {
            panic!("preparation failure must remain readable on reconnect")
        };
        assert_eq!(
            serde_json::to_value(&snapshot.transcript[..2]).unwrap(),
            serde_json::to_value(&before.transcript).unwrap()
        );
        assert!(Arc::ptr_eq(&events.completed_history().unwrap(), &prefix));
        assert_eq!(snapshot.transcript.len(), 2);
        assert_eq!(snapshot.transcript[1].text, "accepted before preparation");
        assert_eq!(snapshot.transcript[1].message_id, None);
        assert_eq!(snapshot.transcript[1].images[0].id, "accepted-image");
        assert!(snapshot.transcript.iter().all(|row| !row.streaming));
        assert_eq!(
            serde_json::to_value(&events.session_snapshot().unwrap().transcript).unwrap(),
            serde_json::to_value(&snapshot.transcript).unwrap(),
        );
        assert!(snapshot.execution.active.is_none());
        assert_eq!(snapshot.execution.last.unwrap().status, AppRunStatus::Error);
        let _ = events.send(AppServerEvent::UserMessageSubmitted {
            text: "retry".into(),
            images: Vec::new(),
        });
        let retried = events.session_snapshot().unwrap();
        assert_eq!(retried.transcript.len(), 2);
        assert_eq!(retried.transcript[0].text, "saved history");
        assert_eq!(retried.transcript[1].text, "retry");
        assert!(retried.transcript[1].images.is_empty());
        events.finish_run_progress(Err(anyhow::anyhow!("retry preparation failed")));
        assert_eq!(events.session_snapshot().unwrap().transcript.len(), 2);
        events.finish_progress(Ok(Vec::new().into()));
        assert!(!events.has_unstarted_input());
        assert!(events.session_snapshot().unwrap().transcript.is_empty());
    }
}

#[test]
fn late_child_refresh_cannot_publish_a_new_active_turn_as_completed_history() {
    use proteus_contracts::app_protocol::{AppExecutionState, AppRun, AppRunStatus};
    let (events, _) = test_event_channel(8);
    let baseline = events.completed_history().unwrap();
    let _ = events.send(AppServerEvent::ExecutionUpdated {
        execution: AppExecutionState {
            active: Some(AppRun {
                run_id: "new-parent-turn".into(),
                options: Default::default(),
                status: AppRunStatus::Running,
                error: None,
            }),
            last: None,
        },
    });
    // A blocking late-binding projection may observe a turn admitted after
    // it was scheduled. Its partial rows must stay out of completed history.
    let partial =
        crate::app_server::transcript_messages(&[crate::model_standard::CanonicalMessage::text(
            crate::model_standard::MessageRole::Assistant,
            "still streaming",
        )]);
    events
        .refresh_idle_history(&Arc::downgrade(&baseline), partial.into())
        .unwrap();
    assert!(Arc::ptr_eq(&events.completed_history().unwrap(), &baseline));
    assert!(events.session_snapshot().unwrap().transcript.is_empty());
}

#[tokio::test]
async fn subscription_snapshot_covers_buffered_events_and_recovers_after_overflow() {
    let (events, _) = test_event_channel(2);
    let sink = RuntimeEventSink::default();
    assert!(sink.0.set(events.clone()).is_ok());
    let context = EventContext::new(
        events.pending_snapshot().session_id,
        new_thread_id(),
        Some(new_turn_id()),
    );
    let message_id = new_message_id();
    let mut subscription = events.subscribe_session();
    sink.append(EventEnvelope::new(
        context.clone(),
        1,
        Event::TurnStarted {
            session_id: context.session_id,
            thread_id: context.thread_id,
            turn_id: context.turn_id.unwrap(),
        },
    ))
    .await
    .unwrap();
    for seq in 2..12 {
        sink.append(EventEnvelope::new(
            context.clone(),
            seq,
            Event::AssistantTextDelta {
                message_id,
                phase: None,
                text: "x".into(),
                offset: (seq - 2) as usize,
            },
        ))
        .await
        .unwrap();
    }
    assert!(matches!(
        subscription.recv().await.unwrap(),
        AppServerEvent::PendingRequestsUpdated { .. }
    ));
    let AppServerEvent::SessionSnapshot { snapshot } = subscription.recv().await.unwrap() else {
        panic!("baseline")
    };
    assert_eq!(snapshot.transcript[0].text, "xxxxxxxxxx");
    assert_eq!(snapshot.seq, 11);
    assert_eq!(snapshot.root_thread_id, Some(context.thread_id));
    // The ring overflowed before sampling. Its retained deltas are already in
    // the baseline and must never be applied to its text a second time.
    let AppServerEvent::EventStreamLagged { .. } = subscription.recv().await.unwrap() else {
        panic!("lag")
    };
    assert!(matches!(
        subscription.recv().await.unwrap(),
        AppServerEvent::SessionSnapshot { .. }
    ));
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(20), subscription.recv())
            .await
            .is_err()
    );
    let mut observer = events.subscribe_events();
    sink.append(EventEnvelope::new(
        context.clone(),
        12,
        Event::AssistantTextDelta {
            message_id,
            phase: None,
            text: "y".into(),
            offset: 10,
        },
    ))
    .await
    .unwrap();
    let event = subscription.recv_shared().await.unwrap();
    assert!(Arc::ptr_eq(&event, &observer.recv().await.unwrap().event));
    let AppServerEvent::Runtime { envelope } = &*event else {
        panic!("new delta")
    };
    assert!(matches!(envelope.event, Event::AssistantTextDelta { ref text, .. } if text == "y"));
    // The authoritative view has no lossy forwarder ahead of it.
    assert_eq!(
        events.session_snapshot().unwrap().transcript[0].text,
        "xxxxxxxxxxy"
    );
}

#[tokio::test]
async fn reconnect_snapshot_replaces_live_progress_with_committed_transcript_once() {
    let (events, _) = test_event_channel(8);
    let stale_refresh = events.completed_history_identity().unwrap();
    let sink = RuntimeEventSink::default();
    assert!(sink.0.set(events.clone()).is_ok());
    let context = EventContext::new(
        events.pending_snapshot().session_id,
        new_thread_id(),
        Some(new_turn_id()),
    );
    let mut subscription = events.subscribe_session();
    sink.append(EventEnvelope::new(
        context.clone(),
        1,
        Event::TurnStarted {
            session_id: context.session_id,
            thread_id: context.thread_id,
            turn_id: context.turn_id.unwrap(),
        },
    ))
    .await
    .unwrap();
    sink.append(EventEnvelope::new(
        context,
        2,
        Event::AssistantTextDelta {
            message_id: new_message_id(),
            phase: None,
            text: "committed".into(),
            offset: 0,
        },
    ))
    .await
    .unwrap();
    let committed =
        crate::app_server::transcript_messages(&[crate::model_standard::CanonicalMessage::text(
            crate::model_standard::MessageRole::Assistant,
            "committed",
        )]);
    events.finish_progress(Ok(committed.into()));
    events.publish_snapshot().unwrap();
    assert!(
        stale_refresh.upgrade().is_none(),
        "obsolete refresh retained its rows"
    );
    assert!(
        !events
            .refresh_idle_history(&stale_refresh, Vec::new().into())
            .unwrap()
    );

    assert!(matches!(
        subscription.recv().await.unwrap(),
        AppServerEvent::PendingRequestsUpdated { .. }
    ));
    let AppServerEvent::SessionSnapshot { snapshot } = subscription.recv().await.unwrap() else {
        panic!("baseline")
    };
    assert_eq!(snapshot.seq, 4);
    assert_eq!(snapshot.transcript.len(), 1);
    assert_eq!(snapshot.transcript[0].text, "committed");
    // Every buffered live delta and the published snapshot are covered by the
    // baseline watermark, including the transition to completed history.
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(20), subscription.recv())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn request_only_revisions_move_unpinned_queue_text_and_preserve_held_snapshots() {
    let (queue, receiver) = watch::channel(QueuedMessagesSnapshot::default());
    let publisher = AppEventPublisher::new(4, crate::domain::new_session_id(), Some(receiver));
    let mut observer = publisher.subscribe_pending();
    let id = crate::domain::new_message_id();
    queue.send_replace(QueuedMessagesSnapshot {
        revision: 1,
        queued: 0,
        rows: vec![(
            id,
            Arc::new(
                "сохранённый черновик 🦀
"
                .repeat(4_096),
            ),
            2,
        )],
    });
    drop(publisher.current_pending());
    let ptr = {
        let old = observer.borrow_and_update();
        AppEventPublisher::published_pending(&old).queued_user_messages[0]
            .text
            .as_ptr()
    };
    let request = |id: &str| AppServerEvent::UserInputRequested {
        request: Box::new(crate::contracts::UserInputRequest::new(
            id,
            "/workspace".into(),
            Vec::new(),
        )),
    };
    let _ = publisher.send(request("tool-a"));
    let held = {
        let event = observer.borrow_and_update();
        let update = AppEventPublisher::published_pending(&event);
        assert_eq!(update.seq, 2);
        assert_eq!(update.queued_user_messages[0].text.as_ptr(), ptr);
        Arc::clone(&event)
    };
    let held_bytes = serde_json::to_vec(&*held).unwrap();
    let _ = publisher.send(request("tool-b"));
    let event = observer.borrow_and_update();
    let current = AppEventPublisher::published_pending(&event);
    assert_eq!(current.seq, 3);
    assert_eq!(current.user_inputs.len(), 2);
    assert_eq!(
        current.queued_user_messages,
        AppEventPublisher::published_pending(&held).queued_user_messages
    );
    assert_eq!(serde_json::to_vec(&*held).unwrap(), held_bytes);
}
