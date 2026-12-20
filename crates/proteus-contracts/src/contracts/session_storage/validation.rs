use super::*;
use crate::storage::journal::{JOURNAL_SCHEMA_VERSION, JournalEntry};

pub(super) fn validate_additional_request(request: &SessionStorageRequest) -> Result<()> {
    match request {
        SessionStorageRequest::CheckWorkspace { workspace_path, .. } => ensure!(
            workspace_path.is_absolute(),
            "storage workspace health requires an absolute workspace path"
        ),
        SessionStorageRequest::CompareSnapshots { snapshot, prefix } => {
            validate_snapshot(snapshot)?;
            validate_snapshot(prefix)?;
            ensure!(
                snapshot.session == prefix.session,
                "storage snapshot comparison crosses sessions"
            );
        }
        SessionStorageRequest::ReadRecords {
            snapshot,
            after_seq,
            ..
        }
        | SessionStorageRequest::ReadDisplayRecords {
            snapshot,
            after_seq,
            ..
        } => {
            validate_snapshot(snapshot)?;
            ensure!(
                *after_seq <= snapshot.revision.session_seq,
                "storage record cursor exceeds its snapshot"
            );
        }
        SessionStorageRequest::ReadConversation { snapshot, point } => {
            validate_snapshot(snapshot)?;
            if let StorageHistoryPoint::Revision { history_revision } = point {
                ensure!(
                    *history_revision <= snapshot.revision.history_revision,
                    "requested history revision exceeds its snapshot"
                );
            }
        }
        SessionStorageRequest::ReadCache {
            session,
            source: Some(source),
            ..
        }
        | SessionStorageRequest::ReadDisplayTail {
            session,
            source: Some(source),
        } => {
            validate_snapshot(source)?;
            ensure!(
                *session == source.session,
                "storage cache source belongs to another session"
            );
        }
        SessionStorageRequest::WriteCache {
            session,
            source,
            value,
            ..
        } => {
            validate_snapshot(source)?;
            ensure!(
                *session == source.session,
                "storage cache source belongs to another session"
            );
            serde_json::to_writer(ByteCounter::new(SESSION_STORAGE_MAX_CACHE_BYTES), value)?;
        }
        SessionStorageRequest::ReadBlobByHash {
            sha256, max_bytes, ..
        } => {
            ensure!(
                *max_bytes <= SESSION_STORAGE_MAX_BLOB_BYTES,
                "storage blob read budget is too large"
            );
            ensure!(
                sha256.len() == 64 && sha256.bytes().all(|byte| byte.is_ascii_hexdigit()),
                "invalid storage blob digest"
            );
        }
        _ => {}
    }
    Ok(())
}

impl StorageCommit {
    /// Bind a direct ACK or a recovered CommitStatus to the original write.
    pub fn validate_acknowledgement(&self, ack: &StorageCommitAck) -> Result<()> {
        validate_ack(&self.lease.session, self.operation_id, ack)?;
        ensure!(
            ack.record.session_seq
                == self
                    .expected
                    .session_seq
                    .checked_add(1)
                    .ok_or_else(|| anyhow::anyhow!("storage sequence overflow"))?,
            "storage commit acknowledged the wrong sequence"
        );
        ensure!(
            ack.record.execution_id == self.attribution.execution_id
                && ack.record.thread_id == self.attribution.thread_id
                && ack.record.turn_id == self.attribution.turn_id,
            "storage commit changed attribution"
        );
        ensure!(
            ack.record.timestamp_ms == self.timestamp_ms
                && ack.record.entry.kind() == self.entry.kind(),
            "storage commit changed record identity"
        );
        let before = self.expected.history_revision;
        let after = ack.revision.history_revision;
        let valid_revision = match &self.entry {
            JournalEntry::HistoryMutated(mutation) => after == mutation.new_revision,
            // A checkpoint may already bind the tool call to a history slot.
            JournalEntry::ToolResultRecorded(_) => {
                (before..=before.saturating_add(1)).contains(&after)
            }
            // Settlement can add several previously recorded tool effects.
            JournalEntry::TurnSettled(_) => (before..=ack.record.session_seq).contains(&after),
            _ => after == before,
        };
        ensure!(
            valid_revision,
            "storage commit acknowledged the wrong history revision"
        );
        Ok(())
    }
}

