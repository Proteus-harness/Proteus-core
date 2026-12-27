use super::*;
use crate::{
    contracts::{ModelCallOrigin, OperationOwner},
    domain::{ExchangeId, ModelRef, TurnId, new_record_id},
    model_standard::{
        CanonicalMessage, CanonicalModelRequest, CanonicalModelResponse, FinishReason, MessageRole,
        TokenUsage,
    },
};
use proteus_contracts::storage::journal::{
    JOURNAL_SCHEMA_VERSION, JournalEntry, JournalRecord, ModelRequestRecorded,
    ModelResponseOutcome, ModelResponseRecorded, TurnSettled, TurnSettlementStatus,
};

fn record(ledger: &Arc<UsageLedger>, turn: TurnId, at: i64, entry: JournalEntry) {
    ledger.lock().unwrap().apply(&JournalRecord {
        schema_version: JOURNAL_SCHEMA_VERSION,
        record_id: new_record_id(),
        session_seq: at as u64,
        timestamp_ms: at,
        session_id: new_session_id(),
        thread_id: Some(root_thread_id()),
        execution_id: None,
        turn_id: Some(turn),
        entry,
    });
}

fn request(ledger: &Arc<UsageLedger>, turn: TurnId, id: u128, at: i64) {
    record(
        ledger,
        turn,
        at,
        JournalEntry::ModelRequestRecorded(ModelRequestRecorded {
            exchange_id: ExchangeId::from_u128(id),
            origin: ModelCallOrigin::Direct,
            owner: OperationOwner::Workflow,
            request: CanonicalModelRequest::new(ModelRef::new("test", id.to_string()), Vec::new()),
        }),
    );
}

fn response(ledger: &Arc<UsageLedger>, turn: TurnId, id: u128, at: i64, usage: Option<TokenUsage>) {
    let mut response = CanonicalModelResponse::new(
        CanonicalMessage::text(MessageRole::Assistant, "answer"),
        Vec::new(),
        FinishReason::Stop,
    );
    response.usage = usage;
    record(
        ledger,
        turn,
        at,
        JournalEntry::ModelResponseRecorded(ModelResponseRecorded {
            exchange_id: ExchangeId::from_u128(id),
            outcome: ModelResponseOutcome::Response { response },
        }),
    );
}

#[test]
fn steering_footer_revisits_pending_prefix_and_resets_for_a_new_ledger() {
    let turn = new_turn_id();
    let session = new_session_id();
    let thread = root_thread_id();
    let envelope =
        |event| EventEnvelope::new(EventContext::new(session, thread, Some(turn)), 1, event);
    let mut progress = TurnProgress::default();
    progress.apply(&envelope(Event::TurnStarted {
        session_id: session,
        thread_id: thread,
        turn_id: turn,
    }));

    let first = Arc::new(UsageLedger::default());
    request(&first, turn, 1, 10);
    response(&first, turn, 1, 12, Some(TokenUsage::new(20, 2)));
    request(&first, turn, 2, 13);
    request(&first, new_turn_id(), 3, 14);
    request(&first, turn, 4, 15);
    response(&first, turn, 4, 20, Some(TokenUsage::new(30, 3)));

    // A stopped status is not permanent while the projection still awaits
    // a response. A later receipt is valid and must be placed in the next footer.
    record(
        &first,
        turn,
        21,
        JournalEntry::TurnSettled(TurnSettled {
            status: TurnSettlementStatus::Canceled,
            output: None,
            error: None,
        }),
    );
    progress.close_steering_block(&first);
    assert!(progress.measured.counted.is_empty());

    let mut footer = |ledger, item| {
        progress.apply(&envelope(Event::AssistantMessageCompleted {
            message_id: crate::domain::MessageId::from_u128(item),
            phase: None,
            text: "answer".into(),
        }));
        progress.close_steering_block(ledger);
        progress.messages.last().unwrap().turn_metrics.clone()
    };

    let early = footer(&first, 1).unwrap();
    assert_eq!(
        early.models,
        [ModelRef::new("test", "1"), ModelRef::new("test", "4")]
    );
    assert_eq!(early.output_tokens, Some(5));
    assert_eq!(early.elapsed_ms, Some(7));

    response(&first, turn, 2, 22, None);
    request(&first, turn, 5, 23);
    response(&first, turn, 5, 25, Some(TokenUsage::new(10, 1)));
    let later = footer(&first, 2).unwrap();
    assert_eq!(
        later.models,
        [ModelRef::new("test", "2"), ModelRef::new("test", "5")]
    );
    assert_eq!(later.output_tokens, None);
    assert_eq!(later.elapsed_ms, Some(11));
    assert!(footer(&first, 3).is_none());

    let second = Arc::new(UsageLedger::default());
    for id in [1, 6, 7, 8, 9] {
        request(&second, turn, id, 26 + id as i64);
        response(
            &second,
            turn,
            id,
            36 + id as i64,
            Some(TokenUsage::new(10, 1)),
        );
    }
    let replacement = footer(&second, 4).unwrap();
    assert_eq!(
        replacement.models,
        ["6", "7", "8", "9"].map(|id| ModelRef::new("test", id)),
    );
    assert_eq!(replacement.output_tokens, Some(4));
}
