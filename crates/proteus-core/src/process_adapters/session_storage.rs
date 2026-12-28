//! Callback-free persistence service selected by the host configuration.
use std::{borrow::Cow, path::Path};

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::Value;

use crate::contracts::{
    SESSION_STORAGE_USAGE_SUMMARY_FEATURE, StorageCommit, StorageCommitAck,
    StorageRecordAttribution, StorageRevision, StorageSnapshot, UsageSummary, UsageSummaryQuery,
    UsageSummaryReply,
};
use crate::domain::{RecordId, SessionId};
use proteus_contracts::standard_process_authority::SESSION_STORAGE_COMMIT_PREFIX_FEATURE;
use proteus_contracts::standard_process_authority::SESSION_STORAGE_COMPACT_COMMIT_ACK_FEATURE;
use proteus_contracts::storage::journal::{
    HistoryMutated, HistoryMutationKind, JournalEntry, JournalRecord,
};

use crate::contracts::{
    PROCESS_SESSION_STORAGE_CONTRACT_VERSION, PROCESS_SESSION_STORAGE_EXECUTE_METHOD,
    SESSION_STORAGE_ATTACHMENT_RETENTION_FEATURE, SESSION_STORAGE_CHECKPOINT_REBASE_FEATURE,
    SESSION_STORAGE_CHECKPOINT_SUFFIX_FEATURE, SESSION_STORAGE_DELETE_CLOSED_FEATURE,
    SESSION_STORAGE_DISPLAY_PROJECTION_FEATURE, SESSION_STORAGE_DISPLAY_TAIL_FEATURE,
    SESSION_STORAGE_MODEL_REQUEST_SUMMARY_FEATURE, SESSION_STORAGE_WORKSPACE_HEALTH_FEATURE,
    SessionStorage, SessionStorageFailure, SessionStorageRequest, SessionStorageResponse,
};

mod history_match;
mod paged_resume;
mod record_page;
use crate::model_standard::CanonicalMessage;
use history_match::Candidate;

use super::{
    ProcessExportClient, ProcessExportConfig, ProcessInvocationError, ProcessInvocationFailure,
};

const DEFAULT_TIMEOUT_MS: u64 = 30_000;
// Cold snapshots and hibernated writers can require a complete journal fold
// inside one call. Leave time for paging under Desktop's startup window.
const JOURNAL_RECOVERY_TIMEOUT_MS: u64 = 240_000;

pub struct ProcessSessionStorage {
    client: ProcessExportClient,
    recovery_client: ProcessExportClient,
}

impl ProcessSessionStorage {
    pub fn new(config: ProcessExportConfig, workspace: &Path) -> Result<Self> {
        let recovery_timeout = config.timeout(JOURNAL_RECOVERY_TIMEOUT_MS);
        let client = ProcessExportClient::connect(
            "session_storage",
            PROCESS_SESSION_STORAGE_CONTRACT_VERSION,
            config,
            workspace,
            DEFAULT_TIMEOUT_MS,
        )?;
        let recovery_client = client.with_timeout(recovery_timeout);
        Ok(Self {
            client,
            recovery_client,
        })
    }

    fn client_for(&self, request: &SessionStorageRequest) -> &ProcessExportClient {
        if recovery_operation(request).is_some() {
            &self.recovery_client
        } else {
            &self.client
        }
    }

    async fn execute_request(
        &self,
        mut request: Cow<'_, SessionStorageRequest>,
    ) -> Result<SessionStorageResponse> {
        let client = self.client_for(&request);
        let method = PROCESS_SESSION_STORAGE_EXECUTE_METHOD;
        if let Some(resume) = paged_resume::Resume::prepare(client, &request)? {
            return read_pages(client, resume).await;
        }
        let response = if let SessionStorageRequest::Commit { commit } = request.as_ref() {
            let request = request.as_ref();
            request.validate()?;
            let compact = if client.supports_feature(SESSION_STORAGE_COMMIT_PREFIX_FEATURE) {
                prefix_request(request, commit)
            } else {
                None
            };
            let mut reply = None;
            if let Some((params, digest)) = compact {
                let value: Value = client
                    .invoke(method, &params)
                    .await
                    .map_err(|error| storage_failure(error, request))?;
                // A miss is a pre-admission response only. Retry with the
                // original operation ID, so even a lost ACK stays idempotent.
                if value != serde_json::json!({"result":"prefix_miss"}) {
                    reply = Some(decode_commit_response(
                        client,
                        commit,
                        value,
                        Some(&digest),
                    )?);
                }
            }
            if let Some(response) = reply {
                response
            } else {
                let value = client
                    .invoke(method, request)
                    .await
                    .map_err(|error| storage_failure(error, request))?;
                decode_commit_response(client, commit, value, None)?
            }
        } else {
            let params = encode_request(&mut request, |request| client.encode(method, request))?;
            client
                .invoke_value(method, params)
                .await
                .map_err(|error| storage_failure(error, &request))?
        };
        request.validate_response(&response)?;
        Ok(response)
    }
}

