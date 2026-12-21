use std::sync::{Arc, mpsc::TrySendError};

use proteus_kernel_contracts::process_module::{
    PROCESS_MODULE_ACTIVITY_METHOD, PROCESS_MODULE_PROGRESS_METHOD,
};
use proteus_process_host::ProcessFrameLane;
use serde_json::Value;

use crate::ProcessModuleRpcError;

use super::{
    ComponentFrame, WireDirection,
    broker::ControlCommand,
    history::trace::Sample,
    invocation::ComponentHostRequest,
    json_size::serialized_payload_len,
    parse_component_frame, parse_wire_id,
    pending::{LoopState, PendingCallback},
    wire::{self, CallbackParams, NotificationParams},
};

impl LoopState {
    pub(super) fn handle_frame(&mut self, frame: Value) {
        let trace = Sample::incoming(self, &frame);
        let frame = if let Some(transfers) = self.worker.as_mut().and_then(|w| w.chunks.as_mut()) {
            let canceled = super::history::chunks::Receiver::reply_id(&frame)
                .and_then(|id| self.pending.get(id))
                .is_some_and(|p| p.cancel.is_some());
            match transfers.incoming.receive_or_discard(frame, canceled) {
                Ok(Some(frame)) => frame,
                Ok(None) => return,
                Err(error) => {
                    self.protocol_failure(format!("invalid history transfer: {error:#}"));
                    return;
                }
            }
        } else {
            frame
        };
        let incoming = match parse_component_frame(frame) {
            Ok(incoming) => incoming,
            Err(error) => {
                self.protocol_failure(format!("invalid component-v1 frame: {error:#}"));
                return;
            }
        };
        match incoming {
            ComponentFrame::Response { id, result } => self.handle_response(id, result, trace),
            ComponentFrame::Request { id, method, params } => {
                self.handle_callback(id, method, params, trace)
            }
            ComponentFrame::Notification { method, params } => {
                self.handle_notification(method, params)
            }
        }
    }

    fn handle_response(
        &mut self,
        id: String,
        mut result: Result<Value, ProcessModuleRpcError>,
        trace: Option<Sample>,
    ) {
        let wire_id = match parse_wire_id(&id) {
            Ok(wire_id) => wire_id,
            Err(error) => {
                self.protocol_failure(format!("invalid response id {id:?}: {error}"));
                return;
            }
        };
        if wire_id.direction != WireDirection::Host
            || wire_id.generation != self.generation
            || wire_id.sequence == 0
        {
            self.protocol_failure(format!(
                "response id {id:?} has wrong direction or generation"
            ));
            return;
        }
        let Some(pending) = self.pending.get(&id) else {
            self.protocol_failure(format!(
                "response references unknown or terminal invocation {id}"
            ));
            return;
        };
        if !pending.is_visible_to_worker() {
            self.protocol_failure(format!(
                "response references invocation {id} before its request reached the worker"
            ));
            return;
        }
        if !pending.outstanding_callbacks.is_empty() {
            self.protocol_failure(format!(
                "invocation {id} returned terminal response with live callbacks"
            ));
            return;
        }
        if pending.cancel.is_some() {
            self.finish(&id, pending.terminal_from_response(result));
            return;
        }
        if pending.invocation.target.slot == "hook"
            && let (Some(history), Ok(value)) = (&pending.history, &mut result)
        {
            let reply = history.lock().unwrap().hook_reply(value, false);
            if let Err(error) = reply {
                self.protocol_failure(format!("invalid hook history: {error}"));
                return;
            }
        }
        if let (Some(read), Ok(value)) = (&pending.read, &mut result) {
            match read.receive(&id, value) {
                Ok(Some(stored)) => {
                    self.worker.as_mut().expect("live worker").stored = Some(stored)
                }
                Ok(None) => {}
                Err(error) => {
                    self.protocol_failure(format!("invalid history reply: {error}"));
                    return;
                }
            }
        }
        if let (Some(sample), Ok(body)) = (trace, &result) {
            sample.received(body);
        }
        let terminal = pending.terminal_from_response(result);
        self.finish(&id, terminal);
    }

