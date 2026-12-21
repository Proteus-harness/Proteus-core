use super::*;
use crate::{
    domain::new_record_id,
    journal::HistoryMutated,
    model_standard::{ContentPart, MessageRole},
};

fn batch(sequence: u64, rows: Vec<CanonicalMessage>) -> JournalRecord {
    JournalRecord {
        schema_version: JOURNAL_SCHEMA_VERSION,
        record_id: new_record_id(),
        session_seq: sequence,
        timestamp_ms: 0,
        session_id: SessionId::from_u128(1),
        execution_id: None,
        thread_id: Some(ThreadId::from_u128(2)),
        turn_id: None,
        entry: JournalEntry::HistoryMutated(HistoryMutated {
            previous_revision: sequence - 1,
            new_revision: sequence,
            mutation: HistoryMutationKind::Append,
            messages: rows,
            compaction: None,
            tool_results: vec![],
        }),
    }
}

fn text(value: &str) -> CanonicalMessage {
    CanonicalMessage::text(MessageRole::User, value)
}

fn compare(rows: &[JournalRecord]) -> Result<()> {
    let id = rows[0].session_id;
    let mut full = JournalValidationState::default();
    let mut audit = HistoryBatchValidator::new(id);
    let mut sequence = 1;
    for row in rows {
        let expected = full
            .apply_sequenced_for_read(id, row.clone(), &mut sequence, |_| {})
            .map(|_| full.history_revision());
        let actual = audit.apply(row.clone());
        assert_eq!(
            expected.as_ref().map_err(ToString::to_string),
            actual.as_ref().map_err(ToString::to_string)
        );
        if actual.is_err() {
            assert!(
                audit
                    .apply(batch(sequence, vec![text("cannot continue")]))
                    .is_err()
            );
        }
        actual?;
        assert!(audit.state.history().is_empty());
    }
    Ok(())
}

#[test]
fn batches_release_payloads_but_keep_cross_record_checks() {
    let first = text(&"test".repeat(1024));
    let start = batch(1, vec![first.clone()]);
    let mut by_id = text("new part");
    by_id.id = first.id;
    let mut by_part = text("new message");
    by_part.parts = first.parts.clone();
    let mut changed = by_part.clone();
    changed.parts[0].payload = ContentPart::Text {
        text: "changed".into(),
    };
    let mut repeated = batch(2, vec![text("new")]);
    repeated.record_id = start.record_id;
    let mut foreign = batch(2, vec![text("wrong session")]);
    foreign.session_id = SessionId::nil();
    let mut wrong_revision = batch(2, vec![text("bad revision")]);
    let JournalEntry::HistoryMutated(m) = &mut wrong_revision.entry else {
        unreachable!()
    };
    m.previous_revision = 0;
    for bad in [
        batch(2, vec![by_id]),
        batch(2, vec![by_part]),
        batch(2, vec![changed]),
        batch(2, vec![]),
        batch(3, vec![text("gap")]),
        repeated,
        foreign,
        wrong_revision,
    ] {
        assert!(compare(&[start.clone(), bad]).is_err());
    }
    let mut replacement = batch(2, vec![text("other")]);
    let JournalEntry::HistoryMutated(m) = &mut replacement.entry else {
        unreachable!()
    };
    m.mutation = HistoryMutationKind::Replace;
    compare(&[
        start.clone(),
        replacement.clone(),
        batch(3, vec![first.clone()]),
    ])
    .unwrap();
    let mut changed = first;
    changed.parts[0].payload = ContentPart::Text {
        text: "different".into(),
    };
    assert!(compare(&[start, replacement, batch(3, vec![changed])]).is_err());
}

#[test]
fn a_checkpoint_never_runs_without_the_resident_history() {
    let mut record = batch(1, vec![text("hello")]);
    let JournalEntry::HistoryMutated(m) = &mut record.entry else {
        unreachable!()
    };
    m.mutation = HistoryMutationKind::Checkpoint;
    assert!(
        HistoryBatchValidator::new(record.session_id)
            .apply(record)
            .is_err()
    );
}

#[test]
fn appends_and_replacements_do_not_rebuild_the_empty_history_owner() {
    let id = SessionId::from_u128(1);
    let mut audit = HistoryBatchValidator::new(id);
    let initial = Arc::downgrade(&audit.state.history);
    let records = (1..=4096)
        .map(|sequence| {
            let mut row = batch(sequence, vec![text("ordinary imported chat message")]);
            if sequence % 1024 == 0 {
                let JournalEntry::HistoryMutated(mutation) = &mut row.entry else {
                    unreachable!()
                };
                mutation.mutation = HistoryMutationKind::Replace;
            }
            row
        })
        .collect::<Vec<_>>();
    for (index, record) in records.into_iter().enumerate() {
        assert_eq!(audit.apply(record).unwrap(), index as u64 + 1);
    }
    assert!(audit.state.history().is_empty());
    let same_empty_owner = initial
        .upgrade()
        .is_some_and(|original| Arc::ptr_eq(&original, &audit.state.history));
    eprintln!("retained original empty history owner: {same_empty_owner}");
    assert!(same_empty_owner);
}
