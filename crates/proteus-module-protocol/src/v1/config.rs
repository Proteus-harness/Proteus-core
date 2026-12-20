use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use proteus_process_host::{
    DEFAULT_MAX_QUEUED_CONTROL_WRITE_BYTES, DEFAULT_MAX_QUEUED_CONTROL_WRITES,
    DEFAULT_MAX_QUEUED_WRITE_BYTES, DEFAULT_MAX_QUEUED_WRITES, ProcessTransportLimits,
    ReceiveLimits,
};

use super::transport_config::DEFAULT_COMPONENT_MAX_FRAME_BYTES;

pub const DEFAULT_V3_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_V3_CANCEL_GRACE: Duration = Duration::from_millis(250);

/// Host-owned bounds for one configured component. None of these limits may
/// vary by `module_id`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ComponentBrokerOptions {
    pub handshake_timeout: Duration,
    pub cancel_grace: Duration,
    pub receive_limits: ReceiveLimits,
    pub notification_limits: ReceiveLimits,
    pub data_writer_capacity: usize,
    pub control_writer_capacity: usize,
    pub max_outbound_frame_bytes: usize,
    pub max_inbound_frame_bytes: usize,
    pub data_writer_byte_capacity: usize,
    pub control_writer_byte_capacity: usize,
    pub root_command_capacity: usize,
    pub control_command_capacity: usize,
    pub max_active_roots: usize,
    pub max_pending_roots: usize,
    pub max_active_total: usize,
    pub reserved_nested: usize,
    pub max_active_nested: usize,
    pub max_callback_depth: usize,
    /// Concurrent callbacks across all invocations descended from one root.
    pub max_pending_callbacks_per_root: usize,
    pub max_pending_callbacks: usize,
    pub max_callback_id_ranges: usize,
}

impl Default for ComponentBrokerOptions {
    fn default() -> Self {
        Self {
            handshake_timeout: DEFAULT_V3_HANDSHAKE_TIMEOUT,
            cancel_grace: DEFAULT_V3_CANCEL_GRACE,
            receive_limits: ReceiveLimits::new(4096, 32 * 1024 * 1024),
            notification_limits: ReceiveLimits::new(64, 4 * 1024 * 1024),
            data_writer_capacity: DEFAULT_MAX_QUEUED_WRITES,
            control_writer_capacity: DEFAULT_MAX_QUEUED_CONTROL_WRITES,
            max_outbound_frame_bytes: DEFAULT_COMPONENT_MAX_FRAME_BYTES,
            max_inbound_frame_bytes: DEFAULT_COMPONENT_MAX_FRAME_BYTES,
            data_writer_byte_capacity: DEFAULT_MAX_QUEUED_WRITE_BYTES,
            control_writer_byte_capacity: DEFAULT_MAX_QUEUED_CONTROL_WRITE_BYTES,
            root_command_capacity: 64,
            control_command_capacity: 256,
            max_active_roots: 16,
            max_pending_roots: 64,
            max_active_total: 32,
            reserved_nested: 16,
            max_active_nested: 16,
            max_callback_depth: 16,
            max_pending_callbacks_per_root: 256,
            max_pending_callbacks: 256,
            max_callback_id_ranges: 65_536,
        }
    }
}

impl ComponentBrokerOptions {
    pub(crate) fn validate(self) -> Result<()> {
        if self.handshake_timeout.is_zero() {
            bail!("component-v1 handshake timeout must be greater than zero");
        }
        if self.cancel_grace.is_zero() {
            bail!("component-v1 cancel grace must be greater than zero");
        }
        if Instant::now().checked_add(self.cancel_grace).is_none() {
            bail!("component-v1 cancel grace exceeds the platform instant range");
        }
        validate_receive("receive", self.receive_limits)?;
        validate_receive("notification", self.notification_limits)?;
        for (label, value) in [
            ("data_writer_capacity", self.data_writer_capacity),
            ("control_writer_capacity", self.control_writer_capacity),
            ("max_outbound_frame_bytes", self.max_outbound_frame_bytes),
            ("max_inbound_frame_bytes", self.max_inbound_frame_bytes),
            ("data_writer_byte_capacity", self.data_writer_byte_capacity),
            (
                "control_writer_byte_capacity",
                self.control_writer_byte_capacity,
            ),
            ("root_command_capacity", self.root_command_capacity),
            ("control_command_capacity", self.control_command_capacity),
            ("max_active_roots", self.max_active_roots),
            ("max_pending_roots", self.max_pending_roots),
            ("max_active_total", self.max_active_total),
            ("reserved_nested", self.reserved_nested),
            ("max_active_nested", self.max_active_nested),
            ("max_callback_depth", self.max_callback_depth),
            (
                "max_pending_callbacks_per_root",
                self.max_pending_callbacks_per_root,
            ),
            ("max_pending_callbacks", self.max_pending_callbacks),
            ("max_callback_id_ranges", self.max_callback_id_ranges),
        ] {
            if value == 0 {
                bail!("component-v1 {label} must be greater than zero");
            }
        }
        if self.max_pending_roots < self.max_active_roots {
            bail!("component-v1 max_pending_roots must cover max_active_roots");
        }
        if self.max_active_total <= self.reserved_nested {
            bail!("component-v1 max_active_total must exceed reserved_nested");
        }
        if self.max_active_roots > self.max_active_total - self.reserved_nested {
            bail!("component-v1 roots must preserve reserved_nested capacity");
        }
        if self.max_active_nested > self.reserved_nested {
            bail!("component-v1 max_active_nested must fit reserved_nested capacity");
        }
        if self.max_callback_depth > self.max_active_nested {
            bail!(
                "component-v1 max_active_nested must cover max_callback_depth to avoid nested admission deadlock"
            );
        }
        Ok(())
    }

    pub(crate) fn transport_limits(self) -> ProcessTransportLimits {
        // Decoded JSON can greatly outweigh its wire bytes. With a dedicated
        // broker consumer, let the pipe pace the producer after two frames.
        let window = ReceiveLimits::new(
            self.receive_limits.max_buffered_frames().min(2),
            self.receive_limits.max_buffered_bytes(),
        );
        ProcessTransportLimits::new(window, self.data_writer_capacity)
            .with_receive_backpressure()
            .with_control_queue(self.control_writer_capacity)
            .with_write_byte_limits(
                self.max_outbound_frame_bytes,
                self.data_writer_byte_capacity,
                self.control_writer_byte_capacity,
            )
    }
}

fn validate_receive(label: &str, limits: ReceiveLimits) -> Result<()> {
    if limits.max_buffered_frames() == 0 {
        bail!("component-v1 {label} frame limit must be greater than zero");
    }
    if limits.max_buffered_bytes() == 0 {
        bail!("component-v1 {label} byte limit must be greater than zero");
    }
    Ok(())
}
