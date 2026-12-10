//! One admitted generation of a conversation worker. Losing the process
//! never reconnects a writer or retries a storage operation.
use std::{os::unix::fs::PermissionsExt, path::Path, sync::Arc};

use anyhow::{Result, ensure};
use proteus_contracts::record_store::conversation::{
    AUTHORITY, AttemptOwner, CONTRACT_VERSION, Launch, METHOD, MODULE_ID, Operation, Outcome,
    Request, Response, SLOT, WORKER_CONTROL,
};
use serde_json::json;

use super::{
    ProcessComponentBinding, ProcessComponentConfig, ProcessComponentLauncher, ProcessExportBinding,
};
use crate::{contracts::CancellationToken, process_adapters::ProcessExportClient};

#[doc(hidden)]
pub struct ConversationClient {
    launch: Launch,
    client: ProcessExportClient,
    generation: u64,
}

impl ConversationClient {
    /// Only the trusted storage owner supplies the exact prepared artifact,
    /// the approved worker executable and its independently known head.
    pub fn connect(worker: &Path, root: &Path, launch: Launch) -> Result<Self> {
        launch.validate()?;
        ensure!(
            worker.is_absolute() && root.is_absolute(),
            "conversation worker and root must be absolute"
        );
        let worker = worker.canonicalize()?;
        let root = root.canonicalize()?;
        let metadata = root.metadata()?;
        ensure!(
            metadata.is_dir() && metadata.permissions().mode() & 0o077 == 0,
            "conversation storage root must be private"
        );
        ensure!(
            !worker.starts_with(&root),
            "conversation worker must be outside the storage root"
        );
        let config: ProcessComponentConfig = serde_json::from_value(json!({
            "command": worker,
            "exports": { (SLOT): { (MODULE_ID): {} } }
        }))?;
        let export = ProcessExportBinding::new(
            SLOT,
            MODULE_ID,
            CONTRACT_VERSION,
            serde_json::to_value(&launch)?,
        )?;
        let binding = ProcessComponentBinding::new("conversation-storage", [export], &[AUTHORITY])?;
        let mut launcher = ProcessComponentLauncher::new(config, binding)?;
        Arc::get_mut(&mut launcher)
            .expect("new launcher")
            .private_store_control = Some(WORKER_CONTROL);
        let client = ProcessExportClient::connect(
            SLOT,
            CONTRACT_VERSION,
            launcher.export(SLOT, MODULE_ID)?,
            &root,
            5000,
        )?;
        let generation = client.pinned_generation()?;
        Ok(Self {
            launch,
            client,
            generation,
        })
    }

    pub async fn open_or_record(
        &self,
        operation: Operation,
        cancellation: &CancellationToken,
    ) -> Result<Outcome> {
        ensure!(
            matches!(operation, Operation::Open { .. } | Operation::Fact { .. }),
            "expected a conversation open or fact operation"
        );
        ensure!(
            !cancellation.is_cancelled(),
            "conversation operation canceled before dispatch"
        );
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => anyhow::bail!("conversation write outcome unconfirmed"),
            result = self.exchange(operation) => result,
        }
    }

    /// The caller already performed the acceptance check. After that check,
    /// cancelling a turn cannot revoke a possible physical commit.
    pub async fn finish_admitted(&self, operation: Operation) -> Result<Outcome> {
        ensure!(
            matches!(operation, Operation::Finish { .. }),
            "expected a conversation finish"
        );
        self.exchange(operation).await
    }

    pub async fn terminal_status(&self, owner: AttemptOwner) -> Result<Outcome> {
        self.exchange(Operation::TerminalStatus { owner }).await
    }

    async fn exchange(&self, operation: Operation) -> Result<Outcome> {
        let request = Request {
            binding: self.launch.binding,
            request: operation,
        };
        self.launch.validate_request(&request)?;
        let response: Response = self
            .client
            .invoke_for_generation(self.generation, METHOD, &request)
            .await?;
        response.validate_for(&request)?;
        Ok(response.response)
    }
}
