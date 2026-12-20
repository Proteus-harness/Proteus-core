use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, mpsc},
    time::Instant,
};

use proteus_process_host::{
    BatchBudget, FrameDispatch, NewlineJsonFraming, ProcessFrameLane, ProcessTransport,
    ProcessWake, SendFrameError,
};
use serde_json::Value;
use tokio::{runtime::Handle, sync::oneshot, task::AbortHandle};

use crate::{ProcessComponentBinding, ProcessContractAuthority, ProcessModuleRpcError};

use super::{
    broker::ControlCommand,
    config::ComponentBrokerOptions,
    history::{chunks, trace::Sample},
    invocation::{AsyncHostRequestDispatcher, CancelCause, InvocationRef, InvocationTerminal},
    notification::NotificationSink,
    signal::CommandSender,
};

pub(super) enum TerminalSender {
    Async(oneshot::Sender<InvocationTerminal>),
    Blocking(mpsc::Sender<InvocationTerminal>),
}

impl TerminalSender {
    pub(super) fn receiver_dropped(&self) -> bool {
        matches!(self, Self::Async(sender) if sender.is_closed())
    }
    pub(super) fn send(self, terminal: InvocationTerminal) {
        match self {
            Self::Async(sender) => {
                let _ = sender.send(terminal);
            }
            Self::Blocking(sender) => {
                let _ = sender.send(terminal);
            }
        }
    }
}

/// The writer claim is separate from admission: even an active frame may
/// still be waiting to be written, and can still be canceled locally.
pub(super) enum Dispatch {
    Queued(Value),
    Active(FrameDispatch),
}

#[derive(Clone, Copy)]
pub(super) struct Cancellation {
    pub cause: CancelCause,
    pub deadline: Instant,
}

pub(super) struct PendingInvocation {
    pub read: Option<super::history::Read>,
    pub history: Option<Arc<std::sync::Mutex<super::history::Base>>>,
    pub side_control: bool,
    pub invocation: InvocationRef,
    pub method: String,
    pub authority: ProcessContractAuthority,
    pub dispatcher: Arc<dyn AsyncHostRequestDispatcher>,
    pub executor: Option<Handle>,
    pub terminal: TerminalSender,
    pub notifications: NotificationSink,
    pub dispatch: Dispatch,
    pub cancel: Option<Cancellation>,
    pub outstanding_callbacks: HashSet<String>,
}

impl PendingInvocation {
    pub(super) fn is_root(&self) -> bool {
        self.invocation.parent_id.is_none() && !self.side_control
    }

    /// A component may reference an invocation only after the writer has
    /// claimed its request. Queued root records already have host-visible ids,
    /// but the worker cannot legitimately know them yet.
    pub(super) fn is_visible_to_worker(&self) -> bool {
        matches!(&self.dispatch, Dispatch::Active(frame) if frame.is_started())
    }

    pub(super) fn terminal_from_response(
        &self,
        result: Result<Value, ProcessModuleRpcError>,
    ) -> InvocationTerminal {
        if let Some(cancel) = self.cancel {
            return InvocationTerminal::canceled(cancel.cause);
        }
        match result {
            Ok(value) => InvocationTerminal::Success(value),
            Err(error) => InvocationTerminal::ModuleError(error),
        }
    }
}

pub(super) struct PendingCallback {
    pub parent_id: String,
    pub root_id: String,
    pub abort: AbortHandle,
}

pub(super) struct WorkerGeneration {
    pub chunks: Option<HistoryTransfers>,
    pub stored: Option<super::history::Stored>,
    pub history: Option<(FrameDispatch, super::history::Base)>,
    pub transport: ProcessTransport<NewlineJsonFraming>,
    pub manifest: proteus_kernel_contracts::process_module::ProcessComponentManifest,
}

pub(super) struct HistoryTransfers {
    pub scope: Option<super::history::Scope>,
    pub incoming: chunks::Receiver,
    outgoing: BatchBudget,
}

impl Default for HistoryTransfers {
    fn default() -> Self {
        Self {
            scope: None,
            incoming: chunks::Receiver::default(),
            outgoing: BatchBudget::new(chunks::MAX_BATCH_BYTES),
        }
    }
}

