use std::{
    error::Error,
    fmt,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Result, bail};
use serde_json::Value;

#[cfg(test)]
mod shared_credit_tests;

/// Default maximum number of frames retained inside one process transport.
pub const DEFAULT_MAX_BUFFERED_FRAMES: usize = 256;

/// Default maximum compact-JSON size retained inside one process transport.
pub const DEFAULT_MAX_BUFFERED_BYTES: usize = 32 * 1024 * 1024;

/// Bounds for frames waiting inside the host.
///
/// The budget always covers the stdout reader queue. Through the sequential
/// [`crate::ProcessSession`] facade it also remains attached to retained
/// JSON-RPC notifications. Frames returned by the protocol-neutral transport
/// caller are no longer part of this budget. Per-frame wire limits remain a
/// framing concern (`NewlineJsonFraming` / `ContentLengthFraming`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReceiveLimits {
    max_buffered_frames: usize,
    max_buffered_bytes: usize,
}

impl ReceiveLimits {
    pub const fn new(max_buffered_frames: usize, max_buffered_bytes: usize) -> Self {
        Self {
            max_buffered_frames,
            max_buffered_bytes,
        }
    }

    pub const fn max_buffered_frames(self) -> usize {
        self.max_buffered_frames
    }

    pub const fn max_buffered_bytes(self) -> usize {
        self.max_buffered_bytes
    }

    pub(crate) fn validate(self) -> Result<()> {
        if self.max_buffered_frames == 0 {
            bail!("receive limit max_buffered_frames must be greater than zero");
        }
        if self.max_buffered_bytes == 0 {
            bail!("receive limit max_buffered_bytes must be greater than zero");
        }
        Ok(())
    }
}

impl Default for ReceiveLimits {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_BUFFERED_FRAMES, DEFAULT_MAX_BUFFERED_BYTES)
    }
}

/// A protocol-neutral failure while receiving a raw frame.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ReceiveFrameError {
    /// No frame arrived before the caller-provided deadline.
    Timeout { timeout: Duration },
    /// The stdout reader stopped because the stream closed, framing failed, or
    /// the bounded receive budget was exhausted.
    ReaderStopped { reason: String },
}

impl ReceiveFrameError {
    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Timeout { .. })
    }
}

impl fmt::Display for ReceiveFrameError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout { timeout } => write!(
                formatter,
                "child did not send a frame within {}ms",
                timeout.as_millis()
            ),
            Self::ReaderStopped { reason } => formatter.write_str(reason),
        }
    }
}

impl Error for ReceiveFrameError {}

#[derive(Debug)]
pub(crate) struct BufferedFrame {
    value: Value,
    _permit: ReceivePermit,
}

impl BufferedFrame {
    pub(crate) fn new(value: Value, permit: ReceivePermit) -> Self {
        Self {
            value,
            _permit: permit,
        }
    }

    pub(crate) fn value(&self) -> &Value {
        &self.value
    }

    /// Move a decoded field while retaining the frame's receive permit.
    pub(crate) fn take_field(&mut self, name: &str) -> Option<Value> {
        self.value.as_object_mut()?.remove(name)
    }

    pub(crate) fn into_value(self) -> Value {
        self.value
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ReceiveBudget {
    // A permit needs a credit owner, not a private copy of this policy.
    shared: Arc<ReceiveBudgetInner>,
}

#[derive(Debug)]
struct ReceiveBudgetInner {
    backpressure: Option<crate::ProcessWake>,
    limits: ReceiveLimits,
    state: Mutex<ReceiveBudgetState>,
}

#[derive(Debug, Default)]
struct ReceiveBudgetState {
    frames: usize,
    bytes: usize,
}

/// A normal backpressured reader can retry without ever formatting a diagnostic.
#[derive(Debug)]
pub(crate) enum ReceivePressure {
    FrameCount { attempted: usize, max: usize },
    AggregateBytes { attempted: usize, max: usize },
}

impl fmt::Display for ReceivePressure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (kind, attempted, max) = match self {
            Self::FrameCount { attempted, max } => ("frame count", attempted, max),
            Self::AggregateBytes { attempted, max } => ("aggregate byte", attempted, max),
        };
        write!(
            formatter,
            "receive buffer exceeded {kind} limit: attempted {attempted}, max {max}"
        )
    }
}

