use super::*;

#[tokio::test]
async fn queue_edit_validates_size_without_changing_order_or_budget_on_failure() {
    let queue = SessionSteering::default();
    let snapshots = queue.subscribe_queue();
    assert_eq!(snapshots.borrow().revision, 0);
    queue.reserve("initial".into()).await.unwrap();
    let receipt = |reservation| match reservation {
        UserMessageReservation::Queued(receipt) => receipt,
        _ => panic!("expected queued"),
    };
    let first = receipt(queue.reserve("a".repeat(MAX_MESSAGE_BYTES)).await.unwrap());
    let second = receipt(
        queue
            .reserve("b".repeat(MAX_MESSAGE_BYTES - 1))
            .await
            .unwrap(),
    );
    let image = crate::domain::ImageRef {
        id: "fixture-image".into(),
        name: "board.png".into(),
        mime_type: "image/png".into(),
        path: "/tmp/board.png".into(),
    };
    let third = receipt(
        queue
            .reserve_message_with_options(
                CanonicalMessage::new(
                    MessageRole::User,
                    vec![
                        crate::model_standard::ContentPart::Image {
                            image: image.clone(),
                        },
                        crate::model_standard::ContentPart::Text { text: "c".into() },
                    ],
                ),
                Default::default(),
            )
            .await
            .unwrap(),
    );
    assert!(queue.update_pending(third.message_id, Some("cc")).is_err());
    assert!(queue.update_pending(first.message_id, Some(" ")).is_err());
    assert_eq!(
        snapshots.borrow().revision,
        3,
        "failed edits do not publish changes"
    );
    let prior = snapshots.borrow().clone();
    queue
        .update_pending(first.message_id, Some("short"))
        .unwrap();
    {
        let current = snapshots.borrow();
        assert_eq!(prior.rows[0].1.len(), MAX_MESSAGE_BYTES);
        assert_eq!(current.rows[0].1.as_str(), "short");
        assert!(Arc::ptr_eq(&prior.rows[1].1, &current.rows[1].1));
    }
    queue
        .update_pending(third.message_id, Some("longer"))
        .unwrap();
    queue.update_pending(second.message_id, None).unwrap();
    assert_eq!(
        queue.queued_messages().await,
        vec![
            (first.message_id, "short".into()),
            (third.message_id, "longer".into())
        ]
    );
    assert_eq!(snapshots.borrow().revision, 6);
    assert_eq!(
        snapshots.borrow().rows,
        vec![
            (first.message_id, Arc::new("short".into()), 0),
            (third.message_id, Arc::new("longer".into()), 1)
        ]
    );
    assert!(queue.state.lock().unwrap().queued[1].message.parts.iter().any(|part| matches!(&part.payload, crate::model_standard::ContentPart::Image { image: kept } if kept == &image)));
    assert_eq!(queue.state.lock().unwrap().queued_bytes, 11);
    assert_eq!(queue.queued_count.load(Ordering::Acquire), 2);
    let delivered = queue.take_for_steering(first.active_turn_id).unwrap();
    assert_eq!(delivered.len(), 2);
    assert_eq!(delivered[0].message.id, first.message_id);
    assert_eq!(delivered[0].text.as_str(), "short");
    assert_eq!(delivered[1].message.id, third.message_id);
    assert_eq!(delivered[1].text.as_str(), "longer");
    assert_eq!(queue.state.lock().unwrap().queued_bytes, 0);
    assert_eq!(queue.queued_count.load(Ordering::Acquire), 0);
    assert_eq!(snapshots.borrow().revision, 7);
    assert!(snapshots.borrow().rows.is_empty());
    assert!(queue.update_pending(first.message_id, None).is_err());
    assert!(
        queue
            .update_pending(first.message_id, Some("late"))
            .is_err()
    );
}

#[tokio::test]
async fn canceled_promotion_and_tail_become_drafts_without_runtime_events() {
    let queue = Arc::new(SessionSteering::default());
    let initial = match queue.reserve("initial".into()).await.unwrap() {
        UserMessageReservation::Start(initial) => initial,
        _ => unreachable!(),
    };
    queue.reserve("follow-up".into()).await.unwrap();
    queue.reserve("canceled".into()).await.unwrap();
    // Watch retains the current value even when nobody was subscribed.
    let snapshots = queue.subscribe_queue();
    assert_eq!(snapshots.borrow().queued, 2);
    let revision = snapshots.borrow().revision;
    let RootTurnSettlement::FollowUp(next) = queue
        .settle_and_take_followup(initial.turn_id)
        .await
        .unwrap()
    else {
        panic!("follow-up expected");
    };
    assert_eq!(next.text, "follow-up");
    assert_eq!(next.delivery, Some(SteeringDeliveryKind::FollowUp));
    assert!(next.intent.is_none());
    assert_eq!(queue.queued_count.load(Ordering::Acquire), 1);
    assert_eq!(
        queue.state.lock().unwrap().queued_bytes,
        "follow-up".len() + "canceled".len()
    );
    assert_eq!(snapshots.borrow().queued, 1);
    assert!(snapshots.borrow().revision > revision);
    let revision = snapshots.borrow().revision;
    drop(queue.run_guard());
    assert_eq!(snapshots.borrow().queued, 0);
    assert!(snapshots.borrow().revision > revision);
    assert_eq!(
        snapshots
            .borrow()
            .rows
            .iter()
            .map(|(_, text, _)| text.as_str())
            .collect::<Vec<_>>(),
        ["follow-up", "canceled"],
    );
}