async fn read_pages(
    client: &ProcessExportClient,
    mut resume: paged_resume::Resume<'_>,
) -> Result<SessionStorageResponse> {
    loop {
        let reply = client
            .invoke_value(PROCESS_SESSION_STORAGE_EXECUTE_METHOD, resume.params())
            .await;
        if let Some(response) = resume.accept(reply)? {
            return Ok(response);
        }
    }
}

fn encode_request(
    request: &mut Cow<'_, SessionStorageRequest>,
    encode: impl FnOnce(&SessionStorageRequest) -> Result<Value>,
) -> Result<Value> {
    request.validate()?;
    // An owned PutBlob needs only its expected receipt after dispatch.
    // A borrowed request may still be needed for retry/reconciliation.
    let data = match request {
        Cow::Owned(SessionStorageRequest::PutBlob { data_base64, .. }) => {
            Some(std::mem::take(data_base64))
        }
        _ => None,
    };
    let mut params = encode(request)?;
    if let Some(data) = data {
        let field = params.get_mut("data_base64").ok_or_else(|| {
            anyhow::anyhow!("serialized storage blob write has no data_base64 field")
        })?;
        *field = Value::String(data);
    }
    Ok(params)
}

#[async_trait]
impl SessionStorage for ProcessSessionStorage {
    fn supports_usage_summary(&self) -> bool {
        self.client
            .supports_feature(SESSION_STORAGE_USAGE_SUMMARY_FEATURE)
    }

    fn read_usage_summary_blocking(
        &self,
        snapshot: &StorageSnapshot,
        query: &UsageSummaryQuery,
    ) -> Result<UsageSummary> {
        ensure!(
            self.supports_usage_summary(),
            "storage usage summaries were not negotiated"
        );
        query.validate()?;
        let request = SessionStorageRequest::ReadUsage {
            snapshot: snapshot.clone(),
        };
        request.validate()?;
        let client = self.client_for(&request);
        let method = PROCESS_SESSION_STORAGE_EXECUTE_METHOD;
        let mut params = client.encode(method, &request)?;
        params["summary"] = serde_json::to_value(query)?;
        let reply: UsageSummaryReply = client
            .invoke_blocking_value(method, params)
            .map_err(|error| storage_failure(error, &request))?;
        reply.checked(snapshot, query)
    }

    fn supports_model_request_summary(&self) -> bool {
        self.client
            .supports_feature(SESSION_STORAGE_MODEL_REQUEST_SUMMARY_FEATURE)
    }

    fn supports_checkpoint_suffix(&self) -> bool {
        self.client
            .supports_feature(SESSION_STORAGE_CHECKPOINT_SUFFIX_FEATURE)
    }

    fn supports_checkpoint_rebase(&self) -> bool {
        self.client
            .supports_feature(SESSION_STORAGE_CHECKPOINT_REBASE_FEATURE)
    }

    fn supports_display_projection(&self) -> bool {
        self.client
            .supports_feature(SESSION_STORAGE_DISPLAY_PROJECTION_FEATURE)
    }

    fn supports_display_tail(&self) -> bool {
        self.client
            .supports_feature(SESSION_STORAGE_DISPLAY_TAIL_FEATURE)
    }

    fn supports_workspace_health(&self) -> bool {
        self.client
            .supports_feature(SESSION_STORAGE_WORKSPACE_HEALTH_FEATURE)
    }

    fn supports_attachment_retention(&self) -> bool {
        self.client
            .supports_feature(SESSION_STORAGE_ATTACHMENT_RETENTION_FEATURE)
    }

