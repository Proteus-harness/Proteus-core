//! Typed, callback-free session_storage/v1 export.
use anyhow::{Result, bail};
use proteus_contracts::contracts::{
    PROCESS_SESSION_STORAGE_CONTRACT_VERSION, PROCESS_SESSION_STORAGE_EXECUTE_METHOD,
    ProcessComponentExportInitialize, ProcessComponentExportManifest, ProcessModuleComposition,
    SESSION_STORAGE_ATTACHMENT_RETENTION_FEATURE, SESSION_STORAGE_DELETE_CLOSED_FEATURE,
    SESSION_STORAGE_DISPLAY_PROJECTION_FEATURE, SESSION_STORAGE_DISPLAY_TAIL_FEATURE,
    SESSION_STORAGE_MODEL_REQUEST_SUMMARY_FEATURE, SESSION_STORAGE_WORKSPACE_HEALTH_FEATURE,
    SessionStorageRequest, SessionStorageResponse,
};
use proteus_contracts::storage::journal::JournalEntry;
use serde_json::Value;

use crate::{Export, hosts::HostBridge};

/// Persistence owns completion of an admitted durable transaction. Its stable
/// operation id allows an ambiguous transport result to be reconciled later.
/// No execution/model/tool callbacks are exposed to this implementation.
pub trait SessionStorageModule: Send + Sync {
    fn supports_model_request_summary(&self) -> bool {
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

    fn execute(&self, request: SessionStorageRequest) -> Result<SessionStorageResponse>;
}

pub struct SessionStorageExport<T> {
    module_id: String,
    host_features: Vec<String>,
    storage: T,
}

impl<T: SessionStorageModule> SessionStorageExport<T> {
    pub fn new(binding: ProcessComponentExportInitialize, storage: T) -> Result<Self> {
        if binding.slot != "session_storage"
            || binding.contract_version != PROCESS_SESSION_STORAGE_CONTRACT_VERSION
            || binding.composition != ProcessModuleComposition::SelectOne
        {
            bail!(
                "SessionStorageExport requires session_storage/{PROCESS_SESSION_STORAGE_CONTRACT_VERSION} select_one"
            );
        }
        // The factory has already selected and configured the implementation.
        // Do not retain its raw configuration for the lifetime of the worker.
        Ok(Self {
            module_id: binding.module_id,
            host_features: binding.host_features,
            storage,
        })
    }

    fn negotiated(&self, feature: &str) -> bool {
        let supported = match feature {
            SESSION_STORAGE_DISPLAY_PROJECTION_FEATURE => {
                self.storage.supports_display_projection()
            }
            SESSION_STORAGE_DISPLAY_TAIL_FEATURE => self.storage.supports_display_tail(),
            SESSION_STORAGE_WORKSPACE_HEALTH_FEATURE => self.storage.supports_workspace_health(),
            SESSION_STORAGE_DELETE_CLOSED_FEATURE => self.storage.supports_delete_closed(),
            SESSION_STORAGE_ATTACHMENT_RETENTION_FEATURE => {
                self.storage.supports_attachment_retention()
            }
            SESSION_STORAGE_MODEL_REQUEST_SUMMARY_FEATURE => {
                self.storage.supports_model_request_summary()
            }
            _ => false,
        };
        supported
            && self
                .host_features
                .iter()
                .any(|offered| offered == feature)
    }
}

impl<T: SessionStorageModule> Export for SessionStorageExport<T> {
    fn manifest(&self) -> ProcessComponentExportManifest {
        ProcessComponentExportManifest {
            slot: "session_storage".into(),
            module_id: self.module_id.clone(),
            contract_version: PROCESS_SESSION_STORAGE_CONTRACT_VERSION.into(),
            composition: ProcessModuleComposition::SelectOne,
            module_features: [
                SESSION_STORAGE_DISPLAY_PROJECTION_FEATURE,
                SESSION_STORAGE_DISPLAY_TAIL_FEATURE,
                SESSION_STORAGE_DELETE_CLOSED_FEATURE,
                SESSION_STORAGE_ATTACHMENT_RETENTION_FEATURE,
                SESSION_STORAGE_MODEL_REQUEST_SUMMARY_FEATURE,
                SESSION_STORAGE_WORKSPACE_HEALTH_FEATURE,
            ]
            .into_iter()
            .filter(|feature| self.negotiated(feature))
            .map(str::to_owned)
            .collect(),
            config_schema: None,
        }
    }

