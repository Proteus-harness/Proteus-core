//! Conservative append projection for a previously published transcript.
//!
//! The storage writer or strict validator verifies the journal. Prefix identities
//! establish that the new records cannot alter any old row or its visibility,
//! dates, deduplication, result, citation or image attachment. Ambiguous suffixes
//! use the existing complete projection instead of guessing a repair boundary.
use anyhow::Result;

use crate::core::{
    HistoryMutationKind, JournalEntry, JournalReadCursor, JournalReadSnapshot, JournalRecord,
    PrefixIdentities, SessionTranscriptAppend, history_message_sha256,
    history_requires_full_display,
};

use super::source::transcript_from_scan;
use crate::core::is_display_kind;
#[cfg(test)]
use crate::{
    core::ModelResponseOutcome,
    model_standard::{CanonicalMessage, ContentPart},
};

/// Only call after strict validation of this snapshot and verification that
/// `previous` identifies its exact previously projected prefix. `baseline`
/// fingerprints come from the strict validator's active history at that cursor,
/// including captured tool results; `final_history_len` is its final history.
/// A checkpoint may retain that exact prefix and add independent new facts.
/// `None` requires the complete renderer; no partial rows are published.
pub(crate) fn journal_transcript_append_from_source(
    source: &mut JournalReadSnapshot,
    previous: &JournalReadCursor,
    baseline: &[[u8; 32]],
    final_history_len: usize,
    requests: &[crate::domain::ModelRequestUsage],
) -> Result<Option<SessionTranscriptAppend>> {
    let Some(conversation_appended) = independent_append(
        |visit| source.scan_display(visit),
        previous.last_session_seq(),
        baseline,
        final_history_len,
    )?
    else {
        return Ok(None);
    };
    let transcript = transcript_from_scan(
        |visit| {
            let unchanged =
                source.scan_selected_after(previous, is_display_kind, |mut record| {
                    strip_checkpoint_baseline(&mut record, baseline.len())?;
                    visit(record)
                })?;
            anyhow::ensure!(unchanged, "journal prefix changed during append projection");
            Ok(())
        },
        None,
        requests,
    )?;
    Ok(Some(SessionTranscriptAppend {
        transcript,
        conversation_appended,
    }))
}

fn independent_append(
    mut scan: impl FnMut(&mut dyn FnMut(JournalRecord) -> Result<()>) -> Result<()>,
    last_session_seq: u64,
    baseline: &[[u8; 32]],
    final_history_len: usize,
) -> Result<Option<usize>> {
    let mut prefix = PrefixIdentities::default();
    let conversation_appended = final_history_len.checked_sub(baseline.len());
    let mut independent = conversation_appended.is_some();
    scan(&mut |mut record| {
        if record.session_seq <= last_session_seq {
            prefix.visit(&record, false);
        } else {
            // Continue the scan after an overlap: raw-prefix mutation and read
            // errors must still be reported before falling back or publishing.
            independent &= inspect_suffix(&mut prefix, baseline, &mut record)?;
        }
        Ok(())
    })?;
    Ok(if independent {
        conversation_appended
    } else {
        None
    })
}

pub(crate) fn journal_transcript_append_committed(
    records: &mut crate::core::DisplayRecords,
    prefix: &mut PrefixIdentities,
    baseline: &[[u8; 32]],
    final_history_len: usize,
    requests: &[crate::domain::ModelRequestUsage],
) -> Result<Option<SessionTranscriptAppend>> {
    append_committed_from_scan(
        |visit| records.scan(visit),
        prefix,
        baseline,
        final_history_len,
        requests,
    )
}

fn append_committed_from_scan(
    mut scan: impl FnMut(&mut dyn FnMut(JournalRecord) -> Result<()>) -> Result<()>,
    prefix: &mut PrefixIdentities,
    baseline: &[[u8; 32]],
    final_history_len: usize,
    requests: &[crate::domain::ModelRequestUsage],
) -> Result<Option<SessionTranscriptAppend>> {
    let Some(conversation_appended) = final_history_len.checked_sub(baseline.len()) else {
        return Ok(None);
    };
    let mut independent = true;
    scan(&mut |mut record| {
        independent &= inspect_suffix(prefix, baseline, &mut record)?;
        Ok(())
    })?;
    if !independent {
        return Ok(None);
    }
    // Independence above must see only the old identities; repeats within
    // this new turn are allowed. Now capture the next prefix in the renderer's
    // first full scan of the same finished, privately owned stage. Index the
    // original facts before stripping checkpoints for display only. The
    // publisher drops this unshared index on any render or publication failure.
    let mut index_next_scan = true;
    let transcript = transcript_from_scan(
        |visit| {
            let index_original = std::mem::take(&mut index_next_scan);
            scan(&mut |mut record| {
                if index_original {
                    prefix.visit(&record, false);
                }
                strip_checkpoint_baseline(&mut record, baseline.len())?;
                visit(record)
            })
        },
        None,
        requests,
    )?;
    Ok(Some(SessionTranscriptAppend {
        transcript,
        conversation_appended,
    }))
}

fn inspect_suffix(
    prefix: &mut PrefixIdentities,
    baseline: &[[u8; 32]],
    record: &mut JournalRecord,
) -> Result<bool> {
    let mut independent = true;
    if let JournalEntry::HistoryMutated(mutation) = &record.entry {
        independent = !history_requires_full_display(mutation);
        match mutation.mutation {
            HistoryMutationKind::Append
            | HistoryMutationKind::CheckpointSuffix { .. }
            | HistoryMutationKind::CheckpointRebase { .. }
            | HistoryMutationKind::Replace => {}
            HistoryMutationKind::Checkpoint => {
                if mutation.messages.len() < baseline.len() {
                    independent = false;
                } else {
                    for (message, expected) in mutation.messages.iter().zip(baseline) {
                        independent &= &history_message_sha256(message)? == expected;
                        // Captured results may enter canonical history
                        // before their first explicit history commit.
                        // Committing one now could reveal an old model
                        // response even when its canonical SHA agrees.
                        independent &= message
                            .parts
                            .iter()
                            .all(|part| prefix.has_explicit_part(&part.part_id));
                    }
                    // Only an exact retained canonical prefix may
                    // repeat old identities. Inspect all new parts.
                    strip_checkpoint_baseline(record, baseline.len())?;
                }
            }
        }
    }
    independent &= prefix.visit(record, true);
    Ok(independent)
}

fn strip_checkpoint_baseline(record: &mut JournalRecord, retained: usize) -> Result<()> {
    if let JournalEntry::HistoryMutated(mutation) = &mut record.entry
        && mutation.mutation == HistoryMutationKind::Checkpoint
    {
        anyhow::ensure!(
            mutation.messages.len() >= retained,
            "checkpoint prefix changed between snapshot passes"
        );
        // Payloads are already hydrated one record at a time. Drop the retained
        // canonical prefix before rendering; never clone it into the suffix.
        let suffix = mutation.messages.len() - retained;
        if retained >= 4_096 && suffix <= retained / 8 {
            // A normal incremental checkpoint can append just a few rows to a
            // very long history. Retire the old row allocation too, rather
            // than carry it into display rendering for that small suffix.
            mutation.messages = mutation.messages.split_off(retained);
        } else {
            mutation.messages.drain(..retained);
        }
    }
    Ok(())
}

#[cfg(test)]
pub(super) mod tests;
