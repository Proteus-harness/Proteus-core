use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use proteus_kernel_contracts::process_module::ProcessComponentManifest;
use proteus_process_host::{NewlineJsonFraming, ProcessTransport};

use crate::{ProcessComponentBinding, handshake::validate_manifest};

use super::{
    COMPONENT_PROTOCOL_V3, ComponentFrame, WireDirection,
    history::{REF_FEATURE, Scope, chunks},
    parse_component_frame, parse_wire_id,
    pending::WorkerGeneration,
    wire::{host_id, initialize_request},
};

// The handshake owns the transport until it can return a validated worker.
pub(super) fn initialize_transport(
    mut transport: ProcessTransport<NewlineJsonFraming>,
    binding: &ProcessComponentBinding,
    generation: u64,
    timeout: Duration,
) -> Result<WorkerGeneration> {
    let started = Instant::now();
    let mut initialize = binding.initialize();
    let scope = Scope::new()?;
    initialize
        .metadata
        .0
        .insert(REF_FEATURE.into(), scope.offer());
    initialize
        .metadata
        .0
        .insert(chunks::FEATURE.into(), serde_json::Value::Bool(true));
    let params = serde_json::to_value(initialize)?;
    let dispatch = transport
        .frame_writer()
        .queue_control_frame(initialize_request(generation, params))
        .context("failed to write component-v1 initialize request")?;
    let Some(write_result) = dispatch.wait_timeout(timeout.saturating_sub(started.elapsed()))
    else {
        // The independent lifecycle owner interrupts a writer blocked in the
        // child pipe. A queued Shutdown alone cannot unblock that write.
        transport.terminate()?;
        bail!("component-v1 initialize request timed out while writing after {timeout:?}");
    };
    write_result.context("failed to write component-v1 initialize request")?;
    let Some(remaining) = timeout
        .checked_sub(started.elapsed())
        .filter(|remaining| !remaining.is_zero())
    else {
        bail!("component-v1 initialize request timed out after {timeout:?}");
    };
    let frame = transport
        .recv_frame(remaining)
        .map_err(anyhow::Error::from)
        .context("component-v1 initialize request failed")?;
    let ComponentFrame::Response { id, result } = parse_component_frame(frame)
        .context("invalid component-v1 initialize response envelope")?
    else {
        bail!("component-v1 initialize must receive one terminal response");
    };
    let wire_id = parse_wire_id(&id).context("invalid component-v1 initialize response id")?;
    if wire_id.direction != WireDirection::Host
        || wire_id.generation != generation
        || wire_id.sequence != 0
        || id != host_id(generation, 0)
    {
        bail!("component-v1 initialize response id {id:?} did not match generation {generation}");
    }
    let manifest: ProcessComponentManifest =
        serde_json::from_value(result.map_err(anyhow::Error::from)?)
            .context("component-v1 initialize returned an invalid manifest")?;
    validate_manifest(&manifest, binding, COMPONENT_PROTOCOL_V3)?;
    let mut transfers = (manifest
        .metadata
        .0
        .get(chunks::FEATURE)
        .and_then(serde_json::Value::as_bool)
        == Some(true))
    .then(super::pending::HistoryTransfers::default);
    if let Some(transfers) = &mut transfers
        && manifest
            .metadata
            .0
            .get(REF_FEATURE)
            .and_then(Scope::from_offer)
            == Some(scope)
    {
        transfers.scope = Some(scope);
    }
    Ok(WorkerGeneration {
        chunks: transfers,
        stored: None,
        history: None,
        transport,
        manifest,
    })
}
