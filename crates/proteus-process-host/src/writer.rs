use std::{
    error::Error,
    fmt,
    io::{self, BufRead, Read},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, Ordering},
        mpsc::{self, SyncSender, TryRecvError, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use serde_json::Value;

use crate::{Framing, ProcessLifecycle, ProcessWake, compact_size::compact_json_len};

#[cfg(test)]
mod dispatch_layout_tests {
    use super::FrameDispatch;

    #[test]
    fn cloned_dispatch_handle_keeps_only_one_shared_dispatch_record() {
        // The handle owns one dispatch Arc and links to the writer status,
        // lifecycle and wake signal. The per-frame state need not be a fifth.
        let bytes = size_of::<FrameDispatch>();
        eprintln!("frame dispatch handle: {bytes} bytes");
        assert_eq!(
            bytes,
            4 * size_of::<usize>(),
            "dispatch keeps a separate state pointer"
        );
    }
}

/// Default number of data frames that may wait for the dedicated stdin writer.
pub const DEFAULT_MAX_QUEUED_WRITES: usize = 256;
/// Default reserved capacity for protocol control frames.
pub const DEFAULT_MAX_QUEUED_CONTROL_WRITES: usize = 64;
/// Default aggregate compact-JSON budget for queued data frames.
pub const DEFAULT_MAX_QUEUED_WRITE_BYTES: usize = 32 * 1024 * 1024;
/// Default aggregate compact-JSON budget reserved for queued control frames.
pub const DEFAULT_MAX_QUEUED_CONTROL_WRITE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug)]
pub(crate) struct WriterLimits {
    pub(crate) max_queued_control_writes: usize,
    pub(crate) max_queued_writes: usize,
    pub(crate) max_frame_bytes: usize,
    pub(crate) max_queued_control_write_bytes: usize,
    pub(crate) max_queued_write_bytes: usize,
}

/// A protocol-neutral failure while writing a frame.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum SendFrameError {
    QueueFull {
        lane: ProcessFrameLane,
        max_queued_writes: usize,
    },
    QueueBytesFull {
        lane: ProcessFrameLane,
        attempted_bytes: usize,
        max_queued_bytes: usize,
    },
    FrameTooLarge {
        bytes: usize,
        max_frame_bytes: usize,
    },
    InvalidFrame {
        reason: String,
    },
    CanceledBeforeWrite,
    WriterStopped {
        reason: String,
    },
}

impl fmt::Display for SendFrameError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::QueueFull {
                lane,
                max_queued_writes,
            } => write!(
                formatter,
                "process {lane} writer queue is full: max {max_queued_writes} frames"
            ),
            Self::QueueBytesFull {
                lane,
                attempted_bytes,
                max_queued_bytes,
            } => write!(
                formatter,
                "process {lane} writer queue needs {attempted_bytes} bytes, max {max_queued_bytes}"
            ),
            Self::FrameTooLarge {
                bytes,
                max_frame_bytes,
            } => write!(
                formatter,
                "outbound process frame is {bytes} bytes, max {max_frame_bytes}"
            ),
            Self::InvalidFrame { reason } => {
                write!(
                    formatter,
                    "failed to measure outbound process frame: {reason}"
                )
            }
            Self::CanceledBeforeWrite => {
                formatter.write_str("queued frame was canceled before write")
            }
            Self::WriterStopped { reason } => formatter.write_str(reason),
        }
    }
}

impl Error for SendFrameError {}

#[derive(Clone, Debug, Default)]
struct WriterStatus {
    inner: Arc<WriterStatusState>,
}

#[derive(Debug, Default)]
struct WriterStatusState {
    failure: Mutex<Option<SendFrameError>>,
    finished: AtomicBool,
}

struct WriterThreadExit<'a> {
    status: &'a WriterStatus,
    wake: &'a ProcessWake,
}

impl Drop for WriterThreadExit<'_> {
    fn drop(&mut self) {
        self.status.inner.finished.store(true, Ordering::Release);
        self.wake.notify();
    }
}

impl WriterStatus {
    fn fail(&self, reason: impl Into<String>) -> SendFrameError {
        let mut failure = self
            .inner
            .failure
            .lock()
            .expect("writer status mutex poisoned");
        if failure.is_none() {
            *failure = Some(SendFrameError::WriterStopped {
                reason: reason.into(),
            });
        }
        failure
            .clone()
            .expect("writer status must contain a failure")
    }

    fn failure(&self) -> SendFrameError {
        self.inner
            .failure
            .lock()
            .expect("writer status mutex poisoned")
            .clone()
            .unwrap_or_else(|| SendFrameError::WriterStopped {
                reason: "child stdin writer stopped".to_owned(),
            })
    }