    fn supports_delete_closed(&self) -> bool {
        self.client
            .supports_feature(SESSION_STORAGE_DELETE_CLOSED_FEATURE)
    }

    #[cfg(unix)]
    fn supports_resume_prefix(&self) -> bool {
        self.client.supports_feature(
            proteus_contracts::standard_process_authority::SESSION_STORAGE_PREFIX_RESUME_FEATURE,
        )
    }

    #[cfg(unix)]
    async fn execute_resume_with_prefix(
        &self,
        request: SessionStorageRequest,
        candidate: proteus_contracts::contracts::session_storage::resume_prefix::LocalPrefix,
    ) -> Result<SessionStorageResponse> {
        let client = self.client_for(&request);
        if self.supports_resume_prefix()
            && let Some(mut resume) = paged_resume::Resume::prepare(client, &request)?
        {
            resume.candidate = Some(candidate);
            return read_pages(client, resume).await;
        }
        drop(candidate);
        self.execute(request).await
    }

    async fn execute_with_history(
        &self,
        request: SessionStorageRequest,
        local: &[CanonicalMessage],
    ) -> Result<SessionStorageResponse> {
        let client = self.client_for(&request);
        let Some((params, candidate)) = Candidate::prepare(client, &request, local)? else {
            return self.execute(request).await;
        };
        let value = client
            .invoke_value(PROCESS_SESSION_STORAGE_EXECUTE_METHOD, params)
            .await
            .map_err(|error| storage_failure(error, &request))?;
        candidate.decode(&request, value)
    }

    fn execute_blocking_with_history(
        &self,
        request: SessionStorageRequest,
        local: &[CanonicalMessage],
    ) -> Result<SessionStorageResponse> {
        let client = self.client_for(&request);
        let Some((params, candidate)) = Candidate::prepare(client, &request, local)? else {
            return self.execute_blocking(request);
        };
        let value = client
            .invoke_blocking_value(PROCESS_SESSION_STORAGE_EXECUTE_METHOD, params)
            .map_err(|error| storage_failure(error, &request))?;
        candidate.decode(&request, value)
    }

    async fn execute(&self, request: SessionStorageRequest) -> Result<SessionStorageResponse> {
        self.execute_request(Cow::Owned(request)).await
    }

    async fn execute_borrowed(
        &self,
        request: &SessionStorageRequest,
    ) -> Result<SessionStorageResponse> {
        self.execute_request(Cow::Borrowed(request)).await
    }

    fn execute_blocking(
        &self,
        mut request: SessionStorageRequest,
    ) -> Result<SessionStorageResponse> {
        request.validate()?;
        if let SessionStorageRequest::WriteCache { value, .. } = &mut request {
            // After validation, only a positive ACK needs the original value's digest.
            let value = value.take();
            let method = PROCESS_SESSION_STORAGE_EXECUTE_METHOD;
            let client = self.client_for(&request);
            let mut params = client.encode(method, &request)?;
            let slot = params.get_mut("value").ok_or_else(|| {
                anyhow::anyhow!("serialized storage cache write has no value field")
            })?;
            let etag = crate::contracts::storage_value_etag(&value)?;
            *slot = value;
            let response: SessionStorageResponse = client
                .invoke_blocking_value(method, params)
                .map_err(|error| storage_failure(error, &request))?;
            response.validate_cache_write_ack(|| Ok(etag))?;
            return Ok(response);
        }
        let client = self.client_for(&request);
        let method = PROCESS_SESSION_STORAGE_EXECUTE_METHOD;
        if let Some(mut resume) = paged_resume::Resume::prepare(client, &request)? {
            loop {
                let reply = client.invoke_blocking_value(method, resume.params());
                if let Some(response) = resume.accept(reply)? {
                    return Ok(response);
                }
            }
        }
        let response = if let SessionStorageRequest::Commit { commit } = &request {
            let value = client
                .invoke_blocking(method, &request)
                .map_err(|error| storage_failure(error, &request))?;
            decode_commit_response(client, commit, value, None)?
        } else if matches!(
            request,
            SessionStorageRequest::ReadRecords { .. }
                | SessionStorageRequest::ReadDisplayRecords { .. }
        ) {
            client
                .invoke_blocking_with(method, &request, record_page::decode)
                .map_err(|error| storage_failure(error, &request))?
        } else {
            client
                .invoke_blocking(method, &request)
                .map_err(|error| storage_failure(error, &request))?
        };
        request.validate_response(&response)?;
        Ok(response)
    }
}

