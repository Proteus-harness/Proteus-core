use super::super::*;
use crate::{
    domain::{new_message_id, new_record_id},
    journal::HistoryMutated,
    model_standard::MessageRole,
};

fn row(text: &str) -> CanonicalMessage {
    CanonicalMessage::text(MessageRole::User, text)
}

fn apply(
    state: &mut JournalValidationState,
    kind: HistoryMutationKind,
    messages: Vec<CanonicalMessage>,
) -> Result<()> {
    let revision = state.history_revision();
    state.apply(&JournalRecord {
        schema_version: JOURNAL_SCHEMA_VERSION,
        record_id: new_record_id(),
        session_seq: state.record_ids.len() as u64 + 1,
        timestamp_ms: 0,
        session_id: SessionId::from_u128(1),
        execution_id: None,
        thread_id: Some(ThreadId::from_u128(2)),
        turn_id: None,
        entry: JournalEntry::HistoryMutated(HistoryMutated {
            previous_revision: revision,
            new_revision: revision + 1,
            mutation: kind,
            messages,
            compaction: None,
            tool_results: vec![],
        }),
    })
}

#[test]
fn captured_id_collision_discards_partial_index_and_preserves_order() {
    let first = row("first");
    let second = row("second");
    let mut initial = JournalValidationState::default();
    apply(
        &mut initial,
        HistoryMutationKind::Append,
        vec![first.clone(), second.clone()],
    )
    .unwrap();
    let mut same_part = row("reused part");
    same_part.parts[0].part_id = second.parts[0].part_id;
    let mut both = same_part.clone();
    both.id = first.id;
    for candidate in [row("fresh"), same_part, both] {
        for aliased in [false, true] {
            let mut state = initial.clone();
            // Force the private-index path unless testing a shared accepted index.
            if !aliased {
                Arc::make_mut(state.active_ids.as_mut().unwrap());
            }
            Arc::make_mut(&mut state.history).insert(1, candidate.clone());
            let expected = full_check(state.history()).map_err(|err| err.to_string());
            let observed = state
                .check_captured_active_ids(1)
                .map_err(|err| err.to_string());
            assert_eq!(observed, expected);
            assert_eq!(state.active_ids.is_some(), expected.is_ok());
            if expected.is_err() {
                // A rejected index may not be reused on the next operation.
                let again = state
                    .check_captured_active_ids(1)
                    .map_err(|err| err.to_string());
                assert_eq!(again, expected);
            }
        }
    }
    let original = initial.active_ids.as_ref().unwrap();
    assert_eq!(original.messages.len(), 2);
    assert_eq!(original.parts.len(), 2);
    assert!(initial.check_active_ids(None).is_ok());
}

#[test]
fn one_row_append_matches_full_active_identity_check() {
    let mut state = JournalValidationState::default();
    let first = row("first");
    let second = row("second");
    apply(
        &mut state,
        HistoryMutationKind::Replace,
        vec![first.clone(), second.clone()],
    )
    .unwrap();
    let mut same_part = first.clone();
    same_part.id = new_message_id();
    let mut both = same_part.clone();
    both.id = second.id;
    let mut empty = row("empty");
    empty.parts.clear();
    let mut empty_duplicate = empty.clone();
    empty_duplicate.id = first.id;
    let mut multipart = row("multipart");
    multipart.parts.push(first.parts[0].clone());
    for candidate in [
        row("new"),
        first.clone(),
        same_part,
        both,
        empty,
        empty_duplicate,
        multipart,
    ] {
        let mut full = state.history().to_vec();
        full.push(candidate.clone());
        let expected = full_check(&full).map_err(|e| e.to_string());
        let mut actual = state.clone();
        let got = apply(&mut actual, HistoryMutationKind::Append, vec![candidate])
            .map_err(|e| e.to_string());
        assert_eq!(got, expected);
        assert_eq!(actual.history(), full);
    }
    // A replacement can remove active IDs; historical use alone isn't an error.
    apply(&mut state, HistoryMutationKind::Replace, vec![second]).unwrap();
    apply(&mut state, HistoryMutationKind::Append, vec![first]).unwrap();
}

#[test]
fn failed_state_cannot_recertify_an_invalid_prefix_by_appending() {
    let mut state = JournalValidationState::default();
    let a = row("a");
    apply(&mut state, HistoryMutationKind::Append, vec![a.clone()]).unwrap();
    let original = apply(&mut state, HistoryMutationKind::Append, vec![a])
        .unwrap_err()
        .to_string();
    let repeated = apply(&mut state, HistoryMutationKind::Append, vec![row("b")])
        .unwrap_err()
        .to_string();
    assert_eq!(repeated, original);
    apply(&mut state, HistoryMutationKind::Replace, vec![row("reset")]).unwrap();
    apply(&mut state, HistoryMutationKind::Append, vec![row("good")]).unwrap();
}

#[test]
fn batch_append_matches_first_duplicate_in_full_check() {
    let mut state = JournalValidationState::default();
    let prefix: Vec<_> = (0..24).map(|i| row(&format!("p{i}"))).collect();
    apply(&mut state, HistoryMutationKind::Replace, prefix.clone()).unwrap();
    let fresh = row("fresh");
    let mut old_part = row("other");
    old_part.parts.push(prefix[2].parts[0].clone());
    let mut old_message = row("different");
    old_message.id = prefix[1].id;
    let mut internal_parts = row("multi");
    let duplicate = internal_parts.parts[0].clone();
    internal_parts.parts.push(duplicate);
    let mut empty = row("empty");
    empty.parts.clear();
    for a in [&fresh, &old_part, &old_message, &internal_parts, &empty] {
        for b in [&fresh, &old_part, &old_message, &internal_parts, &empty] {
            let added = vec![a.clone(), b.clone()];
            let mut full = prefix.clone();
            full.extend(added.iter().cloned());
            let expected = full_check(&full).map_err(|e| e.to_string());
            let mut branch = state.clone();
            let actual =
                apply(&mut branch, HistoryMutationKind::Append, added).map_err(|e| e.to_string());
            assert_eq!(actual, expected);
            assert_eq!(branch.history(), full);
            if let Err(err) = expected {
                let got = apply(
                    &mut branch,
                    HistoryMutationKind::Append,
                    vec![row("a"), row("b")],
                )
                .unwrap_err();
                assert_eq!(err, got.to_string());
            }
        }
    }
}

