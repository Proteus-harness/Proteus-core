//! The root may delegate only the choice to keep or narrow eligible parallelism.

use std::{path::PathBuf, time::Duration};

use anyhow::Result;
use proteus_contracts::contracts::agent_coordination::{
    CONTRACT_VERSION, EligibleTaskCount, SCHEDULE_TASKS_METHOD, SLOT, ScheduleTasks,
    TaskBatchSchedule,
};
use tokio::sync::OnceCell;

use crate::process_adapters::{ProcessExportClient, ProcessExportConfig};

pub(crate) const COORDINATOR_TIMEOUT_MS: u64 = 1_000;

pub(crate) struct TaskCoordinator {
    export: ProcessExportConfig,
    workspace: PathBuf,
    client: OnceCell<ProcessExportClient>,
}

impl TaskCoordinator {
    pub(crate) fn new(export: ProcessExportConfig, workspace: PathBuf) -> Self {
        Self {
            export,
            workspace,
            client: OnceCell::new(),
        }
    }

    pub(super) async fn permits_parallelism(&self, count: usize) -> bool {
        let Some(count) = u16::try_from(count)
            .ok()
            .and_then(|value| EligibleTaskCount::try_from(value).ok())
        else {
            return false;
        };
        let budget = Duration::from_millis(COORDINATOR_TIMEOUT_MS);
        match tokio::time::timeout(budget, self.schedule(ScheduleTasks { count })).await {
            Ok(Ok(TaskBatchSchedule::Parallel)) => true,
            Ok(Ok(TaskBatchSchedule::Serial)) => false,
            Ok(Err(error)) => {
                eprintln!("agent coordinator {}: {error:#}", self.export.module_id());
                false
            }
            Err(_) => {
                eprintln!(
                    "agent coordinator {}: scheduling timed out",
                    self.export.module_id()
                );
                false
            }
        }
    }

    async fn schedule(&self, request: ScheduleTasks) -> Result<TaskBatchSchedule> {
        let client = self
            .client
            .get_or_try_init(|| async {
                let export = self.export.clone();
                let workspace = self.workspace.clone();
                tokio::task::spawn_blocking(move || {
                    ProcessExportClient::connect(
                        SLOT,
                        CONTRACT_VERSION,
                        export,
                        &workspace,
                        COORDINATOR_TIMEOUT_MS,
                    )
                    .map(|client| {
                        client.with_timeout_cap(Duration::from_millis(COORDINATOR_TIMEOUT_MS))
                    })
                })
                .await?
            })
            .await?;
        client.invoke(SCHEDULE_TASKS_METHOD, &request).await
    }
}