// Keep the small mutable suffix. The service must reconstruct the exact
// submitted entry from its leased projection before it may admit the write.
fn prefix_request(
    request: &SessionStorageRequest,
    commit: &StorageCommit,
) -> Option<(Value, String)> {
    const MIN_PREFIX_ENTRY_BYTES: usize = 64 * 1024;
    let (messages, path) = match &commit.entry {
        JournalEntry::HistoryMutated(change)
            if change.mutation == HistoryMutationKind::Checkpoint
                && change.compaction.is_none() =>
        {
            let count = change.messages.len().checked_sub(2)?;
            if count < 8
                || crate::json_size::encoded_len(&commit.entry, MIN_PREFIX_ENTRY_BYTES - 1)
                    .is_some()
            {
                return None;
            }
            // Count at most one small prefix to decide eligibility, then hash
            // the same original compact JSON directly without buffering it.
            let digest = crate::digest_hex::json_sha256_hex(&commit.entry).ok()?;
            return Some((
                checkpoint_prefix_params(commit, change, count, &digest)?,
                digest,
            ));
        }
        JournalEntry::ModelRequestRecorded(model) => (
            &model.request.messages,
            "/commit/entry/payload/request/messages",
        ),
        _ => return None,
    };
    let count = messages.len().checked_sub(2)?;
    if count < 8 {
        return None;
    }
    let bytes = serde_json::to_vec(&commit.entry).ok()?;
    if bytes.len() < MIN_PREFIX_ENTRY_BYTES {
        return None;
    }
    let digest = crate::digest_hex::sha256(&bytes);
    drop(bytes);
    let mut params = serde_json::to_value(request).ok()?;
    // Providers may splice small instructions into the conversation.
    // Refer to the immutable rows by ID, leaving user input and the current
    // sample in place. Any substituted content forces a full resubmission.
    let mut references = Vec::new();
    let rows = params
        .pointer_mut(path)?
        .as_array_mut()?
        .drain(..)
        .enumerate()
        .filter_map(|(index, row)| {
            let msg = &messages[index];
            if index < count && msg.role != crate::model_standard::MessageRole::User {
                references.push((index, msg.id));
                None
            } else {
                Some(row)
            }
        })
        .collect::<Vec<_>>();
    if references.is_empty() {
        return None;
    }
    *params.pointer_mut(path)?.as_array_mut()? = rows;
    params["prefix"] = serde_json::json!({"references":references,"entry_sha256":digest});
    Some((params, digest))
}

fn checkpoint_prefix_params(
    commit: &StorageCommit,
    change: &HistoryMutated,
    prefix_rows: usize,
    digest: &str,
) -> Option<Value> {
    use serde::Serialize;
    struct References<'a>(&'a [CanonicalMessage]);
    impl Serialize for References<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            serializer.collect_seq(
                self.0
                    .iter()
                    .enumerate()
                    .map(|(index, row)| (index, row.id)),
            )
        }
    }
    #[derive(Serialize)]
    struct Prefix<'a> {
        references: References<'a>,
        entry_sha256: &'a str,
    }
    let StorageCommit {
        lease,
        operation_id,
        expected,
        timestamp_ms,
        attribution,
        entry: _,
    } = commit;
    let HistoryMutated {
        previous_revision,
        new_revision,
        mutation,
        messages,
        compaction,
        tool_results,
    } = change;
    let (prefix, suffix) = messages.split_at(prefix_rows);
    let mut params = serde_json::to_value(SessionStorageRequest::Commit {
        commit: StorageCommit {
            lease: lease.clone(),
            operation_id: *operation_id,
            expected: *expected,
            timestamp_ms: *timestamp_ms,
            attribution: *attribution,
            entry: JournalEntry::HistoryMutated(HistoryMutated {
                previous_revision: *previous_revision,
                new_revision: *new_revision,
                mutation: *mutation,
                // Just the final two rows, whose bodies are Arc-backed.
                messages: suffix.to_vec(),
                compaction: compaction.clone(),
                tool_results: Vec::new(),
            }),
        },
    })
    .ok()?;
    // The binding arguments may themselves be large. Encode them by reference
    // rather than cloning them into the temporary commit above.
    if !tool_results.is_empty() {
        *params.pointer_mut("/commit/entry/payload/tool_results")? =
            serde_json::to_value(tool_results).ok()?;
    }
    params["prefix"] = serde_json::to_value(Prefix {
        references: References(prefix),
        entry_sha256: digest,
    })
    .ok()?;
    Some(params)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UnchangedCommitAck {
    operation_id: RecordId,
    revision: StorageRevision,
    schema_version: u32,
    record_id: RecordId,
    session_seq: u64,
    timestamp_ms: i64,
    session_id: SessionId,
    attribution: StorageRecordAttribution,
    entry_sha256: String,
}