    fn failure_if_any(&self) -> Option<SendFrameError> {
        self.inner
            .failure
            .lock()
            .expect("writer status mutex poisoned")
            .clone()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcessFrameLane {
    Control,
    Data,
}

impl fmt::Display for ProcessFrameLane {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Control => formatter.write_str("control"),
            Self::Data => formatter.write_str("data"),
        }
    }
}

const DISPATCH_QUEUED: u8 = 0;
const DISPATCH_WRITING: u8 = 1;
const DISPATCH_WRITTEN: u8 = 2;
const DISPATCH_CANCELED: u8 = 3;
const DISPATCH_FAILED: u8 = 4;
const DISPATCH_DISCARDED: u8 = 5;

struct DispatchCompletion {
    state: AtomicU8,
    result: Mutex<Option<std::result::Result<(), SendFrameError>>>,
    // Admission may be canceled behind a blocked pipe. Release both the
    // payload (including any temporary file) and its byte permit immediately.
    queued: Mutex<Option<(Frames, WriterPermit)>>,
}

impl fmt::Debug for DispatchCompletion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DispatchCompletion")
            .field("state", &self.state)
            .field("result", &self.result)
            .finish_non_exhaustive()
    }
}

/// Completion token for one frame accepted into a bounded writer lane.
///
/// A queued data frame can be withdrawn before the writer begins it. This lets
/// multiplexed protocol layers settle an invocation canceled during admission
/// without sending a control frame for work the child never observed.
#[derive(Clone, Debug)]
pub struct FrameDispatch {
    completion: Arc<DispatchCompletion>,
    status: WriterStatus,
    lifecycle: ProcessLifecycle,
    wake: ProcessWake,
}

impl FrameDispatch {
    fn queued(
        status: WriterStatus,
        lifecycle: ProcessLifecycle,
        wake: ProcessWake,
        frames: Frames,
        permit: WriterPermit,
    ) -> Self {
        Self {
            completion: Arc::new(DispatchCompletion {
                state: AtomicU8::new(DISPATCH_QUEUED),
                result: Mutex::new(None),
                queued: Mutex::new(Some((frames, permit))),
            }),
            status,
            lifecycle,
            wake,
        }
    }

    /// Withdraws a frame that has not reached the writer yet.
    pub fn cancel_before_write(&self) -> bool {
        self.finish_unclaimed(DISPATCH_CANCELED, || SendFrameError::CanceledBeforeWrite)
    }

    fn finish_unclaimed(&self, terminal: u8, error: impl FnOnce() -> SendFrameError) -> bool {
        if self
            .completion
            .state
            .compare_exchange(
                DISPATCH_QUEUED,
                terminal,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return false;
        }
        self.completion.queued.lock().unwrap().take();
        self.complete(Err(error()));
        true
    }

    pub fn is_written(&self) -> bool {
        self.completion.state.load(Ordering::Acquire) == DISPATCH_WRITTEN
    }

    /// Returns true once the writer has claimed the frame. A later control
    /// frame cannot overtake it after this point.
    pub fn is_started(&self) -> bool {
        matches!(
            self.completion.state.load(Ordering::Acquire),
            DISPATCH_WRITING | DISPATCH_WRITTEN | DISPATCH_FAILED
        )
    }

    pub fn wait(&self) -> std::result::Result<(), SendFrameError> {
        self.wait_for_completion(None)
            .expect("unbounded dispatch wait cannot time out")
    }

    /// Waits for completion within the supplied budget. A timeout does not
    /// withdraw or interrupt the frame; the protocol owner must cancel the
    /// dispatch or terminate its generation before releasing the transport.
    pub fn wait_timeout(
        &self,
        timeout: Duration,
    ) -> Option<std::result::Result<(), SendFrameError>> {
        self.wait_for_completion(Some(timeout))
    }

    fn wait_for_completion(
        &self,
        timeout: Option<Duration>,
    ) -> Option<std::result::Result<(), SendFrameError>> {
        let started = Instant::now();
        loop {
            let observed = self.wake.revision();
            if let Some(result) = self.completed_result() {
                return Some(result);
            }
            if let Some(reason) = self.lifecycle.stopped_reason() {
                if !self.claimed_before_clean_exit() {
                    return Some(
                        self.completed_result()
                            .unwrap_or_else(|| Err(self.status.fail(reason))),
                    );
                }
            } else if let Some(failure) = self.status.failure_if_any()
                && !self.claimed_before_clean_exit()
            {
                return Some(self.completed_result().unwrap_or(Err(failure)));
            }
            let remaining = match timeout {
                Some(timeout) => Some(timeout.checked_sub(started.elapsed())?),
                None => None,
            };
            self.wake.wait(observed, remaining);
        }
    }