    fn handle_callback(
        &mut self,
        id: String,
        method: String,
        params: Value,
        trace: Option<Sample>,
    ) {
        let wire_id = match parse_wire_id(&id) {
            Ok(wire_id) => wire_id,
            Err(error) => {
                self.protocol_failure(format!("invalid callback id {id:?}: {error}"));
                return;
            }
        };
        if wire_id.direction != WireDirection::Module
            || wire_id.generation != self.generation
            || wire_id.sequence == 0
        {
            self.protocol_failure(format!(
                "callback id {id:?} has wrong direction or generation"
            ));
            return;
        }
        if let Err(error) = self
            .used_callback_ids
            .insert(wire_id.sequence, self.options.max_callback_id_ranges)
        {
            match error {
                super::callback_ids::InsertError::Reused => {
                    self.protocol_failure(format!("callback id {id} was reused"))
                }
                super::callback_ids::InsertError::Capacity => self.resource_failure(
                    "component exceeded callback-id range retention limit".into(),
                ),
            }
            return;
        }
        let callback_params = match serde_json::from_value::<CallbackParams>(params) {
            Ok(params) => params,
            Err(error) => {
                self.protocol_failure(format!("callback {id} has invalid params: {error}"));
                return;
            }
        };
        let parent_wire_id = match parse_wire_id(&callback_params.invocation_id) {
            Ok(parent_id) => parent_id,
            Err(error) => {
                self.protocol_failure(format!(
                    "callback {id} names invalid parent {:?}: {error}",
                    callback_params.invocation_id
                ));
                return;
            }
        };
        if parent_wire_id.direction != WireDirection::Host
            || parent_wire_id.generation != self.generation
            || parent_wire_id.sequence == 0
        {
            self.protocol_failure(format!(
                "callback {id} names wrong-generation parent {:?}",
                callback_params.invocation_id
            ));
            return;
        }
        let Some(parent) = self.pending.get(&callback_params.invocation_id) else {
            self.protocol_failure(format!(
                "callback {id} names forged, stale, or terminal parent {:?}",
                callback_params.invocation_id
            ));
            return;
        };
        if !parent.is_visible_to_worker() {
            self.protocol_failure(format!(
                "callback {id} references parent {} before its request reached the worker",
                callback_params.invocation_id
            ));
            return;
        }
        if parent.cancel.is_some() {
            self.protocol_failure(format!(
                "callback {id} arrived after parent {} was canceled",
                callback_params.invocation_id
            ));
            return;
        }
        if !parent.authority.allows_host_method(&method) {
            let error = ProcessModuleRpcError::new(
                -32601,
                format!(
                    "host method {method:?} is forbidden for {}/{}",
                    parent.authority.slot, parent.authority.contract_version
                ),
            );
            self.queue_callback_response(&id, Err(error), None);
            self.protocol_failure(format!(
                "callback {id} requested forbidden host method {method:?}"
            ));
            return;
        }

        let root_id = parent.invocation.root_id.clone();
        let callback_count = self
            .pending_callback_counts
            .get(&root_id)
            .copied()
            .unwrap_or(0);
        if callback_count >= self.options.max_pending_callbacks_per_root {
            let error = ProcessModuleRpcError::new(
                -32012,
                format!(
                    "root invocation {root_id} exceeded pending callback limit {}",
                    self.options.max_pending_callbacks_per_root
                ),
            );
            self.queue_callback_response(&id, Err(error), None);
            return;
        }
        if self.callbacks.len() >= self.options.max_pending_callbacks {
            let error = ProcessModuleRpcError::new(
                -32013,
                format!(
                    "component exceeded pending callback limit {}",
                    self.options.max_pending_callbacks
                ),
            );
            self.queue_callback_response(&id, Err(error), None);
            return;
        }
        let Some(executor) = parent.executor.clone() else {
            let error = ProcessModuleRpcError::new(
                -32601,
                "host callbacks are forbidden during synchronous invocation",
            );
            self.queue_callback_response(&id, Err(error), None);
            self.protocol_failure(format!("synchronous invocation received callback {id}"));
            return;
        };
        let dispatcher = Arc::clone(&parent.dispatcher);
        let history = parent.history.clone();
        let mut request = ComponentHostRequest {
            invocation: parent.invocation.clone(),
            method,
            params: callback_params.params,
        };
        let generation = self.generation;
        let callback_id = id.clone();
        let control_tx = self.control_tx.clone();
        let task = executor.spawn(async move {
            let mut reply_trace = None;
            let preparation = if let Some(history) = &history {
                let base = history.lock().unwrap().clone();
                base.begin(&request.method, &mut request.params, false)
            } else {
                Ok(None)
            };
            let result = match preparation {
                Ok(next) => {
                    if let Some(sample) = &trace {
                        sample.received(&request.params);
                    }
                    dispatcher.dispatch(request).await.and_then(|mut value| {
                        reply_trace = trace.as_ref().map(|sample| sample.reply(&value));
                        if let (Some(next), Some(history)) = (next, history) {
                            next.finish(&mut value, true)
                                .map_err(|e| ProcessModuleRpcError::new(-32603, e.to_string()))?;
                            *history.lock().unwrap() = next;
                        }
                        Ok(value)
                    })
                }
                Err(e) => Err(ProcessModuleRpcError::new(-32602, e.to_string())),
            };
            let command = ControlCommand::CallbackComplete {
                generation,
                callback_id,
                trace: reply_trace.filter(|_| result.is_ok()),
                result,
            };
            match control_tx.try_send(command) {
                Ok(()) | Err(TrySendError::Disconnected(_)) => {}
                Err(TrySendError::Full(command)) => {
                    // Completion delivery must be reliable, but a full host
                    // control queue must not block a Tokio worker thread.
                    let _ = tokio::task::spawn_blocking(move || control_tx.send(command)).await;
                }
            }
        });
        let abort = task.abort_handle();
        drop(task);
        *self
            .pending_callback_counts
            .entry(root_id.clone())
            .or_default() += 1;
        self.callbacks.insert(
            id.clone(),
            PendingCallback {
                parent_id: callback_params.invocation_id.clone(),
                root_id,
                abort,
            },
        );
        self.pending
            .get_mut(&callback_params.invocation_id)
            .expect("callback parent disappeared before task registration")
            .outstanding_callbacks
            .insert(id);
    }

