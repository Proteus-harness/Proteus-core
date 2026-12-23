//! Build a strict read projection and hand the same validation state to a writer.
use super::{super::ordered_pending::ordered_pending_ids, *};

impl JournalProjection {
    pub fn build(session_id: SessionId, records: Vec<JournalRecord>) -> Result<Self> {
        let state = validate_records(session_id, &records)?;
        Ok(Self::from_validated(records, state))
    }

    pub fn from_validated(records: Vec<JournalRecord>, state: JournalValidationState) -> Self {
        let interrupted_model_exchanges =
            ordered_pending_ids(state.model_requests.keys(), &state.model_responses);
        let unresolved_tool_calls = state
            .tool_calls
            .iter()
            .filter(|(call_id, lifecycle)| {
                !lifecycle.completed
                    && !lifecycle
                        .owner
                        .and_then(|owner| state.pending_tool_effects.get(&owner))
                        .is_some_and(|effects| effects.contains_key(*call_id))
            })
            .map(|(call_id, _)| call_id.clone())
            .collect::<Vec<_>>();
        let unsettled_turns = ordered_pending_ids(state.opened_turns.keys(), &state.settled_turns);

        let interrupted_context_builds = state.context.interrupted();

        Self {
            records,
            history: Arc::unwrap_or_clone(state.history),
            history_revision: state.history_revision,
            interrupted_turns: Arc::unwrap_or_clone(state.interrupted_turns),
            interrupted_model_exchanges,
            interrupted_context_builds,
            unresolved_tool_calls,
            unsettled_turns,
        }
    }
}

impl JournalValidationState {
    /// Apply the same strict validation as a collected journal projection.
    pub fn validate_records(session_id: SessionId, records: &[JournalRecord]) -> Result<()> {
        validate_records(session_id, records).map(drop)
    }
}

fn validate_records(
    session_id: SessionId,
    records: &[JournalRecord],
) -> Result<JournalValidationState> {
    let mut state = JournalValidationState::default();
    let mut expected_seq = 1_u64;
    for record in records {
        state.apply_sequenced(session_id, record, &mut expected_seq)?;
    }
    Ok(state)
}
