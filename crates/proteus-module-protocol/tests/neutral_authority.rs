//! Existing broker and process host with a host-admitted nonstandard contract.
use std::{fs, path::Path, time::Duration};

use anyhow::{Result, ensure};
use proteus_kernel_contracts::process_module::ProcessModuleComposition;
use proteus_module_protocol::{
    ProcessComponentBinding, ProcessContractAuthority, ProcessExportBinding,
    v3::{ComponentBroker, ComponentBrokerErrorKind, ComponentBrokerOptions, InvocationTerminal},
};
use proteus_process_host::ProcessSpec;
use serde::{Deserialize, Serialize};
use serde_json::json;

const CALCULATION: ProcessContractAuthority = ProcessContractAuthority {
    slot: "calculations",
    contract_version: "v1",
    composition: ProcessModuleComposition::SelectOne,
    module_methods: &["calculation.aggregate"],
    module_method_features: &[("calculation.aggregate", "typed_sums")],
    host_methods: &[],
    host_features: &["typed_sums"],
    required_features: &["typed_sums"],
};
const WAIT: Duration = Duration::from_secs(3);

#[derive(Serialize)]
struct CalculationInput {
    values: Vec<i32>,
}
#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct CalculationOutput {
    count: u32,
    sum: i64,
}

#[tokio::test]
async fn only_host_admitted_calculation_dispatches_with_required_feature() -> Result<()> {
    // Use no real workspace data or external service.
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "proteus-neutral-authority-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir(&root)?;
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());
    let marker = root.join("started");
    let worker =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/neutral_calculation.py");
    let export = ProcessExportBinding::new("calculations", "fixture", "v1", json!({}))?;
    let target = export.export_ref();
    let connect = |table: &[ProcessContractAuthority], ack: &str| -> Result<ComponentBroker> {
        let binding = ProcessComponentBinding::new("neutral", [export.clone()], table)?;
        ComponentBroker::connect(
            ProcessSpec::new("python3").args([
                worker.to_string_lossy().into_owned(),
                marker.to_string_lossy().into_owned(),
                ack.to_owned(),
            ]),
            binding,
            ComponentBrokerOptions::default(),
        )
    };
    let wrong = ProcessContractAuthority {
        contract_version: "v2",
        ..CALCULATION
    };
    for table in [&[][..], &[wrong][..], &[CALCULATION, CALCULATION][..]] {
        ensure!(connect(table, "yes").is_err());
        ensure!(
            !marker.exists(),
            "invalid host admission must not launch a process"
        );
    }

    let unsupported = connect(&[CALCULATION], "no").unwrap_err();
    ensure!(format!("{unsupported:#}").contains("required feature"));
    ensure!(fs::read_to_string(&marker)? == "started\n");

    let broker = connect(&[CALCULATION], "yes")?;
    ensure!(broker.authority(&target)? == CALCULATION);
    let error = match broker
        .start_invocation(&target, "calculation.other", json!({}), WAIT)
        .await
    {
        Ok(_) => anyhow::bail!("unadmitted method started"),
        Err(error) => error,
    };
    ensure!(error.kind == ComponentBrokerErrorKind::InvalidInput);
    ensure!(fs::read_to_string(&marker)? == "started\nstarted\n");
    let input = serde_json::to_value(CalculationInput {
        values: vec![-3, 5, 4],
    })?;
    let mut invocation = broker
        .start_invocation(&target, "calculation.aggregate", input, WAIT)
        .await?;
    let InvocationTerminal::Success(value) = invocation.result().await? else {
        anyhow::bail!("expected successful aggregate");
    };
    let result: CalculationOutput = serde_json::from_value(value)?;
    ensure!(result == CalculationOutput { count: 3, sum: 6 });
    ensure!(fs::read_to_string(&marker)? == "started\nstarted\ndispatch\n");
    Ok(())
}
