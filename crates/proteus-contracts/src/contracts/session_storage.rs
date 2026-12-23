//! Callback-free persistence boundary. Storage chooses encoding, indexes and
//! leases; callers own execution order and only advance after durable ACK.
use std::path::PathBuf;

use anyhow::{Result, ensure};
use async_trait::async_trait;
pub use proteus_kernel_contracts::storage::StorageBlobRef;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    contracts::{ModelContextObservation, WorkflowHistoryInterruption},
    domain::{ExecutionId, PartId, RecordId, SessionId, SessionUsageSnapshot, ThreadId, TurnId},
    model_standard::CanonicalMessage,
    storage::journal::{JournalEntry, JournalRecord},
};

pub const PROCESS_SESSION_STORAGE_CONTRACT_VERSION: &str = "v1";
pub const PROCESS_SESSION_STORAGE_EXECUTE_METHOD: &str = "execute";
pub const SESSION_STORAGE_DISPLAY_PROJECTION_FEATURE: &str = "display_projection";
pub const SESSION_STORAGE_DISPLAY_TAIL_FEATURE: &str = "display_tail";
pub const SESSION_STORAGE_DELETE_CLOSED_FEATURE: &str = "delete_closed";
pub const SESSION_STORAGE_CHECKPOINT_SUFFIX_FEATURE: &str = "checkpoint_suffix_v1";
pub const SESSION_STORAGE_CHECKPOINT_REBASE_FEATURE: &str = "checkpoint_rebase_v1";
pub const SESSION_STORAGE_MODEL_REQUEST_SUMMARY_FEATURE: &str = "model_request_summary_v1";
pub const SESSION_STORAGE_MODEL_STEPS_FEATURE: &str = "session_storage.model_steps.v1";
pub const SESSION_STORAGE_WORKSPACE_HEALTH_FEATURE: &str = "workspace_health_v1";
pub const SESSION_STORAGE_MAX_DISPLAY_TAIL_RECORDS: usize = 128;
pub const SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES: usize = 32 * 1024 * 1024;
pub const SESSION_STORAGE_MAX_PAGE_RECORDS: u32 = 1024;
pub const SESSION_STORAGE_PAGE_BYTE_BUDGET: usize = 4 * 1024 * 1024;
/// A page normally fits PAGE_BYTE_BUDGET. One larger canonical record may be
/// returned alone, within this explicit cap and the selected transport budget.
pub const SESSION_STORAGE_MAX_RECORD_BYTES: usize = 65 * 1024 * 1024;
pub const SESSION_STORAGE_MAX_METADATA_BYTES: usize = 1024 * 1024;
pub const SESSION_STORAGE_MAX_CACHE_BYTES: usize = 64 * 1024 * 1024;
pub const SESSION_STORAGE_MAX_BLOB_BYTES: u64 = 64 * 1024 * 1024;

/// Storage errors that a host can handle without interpreting display text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "session_storage_error", rename_all = "snake_case")]
pub enum SessionStorageFailure {
    MissingSession,
    InvalidWriterLease,
}

impl std::fmt::Display for SessionStorageFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::MissingSession => "session no longer exists",
            Self::InvalidWriterLease => "writer lease is expired or unknown",
        })
    }
}

impl std::error::Error for SessionStorageFailure {}

#[cfg(unix)]
pub mod resume_prefix;
mod retention;
mod usage_summary;
pub use usage_summary::{
    SESSION_STORAGE_USAGE_SUMMARY_FEATURE, UsageSummary, UsageSummaryQuery, UsageSummaryReply,
};
#[cfg(test)]
mod tests;
mod validation;
pub use retention::*;
mod value_hash;
pub use value_hash::{storage_value_etag, storage_value_etag_with_len};