impl SessionStorageRequest {
    /// Validate the discriminant and binding of an untrusted process result.
    /// Canonical journal lifecycle validation remains a separate semantic fold.
    pub fn validate_response(&self, response: &SessionStorageResponse) -> Result<()> {
        match (self, response) {
            (
                Self::ReadDisplayTail { session, source },
                SessionStorageResponse::DisplayTail {
                    records,
                    source_matches,
                },
            ) => {
                ensure!(
                    !source_matches || (source.is_some() && records.is_empty()),
                    "storage display tail claimed an unspecified source"
                );
                ensure!(
                    records.len() <= SESSION_STORAGE_MAX_DISPLAY_TAIL_RECORDS,
                    "storage display tail exceeds its record budget"
                );
                let mut sequence = 0;
                for record in records {
                    ensure!(
                        record.session_id == session.session_id
                            && record.schema_version == JOURNAL_SCHEMA_VERSION
                            && record.session_seq > sequence
                            && record.entry.kind().is_display_record(),
                        "invalid provisional storage display record"
                    );
                    sequence = record.session_seq;
                }
                serde_json::to_writer(ByteCounter::new(SESSION_STORAGE_PAGE_BYTE_BUDGET), records)?;
            }
            (
                Self::Create {
                    workspace_path,
                    session_id,
                    parent_session_id,
                    ..
                },
                SessionStorageResponse::Session { descriptor },
            ) => {
                validate_descriptor(descriptor)?;
                ensure!(
                    descriptor.session.session_id == *session_id
                        && descriptor.parent_session_id == *parent_session_id,
                    "storage returned a different created session"
                );
                ensure!(
                    descriptor.workspace_path == *workspace_path,
                    "storage returned a different workspace"
                );
            }
            (Self::Open { .. }, SessionStorageResponse::Session { descriptor }) => {
                validate_descriptor(descriptor)?
            }
            (Self::Describe { session }, SessionStorageResponse::Session { descriptor }) => {
                validate_descriptor(descriptor)?;
                ensure!(
                    descriptor.session == *session,
                    "storage descriptor belongs to another session"
                );
            }
            (Self::List { workspace_path, .. }, SessionStorageResponse::Sessions { sessions }) => {
                validate_catalog(
                    sessions,
                    |entry| &entry.descriptor,
                    workspace_path.as_deref(),
                    "storage catalog contains duplicate sessions",
                    "storage catalog returned another workspace",
                )?
            }
            (
                Self::ListCandidates { workspace_path, .. },
                SessionStorageResponse::Candidates { sessions },
            ) => validate_catalog(
                sessions,
                |entry| entry,
                workspace_path.as_deref(),
                "storage candidates contain duplicate sessions",
                "storage candidate belongs to another workspace",
            )?,
            (
                Self::CheckWorkspace { workspace_path, .. },
                SessionStorageResponse::Candidates { sessions },
            ) => validate_catalog(
                sessions,
                |entry| entry,
                Some(workspace_path),
                "storage workspace health contains duplicate sessions",
                "storage workspace health returned another workspace",
            )?,
            (Self::AcquireWriter { session }, SessionStorageResponse::Writer { lease, .. }) => {
                ensure!(
                    lease.session == *session,
                    "writer lease belongs to another session"
                );
            }
            (Self::Commit { commit }, SessionStorageResponse::Committed { ack }) => {
                commit.validate_acknowledgement(ack)?;
            }
            (
                Self::CommitStatus {
                    session,
                    operation_id,
                },
                SessionStorageResponse::CommitStatus { ack },
            ) => {
                if let Some(ack) = ack {
                    validate_ack(session, *operation_id, ack)?;
                }
            }
            (Self::OpenSnapshot { session }, SessionStorageResponse::Snapshot { snapshot }) => {
                validate_snapshot(snapshot)?;
                ensure!(
                    snapshot.session == *session,
                    "snapshot belongs to another session"
                );
            }
            (
                Self::OpenDisplaySnapshot { session },
                SessionStorageResponse::DisplaySnapshot { projection },
            ) => {
                if let Some(StorageDisplaySnapshot { snapshot, state }) = projection {
                    validate_snapshot(snapshot)?;
                    ensure!(
                        snapshot.session == *session
                            && state.conversation.revision == snapshot.revision
                            && state.usage.session_id == session.session_id
                            && state.usage.revision <= snapshot.revision.session_seq,
                        "display projection escaped its committed prefix"
                    );
                    serde_json::to_writer(
                        ByteCounter::new(SESSION_STORAGE_MAX_DISPLAY_STATE_BYTES),
                        state,
                    )?;
                }
            }
            (
                Self::ReadRecords {
                    snapshot,
                    after_seq,
                    limit,
                }
                | Self::ReadDisplayRecords {
                    snapshot,
                    after_seq,
                    limit,
                },
                SessionStorageResponse::Records { page },
            ) => {
                ensure!(
                    page.snapshot == *snapshot,
                    "storage changed the fixed record snapshot"
                );
                ensure!(
                    page.records.len() <= *limit as usize,
                    "storage exceeded record page bound"
                );
                let byte_budget = if page.records.len() == 1 {
                    SESSION_STORAGE_MAX_RECORD_BYTES
                } else {
                    SESSION_STORAGE_PAGE_BYTE_BUDGET
                };
                let mut counter = ByteCounter::new(byte_budget);
                for record in &page.records {
                    serde_json::to_writer(&mut counter, record)?;
                }
                let display_only = matches!(self, Self::ReadDisplayRecords { .. });
                let mut sequence = *after_seq;
                for record in &page.records {
                    ensure!(
                        record.session_id == snapshot.session.session_id
                            && record.schema_version == JOURNAL_SCHEMA_VERSION
                            && record.session_seq > sequence
                            && record.session_seq <= snapshot.revision.session_seq
                            && if display_only {
                                record.entry.kind().is_display_record()
                            } else {
                                record.session_seq - sequence == 1
                            },
                        "storage record page escaped its committed prefix"
                    );
                    sequence = record.session_seq;
                }
                let next = (sequence < snapshot.revision.session_seq
                    && (!display_only || page.next_after_seq.is_some()))
                .then_some(sequence);
                ensure!(
                    page.next_after_seq == next && (next.is_none() || !page.records.is_empty()),
                    "storage record cursor does not advance"
                );
            }
            (Self::CompareSnapshots { .. }, SessionStorageResponse::SnapshotPrefix { .. }) => {}
            (
                Self::ReadConversation { snapshot, point },
                SessionStorageResponse::Conversation { conversation },
            ) => {
                ensure!(
                    conversation.revision.session_seq <= snapshot.revision.session_seq
                        && conversation.revision.history_revision
                            <= snapshot.revision.history_revision,
                    "conversation escaped its committed prefix"
                );
                match point {
                    StorageHistoryPoint::Current => ensure!(
                        conversation.revision == snapshot.revision,
                        "storage changed current conversation revision"
                    ),
                    StorageHistoryPoint::Revision { history_revision } => ensure!(
                        conversation.revision.history_revision == *history_revision,
                        "storage returned another history revision"
                    ),
                    StorageHistoryPoint::BeforeReplacement { .. } => {
                        ensure!(
                            conversation.revision.session_seq < snapshot.revision.session_seq
                                && conversation.revision.history_revision
                                    < snapshot.revision.history_revision,
                            "storage did not return a pre-replacement snapshot"
                        );
                    }
                }
            }
            (Self::ReadUsage { snapshot }, SessionStorageResponse::Usage { usage }) => {
                ensure!(
                    usage.session_id == snapshot.session.session_id
                        && usage.revision <= snapshot.revision.session_seq,
                    "usage escaped its committed prefix"
                );
            }
            (Self::Resume { lease }, SessionStorageResponse::Resumed { state }) => {
                ensure!(
                    state.usage.session_id == lease.session.session_id
                        && state.usage.revision <= state.conversation.revision.session_seq,
                    "resume facts belong to another session or prefix"
                );
            }
            (Self::ReadCommittedTurn { .. }, SessionStorageResponse::CommittedTurn { .. }) => {}
            (
                Self::ReadExecutionState { .. },
                SessionStorageResponse::ExecutionState { model_steps, .. },
            ) => {
                if let Some(steps) = model_steps {
                    ensure!(
                        steps.len() <= crate::contracts::MAX_MODEL_STEPS
                            && steps.values().all(|s| s.valid()),
                        "invalid step usage in execution state"
                    );
                }
            }
            (
                Self::ReadModelContextBeforeTurn { .. }
                | Self::ReadWriterModelContextBeforeTurn { .. },
                SessionStorageResponse::ModelContext { .. },
            ) => {}
            (
                Self::ReadMetadata { .. }
                | Self::CompareExchangeMetadata { .. }
                | Self::CompareExchangeSessionMetadata { .. },
                SessionStorageResponse::Metadata { document },
            ) => {
                if let Self::CompareExchangeMetadata { value, .. }
                | Self::CompareExchangeSessionMetadata { value, .. } = self
                {
                    ensure!(
                        document.as_ref().map(|document| &document.value) == value.as_ref(),
                        "storage metadata ACK changed the committed value"
                    );
                }
                if let Some(document) = document {
                    ensure!(
                        !document.etag.is_empty(),
                        "storage metadata has no revision"
                    );
                    ensure!(
                        metadata_value_fits(&document.value)?,
                        "storage metadata response is too large"
                    );
                }
            }
            (Self::ReadCache { .. }, SessionStorageResponse::Metadata { document }) => {
                if let Some(document) = document {
                    ensure!(!document.etag.is_empty(), "storage cache has no revision");
                    serde_json::to_writer(
                        ByteCounter::new(SESSION_STORAGE_MAX_CACHE_BYTES),
                        &document.value,
                    )?;
                }
            }
            (Self::WriteCache { value, .. }, response) => {
                response.validate_cache_write_ack(|| storage_value_etag(value))?;
            }
            (
                Self::InspectAttachmentRetention { session },
                SessionStorageResponse::AttachmentRetention { report },
            ) => report.validate_for(session)?,
            (Self::PutBlob { expected, .. }, SessionStorageResponse::Blob { blob, .. }) => {
                ensure!(blob == expected, "storage returned another blob")
            }
            (
                Self::ReadBlobByHash {
                    sha256, max_bytes, ..
                },
                SessionStorageResponse::BlobData { blob, data_base64 },
            ) => {
                ensure!(
                    blob.sha256 == *sha256 && blob.bytes <= *max_bytes,
                    "storage blob escaped its requested digest or byte budget"
                );
                ensure!(
                    data_base64.len() as u64 <= max_bytes.div_ceil(3) * 4,
                    "storage blob encoding escaped its byte budget"
                );
            }
            (
                Self::ReadBlob { blob: expected, .. },
                SessionStorageResponse::BlobData { blob, data_base64 },
            ) => {
                ensure!(blob == expected, "storage returned another blob");
                ensure!(
                    data_base64.len() as u64 <= SESSION_STORAGE_MAX_BLOB_BYTES.div_ceil(3) * 4,
                    "storage blob response is too large"
                );
            }
            (
                Self::ReleaseWriter { .. }
                | Self::HibernateWriter { .. }
                | Self::ReleaseSnapshot { .. }
                | Self::Delete { .. }
                | Self::DeleteClosed { .. },
                SessionStorageResponse::Done,
            ) => {}
            _ => anyhow::bail!("storage response does not match the requested operation"),
        }
        Ok(())
    }
}

