//! Fixed callback-free private RecordStore transport, not a public slot.
use super::*;
use crate::process_adapters::ProcessExportClient;
use proteus_contracts::record_store::{
    ACCEPTED, APPEND_ACCEPTED, AUTHORITY, AcceptedRead, AggregateCandidate, AppendAccepted,
    CONTRACT_VERSION, ReadAccepted, RecordStoreFormat, RecordStoreInit, RecordStoreReceipt, SLOT,
    execution_log::{
        AggregateExecutionFact, ExecutionLogAppend, ExecutionLogBinding, ExecutionLogInit,
        ExecutionLogRead, ExecutionLogReadRequest, ExecutionLogVersion, ExecutionRow,
    },
};
use serde_json::json;

pub(crate) struct RecordStoreClient {
    client: ProcessExportClient,
    execution: Option<ExecutionLogBinding>,
}

impl RecordStoreClient {
    pub(crate) fn connect(
        worker: &Path,
        root: &Path,
        init: RecordStoreInit,
        private_control: bool,
    ) -> Result<Self> {
        init.validate().map_err(anyhow::Error::msg)?;
        anyhow::ensure!(
            !init.format.is_execution_log(),
            "legacy init does not open ExecutionLog/v1"
        );
        Self::connect_bound(worker, root, init.format, &init, private_control, None)
    }

    pub(crate) fn execution_row(
        binding: &ExecutionLogBinding,
        fact: AggregateExecutionFact,
    ) -> ExecutionRow<AggregateExecutionFact> {
        let (sequence, id) = match &fact {
            AggregateExecutionFact::Admitted { .. } => (1, binding.admission),
            AggregateExecutionFact::ResultAccepted { .. } => (2, binding.completion),
        };
        ExecutionRow {
            schema: ExecutionLogVersion::V1,
            log_id: binding.log_id,
            execution_id: binding.execution_id,
            generation: binding.generation,
            record_id: id.record_id,
            operation_id: id.operation_id,
            sequence,
            fact,
        }
    }

    pub(crate) fn connect_execution(
        worker: &Path,
        root: &Path,
        init: ExecutionLogInit,
    ) -> Result<Self> {
        init.validate()?;
        Self::connect_bound(worker, root, init.format, &init, true, Some(init.binding))
    }

    fn connect_bound(
        worker: &Path,
        root: &Path,
        format: RecordStoreFormat,
        init: &impl serde::Serialize,
        private_control: bool,
        execution: Option<ExecutionLogBinding>,
    ) -> Result<Self> {
        anyhow::ensure!(
            worker.is_absolute() && root.is_absolute(),
            "worker and root paths must be absolute"
        );
        let worker = worker.canonicalize()?;
        let root = root.canonicalize()?;
        let root_meta = root.metadata()?;
        anyhow::ensure!(root_meta.is_dir(), "record store needs an approved root");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            anyhow::ensure!(
                root_meta.permissions().mode() & 0o077 == 0,
                "record store root must be private"
            );
        }

