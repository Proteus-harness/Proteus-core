//! Callback-free persistence service selected by the host configuration.
use std::path::Path;

use anyhow::Result;
use async_trait::async_trait;

use crate::contracts::{
    PROCESS_SESSION_STORAGE_CONTRACT_VERSION, PROCESS_SESSION_STORAGE_EXECUTE_METHOD,
    SESSION_STORAGE_ATTACHMENT_RETENTION_FEATURE, SESSION_STORAGE_DELETE_CLOSED_FEATURE,
    SESSION_STORAGE_DISPLAY_PROJECTION_FEATURE, SESSION_STORAGE_DISPLAY_TAIL_FEATURE,
    SessionStorage, SessionStorageFailure, SessionStorageRequest, SessionStorageResponse,
};

use super::{
    ProcessExportClient, ProcessExportConfig, ProcessInvocationError, ProcessInvocationFailure,
};

const DEFAULT_TIMEOUT_MS: u64 = 30_000;
// Cold snapshots and hibernated writers can require a complete journal fold
// inside one call. Leave time for paging under Desktop's startup window.
const JOURNAL_RECOVERY_TIMEOUT_MS: u64 = 60_000;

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
        request: &SessionStorageRequest,
    ) -> Result<SessionStorageResponse> {
        request.validate()?;
        let response = self
            .client_for(request)
            .invoke(PROCESS_SESSION_STORAGE_EXECUTE_METHOD, request)
            .await
            .map_err(|error| storage_failure(error, request))?;
        request.validate_response(&response)?;
        Ok(response)
    }
}

#[async_trait]
impl SessionStorage for ProcessSessionStorage {
    fn supports_display_projection(&self) -> bool {
        self.client
            .supports_feature(SESSION_STORAGE_DISPLAY_PROJECTION_FEATURE)
    }

    fn supports_display_tail(&self) -> bool {
        self.client
            .supports_feature(SESSION_STORAGE_DISPLAY_TAIL_FEATURE)
    }

    fn supports_attachment_retention(&self) -> bool {
        self.client
            .supports_feature(SESSION_STORAGE_ATTACHMENT_RETENTION_FEATURE)
    }

    fn supports_delete_closed(&self) -> bool {
        self.client
            .supports_feature(SESSION_STORAGE_DELETE_CLOSED_FEATURE)
    }

    async fn execute(&self, request: SessionStorageRequest) -> Result<SessionStorageResponse> {
        self.execute_request(&request).await
    }

    async fn execute_borrowed(
        &self,
        request: &SessionStorageRequest,
    ) -> Result<SessionStorageResponse> {
        self.execute_request(request).await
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
        let response = self
            .client_for(&request)
            .invoke_blocking(PROCESS_SESSION_STORAGE_EXECUTE_METHOD, &request)
            .map_err(|error| storage_failure(error, &request))?;
        request.validate_response(&response)?;
        Ok(response)
    }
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