impl ReceiveBudget {
    #[cfg(test)]
    pub(crate) fn new(limits: ReceiveLimits) -> Self {
        Self::with_backpressure(limits, None)
    }

    pub(crate) fn with_backpressure(
        limits: ReceiveLimits,
        backpressure: Option<crate::ProcessWake>,
    ) -> Self {
        Self {
            shared: Arc::new(ReceiveBudgetInner {
                backpressure,
                limits,
                state: Mutex::new(ReceiveBudgetState::default()),
            }),
        }
    }

    pub(crate) fn can_wait(&self, bytes: usize) -> bool {
        self.shared.backpressure.is_some() && bytes <= self.shared.limits.max_buffered_bytes
    }

    pub(crate) fn reserve(&self, bytes: usize) -> Result<ReceivePermit, ReceivePressure> {
        let budget = &self.shared;
        let mut state = budget.state.lock().expect("receive budget mutex poisoned");
        let next_frames = state.frames.saturating_add(1);
        if next_frames > budget.limits.max_buffered_frames {
            return Err(ReceivePressure::FrameCount {
                attempted: next_frames,
                max: budget.limits.max_buffered_frames,
            });
        }

        let next_bytes = state.bytes.saturating_add(bytes);
        if next_bytes > budget.limits.max_buffered_bytes {
            return Err(ReceivePressure::AggregateBytes {
                attempted: next_bytes,
                max: budget.limits.max_buffered_bytes,
            });
        }

        state.frames = next_frames;
        state.bytes = next_bytes;
        Ok(ReceivePermit {
            budget: self.clone(),
            bytes,
        })
    }
}

#[derive(Debug)]
pub(crate) struct ReceivePermit {
    budget: ReceiveBudget,
    bytes: usize,
}

impl Drop for ReceivePermit {
    fn drop(&mut self) {
        let budget = &self.budget.shared;
        let mut state = budget.state.lock().expect("receive budget mutex poisoned");
        debug_assert!(state.frames > 0);
        debug_assert!(state.bytes >= self.bytes);
        state.frames = state.frames.saturating_sub(1);
        state.bytes = state.bytes.saturating_sub(self.bytes);
        drop(state);
        if let Some(wake) = &budget.backpressure {
            wake.notify();
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ReaderStatus {
    failure: Arc<Mutex<Option<ReceiveFrameError>>>,
}

impl ReaderStatus {
    pub(crate) fn fail(&self, reason: impl Into<String>) {
        let mut failure = self.failure.lock().expect("reader status mutex poisoned");
        if failure.is_none() {
            *failure = Some(ReceiveFrameError::ReaderStopped {
                reason: reason.into(),
            });
        }
    }

    pub(crate) fn failure_if_any(&self) -> Option<ReceiveFrameError> {
        self.failure
            .lock()
            .expect("reader status mutex poisoned")
            .clone()
    }

    pub(crate) fn failure(&self) -> ReceiveFrameError {
        self.failure_if_any()
            .unwrap_or_else(|| ReceiveFrameError::ReaderStopped {
                reason: "child stdout reader stopped".to_owned(),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pressure_reports_exact_limits_and_count_precedence() {
        let budget = ReceiveBudget::new(ReceiveLimits::new(1, 6));
        let permit = budget.reserve(4).unwrap();
        let count = budget.reserve(5).unwrap_err();
        assert_eq!(
            count.to_string(),
            "receive buffer exceeded frame count limit: attempted 2, max 1"
        );
        drop(permit);
        let bytes = budget.reserve(7).unwrap_err();
        assert_eq!(
            bytes.to_string(),
            "receive buffer exceeded aggregate byte limit: attempted 7, max 6"
        );
        assert!(budget.reserve(6).is_ok());
    }
}
