use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::TryRecvError,
    },
    time::Instant,
};

use anyhow::Result;
use proteus_process_host::{
    NewlineJsonFraming, ProcessFrameLane, ProcessTransport, SendFrameError,
};

use super::{
    broker::{ComponentBrokerSnapshot, ControlCommand, RootCommand, StartRequest},
    handshake::initialize_transport,
    invocation::{
        CancelCause, ComponentBrokerError, ComponentBrokerErrorKind, ComponentFailure,
        InvocationRef, InvocationTerminal, StartMeta,
    },
    pending::{Dispatch, LoopState, PendingInvocation, WorkerGeneration},
    signal::CommandReceiver,
    wire,
};

const MAX_CONTROL_COMMANDS_PER_TICK: usize = 64;
const MAX_ROOT_COMMANDS_PER_TICK: usize = 8;
const MAX_FRAMES_PER_TICK: usize = 32;

impl LoopState {
    pub(super) fn run(
        &mut self,
        root_rx: &CommandReceiver<RootCommand>,
        control_rx: &CommandReceiver<ControlCommand>,
        stopped: &AtomicBool,
    ) -> Option<u64> {
        'broker: loop {
            let observed = self.wake.revision();
            if stopped.load(Ordering::Acquire) {
                break;
            }
            let mut active_tick = false;
            for _ in 0..MAX_CONTROL_COMMANDS_PER_TICK {
                match control_rx.try_recv() {
                    Ok(command) => {
                        active_tick = true;
                        if self.handle_control(command) || stopped.load(Ordering::Acquire) {
                            break 'broker;
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        break 'broker;
                    }
                }
            }
            self.enforce_deadlines();

            for _ in 0..MAX_ROOT_COMMANDS_PER_TICK {
                match root_rx.try_recv() {
                    Ok(RootCommand::Start(request)) => {
                        active_tick = true;
                        self.accept_start(request);
                    }
                    Ok(RootCommand::ReleaseIdle { ack }) => {
                        active_tick = true;
                        if !ack.is_closed() {
                            let _ = ack.send(self.release_idle_worker());
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => break,
                }
            }

            for _ in 0..MAX_FRAMES_PER_TICK {
                let frame = match self.worker.as_mut() {
                    Some(worker) => worker.transport.try_recv_frame(),
                    None => Ok(None),
                };
                match frame {
                    Ok(Some(frame)) => {
                        active_tick = true;
                        self.handle_frame(frame);
                        if self.worker.is_none() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(error) => {
                        active_tick = true;
                        self.reader_failed(error);
                        break;
                    }
                }
            }

            if !active_tick {
                if self.worker.is_none()
                    && self.retired_manifest.is_some()
                    && self.pending.is_empty()
                    && self.callbacks.is_empty()
                {
                    return Some(observed);
                }
                let deadline = self
                    .pending
                    .values()
                    .map(|pending| {
                        pending
                            .cancel
                            .map_or(pending.invocation.deadline, |cancel| cancel.deadline)
                    })
                    .min();
                self.wake.wait(
                    observed,
                    deadline.map(|value| value.saturating_duration_since(Instant::now())),
                );
            }
        }
        self.reset_generation(ComponentFailure::Shutdown);
        None
    }

    fn handle_control(&mut self, command: ControlCommand) -> bool {
        match command {
            ControlCommand::ReleaseAfterDiscovery { ack } => {
                let result = if self.runtime_started {
                    Ok(false)
                } else {
                    self.release_idle_worker()
                };
                let _ = ack.send(result);
            }
            ControlCommand::EnsureReady { ack } => {
                // Readiness still requires the live, validated generation.
                // Metadata is copied only for callers that actually request it.
                let result = self
                    .ensure_worker()
                    .map(|_| ())
                    .map_err(|error| format!("{error:#}"));
                let _ = ack.send(result);
            }
            ControlCommand::ReadManifest {
                allow_retired_metadata,
                ack,
            } => {
                if allow_retired_metadata && let Some(manifest) = &self.retired_manifest {
                    let _ = ack.send(Ok(manifest.clone()));
                    return false;
                }
                let result = self
                    .ensure_worker()
                    .map(|worker| worker.manifest.clone())
                    .map_err(|error| format!("{error:#}"));
                let _ = ack.send(result);
            }
            ControlCommand::StartNested(request) => self.accept_start(*request),
            ControlCommand::Cancel {
                id,
                generation,
                cause,
                ack,
            } => {
                let result = self.cancel(&id, generation, cause);
                let _ = ack.send(result);
            }
            ControlCommand::CallbackComplete {
                generation,
                callback_id,
                result,
                trace,
            } => self.complete_callback(generation, &callback_id, result, trace.map(|s| *s)),
            ControlCommand::Inspect { ack } => {
                let _ = ack.send(self.snapshot());
            }
            ControlCommand::Reset { ack } => {
                self.reset_generation(ComponentFailure::Shutdown);
                let _ = ack.send(());
            }
            ControlCommand::Shutdown => return true,
        }
        false
    }

    fn snapshot(&self) -> ComponentBrokerSnapshot {
        ComponentBrokerSnapshot {
            generation: self.generation,
            pid: self.worker.as_ref().map(|worker| worker.transport.pid()),
            active_invocations: self.active_roots + self.active_nested,
            pending_invocations: self.pending.len(),
            pending_callbacks: self.callbacks.len(),
            last_failure: self.last_failure,
            last_failure_reason: self.last_failure_reason.clone(),
        }
    }

    fn release_idle_worker(&mut self) -> Result<bool, ComponentBrokerError> {
        if !self.pending.is_empty() || !self.callbacks.is_empty() {
            return Ok(false);
        }
        let Some(mut worker) = self.worker.take() else {
            return Ok(false);
        };
        if let Err(error) = worker.transport.terminate() {
            let reason = format!(
                "failed to terminate idle component generation {}: {error:#}",
                self.generation,
            );
            self.resource_failure(reason.clone());
            return Err(ComponentBrokerError::new(
                ComponentBrokerErrorKind::RuntimeUnavailable,
                reason,
            ));
        }
        self.retired_manifest = Some(worker.manifest);
        self.advance_generation();
        Ok(true)
    }

    fn ensure_worker(&mut self) -> Result<&WorkerGeneration> {
        if self.worker.is_none() {
            self.retired_manifest = None;
            self.worker = Some(self.start_worker()?);
        }
        Ok(self.worker.as_ref().expect("initialized worker"))
    }

    fn start_worker(&mut self) -> Result<WorkerGeneration> {
        let transport = ProcessTransport::spawn_with_wake(
            &self.spec,
            NewlineJsonFraming::new(self.options.max_inbound_frame_bytes),
            self.options.transport_limits(),
            self.wake.clone(),
        )
        .map_err(|error| {
            self.resource_failure(format!(
                "failed to spawn component generation {}: {error:#}",
                self.generation
            ));
            component_spawn_error(error)
        })?;
        initialize_transport(
            transport,
            &self.binding,
            self.generation,
            self.options.handshake_timeout,
        )
        .map_err(|error| {
            let reason = format!(
                "component generation {} failed strict initialization: {error:#}",
                self.generation
            );
            self.protocol_failure(reason.clone());
            anyhow::anyhow!(reason)
        })
    }

    fn accept_start(&mut self, request: StartRequest) {
        if request.terminal.receiver_dropped() {
            return;
        }
        if request.bootstrap && (self.runtime_started || !self.pending.is_empty()) {
            request.ack.send(Err(ComponentBrokerError::new(
                ComponentBrokerErrorKind::BootstrapClosed,
                "component-v1 bootstrap is closed after runtime traffic starts",
            )));
            return;
        }
        let authority = match self.binding.authority(&request.target) {
            Ok(export) => export,
            Err(error) => {
                request.ack.send(Err(ComponentBrokerError::new(
                    ComponentBrokerErrorKind::InvalidInput,
                    error.to_string(),
                )));
                return;
            }
        };
        if !authority.allows_module_method(&request.method) {
            request.ack.send(Err(ComponentBrokerError::new(
                ComponentBrokerErrorKind::InvalidInput,
                format!(
                    "module method {:?} is not part of {}/{}",
                    request.method, authority.slot, authority.contract_version
                ),
            )));
            return;
        }

        let (root_id, parent_id, depth, effective_deadline) = match &request.parent {
            Some(parent_ref) => {
                let Some(parent) = self.pending.get(parent_ref.id()) else {
                    request.ack.send(Err(ComponentBrokerError::new(
                        ComponentBrokerErrorKind::ParentInactive,
                        format!("parent invocation {} is not active", parent_ref.id()),
                    )));
                    return;
                };
                if parent_ref.generation != self.generation
                    || parent.invocation != *parent_ref
                    || parent.cancel.is_some()
                {
                    request.ack.send(Err(ComponentBrokerError::new(
                        ComponentBrokerErrorKind::ParentInactive,
                        format!("parent invocation {} is stale or canceled", parent_ref.id()),
                    )));
                    return;
                }
                let depth = parent.invocation.depth.saturating_add(1);
                if depth > self.options.max_callback_depth {
                    request.ack.send(Err(ComponentBrokerError::new(
                        ComponentBrokerErrorKind::Admission,
                        format!(
                            "nested invocation depth {depth} exceeds max {}",
                            self.options.max_callback_depth
                        ),
                    )));
                    return;
                }
                if self.active_nested >= self.options.max_active_nested
                    || self.active_roots + self.active_nested >= self.options.max_active_total
                {
                    request.ack.send(Err(ComponentBrokerError::new(
                        ComponentBrokerErrorKind::Admission,
                        "component-v1 nested admission capacity is exhausted",
                    )));
                    return;
                }
                (
                    parent.invocation.root_id.clone(),
                    Some(parent_ref.id.clone()),
                    depth,
                    request.deadline.min(parent.invocation.deadline),
                )
            }
            None => {
                let pending_roots = self
                    .pending
                    .values()
                    .filter(|pending| pending.is_root())
                    .count();
                if request.expected_generation.is_none()
                    && pending_roots >= self.options.max_pending_roots
                {
                    request.ack.send(Err(ComponentBrokerError::new(
                        ComponentBrokerErrorKind::Admission,
                        format!(
                            "component-v1 root pending capacity exhausted: max {}",
                            self.options.max_pending_roots
                        ),
                    )));
                    return;
                }
                (String::new(), None, 0, request.deadline)
            }
        };

        if request
            .expected_generation
            .is_some_and(|generation| generation != self.generation || self.worker.is_none())
        {
            request.ack.send(Err(ComponentBrokerError::new(
                ComponentBrokerErrorKind::RuntimeUnavailable,
                "terminal worker generation is no longer available",
            )));
            return;
        }
        // Generation-fenced controls use the bounded reserved lane, so a
        // long-running root cannot prevent stdin delivery to its own process.
        let side_control = request.expected_generation.is_some();
        if side_control
            && (self.active_nested >= self.options.max_active_nested
                || self.active_roots + self.active_nested >= self.options.max_active_total)
        {
            request.ack.send(Err(ComponentBrokerError::new(
                ComponentBrokerErrorKind::Admission,
                "side-control capacity exhausted",
            )));
            return;
        }
        let worker = match self.ensure_worker() {
            Ok(worker) => worker,
            Err(error) => {
                request.ack.send(Err(ComponentBrokerError::new(
                    ComponentBrokerErrorKind::RuntimeUnavailable,
                    format!("component-v1 worker startup failed; next call may retry: {error:#}"),
                )));
                return;
            }
        };
        // Initialization may block while the caller abandons admission.
        if request.terminal.receiver_dropped() {
            return;
        }
        if let Some(feature) = authority.feature_for_module_method(&request.method) {
            let acknowledged = worker.manifest.exports.iter().any(|export| {
                export.slot == request.target.slot
                    && export.module_id == request.target.module_id
                    && export.module_features.iter().any(|value| value == feature)
            });
            if !acknowledged {
                // This is an admission disposition, never a worker-supplied
                // RPC error. Reject before allocating an id or touching siblings.
                request.ack.send(Err(ComponentBrokerError::new(
                    ComponentBrokerErrorKind::UnsupportedFeature,
                    format!(
                        "component generation {} export {}/{} did not acknowledge {feature:?}",
                        self.generation, request.target.slot, request.target.module_id
                    ),
                )));
                return;
            }
        }
        let pid = worker.transport.pid();
        let id = wire::host_id(self.generation, self.next_host_sequence);
        self.next_host_sequence = self.next_host_sequence.saturating_add(1);
        let root_id = if root_id.is_empty() {
            id.clone()
        } else {
            root_id
        };
        let invocation = InvocationRef {
            id: id.clone(),
            generation: self.generation,
            target: request.target,
            root_id,
            parent_id,
            depth,
            deadline: effective_deadline,
        };
        let meta = StartMeta {
            invocation: invocation.clone(),
            pid,
        };
        let pending = PendingInvocation {
            read: None,
            history: None,
            side_control,
            invocation,
            method: request.method,
            authority,
            dispatcher: request.dispatcher,
            executor: request.executor,
            terminal: request.terminal,
            notifications: request.notifications,
            dispatch: Dispatch::Queued(request.params),
            cancel: None,
            outstanding_callbacks: Default::default(),
        };
        let is_root = pending.is_root();
        self.pending.insert(id.clone(), pending);
        if !request.bootstrap {
            self.runtime_started = true;
        }
        if !request.ack.send(Ok(meta)) {
            // No caller can own this invocation, and it has not been queued.
            self.finish_without_admission(&id, InvocationTerminal::Canceled);
            return;
        }

        if effective_deadline <= Instant::now() {
            self.finish(&id, InvocationTerminal::TimedOut);
        } else if is_root && !self.can_activate_root() {
            self.queued_roots.push_back(id);
        } else {
            self.activate(&id);
        }
    }

    pub(super) fn can_activate_root(&self) -> bool {
        self.active_roots < self.options.max_active_roots
            && self.active_roots + self.active_nested
                < self.options.max_active_total - self.options.reserved_nested
    }

    pub(super) fn activate(&mut self, id: &str) {
        let pending = self
            .pending
            .get_mut(id)
            .expect("pending invocation disappeared before activation");
        let Dispatch::Queued(params) = &mut pending.dispatch else {
            panic!("invocation activated twice");
        };
        if let Some(cancel) = pending.cancel {
            // Cancellation already visited the tree; inactive records normally
            // settle immediately. Preserve its recorded cause if one remains.
            self.finish_without_admission(id, InvocationTerminal::canceled(cancel.cause));
            return;
        }
        let cause = if pending.terminal.receiver_dropped() {
            Some(CancelCause::User)
        } else if pending.invocation.deadline <= Instant::now() {
            Some(CancelCause::Timeout)
        } else {
            None
        };
        if let Some(cause) = cause {
            // Queued parents can already own nested invocations. Cancel the
            // whole tree before the caller continues iterative admission.
            let generation = pending.invocation.generation;
            let _ = self.cancel_without_admission(id, generation, cause);
            return;
        }

        let supports_budget = self.worker.as_ref().is_some_and(|worker| {
            worker
                .manifest
                .metadata
                .0
                .get(proteus_kernel_contracts::process_module::PROCESS_INVOCATION_BUDGET_METADATA)
                .and_then(serde_json::Value::as_bool)
                == Some(true)
        });
        let trace = super::history::trace::Sample::invocation(
            &pending.invocation.target.slot,
            &pending.method,
            params,
        );
        let history = self.worker.as_ref().and_then(|worker| {
            if worker
                .manifest
                .metadata
                .0
                .get(super::history::FEATURE)?
                .as_bool()
                != Some(true)
            {
                return None;
            }
            let scope = worker.chunks.as_ref().and_then(|t| t.scope);
            pending.read = super::history::Read::negotiate_scoped(
                scope,
                worker.stored.as_ref(),
                &pending.invocation.target,
                &pending.method,
                params,
                true,
            );
            // An unclaimed frame can still be withdrawn. Never build a delta
            // on it, even if it has already been admitted by the broker.
            let previous = worker
                .history
                .as_ref()
                .filter(|(dispatch, _)| dispatch.is_started())
                .map(|(_, base)| base);
            super::history::Base::send_scoped(
                scope,
                previous,
                id,
                &pending.invocation.target,
                &pending.method,
                params,
            )
        });
        let frame = match wire::invocation_request(
            id,
            &pending.method,
            &pending.invocation.target,
            &pending.invocation.root_id,
            pending.invocation.parent_id.as_deref(),
            pending.invocation.depth,
            supports_budget.then(|| {
                let remaining = pending
                    .invocation
                    .deadline
                    .saturating_duration_since(Instant::now());
                u64::try_from(remaining.as_millis())
                    .unwrap_or(u64::MAX)
                    .saturating_add(1)
            }),
            params.take(),
        ) {
            Ok(frame) => frame,
            Err(error) => {
                self.protocol_failure(format!("failed to encode invocation {id}: {error}"));
                return;
            }
        };
        let dispatch = self
            .worker
            .as_ref()
            .expect("active invocation requires a worker")
            .queue(
                frame,
                ProcessFrameLane::Data,
                self.options.max_outbound_frame_bytes,
                trace,
            );
        let dispatch = match dispatch {
            Ok(dispatch) => dispatch,
            Err(SendFrameError::FrameTooLarge {
                bytes,
                max_frame_bytes,
            }) => {
                // No bytes or queue slots have been consumed. Keep the worker,
                // its other invocations and the outer admission loop alive.
                self.finish_without_admission(
                    id,
                    InvocationTerminal::FrameTooLarge {
                        bytes,
                        max_frame_bytes,
                    },
                );
                return;
            }
            Err(error) => {
                self.resource_failure(format!("failed to queue invocation {id}: {error}"));
                return;
            }
        };
        if let Some(base) = history {
            if matches!(pending.invocation.target.slot.as_str(), "workflow" | "hook") {
                pending.history = Some(std::sync::Arc::new(std::sync::Mutex::new(base.clone())));
            }
            if let Some(base) = base.connection_base() {
                self.worker.as_mut().unwrap().history = Some((dispatch.clone(), base));
            }
        }
        pending.dispatch = Dispatch::Active(dispatch);
        if pending.is_root() {
            self.active_roots += 1;
        } else {
            self.active_nested += 1;
        }
    }
}

fn component_spawn_error(error: anyhow::Error) -> anyhow::Error {
    error.context("failed to spawn component process")
}

#[cfg(test)]
#[path = "runtime_tests.rs"]
mod tests;