/// The key is interpreted only by the selected storage implementation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(deny_unknown_fields)]
pub struct SessionLocator {
    pub session_id: SessionId,
    pub key: String,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StorageRevision {
    pub session_seq: u64,
    pub history_revision: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StorageSessionDescriptor {
    pub session: SessionLocator,
    pub parent_session_id: Option<SessionId>,
    pub workspace_path: PathBuf,
    /// Advisory location for display/export; it does not authorize direct reads.
    pub local_path: Option<PathBuf>,
    /// Optional physical record locator for diagnostics/export. Clients still
    /// read records through the selected storage service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_location: Option<PathBuf>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StorageSessionSummary {
    pub descriptor: StorageSessionDescriptor,
    pub message_count: usize,
    pub preview: Option<String>,
}

/// An immutable committed prefix; a restarted implementation may reject an
/// expired handle, but may never silently read a newer prefix under this id.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StorageSnapshot {
    pub session: SessionLocator,
    pub snapshot_id: String,
    pub revision: StorageRevision,
    pub content_sha256: String,
}

/// Writer ownership is generation-fenced independently of history revision.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StorageWriterLease {
    pub session: SessionLocator,
    pub token: Uuid,
    pub generation: Uuid,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StorageRecordAttribution {
    pub execution_id: Option<ExecutionId>,
    pub thread_id: Option<ThreadId>,
    pub turn_id: Option<TurnId>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct StorageCommit {
    pub lease: StorageWriterLease,
    /// Assigned before dispatch and stored atomically as the journal record id.
    /// Repetition with identical canonical content returns the original ACK.
    pub operation_id: RecordId,
    pub expected: StorageRevision,
    pub timestamp_ms: i64,
    pub attribution: StorageRecordAttribution,
    pub entry: JournalEntry,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct StorageCommitAck {
    pub operation_id: RecordId,
    pub revision: StorageRevision,
    /// The canonical/redacted record actually committed, including its sequence.
    pub record: JournalRecord,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum StorageHistoryPoint {
    Current,
    Revision {
        history_revision: u64,
    },
    /// Snapshot immediately before the committed replacement introducing part.
    BeforeReplacement {
        part_id: PartId,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct StorageConversation {
    pub messages: Vec<CanonicalMessage>,
    pub revision: StorageRevision,
    pub model_context: Vec<ModelContextObservation>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct StorageResumeState {
    pub conversation: StorageConversation,
    pub usage: SessionUsageSnapshot,
    pub last_history_turn: Option<TurnId>,
    pub interrupted_turns: Vec<WorkflowHistoryInterruption>,
}

/// Strictly folded state and a pinned cursor over display records. This read
/// grants no execution or writer authority.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct StorageDisplaySnapshot {
    pub snapshot: StorageSnapshot,
    pub state: StorageResumeState,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct StorageCommittedTurn {
    pub messages: Vec<CanonicalMessage>,
    pub changed_compactions: usize,
    pub revision: StorageRevision,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct StorageRecordPage {
    pub snapshot: StorageSnapshot,
    pub records: Vec<JournalRecord>,
    pub next_after_seq: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct StorageMetadataDocument {
    pub etag: String,
    pub value: serde_json::Value,
}

/// The same operations and permissions apply to every storage implementation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum SessionStorageRequest {
    Create {
        config_root: PathBuf,
        workspace_path: PathBuf,
        session_id: SessionId,
        parent_session_id: Option<SessionId>,
    },
    Open {
        path: PathBuf,
    },
    Describe {
        session: SessionLocator,
    },
    List {
        config_root: PathBuf,
        workspace_path: Option<PathBuf>,
        audit: bool,
    },
    /// Display discovery only. Descriptors identify candidates without validating
    /// journal records or granting authority to resume execution.
    ListCandidates {
        config_root: PathBuf,
        workspace_path: Option<PathBuf>,
    },
    /// Strictly check persisted session descriptors in one workspace.
    CheckWorkspace {
        config_root: PathBuf,
        workspace_path: PathBuf,
    },
    AcquireWriter {
        session: SessionLocator,
    },
    ReleaseWriter {
        lease: StorageWriterLease,
    },
    HibernateWriter {
        lease: StorageWriterLease,
    },
    Commit {
        commit: StorageCommit,
    },
    CommitStatus {
        session: SessionLocator,
        operation_id: RecordId,
    },
    OpenSnapshot {
        session: SessionLocator,
    },
    OpenDisplaySnapshot {
        session: SessionLocator,
    },
    /// A bounded provisional display read without a verified history cursor.
    ReadDisplayTail {
        session: SessionLocator,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<StorageSnapshot>,
    },
    ReleaseSnapshot {
        snapshot: StorageSnapshot,
    },
    CompareSnapshots {
        snapshot: StorageSnapshot,
        prefix: StorageSnapshot,
    },
    ReadRecords {
        snapshot: StorageSnapshot,
        after_seq: u64,
        limit: u32,
    },
    ReadDisplayRecords {
        snapshot: StorageSnapshot,
        after_seq: u64,
        limit: u32,
    },
    ReadConversation {
        snapshot: StorageSnapshot,
        point: StorageHistoryPoint,
    },
    ReadUsage {
        snapshot: StorageSnapshot,
    },
    Resume {
        lease: StorageWriterLease,
    },
    ReadExecutionState {
        lease: StorageWriterLease,
    },
    ReadCommittedTurn {
        lease: StorageWriterLease,
        thread_id: ThreadId,
        turn_id: TurnId,
    },
    ReadModelContextBeforeTurn {
        snapshot: StorageSnapshot,
        turn_id: TurnId,
    },
    /// Latest admitted-turn facts under the caller's writer lease. This avoids
    /// constructing a read snapshot during the serialized execution hot path.
    ReadWriterModelContextBeforeTurn {
        lease: StorageWriterLease,
        turn_id: TurnId,
    },
    ReadMetadata {
        session: SessionLocator,
        key: String,
    },
    /// Disposable projections never acquire writer ownership or become journal
    /// facts. A source filter may require an exact fixed-prefix cache match.
    ReadCache {
        session: SessionLocator,
        key: String,
        source: Option<StorageSnapshot>,
    },
    /// Store only while the source is still current and the same session exists.
    /// A stale/deleted source returns CacheWritten { etag: None }.
    WriteCache {
        session: SessionLocator,
        key: String,
        source: StorageSnapshot,
        value: serde_json::Value,
    },
    CompareExchangeMetadata {
        lease: StorageWriterLease,
        operation_id: Uuid,
        key: String,
        expected_etag: Option<String>,
        value: Option<serde_json::Value>,
    },
    /// Update metadata of an existing session under temporary writer ownership.
    /// This does not recover, create or modify a journal.
    CompareExchangeSessionMetadata {
        session: SessionLocator,
        operation_id: Uuid,
        key: String,
        expected_etag: Option<String>,
        value: Option<serde_json::Value>,
    },
    /// Optional, read-only inventory. No caller chooses a filesystem path.
    InspectAttachmentRetention {
        session: SessionLocator,
    },
    PutBlob {
        lease: StorageWriterLease,
        operation_id: Uuid,
        data_base64: String,
        expected: StorageBlobRef,
    },
    ReadBlob {
        session: SessionLocator,
        blob: StorageBlobRef,
    },
    ReadBlobByHash {
        session: SessionLocator,
        sha256: String,
        max_bytes: u64,
    },
    Delete {
        lease: StorageWriterLease,
        operation_id: Uuid,
    },
    /// Retire an existing session under exclusive storage ownership without
    /// opening its journal. The module checks membership in the supplied root.
    DeleteClosed {
        config_root: PathBuf,
        session: SessionLocator,
        operation_id: Uuid,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "result", rename_all = "snake_case", deny_unknown_fields)]
pub enum SessionStorageResponse {
    DisplayTail {
        records: Vec<JournalRecord>,
        source_matches: bool,
    },
    Session {
        descriptor: StorageSessionDescriptor,
    },
    Candidates {
        sessions: Vec<StorageSessionDescriptor>,
    },
    Sessions {
        sessions: Vec<StorageSessionSummary>,
    },
    Writer {
        lease: StorageWriterLease,
        revision: StorageRevision,
    },
    Committed {
        ack: StorageCommitAck,
    },
    CommitStatus {
        ack: Option<StorageCommitAck>,
    },
    Snapshot {
        snapshot: StorageSnapshot,
    },
    DisplaySnapshot {
        /// None means the projection could not be staged within its budget.
        projection: Option<StorageDisplaySnapshot>,
    },
    SnapshotPrefix {
        matches: bool,
    },
    Records {
        page: StorageRecordPage,
    },
    Conversation {
        conversation: StorageConversation,
    },
    Usage {
        usage: SessionUsageSnapshot,
    },
    Resumed {
        state: StorageResumeState,
    },
    ExecutionState {
        revision: StorageRevision,
        interrupted_turns: Vec<WorkflowHistoryInterruption>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        explicit_history_prefix_len: Option<usize>,
        /// The same writer cut as the history revision. Never part of the journal.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_steps: Option<super::ModelSteps>,
    },
    CommittedTurn {
        state: StorageCommittedTurn,
    },
    ModelContext {
        observations: Vec<ModelContextObservation>,
    },
    Metadata {
        document: Option<StorageMetadataDocument>,
    },
    CacheWritten {
        etag: Option<String>,
    },
    AttachmentRetention {
        report: AttachmentRetention,
    },
    Blob {
        blob: StorageBlobRef,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        local_path: Option<PathBuf>,
    },
    BlobData {
        blob: StorageBlobRef,
        data_base64: String,
    },
    Done,
}

impl SessionStorageRequest {
    pub fn validate(&self) -> Result<()> {
        validation::validate_additional_request(self)?;
        if let Self::ReadRecords { limit, .. } | Self::ReadDisplayRecords { limit, .. } = self {
            ensure!(
                (1..=SESSION_STORAGE_MAX_PAGE_RECORDS).contains(limit),
                "invalid storage record page limit"
            );
        }
        if let Self::ReadMetadata { key, .. }
        | Self::CompareExchangeMetadata { key, .. }
        | Self::CompareExchangeSessionMetadata { key, .. }
        | Self::ReadCache { key, .. }
        | Self::WriteCache { key, .. } = self
        {
            ensure!(
                !key.is_empty()
                    && key.len() <= 256
                    && !key.contains(['/', '\\'])
                    && key != "."
                    && key != "..",
                "invalid storage metadata key"
            );
        }
        if let Self::CompareExchangeMetadata {
            value: Some(value), ..
        }
        | Self::CompareExchangeSessionMetadata {
            value: Some(value), ..
        } = self
        {
            ensure!(
                !value.is_null(),
                "null storage metadata is reserved for deletion"
            );
            ensure!(
                validation::metadata_value_fits(value)?,
                "storage metadata is too large"
            );
        }
        if let Self::PutBlob {
            expected,
            data_base64,
            ..
        } = self
        {
            ensure!(
                expected.bytes <= SESSION_STORAGE_MAX_BLOB_BYTES,
                "storage blob is too large"
            );
            ensure!(
                data_base64.len() as u64 <= SESSION_STORAGE_MAX_BLOB_BYTES.div_ceil(3) * 4,
                "storage blob encoding is too large"
            );
        }
        Ok(())
    }
}

#[async_trait]
pub trait SessionStorage: Send + Sync {
    fn supports_usage_summary(&self) -> bool {
        false
    }

    /// Only offered by negotiated peers. Never retry an invalid reply as a ledger read.
    fn read_usage_summary_blocking(
        &self,
        _snapshot: &StorageSnapshot,
        _query: &UsageSummaryQuery,
    ) -> Result<UsageSummary> {
        anyhow::bail!("storage usage summaries were not negotiated")
    }

    fn supports_model_request_summary(&self) -> bool {
        false
    }

    fn supports_checkpoint_suffix(&self) -> bool {
        false
    }

    fn supports_checkpoint_rebase(&self) -> bool {
        false
    }

    fn supports_display_projection(&self) -> bool {
        false
    }

    fn supports_display_tail(&self) -> bool {
        false
    }

    fn supports_workspace_health(&self) -> bool {
        false
    }

    fn supports_attachment_retention(&self) -> bool {
        false
    }

    fn supports_delete_closed(&self) -> bool {
        false
    }

    async fn execute(&self, request: SessionStorageRequest) -> Result<SessionStorageResponse>;

    /// Execute a request the caller must retain to reconcile or retry its outcome.
    async fn execute_borrowed(
        &self,
        request: &SessionStorageRequest,
    ) -> Result<SessionStorageResponse> {
        self.execute(request.clone()).await
    }

    #[cfg(unix)]
    fn supports_resume_prefix(&self) -> bool {
        false
    }

    /// Only a live writer can confirm that a private local prefix matches
    /// the start of the leased conversation. Other backends ignore the hint.
    #[cfg(unix)]
    async fn execute_resume_with_prefix(
        &self,
        request: SessionStorageRequest,
        _candidate: resume_prefix::LocalPrefix,
    ) -> Result<SessionStorageResponse> {
        self.execute(request).await
    }

    /// A local hint for a committed-turn read, never an authority. Implementations
    /// must return the same durable, redacted state as an unconditional read.
    async fn execute_with_history(
        &self,
        request: SessionStorageRequest,
        _local: &[CanonicalMessage],
    ) -> Result<SessionStorageResponse> {
        self.execute(request).await
    }

    fn execute_blocking(&self, request: SessionStorageRequest) -> Result<SessionStorageResponse>;

    /// Blocking counterpart for the display worker's pinned conversation read.
    fn execute_blocking_with_history(
        &self,
        request: SessionStorageRequest,
        _local: &[CanonicalMessage],
    ) -> Result<SessionStorageResponse> {
        self.execute_blocking(request)
    }
}