        // The explicit private owner selects the approved worker and root. Neither
        // an AppConfig nor an inference caller can fill these arguments.
        let module_id = format.module_id();
        let config: ProcessComponentConfig = serde_json::from_value(json!({
            "command": worker,
            "exports": { (SLOT): { (module_id): {} } }
        }))?;
        config.validate_for("private-test-store", "private record store")?;
        let export = ProcessExportBinding::new(
            SLOT,
            module_id,
            CONTRACT_VERSION,
            serde_json::to_value(init)?,
        )?;
        let binding = ProcessComponentBinding::new("private-test-store", [export], &[AUTHORITY])?;
        let mut launcher = ProcessComponentLauncher::new(config, binding)?;
        Arc::get_mut(&mut launcher)
            .expect("new launcher")
            .private_store_control = private_control.then_some(format.worker_control());
        let config = launcher.export(SLOT, module_id)?;
        Ok(Self {
            client: ProcessExportClient::connect(SLOT, CONTRACT_VERSION, config, &root, 3000)?,
            execution,
        })
    }

    pub(crate) async fn append_accepted(
        &self,
        request: &AppendAccepted,
    ) -> Result<RecordStoreReceipt> {
        anyhow::ensure!(
            self.execution.is_none(),
            "legacy operation on ExecutionLog/v1"
        );
        request.validate().map_err(anyhow::Error::msg)?;
        let receipt: RecordStoreReceipt = self.client.invoke(APPEND_ACCEPTED, request).await?;
        anyhow::ensure!(
            receipt.operation_id == request.operation_id
                && receipt.sequence.checked_sub(1) == Some(request.expected_sequence)
                && receipt.accepted == request.accepted,
            "inconsistent record store append receipt"
        );
        Ok(receipt)
    }

    pub(crate) async fn accepted(&self, request: ReadAccepted) -> Result<AcceptedRead> {
        anyhow::ensure!(
            self.execution.is_none(),
            "legacy operation on ExecutionLog/v1"
        );
        request.validate().map_err(anyhow::Error::msg)?;
        let outcome = self.client.invoke(ACCEPTED, &request).await?;
        if let AcceptedRead::VerifiedAccepted { receipt } = &outcome {
            anyhow::ensure!(
                receipt.operation_id == request.operation_id
                    && (1..=i64::MAX as u64).contains(&receipt.sequence),
                "inconsistent record store read receipt"
            );
            receipt.accepted.validate().map_err(anyhow::Error::msg)?;
        }
        Ok(outcome)
    }

    pub(crate) async fn append_execution(
        &self,
        expected: &ExecutionLogBinding,
        candidate: &AggregateCandidate,
    ) -> Result<RecordStoreReceipt> {
        let binding = self
            .execution
            .as_ref()
            .context("not an ExecutionLog/v1 port")?;
        candidate.validate().map_err(anyhow::Error::msg)?;
        anyhow::ensure!(
            expected.log_id == binding.log_id
                && expected.execution_id == binding.execution_id
                && expected.generation == binding.generation
                && expected.completion == binding.completion
                && expected.admission.record_id == binding.admission.record_id,
            "execution result does not match the bound admission"
        );
        let request = ExecutionLogAppend {
            expected_sequence: 1,
            row: Self::execution_row(
                binding,
                AggregateExecutionFact::ResultAccepted {
                    admission_record: binding.admission.record_id,
                    candidate: candidate.clone(),
                },
            ),
        };
        let receipt: RecordStoreReceipt = self.client.invoke(APPEND_ACCEPTED, &request).await?;
        anyhow::ensure!(
            receipt.operation_id == binding.completion.operation_id
                && receipt.sequence == 2
                && receipt.accepted == *candidate,
            "invalid execution result receipt"
        );
        Ok(receipt)
    }

    pub(crate) async fn read_execution(
        &self,
        request: ExecutionLogReadRequest,
    ) -> Result<ExecutionLogRead> {
        let binding = self.execution.context("not an ExecutionLog/v1 port")?;
        request.validate()?;
        anyhow::ensure!(
            request.operation_id == binding.completion.operation_id,
            "unexpected execution result key"
        );
        let outcome: ExecutionLogRead = self.client.invoke(ACCEPTED, &request).await?;
        anyhow::ensure!(
            request.expected_input_sha256.is_some()
                || !matches!(outcome, ExecutionLogRead::InputConflict {}),
            "unbound execution lookup cannot conflict with an input"
        );
        if let ExecutionLogRead::VerifiedAccepted { receipt } = &outcome {
            anyhow::ensure!(
                receipt.operation_id == binding.completion.operation_id && receipt.sequence == 2,
                "invalid durable execution result receipt"
            );
            receipt.accepted.validate().map_err(anyhow::Error::msg)?;
        }
        Ok(outcome)
    }
}