    fn invoke(&self, method: &str, params: Value, _host: &HostBridge) -> Result<Value> {
        if method != PROCESS_SESSION_STORAGE_EXECUTE_METHOD {
            bail!("unsupported session storage method: {method}");
        }
        let request: SessionStorageRequest = serde_json::from_value(params)?;
        if let SessionStorageRequest::Commit { commit } = &request
            && matches!(commit.entry, JournalEntry::ModelRequestSummaryRecorded(_))
            && !self.negotiated(SESSION_STORAGE_MODEL_REQUEST_SUMMARY_FEATURE)
        {
            bail!("session storage model request summaries were not negotiated");
        }
        if matches!(
            request,
            SessionStorageRequest::OpenDisplaySnapshot { .. }
                | SessionStorageRequest::ReadDisplayRecords { .. }
        ) && !self.negotiated(SESSION_STORAGE_DISPLAY_PROJECTION_FEATURE)
        {
            bail!("session storage display projection was not negotiated");
        }
        if matches!(request, SessionStorageRequest::ReadDisplayTail { .. })
            && !self.negotiated(SESSION_STORAGE_DISPLAY_TAIL_FEATURE)
        {
            bail!("session storage display tail was not negotiated");
        }
        if matches!(request, SessionStorageRequest::CheckWorkspace { .. })
            && !self.negotiated(SESSION_STORAGE_WORKSPACE_HEALTH_FEATURE)
        {
            bail!("session storage workspace health was not negotiated");
        }
        if matches!(request, SessionStorageRequest::DeleteClosed { .. })
            && !self.negotiated(SESSION_STORAGE_DELETE_CLOSED_FEATURE)
        {
            bail!("session storage closed deletion was not negotiated");
        }
        if matches!(
            request,
            SessionStorageRequest::InspectAttachmentRetention { .. }
        ) && !self.negotiated(SESSION_STORAGE_ATTACHMENT_RETENTION_FEATURE)
        {
            bail!("session storage attachment retention was not negotiated");
        }
        request.validate()?;
        let read_blob = matches!(
            request,
            SessionStorageRequest::ReadBlob { .. } | SessionStorageRequest::ReadBlobByHash { .. }
        );
        let response = self.storage.execute(request)?;
        if read_blob {
            Ok(serialize_blob_response(response, |shell| {
                serde_json::to_value(shell)
            })?)
        } else {
            Ok(serde_json::to_value(response)?)
        }
    }
}

fn serialize_blob_response(
    mut response: SessionStorageResponse,
    serialize_shell: impl FnOnce(&SessionStorageResponse) -> serde_json::Result<Value>,
) -> serde_json::Result<Value> {
    if let SessionStorageResponse::BlobData { data_base64, .. } = &mut response
        && !data_base64.is_empty()
        && data_base64.capacity() == data_base64.len()
    {
        // Serde still defines the response shape and key order. Only move a
        // tight buffer: the transport can hold this Value while waiting to write.
        let data = std::mem::take(data_base64);
        if let Ok(mut shell) = serialize_shell(&response)
            && let Some(slot) = shell.get_mut("data_base64")
            && slot.as_str() == Some("")
        {
            *slot = Value::String(data);
            return Ok(shell);
        }
        let SessionStorageResponse::BlobData { data_base64, .. } = &mut response else {
            unreachable!("serialization did not change the response variant");
        };
        *data_base64 = data;
    }
    serde_json::to_value(response)
}