impl SessionStorageResponse {
    /// Check the response to a source-bound cache write against its canonical digest.
    /// A stale source does not return an ETag and does not require one to be computed.
    pub fn validate_cache_write_ack(
        &self,
        expected: impl FnOnce() -> Result<String>,
    ) -> Result<()> {
        let Self::CacheWritten { etag } = self else {
            anyhow::bail!("storage response does not match the requested operation");
        };
        if let Some(etag) = etag {
            ensure!(
                *etag == expected()?,
                "storage cache ACK differs from the requested projection"
            );
        }
        Ok(())
    }
}

fn validate_catalog<T>(
    rows: &[T],
    descriptor: impl Fn(&T) -> &StorageSessionDescriptor,
    workspace: Option<&std::path::Path>,
    duplicate: &'static str,
    wrong_workspace: &'static str,
) -> Result<()> {
    // Keep tiny catalogs allocation-free. For longer decoded responses,
    // bound the initial reservation even if the remaining rows are invalid.
    const SMALL: usize = 8;
    let mut identities = std::collections::HashSet::new();
    for (i, row) in rows.iter().enumerate() {
        let current = descriptor(row);
        validate_descriptor(current)?;
        let unique = if i < SMALL {
            !rows[..i]
                .iter()
                .any(|prior| descriptor(prior).session == current.session)
        } else {
            if i == SMALL {
                identities.reserve(rows.len().min(128));
                identities.extend(rows[..i].iter().map(|prior| &descriptor(prior).session));
            }
            identities.insert(&current.session)
        };
        ensure!(unique, duplicate);
        if let Some(workspace) = workspace {
            ensure!(current.workspace_path == workspace, wrong_workspace);
        }
    }
    Ok(())
}

