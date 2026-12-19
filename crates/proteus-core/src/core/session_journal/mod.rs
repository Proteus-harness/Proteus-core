//! Canonical execution facts and host recorders; physical storage is external.
mod context_trace;
mod recorder;
pub use proteus_contracts::storage::journal::*;
pub use proteus_session_semantics::JournalProjection;
#[cfg(test)]
use proteus_session_semantics::JournalValidationState;
pub(crate) use proteus_session_semantics::{history_message_sha256, redacted_history};
pub use recorder::{SessionExecutionRecorder, SessionToolExecutionRecorder};
pub(crate) mod history_capture {
    pub(crate) use proteus_session_semantics::HistoryCapture;
}
pub(crate) use crate::core::session_store::remote::snapshot::{
    RemoteJournalCursor as JournalReadCursor, RemoteJournalSnapshot as JournalReadSnapshot,
    RemoteValidatedRead as ValidatedJournalRead,
};
// The default backend's existing archive constants remain descriptive, never a reader.
pub const JOURNAL_FILE: &str = "journal.jsonl";
pub const DEFAULT_BLOB_THRESHOLD_BYTES: usize = 256 * 1024;
#[cfg(test)]
mod context_tests;
#[cfg(test)]
mod tests;

#[cfg(test)]
mod hooks_tests;

pub(crate) use crate::core::session_store::remote::snapshot::is_display_kind;

// No previous prefix can be extended across either of these acknowledged
// mutations. Other shapes still require the full append-proof checks.
pub(crate) fn history_requires_full_display(mutation: &HistoryMutated) -> bool {
    mutation.compaction.is_some() || mutation.mutation == HistoryMutationKind::Replace
}