impl WorkerGeneration {
    pub fn queue(
        &self,
        frame: Value,
        lane: ProcessFrameLane,
        limit: usize,
        mut trace: Option<Sample>,
    ) -> Result<FrameDispatch, SendFrameError> {
        if let Some(sample) = &mut trace {
            sample.outgoing(self, &frame);
        }
        let writer = self.transport.frame_writer();
        let frame = if let Some(transfers) = &self.chunks {
            match chunks::split(frame, limit).map_err(|error| match error {
                chunks::SplitError::Limit(bytes, max_frame_bytes) => {
                    SendFrameError::FrameTooLarge {
                        bytes,
                        max_frame_bytes,
                    }
                }
                chunks::SplitError::Spool(error) => SendFrameError::InvalidFrame {
                    reason: error.to_string(),
                },
            })? {
                chunks::Outgoing::Single(frame) => frame,
                chunks::Outgoing::Batch(batch) => {
                    let (file, bytes) = batch.into_parts();
                    let dispatch =
                        self.transport
                            .queue_json_lines(file, bytes, lane, &transfers.outgoing)?;
                    if let Some(sample) = trace {
                        sample.queued(bytes, "batch", transfers.outgoing.byte_usage());
                    }
                    return Ok(dispatch);
                }
            }
        } else {
            frame
        };
        let trace = trace.map(|sample| {
            let bytes = super::json_size::serialized_payload_len(&frame).unwrap_or_default() + 1;
            (sample, bytes)
        });
        let dispatch = match lane {
            ProcessFrameLane::Data => writer.queue_frame(frame),
            ProcessFrameLane::Control => writer.queue_control_frame(frame),
        }?;
        if let Some((sample, bytes)) = trace {
            let queue = match lane {
                ProcessFrameLane::Data => "data",
                ProcessFrameLane::Control => "control",
            };
            sample.queued(bytes, queue, writer.byte_usage(lane));
        }
        Ok(dispatch)
    }
}

pub(super) struct LoopState {
    pub spec: proteus_process_host::ProcessSpec,
    pub binding: ProcessComponentBinding,
    pub options: ComponentBrokerOptions,
    pub control_tx: CommandSender<ControlCommand>,
    pub wake: ProcessWake,
    pub generation: u64,
    pub next_host_sequence: u64,
    pub worker: Option<WorkerGeneration>,
    pub retired_manifest:
        Option<proteus_kernel_contracts::process_module::ProcessComponentManifest>,
    pub pending: HashMap<String, PendingInvocation>,
    pub queued_roots: VecDeque<String>,
    pub callbacks: HashMap<String, PendingCallback>,
    pub used_callback_ids: super::callback_ids::CallbackIds,
    pub pending_callback_counts: HashMap<String, usize>,
    pub active_roots: usize,
    pub active_nested: usize,
    pub runtime_started: bool,
    pub last_failure: Option<super::invocation::ComponentFailure>,
    pub last_failure_reason: Option<String>,
}

impl LoopState {
    pub(super) fn new(
        spec: proteus_process_host::ProcessSpec,
        binding: ProcessComponentBinding,
        options: ComponentBrokerOptions,
        control_tx: CommandSender<ControlCommand>,
        wake: ProcessWake,
    ) -> Self {
        Self {
            spec,
            binding,
            options,
            control_tx,
            wake,
            generation: 1,
            next_host_sequence: 1,
            worker: None,
            retired_manifest: None,
            pending: HashMap::new(),
            queued_roots: VecDeque::new(),
            callbacks: HashMap::new(),
            used_callback_ids: Default::default(),
            pending_callback_counts: HashMap::new(),
            active_roots: 0,
            active_nested: 0,
            runtime_started: false,
            last_failure: None,
            last_failure_reason: None,
        }
    }

    /// All individual completion/abort paths release the same root budget.
    /// Generation reset drains callbacks and clears the entire budget at once.
    pub(super) fn remove_callback(&mut self, id: &str) -> Option<PendingCallback> {
        let callback = self.callbacks.remove(id)?;
        let count = self
            .pending_callback_counts
            .get_mut(&callback.root_id)
            .expect("pending callback must own a root budget entry");
        *count -= 1;
        if *count == 0 {
            self.pending_callback_counts.remove(&callback.root_id);
        }
        Some(callback)
    }
}
