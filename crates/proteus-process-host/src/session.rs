use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};

use crate::{
    Framing, ProcessFrameWriter, ProcessLifecycle, ProcessSpec, ProcessTransport,
    ProcessTransportLimits, ReceiveFrameError, ReceiveLimits, receive::BufferedFrame,
};

fn drain_buffered_notifications(notifications: &mut Vec<BufferedFrame>) -> Vec<Value> {
    const REUSABLE_SLOTS: usize = 32;

    let drained = notifications
        .drain(..)
        .map(BufferedFrame::into_value)
        .collect();
    // A transient burst should not set this long-lived worker's idle footprint.
    // Keep the usual small queue warm without retaining a bulk allocation.
    if notifications.capacity() > REUSABLE_SLOTS {
        *notifications = Vec::new();
    }
    drained
}

#[cfg(test)]
mod notification_storage_tests;

/// Sequential JSON-RPC-style facade over a protocol-neutral duplex transport.
///
/// LSP keeps its existing
/// single-caller semantics here. New multiplexed protocol layers use
/// [`ProcessTransport`] directly instead of duplicating child ownership.
#[derive(Debug)]
pub struct ProcessSession<F: Framing> {
    transport: ProcessTransport<F>,
    next_request_id: i64,
    notifications: Vec<BufferedFrame>,
}

fn outbound_message(id: Option<i64>, method: &str, params: Value) -> Value {
    // Build only the RPC metadata through serde; the caller already owns a
    // JSON tree. Move it into the same envelope instead of serializing a copy.
    let mut message = match id {
        Some(id) => json!({"jsonrpc": "2.0", "id": id, "method": method}),
        None => json!({"jsonrpc": "2.0", "method": method}),
    };
    message["params"] = params;
    message
}

impl<F: Framing> ProcessSession<F> {
    pub fn spawn(spec: &ProcessSpec, framing: F) -> Result<Self> {
        Self::spawn_with_transport_limits(spec, framing, ProcessTransportLimits::default())
    }

    pub fn spawn_with_receive_limits(
        spec: &ProcessSpec,
        framing: F,
        receive_limits: ReceiveLimits,
    ) -> Result<Self> {
        Self::spawn_with_transport_limits(
            spec,
            framing,
            ProcessTransportLimits::new(receive_limits, crate::DEFAULT_MAX_QUEUED_WRITES),
        )
    }

    pub fn spawn_with_transport_limits(
        spec: &ProcessSpec,
        framing: F,
        limits: ProcessTransportLimits,
    ) -> Result<Self> {
        Ok(Self {
            transport: ProcessTransport::spawn_with_limits(spec, framing, limits)?,
            next_request_id: 1,
            notifications: Vec::new(),
        })
    }

    pub fn pid(&self) -> u32 {
        self.transport.pid()
    }

    pub fn lifecycle(&self) -> ProcessLifecycle {
        self.transport.lifecycle()
    }

    pub fn frame_writer(&self) -> ProcessFrameWriter {
        self.transport.frame_writer()
    }

    /// Sends one protocol-neutral frame to the child.
    pub fn send_frame(&mut self, message: Value) -> Result<()> {
        self.transport.send_frame(message).map_err(Into::into)
    }

    /// Waits for one protocol-neutral frame without changing process state on
    /// timeout. The caller decides whether to continue, abort, or terminate.
    pub fn recv_frame(
        &mut self,
        timeout: Duration,
    ) -> std::result::Result<Value, ReceiveFrameError> {
        self.recv_buffered_frame(timeout)
            .map(BufferedFrame::into_value)
    }

    /// Returns a queued frame immediately, or `None` while the reader remains
    /// live and no frame is ready.
    pub fn try_recv_frame(&mut self) -> std::result::Result<Option<Value>, ReceiveFrameError> {
        self.try_recv_buffered_frame()
            .map(|frame| frame.map(BufferedFrame::into_value))
    }