// Frozen full-scan oracle: compare exact first failures as well as acceptance.
fn full_check(messages: &[CanonicalMessage]) -> Result<()> {
    let mut message_ids = std::collections::HashSet::new();
    let mut part_ids = std::collections::HashSet::new();
    for message in messages {
        if !message_ids.insert(message.id) {
            bail!(
                "active history contains duplicate message id {}",
                message.id
            );
        }
        for part in &message.parts {
            if !part_ids.insert(part.part_id) {
                bail!(
                    "active history contains duplicate part id {} at message {}",
                    part.part_id,
                    message.id,
                );
            }
        }
    }
    Ok(())
}

#[test]
fn branches_and_replacement_follow_active_membership_not_all_known_parts() {
    use HistoryMutationKind::{Append, Replace};
    let shared = row("shared");
    let removed = row("removed");
    let added = row("left branch");
    let mut left = JournalValidationState::default();
    apply(&mut left, Append, vec![shared.clone(), removed.clone()]).unwrap();
    let mut right = left.clone();
    apply(&mut left, Append, vec![added.clone()]).unwrap();
    apply(&mut right, Replace, vec![shared.clone()]).unwrap();
    // Both the previously removed stable identities and an independent branch's
    // new identities are legal here; neither is currently active on the right.
    apply(&mut right, Append, vec![removed.clone(), added]).unwrap();
    let expected = format!(
        "active history contains duplicate message id {}",
        removed.id
    );
    assert_eq!(
        apply(&mut left, Append, vec![removed.clone()])
            .unwrap_err()
            .to_string(),
        expected
    );
    assert_eq!(
        apply(&mut right, Append, vec![removed])
            .unwrap_err()
            .to_string(),
        expected
    );
}

#[test]
fn unchanged_checkpoint_keeps_shared_indexes_but_still_checks_a_restored_prefix() {
    let mut state = JournalValidationState::default();
    let rows: Vec<_> = (0..2048).map(|_| row("old")).collect();
    apply(&mut state, HistoryMutationKind::Append, rows).unwrap();
    let parent = state.clone();
    state.retain_prefix_ids(state.history.len());
    state.extend_history(std::iter::empty());
    state.check_active_ids(Some(0)).unwrap();
    assert!(Arc::ptr_eq(&state.history, &parent.history));
    assert!(Arc::ptr_eq(
        state.active_ids.as_ref().unwrap(),
        parent.active_ids.as_ref().unwrap()
    ));
    apply(&mut state, HistoryMutationKind::Append, vec![row("new")]).unwrap();
    assert_eq!(state.history.len(), 2049);
    assert_eq!(parent.history.len(), 2048);
    assert!(state.history.capacity() < 3072);
    assert_eq!(parent.active_ids.as_ref().unwrap().messages.len(), 2048);
    let duplicate = state.history[0].clone();
    state.active_ids = None;
    state.extend_history(std::iter::once(duplicate));
    assert!(state.check_active_ids(Some(0)).is_err());
    assert!(state.active_ids.is_none());
}

#[test]
fn wide_candidate_keeps_accepted_index_unchanged_and_rejects_collisions() {
    let mut accepted = JournalValidationState::default();
    let rows: Vec<_> = (0..2048).map(|i| row(&format!("message {i}"))).collect();
    apply(&mut accepted, HistoryMutationKind::Append, rows).unwrap();
    let before = accepted.active_ids.as_ref().unwrap();
    assert!(matches!(&before.messages, super::ActiveSet::Wide(_)));
    assert!(matches!(&before.parts, super::ActiveSet::Wide(_)));
    let mut candidate = accepted.clone();
    let index = candidate.history.len();
    Arc::make_mut(&mut candidate.history).push(row("fresh capture"));
    candidate.check_captured_active_ids(index).unwrap();
    assert_eq!(before.messages.len(), index);
    assert_eq!(before.parts.len(), index);
    let updated = candidate.active_ids.as_ref().unwrap();
    assert_eq!(updated.messages.len(), index + 1);
    assert_eq!(updated.parts.len(), index + 1);
    let (super::ActiveSet::Wide(before_messages), super::ActiveSet::Wide(updated_messages)) =
        (&before.messages, &updated.messages)
    else {
        unreachable!("wide accepted and candidate index");
    };
    assert_eq!(
        before_messages
            .shards
            .iter()
            .zip(&updated_messages.shards)
            .filter(|(left, right)| !Arc::ptr_eq(left, right))
            .count(),
        1
    );

    let mut collision = row("reused part");
    collision.parts[0].part_id = accepted.history[5].parts[0].part_id;
    Arc::make_mut(&mut candidate.history).push(collision);
    let err = candidate.check_captured_active_ids(index + 1).unwrap_err();
    assert_eq!(
        err.to_string(),
        full_check(candidate.history()).unwrap_err().to_string()
    );
    assert!(candidate.active_ids.is_none());
    assert_eq!(before.parts.len(), index);
}