#[tokio::test]
async fn retained_attachment_requires_explicit_resend_and_survives_an_interrupted_admission() {
    let queue = Arc::new(SessionSteering::default());
    queue.reserve("initial".into()).await.unwrap();
    let image = crate::domain::ImageRef {
        id: "queued-image".into(),
        name: "queued.png".into(),
        mime_type: "image/png".into(),
        path: "images/queued.png".into(),
    };
    let message = CanonicalMessage::new(
        MessageRole::User,
        vec![crate::model_standard::ContentPart::Image {
            image: image.clone(),
        }],
    );
    let id = message.id;
    queue
        .reserve_message_with_options(message, Default::default())
        .await
        .unwrap();
    let snapshots = queue.subscribe_queue();
    drop(queue.run_guard());
    assert_eq!(snapshots.borrow().queued, 0);
    assert_eq!(snapshots.borrow().rows[0].0, id);
    assert_eq!(snapshots.borrow().rows[0].2, 1);
    assert_eq!(queue.queued_count.load(Ordering::Acquire), 0);

    let UserMessageReservation::Start(unrelated) = queue.reserve("new input".into()).await.unwrap()
    else {
        panic!("an unrelated input must start normally");
    };
    assert!(
        queue
            .take_for_steering(unrelated.turn_id)
            .unwrap()
            .is_empty()
    );
    assert!(
        queue
            .try_reserve_message_with_options(PreparedUserMessage::Retained(id), Default::default())
            .is_err()
    );
    drop(queue.run_guard());
    assert_eq!(snapshots.borrow().queued, 0);
    assert_eq!(snapshots.borrow().rows[0].0, id);

    let resend = || {
        let options = crate::domain::RunOptions {
            intent: Some("review".into()),
            ..Default::default()
        };
        let UserMessageReservationAttempt::Ready(UserMessageReservation::Start(resend)) = queue
            .try_reserve_message_with_options(PreparedUserMessage::Retained(id), options)
            .unwrap()
        else {
            panic!("explicit resend must start a turn");
        };
        assert_eq!(resend.message.id, id);
        assert_eq!(resend.delivery, Some(SteeringDeliveryKind::FollowUp));
        assert_eq!(resend.intent.as_deref(), Some("review"));
        assert_eq!(resend.message.image_refs().collect::<Vec<_>>(), [&image]);
        assert!(snapshots.borrow().rows.is_empty());
    };
    resend();
    drop(queue.run_guard());
    assert_eq!(snapshots.borrow().queued, 0);
    assert_eq!(snapshots.borrow().rows[0].0, id);
    resend();
    queue.confirm_admitted(id);
    drop(queue.run_guard());
    assert!(snapshots.borrow().rows.is_empty());
}

#[tokio::test]
async fn repeated_same_text_edits_keep_the_queued_canonical_payload() {
    let queue = SessionSteering::default();
    queue.reserve("initial".into()).await.unwrap();
    let text = "d".repeat(MAX_MESSAGE_BYTES);
    let UserMessageReservation::Queued(receipt) = queue.reserve(text.clone()).await.unwrap() else {
        panic!("expected queued draft");
    };
    let watch = queue.subscribe_queue();
    let initial_revision = watch.borrow().revision;
    let original = queue.state.lock().unwrap().queued[0].message.clone();

    for _ in 0..4 {
        assert_eq!(
            queue
                .update_pending(receipt.message_id, Some(&text))
                .unwrap(),
            (receipt.active_turn_id, 1),
        );
    }

    assert_eq!(watch.borrow().revision, initial_revision);
    let items = queue.take_for_steering(receipt.active_turn_id).unwrap();
    assert_eq!(items[0].message, original);
    assert_eq!(items[0].message.parts.as_ptr(), original.parts.as_ptr());
}

#[tokio::test]
async fn unchanged_display_text_still_normalizes_a_multi_part_draft() {
    use crate::model_standard::ContentPart;
    let queue = SessionSteering::default();
    queue.reserve("initial".into()).await.unwrap();
    let message = CanonicalMessage::new(
        MessageRole::User,
        vec![
            ContentPart::Text {
                text: "first".into(),
            },
            ContentPart::Text {
                text: "second".into(),
            },
        ],
    );
    let text = message.display_text();
    let UserMessageReservation::Queued(receipt) = queue
        .reserve_message_with_options(message, Default::default())
        .await
        .unwrap()
    else {
        panic!("expected queued draft");
    };
    queue
        .update_pending(receipt.message_id, Some(&text))
        .unwrap();
    let items = queue.take_for_steering(receipt.active_turn_id).unwrap();
    assert!(matches!(
        items[0].message.parts.as_slice(),
        [part] if matches!(&part.payload, ContentPart::Text { text: body } if body == &text)
    ));
}