fn validate_descriptor(descriptor: &StorageSessionDescriptor) -> Result<()> {
    ensure!(
        !descriptor.session.key.trim().is_empty(),
        "storage session locator is empty"
    );
    ensure!(
        descriptor.parent_session_id != Some(descriptor.session.session_id),
        "storage session is its own parent"
    );
    Ok(())
}

fn validate_snapshot(snapshot: &StorageSnapshot) -> Result<()> {
    ensure!(
        !snapshot.snapshot_id.trim().is_empty(),
        "storage snapshot id is empty"
    );
    ensure!(
        snapshot.content_sha256.len() == 64
            && snapshot
                .content_sha256
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit()),
        "storage snapshot fingerprint is invalid"
    );
    Ok(())
}

fn validate_ack(
    session: &SessionLocator,
    operation_id: RecordId,
    ack: &StorageCommitAck,
) -> Result<()> {
    ensure!(
        ack.operation_id == operation_id
            && ack.record.record_id == operation_id
            && ack.record.session_id == session.session_id,
        "storage acknowledged another operation"
    );
    ensure!(
        ack.record.schema_version == JOURNAL_SCHEMA_VERSION
            && ack.record.session_seq == ack.revision.session_seq
            && ack.record.session_seq > 0,
        "storage ACK has an invalid committed record"
    );
    Ok(())
}

// Use the same compact formatter as to_vec, and preserve post-serialization validation.
pub(super) fn metadata_value_fits(value: &serde_json::Value) -> serde_json::Result<bool> {
    struct Budget(Option<usize>);
    impl std::io::Write for Budget {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self
                .0
                .and_then(|remaining| remaining.checked_sub(bytes.len()));
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut budget = Budget(Some(SESSION_STORAGE_MAX_METADATA_BYTES));
    serde_json::to_writer(&mut budget, value)?;
    Ok(budget.0.is_some())
}

/// Count encoded payload bytes without allocating a second copy of record data.
struct ByteCounter {
    remaining: usize,
}

impl ByteCounter {
    fn new(limit: usize) -> Self {
        Self { remaining: limit }
    }
}

impl std::io::Write for ByteCounter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.remaining {
            return Err(std::io::Error::other(
                "storage record page exceeds its byte budget",
            ));
        }
        self.remaining -= bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