    pub(super) fn complete_callback(
        &mut self,
        generation: u64,
        callback_id: &str,
        result: Result<Value, ProcessModuleRpcError>,
        trace: Option<Sample>,
    ) {
        if generation != self.generation {
            return;
        }
        let Some(callback) = self.remove_callback(callback_id) else {
            return;
        };
        let Some(parent) = self.pending.get_mut(&callback.parent_id) else {
            return;
        };
        parent.outstanding_callbacks.remove(callback_id);
        self.queue_callback_response(callback_id, result, trace);
    }

    fn queue_callback_response(
        &mut self,
        callback_id: &str,
        result: Result<Value, ProcessModuleRpcError>,
        trace: Option<Sample>,
    ) {
        let frame = match result {
            Ok(value) => wire::callback_result(callback_id, value),
            Err(error) => wire::callback_error(callback_id, &error),
        };
        let send_result = self.worker.as_ref().map(|worker| {
            worker.queue(
                frame,
                ProcessFrameLane::Control,
                self.options.max_outbound_frame_bytes,
                trace,
            )
        });
        if let Some(Err(error)) = send_result {
            self.resource_failure(format!(
                "failed to queue callback response {callback_id}: {error}"
            ));
        }
    }

    fn handle_notification(&mut self, method: String, params: Value) {
        if !matches!(
            method.as_str(),
            PROCESS_MODULE_PROGRESS_METHOD | PROCESS_MODULE_ACTIVITY_METHOD
        ) {
            self.protocol_failure(format!(
                "component sent unsupported notification {method:?}"
            ));
            return;
        }
        let params = match serde_json::from_value::<NotificationParams>(params) {
            Ok(params) => params,
            Err(error) => {
                self.protocol_failure(format!(
                    "notification {method:?} has invalid params: {error}"
                ));
                return;
            }
        };
        let wire_id = match parse_wire_id(&params.invocation_id) {
            Ok(id) => id,
            Err(error) => {
                self.protocol_failure(format!(
                    "notification names invalid invocation {:?}: {error}",
                    params.invocation_id
                ));
                return;
            }
        };
        if wire_id.direction != WireDirection::Host
            || wire_id.generation != self.generation
            || wire_id.sequence == 0
        {
            self.protocol_failure(format!(
                "notification names wrong-generation invocation {:?}",
                params.invocation_id
            ));
            return;
        }
        let Some(pending) = self.pending.get(&params.invocation_id) else {
            self.protocol_failure(format!(
                "notification names unknown or terminal invocation {:?}",
                params.invocation_id
            ));
            return;
        };
        if !pending.is_visible_to_worker() {
            self.protocol_failure(format!(
                "notification references invocation {} before its request reached the worker",
                params.invocation_id
            ));
            return;
        }
        let _delivery = pending
            .notifications
            .try_send(method, params.payload, |payload| {
                serialized_payload_len(payload).unwrap_or(usize::MAX)
            });
    }
}
