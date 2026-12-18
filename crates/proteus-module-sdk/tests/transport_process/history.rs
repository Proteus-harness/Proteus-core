use std::sync::Arc;

use super::*;
use proteus_module_sdk::{
    contracts::{
        contracts::{
            ProcessComponentExportInitialize, ProcessComponentExportManifest,
            WorkflowHistoryCheckpoint, WorkflowHistoryUpdate,
        },
        model_standard::{CanonicalMessage, MessageRole},
        process_module::WorkflowModuleHost,
    },
    hosts::{HostBridge, WorkflowHostBridge},
    protocol::v1::{
        AsyncHostRequestDispatcher, CancelCause, ComponentHostRequest, HostRequestFuture,
    },
};
use serde_json::Value;
use tokio::sync::Notify;

pub(super) struct Workflow(pub ProcessComponentExportInitialize);

impl Export for Workflow {
    fn manifest(&self) -> ProcessComponentExportManifest {
        ProcessComponentExportManifest {
            slot: self.0.slot.clone(),
            module_id: self.0.module_id.clone(),
            contract_version: self.0.contract_version.clone(),
            composition: self.0.composition,
            module_features: vec![],
            config_schema: None,
        }
    }

    fn invoke(&self, _: &str, mut params: Value, host: &HostBridge) -> Result<Value> {
        let rows = serde_json::from_value(params["history"].take())?;
        let checkpoint = WorkflowHistoryCheckpoint {
            history: WorkflowHistoryUpdate::new(rows),
            tool_results: vec![],
            preparation_target: None,
        };
        let reply = WorkflowHostBridge(host.clone())
            .checkpoint_history(&checkpoint)
            .map_err(|e| anyhow::anyhow!(e.message))?;
        ensure!(reply.messages == checkpoint.history.new_messages);
        Ok(json!({"status":"success","result":{"new_messages":reply.messages}}))
    }
}

struct Checkpoint {
    expected: Value,
    hold: Option<Arc<Notify>>,
}

impl AsyncHostRequestDispatcher for Checkpoint {
    fn dispatch(&self, mut request: ComponentHostRequest) -> HostRequestFuture {
        assert_eq!(request.method, "host.history.checkpoint");
        let messages = request.params["history"]["new_messages"].take();
        assert_eq!(messages, self.expected);
        let hold = self.hold.clone();
        Box::pin(async move {
            if let Some(started) = hold {
                started.notify_one();
                std::future::pending::<()>().await;
            }
            Ok(
                json!({"history":WorkflowHistoryUpdate::new(vec![]),"messages":messages,"revision":1}),
            )
        })
    }
}

pub(super) async fn exercise() -> Result<()> {
    const LIMIT: usize = 4096;
    let spec = ProcessSpec::new(std::env::current_exe()?.to_string_lossy())
        .env(CHILD_ENV, "1")
        .env(COMPONENT_MAX_FRAME_BYTES_ENV, LIMIT.to_string());
    let binding = ProcessComponentBinding::new(
        "history-probe",
        [ProcessExportBinding::new(
            "workflow",
            "echo",
            "v1",
            json!({}),
        )?],
        PROCESS_CONTRACT_AUTHORITIES,
    )?;
    let options = ComponentTransportConfig {
        max_frame_bytes: LIMIT,
    }
    .apply(ComponentBrokerOptions {
        data_writer_capacity: 1,
        // A canceled callback needs a rejection and a cancel notification,
        // even if the sibling's entire multipart reply is already queued.
        control_writer_capacity: 3,
        data_writer_byte_capacity: LIMIT,
        control_writer_byte_capacity: LIMIT,
        cancel_grace: Duration::from_secs(3),
        ..Default::default()
    })?;
    let broker = ComponentBroker::connect(spec, binding, options)?;
    let target = ProcessComponentExportRef::new("workflow", "echo");
    let rows = |tag: &str| {
        json!(
            (0..200)
                .map(|i| CanonicalMessage::text(
                    MessageRole::Assistant,
                    format!("{tag}/{i}:{}", "я🦀\n\"".repeat(80))
                ))
                .collect::<Vec<_>>()
        )
    };
    let start = |messages: Value, hold| {
        broker.start_invocation_with_dispatcher(
            &target,
            "run",
            json!({"history":messages}),
            TIMEOUT,
            Arc::new(Checkpoint {
                expected: messages,
                hold,
            }),
        )
    };

    // Keep an earlier callback live while a second run replaces the seed.
    let started = Arc::new(Notify::new());
    let mut first = start(rows("cancel"), Some(started.clone())).await?;
    tokio::time::timeout(TIMEOUT, started.notified()).await?;
    let expected = rows("sibling");
    let mut sibling = start(expected.clone(), None).await?;
    first.cancel(CancelCause::User)?;
    ensure!(first.result().await? == InvocationTerminal::Canceled);
    let InvocationTerminal::Success(output) = sibling.result().await? else {
        bail!("multipart history failed: {:?}", broker.snapshot()?);
    };
    ensure!(output["result"]["new_messages"] == expected);
    ensure!(broker.snapshot()?.pid == Some(first.pid()));
    Ok(())
}