    pub fn request(&mut self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let request_id = self.next_request_id();
        let request = outbound_message(Some(request_id), method, params);
        let started = Instant::now();
        let dispatch = self.frame_writer().queue_frame(request)?;
        match dispatch.wait_timeout(timeout.saturating_sub(started.elapsed())) {
            Some(result) => result?,
            None => {
                self.terminate_best_effort();
                bail!(
                    "child did not accept request within {}ms",
                    timeout.as_millis()
                );
            }
        }
        self.recv_response(request_id, started, timeout)
    }

    pub fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        self.send_frame(outbound_message(None, method, params))
    }

    pub fn drain_notifications(&mut self) -> Vec<Value> {
        drain_buffered_notifications(&mut self.notifications)
    }

    pub fn wait_notification(&mut self, method: &str, timeout: Duration) -> Result<Value> {
        if let Some(index) = self
            .notifications
            .iter()
            .position(|message| notification_method(message.value()) == Some(method))
        {
            return Ok(self.notifications.remove(index).into_value());
        }

        let started = Instant::now();
        loop {
            let message = self.recv_frame_before(started, timeout, "notification")?;
            if notification_method(message.value()) == Some(method) {
                return Ok(message.into_value());
            }
            if is_notification(message.value()) {
                self.notifications.push(message);
            }
        }
    }

    fn recv_response(
        &mut self,
        expected_id: i64,
        started: Instant,
        timeout: Duration,
    ) -> Result<Value> {
        loop {
            let mut message = self.recv_frame_before(started, timeout, "response")?;
            if is_notification(message.value()) {
                self.notifications.push(message);
                continue;
            }

            let Some(id) = message.value().get("id") else {
                continue;
            };
            if id != &json!(expected_id) {
                bail!("response id {id} did not match expected id {expected_id}");
            }
            if let Some(error) = message.value().get("error") {
                bail!("JSON-RPC error response: {error}");
            }
            return message
                .take_field("result")
                .ok_or_else(|| anyhow!("JSON-RPC response missing result"));
        }
    }

    fn recv_frame_before(
        &mut self,
        started: Instant,
        timeout: Duration,
        expected: &str,
    ) -> Result<BufferedFrame> {
        let elapsed = started.elapsed();
        if elapsed >= timeout {
            self.terminate_best_effort();
            bail!(
                "child did not send {expected} within {}ms",
                timeout.as_millis()
            );
        }

        match self.recv_buffered_frame(timeout - elapsed) {
            Ok(frame) => Ok(frame),
            Err(ReceiveFrameError::Timeout { .. }) => {
                self.terminate_best_effort();
                bail!(
                    "child did not send {expected} within {}ms",
                    timeout.as_millis()
                );
            }
            Err(error) => Err(error.into()),
        }
    }

    fn recv_buffered_frame(
        &mut self,
        timeout: Duration,
    ) -> std::result::Result<BufferedFrame, ReceiveFrameError> {
        self.transport.recv_buffered_frame(timeout)
    }

    fn try_recv_buffered_frame(
        &mut self,
    ) -> std::result::Result<Option<BufferedFrame>, ReceiveFrameError> {
        self.transport.try_recv_buffered_frame()
    }

    fn next_request_id(&mut self) -> i64 {
        let request_id = self.next_request_id;
        self.next_request_id += 1;
        request_id
    }

    /// Terminates the child without creating a replacement session.
    pub fn terminate(&mut self) -> Result<()> {
        self.transport.terminate()
    }

    fn terminate_best_effort(&mut self) {
        let _ = self.terminate();
    }
}

fn is_notification(message: &Value) -> bool {
    notification_method(message).is_some()
}

fn notification_method(message: &Value) -> Option<&str> {
    // A peer request can share the method name of a notification. Both the
    // current wait and deferred queue use the same notification classifier.
    if message.get("id").is_some() {
        return None;
    }
    message.get("method").and_then(Value::as_str)
}
