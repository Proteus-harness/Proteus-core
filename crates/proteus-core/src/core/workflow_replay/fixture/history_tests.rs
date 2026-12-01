use super::*;
use crate::{
    core::{HistoryMutated, JOURNAL_SCHEMA_VERSION, TurnSettlementStatus},
    domain::{new_execution_id, new_record_id, new_session_id, new_thread_id, new_turn_id},
};

#[test]
fn selected_history_preserves_the_opening_interruption_frontier() {
    let session_id = new_session_id();
    let thread_id = new_thread_id();
    let prior = new_turn_id();
    let selected = new_turn_id();
    let following = new_turn_id();
    let prior_user = CanonicalMessage::text(MessageRole::User, "prior");
    let selected_user = CanonicalMessage::text(MessageRole::User, "selected");
    let following_user = CanonicalMessage::text(MessageRole::User, "following");
    let compacted = CanonicalMessage::text(MessageRole::Assistant, "compacted history");
    let mut records = Vec::new();
    let mut revision = 0;

    for (turn_id, text, message, status) in [
        (prior, "prior", &prior_user, TurnSettlementStatus::Canceled),
        (
            selected,
            "selected",
            &selected_user,
            TurnSettlementStatus::Success,
        ),
        (
            following,
            "following",
            &following_user,
            TurnSettlementStatus::Canceled,
        ),
    ] {
        let execution_id = new_execution_id();
        let mut record = |entry| {
            let is_opening = matches!(entry, JournalEntry::TurnOpened(_));
            records.push(JournalRecord {
                schema_version: JOURNAL_SCHEMA_VERSION,
                record_id: new_record_id(),
                session_seq: records.len() as u64 + 1,
                timestamp_ms: 0,
                session_id,
                execution_id: is_opening.then_some(execution_id),
                thread_id: Some(thread_id),
                turn_id: Some(turn_id),
                entry,
            });
        };
        record(JournalEntry::TurnOpened(TurnOpened {
            task: AgentTask::new(text, std::env::temp_dir()),
            intent: None,
            base_history_revision: revision,
            module_epoch: 0,
            config_snapshot: serde_json::Value::Null,
        }));
        record(JournalEntry::HistoryMutated(HistoryMutated {
            previous_revision: revision,
            new_revision: revision + 1,
            mutation: HistoryMutationKind::Append,
            messages: vec![message.clone()],
            compaction: None,
            tool_results: vec![],
        }));
        revision += 1;
        if turn_id == selected {
            let mut report = HistoryCompactionReport::unchanged(2, None);
            report.changed = true;
            report.output_messages = 1;
            record(JournalEntry::HistoryMutated(HistoryMutated {
                previous_revision: revision,
                new_revision: revision + 1,
                mutation: HistoryMutationKind::Replace,
                messages: vec![compacted.clone()],
                compaction: Some(report),
                tool_results: vec![],
            }));
            revision += 1;
        }
        record(JournalEntry::TurnSettled(TurnSettled {
            status,
            output: None,
            error: None,
        }));
    }

    let projection = JournalProjection::build(session_id, records).unwrap();
    assert_eq!(projection.interrupted_turns[0].turn_id, following);
    let (turn_id, thread_id, _, opened) = select_turn(&projection.records, Some(selected)).unwrap();
    let history = select_history(&projection.records, turn_id, thread_id, opened).unwrap();
    assert_eq!(history.initial_revision, 2);
    assert_eq!(history.interrupted_turns.len(), 1);
    assert_eq!(history.interrupted_turns[0].turn_id, prior);
    assert_eq!(history.interrupted_turns[0].after_message_id, prior_user.id);
    assert_eq!(history.initial, [prior_user, selected_user]);
    assert_eq!(history.final_history, [compacted]);
}
