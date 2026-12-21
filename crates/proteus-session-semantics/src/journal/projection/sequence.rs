//! Identical envelope/order checks for collected projections and streaming recovery.
use super::*;

/// A read-only check for journals made entirely of appends and replacements.
/// A checkpoint or tool result can refer back to the actual messages, so this
/// validator deliberately cannot become a writable or resumable projection.
pub struct HistoryBatchValidator {
    session: SessionId,
    next_seq: Option<u64>,
    state: JournalValidationState,
}

impl HistoryBatchValidator {
    pub fn new(session: SessionId) -> Self {
        Self {
            session,
            next_seq: Some(1),
            state: JournalValidationState::default(),
        }
    }

    /// Return the validated history revision. Discard the validator on error.
    pub fn apply(&mut self, record: JournalRecord) -> Result<u64> {
        let Some(mut next) = self.next_seq.take() else {
            bail!("history batch validation already failed");
        };
        if !matches!(&record.entry, JournalEntry::HistoryMutated(m)
            if matches!(m.mutation, HistoryMutationKind::Append | HistoryMutationKind::Replace))
        {
            bail!("expected a journal of history appends and replacements");
        }
        self.state.fold_owned_read(
            self.session,
            record.into(),
            &mut next,
            HistoryPayload::AuditOnly,
            |_| {},
        )?;
        // The owned mutation path builds or updates the complete ID index
        // even when read-only auditing doesn't adopt the payload.
        debug_assert!(self.state.active_ids.is_some());
        debug_assert!(self.state.history.is_empty());
        self.next_seq = Some(next);
        Ok(self.state.history_revision())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HistoryPayload {
    Retain,
    AuditOnly,
}

#[cfg(test)]
mod batches;

impl JournalValidationState {
    pub fn apply_sequenced(
        &mut self,
        session_id: SessionId,
        record: &JournalRecord,
        expected_seq: &mut u64,
    ) -> Result<()> {
        check_envelope(session_id, record, *expected_seq)?;
        self.apply(record)?;
        *expected_seq = expected_seq.saturating_add(1);
        Ok(())
    }

    pub fn apply_decoded_ref(
        &mut self,
        session_id: SessionId,
        record: &JournalReadRecord,
        expected_seq: &mut u64,
    ) -> Result<()> {
        check_envelope(session_id, record, *expected_seq)?;
        self.apply_with_blocks(record, Some(record))?;
        *expected_seq = expected_seq.saturating_add(1);
        Ok(())
    }

    /// Fold an owned journal record in a temporary recovery pass. The observer
    /// receives the original record only after full validation, and before any
    /// owned append or replacement messages are moved. Discard this state on error, just as
    /// when building a collected projection.
    pub fn apply_sequenced_for_read(
        &mut self,
        session_id: SessionId,
        record: JournalRecord,
        expected_seq: &mut u64,
        observe: impl FnOnce(&JournalRecord),
    ) -> Result<()> {
        self.apply_decoded_for_read(session_id, record.into(), expected_seq, observe)
    }

    pub fn apply_decoded_for_read(
        &mut self,
        session_id: SessionId,
        record: JournalReadRecord,
        expected_seq: &mut u64,
        observe: impl FnOnce(&JournalRecord),
    ) -> Result<()> {
        self.fold_owned_read(
            session_id,
            record,
            expected_seq,
            HistoryPayload::Retain,
            observe,
        )
    }

    fn fold_owned_read(
        &mut self,
        session_id: SessionId,
        record: JournalReadRecord,
        expected_seq: &mut u64,
        payload: HistoryPayload,
        observe: impl FnOnce(&JournalRecord),
    ) -> Result<()> {
        check_envelope(session_id, &record, *expected_seq)?;
        if let JournalEntry::HistoryMutated(mutation) = &record.entry
            && matches!(
                mutation.mutation,
                HistoryMutationKind::Append | HistoryMutationKind::Replace
            )
        {
            self.require_new_record_id(&record)?;
            self.validate_history_mutation(&record, mutation, Some(&record))?;
            // Origins are needed for block validation, but never for indexing ids
            // or for the observer, which receives only the canonical journal DTO.
            let record = record.into_record();
            let JournalEntry::HistoryMutated(mutation) = &record.entry else {
                unreachable!("validated history mutation");
            };
            let replace = mutation.mutation == HistoryMutationKind::Replace;
            if replace {
                self.prepare_history_replacement(mutation)?;
                // The previous conversation is no longer a consumer input.
                // Drop this recovery owner's reference before indexing or
                // staging the replacement, as on the borrowed path.
                if payload == HistoryPayload::Retain {
                    self.history = Arc::default();
                }
                self.check_replacement_ids(&mutation.messages)?;
            } else {
                super::facts::validate_history_append(mutation)?;
                self.check_owned_append_ids(&mutation.messages)?;
                self.note_explicit_append(mutation.messages.len());
            }
            self.finish_history_mutation(&record, mutation);
            observe(&record);
            if payload == HistoryPayload::Retain {
                let JournalEntry::HistoryMutated(mutation) = record.entry else {
                    unreachable!("validated history mutation");
                };
                if replace || self.history.is_empty() {
                    self.history = Arc::new(mutation.messages);
                } else {
                    Arc::make_mut(&mut self.history).extend(mutation.messages);
                }
            }
        } else {
            debug_assert!(payload == HistoryPayload::Retain);
            self.apply_with_blocks(&record, Some(&record))?;
            let record = record.into_record();
            observe(&record);
        }
        *expected_seq = expected_seq.saturating_add(1);
        Ok(())
    }
}

fn check_envelope(session_id: SessionId, record: &JournalRecord, expected_seq: u64) -> Result<()> {
    if record.schema_version != JOURNAL_SCHEMA_VERSION {
        bail!(
            "unsupported journal schema_version {} in record {}; expected {}",
            record.schema_version,
            record.record_id,
            JOURNAL_SCHEMA_VERSION
        );
    }
    if record.session_id != session_id {
        bail!(
            "journal record {} belongs to session {}, expected {}",
            record.record_id,
            record.session_id,
            session_id
        );
    }
    if record.session_seq != expected_seq {
        bail!(
            "journal sequence mismatch: expected {}, found {}",
            expected_seq,
            record.session_seq
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests;