    fn completed_result(&self) -> Option<std::result::Result<(), SendFrameError>> {
        self.completion
            .result
            .lock()
            .expect("frame dispatch mutex poisoned")
            .clone()
    }

    fn claimed_before_clean_exit(&self) -> bool {
        // Unix cleanup closes the process group's pipe owners. A clean exit
        // can still precede publication of the claimed write's real result;
        // in that case only the writer knows whether that write succeeded.
        cfg!(unix)
            && self.is_started()
            && !self.status.inner.finished.load(Ordering::Acquire)
            && matches!(self.lifecycle.try_exit(), Ok(Some(exit)) if exit.success())
    }

    fn begin_write(&self) -> bool {
        self.completion
            .state
            .compare_exchange(
                DISPATCH_QUEUED,
                DISPATCH_WRITING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    fn finish(&self, result: std::result::Result<(), SendFrameError>) {
        self.completion.state.store(
            if result.is_ok() {
                DISPATCH_WRITTEN
            } else {
                DISPATCH_FAILED
            },
            Ordering::Release,
        );
        self.complete(result);
    }

    fn complete(&self, result: std::result::Result<(), SendFrameError>) {
        let mut current = self
            .completion
            .result
            .lock()
            .expect("frame dispatch mutex poisoned");
        if current.is_none() {
            *current = Some(result);
            self.wake.notify();
        }
    }
}

enum Frames {
    Single(Value),
    Batch(Vec<Value>),
    JsonLines(std::fs::File, usize),
}

/// Separate aggregate budget for a protocol's multipart writes. Share one
/// instance across all producers and both lanes of a process generation.
pub struct BatchBudget(Arc<WriterBudget>);

impl BatchBudget {
    /// Snapshot of (reserved, capacity) in bytes, including the active write.
    pub fn byte_usage(&self) -> (usize, usize) {
        self.0.byte_usage()
    }

    pub fn new(max_bytes: usize) -> Self {
        Self(Arc::new(WriterBudget {
            max_bytes,
            queued_bytes: Mutex::new(0),
        }))
    }
}

#[derive(Debug)]
struct WriterBudget {
    max_bytes: usize,
    queued_bytes: Mutex<usize>,
}

impl WriterBudget {
    fn byte_usage(&self) -> (usize, usize) {
        let queued = self.queued_bytes.lock().unwrap_or_else(|e| e.into_inner());
        (*queued, self.max_bytes)
    }

    fn reserve(
        self: &Arc<Self>,
        lane: ProcessFrameLane,
        bytes: usize,
    ) -> std::result::Result<WriterPermit, SendFrameError> {
        let mut queued = self
            .queued_bytes
            .lock()
            .expect("writer byte budget mutex poisoned");
        let attempted_bytes = queued.saturating_add(bytes);
        if attempted_bytes > self.max_bytes {
            return Err(SendFrameError::QueueBytesFull {
                lane,
                attempted_bytes,
                max_queued_bytes: self.max_bytes,
            });
        }
        *queued = attempted_bytes;
        Ok(WriterPermit {
            bytes,
            budget: Arc::clone(self),
        })
    }

    fn release(&self, bytes: usize) {
        let mut queued = self
            .queued_bytes
            .lock()
            .expect("writer byte budget mutex poisoned");
        *queued = queued.saturating_sub(bytes);
    }
}

#[derive(Debug)]
struct WriterPermit {
    bytes: usize,
    budget: Arc<WriterBudget>,
}

impl Drop for WriterPermit {
    fn drop(&mut self) {
        self.budget.release(self.bytes);
    }
}

/// Cloneable bounded handle for writing whole frames to one process
/// generation. A dedicated writer thread is the sole owner of child stdin, so
/// concurrent callers cannot interleave bytes from different frames.
#[derive(Clone)]
pub struct ProcessFrameWriter {
    control_commands: SyncSender<FrameDispatch>,
    data_commands: SyncSender<FrameDispatch>,
    status: WriterStatus,
    stopping: Arc<AtomicBool>,
    lifecycle: ProcessLifecycle,
    wake: ProcessWake,
    max_queued_writes: usize,
    max_queued_control_writes: usize,
    max_frame_bytes: usize,
    data_budget: Arc<WriterBudget>,
    control_budget: Arc<WriterBudget>,
}

impl fmt::Debug for ProcessFrameWriter {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProcessFrameWriter")
            .field("pid", &self.lifecycle.pid())
            .field("max_queued_writes", &self.max_queued_writes)
            .field("max_queued_control_writes", &self.max_queued_control_writes)
            .field("max_frame_bytes", &self.max_frame_bytes)
            .field("stopping", &self.stopping.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

impl ProcessFrameWriter {
    /// Single-frame lane (reserved, capacity), excluding separate batch budgets.
    pub fn byte_usage(&self, lane: ProcessFrameLane) -> (usize, usize) {
        match lane {
            ProcessFrameLane::Control => self.control_budget.byte_usage(),
            ProcessFrameLane::Data => self.data_budget.byte_usage(),
        }
    }

    pub fn send_frame(&self, value: Value) -> std::result::Result<(), SendFrameError> {
        self.queue_frame(value)?.wait()
    }

    pub fn send_control_frame(&self, value: Value) -> std::result::Result<(), SendFrameError> {
        self.queue_control_frame(value)?.wait()
    }

    pub fn queue_frame(&self, value: Value) -> std::result::Result<FrameDispatch, SendFrameError> {
        self.queue(value, ProcessFrameLane::Data)
    }

    pub fn queue_control_frame(
        &self,
        value: Value,
    ) -> std::result::Result<FrameDispatch, SendFrameError> {
        self.queue(value, ProcessFrameLane::Control)
    }

    fn queue(
        &self,
        value: Value,
        lane: ProcessFrameLane,
    ) -> std::result::Result<FrameDispatch, SendFrameError> {
        let budget = match lane {
            ProcessFrameLane::Control => &self.control_budget,
            ProcessFrameLane::Data => &self.data_budget,
        };
        self.enqueue(Frames::Single(value), lane, budget)
    }

    /// One dispatch, one cancellation point and no interleaving, even with
    /// control traffic. Check every frame before admitting the first byte.
    pub fn queue_batch(
        &self,
        frames: Vec<Value>,
        lane: ProcessFrameLane,
        budget: &BatchBudget,
    ) -> std::result::Result<FrameDispatch, SendFrameError> {
        if frames.len() < 2 {
            return Err(SendFrameError::InvalidFrame {
                reason: "multipart write needs at least two frames".into(),
            });
        }
        self.enqueue(Frames::Batch(frames), lane, &budget.0)
    }

    pub(crate) fn queue_json_lines(
        &self,
        file: std::fs::File,
        bytes: usize,
        lane: ProcessFrameLane,
        budget: &BatchBudget,
    ) -> std::result::Result<FrameDispatch, SendFrameError> {
        if bytes == 0 || file.metadata().map(|m| m.len()).ok() != Some(bytes as u64) {
            return Err(SendFrameError::InvalidFrame {
                reason: "invalid JSON batch length".into(),
            });
        }
        self.enqueue(Frames::JsonLines(file, bytes), lane, &budget.0)
    }

    fn enqueue(
        &self,
        frames: Frames,
        lane: ProcessFrameLane,
        budget: &Arc<WriterBudget>,
    ) -> std::result::Result<FrameDispatch, SendFrameError> {
        if self.stopping.load(Ordering::Acquire) {
            return Err(self.status.failure());
        }
        if let Some(reason) = self.lifecycle.stopped_reason() {
            return Err(self.status.fail(reason));
        }

        let mut total = 0usize;
        let values = match &frames {
            Frames::Single(value) => std::slice::from_ref(value),
            Frames::Batch(values) => values.as_slice(),
            Frames::JsonLines(_, bytes) => {
                total = *bytes;
                &[]
            }
        };
        for value in values {
            let bytes = compact_json_len(value).map_err(|error| SendFrameError::InvalidFrame {
                reason: error.to_string(),
            })?;
            if bytes > self.max_frame_bytes {
                return Err(SendFrameError::FrameTooLarge {
                    bytes,
                    max_frame_bytes: self.max_frame_bytes,
                });
            }
            total = total.saturating_add(bytes);
        }
        let permit = budget.reserve(lane, total)?;

        let dispatch = FrameDispatch::queued(
            self.status.clone(),
            self.lifecycle.clone(),
            self.wake.clone(),
            frames,
            permit,
        );
        let (sender, max_queued_writes) = match lane {
            ProcessFrameLane::Control => (&self.control_commands, self.max_queued_control_writes),
            ProcessFrameLane::Data => (&self.data_commands, self.max_queued_writes),
        };
        match sender.try_send(dispatch.clone()) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                return Err(SendFrameError::QueueFull {
                    lane,
                    max_queued_writes,
                });
            }
            Err(TrySendError::Disconnected(_)) => return Err(self.status.failure()),
        }

        self.wake.notify();
        Ok(dispatch)
    }
}

fn write_json_lines(
    writer: &mut impl io::Write,
    file: std::fs::File,
    mut remaining: usize,
    limit: usize,
) -> anyhow::Result<()> {
    let mut reader = io::BufReader::new(file);
    let mut line = Vec::new();
    while remaining > 0 {
        line.clear();
        let len = (&mut reader)
            .take(limit.min(remaining) as u64)
            .read_until(b'\n', &mut line)?;
        anyhow::ensure!(
            line.last() == Some(&b'\n'),
            "oversized or truncated newline batch"
        );
        writer.write_all(&line)?;
        remaining -= len;
    }
    writer.flush()?;
    Ok(())
}

pub(crate) fn spawn_writer<W, F>(
    mut stdin: W,
    framing: F,
    limits: WriterLimits,
    stopping: Arc<AtomicBool>,
    lifecycle: ProcessLifecycle,
    wake: ProcessWake,
) -> (ProcessFrameWriter, JoinHandle<()>)
where
    W: io::Write + Send + 'static,
    F: Framing,
{
    let (control_tx, control_commands) =
        mpsc::sync_channel::<FrameDispatch>(limits.max_queued_control_writes);
    let (data_tx, data_commands) = mpsc::sync_channel::<FrameDispatch>(limits.max_queued_writes);
    let status = WriterStatus::default();
    let control_budget = Arc::new(WriterBudget {
        max_bytes: limits.max_queued_control_write_bytes,
        queued_bytes: Mutex::new(0),
    });
    let data_budget = Arc::new(WriterBudget {
        max_bytes: limits.max_queued_write_bytes,
        queued_bytes: Mutex::new(0),
    });
    let writer = ProcessFrameWriter {
        control_commands: control_tx,
        data_commands: data_tx,
        status: status.clone(),
        stopping: Arc::clone(&stopping),
        lifecycle,
        wake: wake.clone(),
        max_queued_writes: limits.max_queued_writes,
        max_queued_control_writes: limits.max_queued_control_writes,
        max_frame_bytes: limits.max_frame_bytes,
        data_budget,
        control_budget,
    };
    let thread = thread::spawn(move || {
        let _on_exit = WriterThreadExit {
            status: &status,
            wake: &wake,
        };
        loop {
            // Snapshot before every wait predicate, including shutdown. A stop
            // notification between checking the flag and reading the revision
            // could otherwise be consumed before this idle writer starts waiting.
            let observed = wake.revision();
            if stopping.load(Ordering::Acquire) {
                break;
            }
            let dispatch = match control_commands.try_recv() {
                Ok(command) => command,
                Err(_) => match data_commands.try_recv() {
                    Ok(command) => command,
                    Err(TryRecvError::Disconnected) => break,
                    Err(TryRecvError::Empty) => {
                        wake.wait(observed, None);
                        continue;
                    }
                },
            };
            if !dispatch.begin_write() {
                continue;
            }
            let (frames, permit) = dispatch
                .completion
                .queued
                .lock()
                .unwrap()
                .take()
                .expect("claimed frame");
            if stopping.load(Ordering::Acquire) {
                drop((frames, permit));
                dispatch.finish(Err(status.fail("process transport stopped")));
                break;
            }
            let result = match frames {
                Frames::Single(value) => {
                    framing.write_frame_with_capacity_hint(&mut stdin, &value, permit.bytes)
                }
                Frames::Batch(values) => values
                    .into_iter()
                    .try_for_each(|value| framing.write_frame(&mut stdin, &value)),
                Frames::JsonLines(file, bytes) => {
                    write_json_lines(&mut stdin, file, bytes, limits.max_frame_bytes)
                }
            };
            // Once IO has finished, return the full lane credit before
            // publishing completion; that caller can immediately enqueue again.
            drop(permit);
            match result {
                Ok(()) => dispatch.finish(Ok(())),
                Err(error) => {
                    let failure =
                        status.fail(format!("failed to write frame to child stdin: {error}"));
                    dispatch.finish(Err(failure));
                    break;
                }
            }
        }
        stopping.store(true, Ordering::Release);
        let failure = status.fail("child stdin writer stopped");
        wake.notify();
        for dispatch in control_commands.try_iter().chain(data_commands.try_iter()) {
            // Discarding queued work did not claim it for the child pipe.
            dispatch.finish_unclaimed(DISPATCH_DISCARDED, || failure.clone());
        }
    });
    (writer, thread)
}