impl UnchangedCommitAck {
    fn restore(
        self,
        commit: &StorageCommit,
        expected: Option<&str>,
    ) -> Result<SessionStorageResponse> {
        // The worker authenticates which entry was stored. Comparing the exact
        // serialization also covers normalization when decoding the input.
        ensure!(
            match expected {
                Some(digest) => self.entry_sha256 == digest,
                None => self.entry_sha256 == crate::digest_hex::json_sha256_hex(&commit.entry)?,
            },
            "compact storage ACK entry differs from the submitted entry"
        );
        Ok(SessionStorageResponse::Committed {
            ack: StorageCommitAck {
                operation_id: self.operation_id,
                revision: self.revision,
                record: JournalRecord {
                    schema_version: self.schema_version,
                    record_id: self.record_id,
                    session_seq: self.session_seq,
                    timestamp_ms: self.timestamp_ms,
                    session_id: self.session_id,
                    execution_id: self.attribution.execution_id,
                    thread_id: self.attribution.thread_id,
                    turn_id: self.attribution.turn_id,
                    entry: commit.entry.clone(),
                },
            },
        })
    }
}

fn decode_commit_response(
    client: &ProcessExportClient,
    commit: &StorageCommit,
    mut value: Value,
    expected: Option<&str>,
) -> Result<SessionStorageResponse> {
    if let Some(result) = value.as_object_mut()
        && result.get("result").and_then(Value::as_str) == Some("committed_unchanged")
    {
        ensure!(
            client.supports_feature(SESSION_STORAGE_COMPACT_COMMIT_ACK_FEATURE),
            "unnegotiated compact storage ACK"
        );
        result.remove("result");
        let ack = serde_json::from_value::<UnchangedCommitAck>(value)
            .context("invalid compact storage ACK")?;
        return ack.restore(commit, expected);
    }
    serde_json::from_value(value).map_err(|source| {
        client.reset();
        anyhow::Error::from(source).context("invalid storage commit response")
    })
}

fn recovery_operation(request: &SessionStorageRequest) -> Option<&'static str> {
    use SessionStorageRequest::*;
    Some(match request {
        AcquireWriter { .. } => "acquire_writer",
        Resume { .. } => "resume",
        ReadExecutionState { .. } => "read_execution_state",
        ReadCommittedTurn { .. } => "read_committed_turn",
        ReadWriterModelContextBeforeTurn { .. } => "read_writer_model_context_before_turn",
        Commit { .. } => "commit",
        OpenSnapshot { .. } => "open_snapshot",
        OpenDisplaySnapshot { .. } => "open_display_snapshot",
        InspectAttachmentRetention { .. } => "inspect_attachment_retention",
        List { .. } => "list",
        _ => return None,
    })
}

fn storage_failure(error: anyhow::Error, request: &SessionStorageRequest) -> anyhow::Error {
    let failure = error
        .downcast_ref::<ProcessInvocationError>()
        .map(ProcessInvocationError::failure);
    if let Some(ProcessInvocationFailure::Module(rpc)) = failure
        && let Some(data) = &rpc.data
        && let Ok(failure) = serde_json::from_value::<SessionStorageFailure>(data.clone())
    {
        return error.context(failure);
    }
    if matches!(failure, Some(ProcessInvocationFailure::TimedOut))
        && let Some(operation) = recovery_operation(request)
    {
        let message = format!("session storage {operation}: {error}");
        return error.context(message);
    }
    error
}

#[cfg(test)]
mod tests;
