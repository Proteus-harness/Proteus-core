//! Bounded stdout buffering. Overflow is a peer failure, never silent event
//! loss or a blocked reader hiding control responses behind progress events.

use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use proteus_contracts::app_protocol::StdioOutput;
use proteus_process_host::{
    DEFAULT_MAX_BUFFERED_BYTES, DEFAULT_MAX_BUFFERED_FRAMES, DEFAULT_MAX_FRAME_BYTES,
};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, BufReader},
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch},
    task::JoinHandle,
};

struct BufferedOutput {
    output: StdioOutput,
    _bytes: OwnedSemaphorePermit,
}

#[derive(Clone)]
enum ReaderState {
    Running,
    Closed,
    Failed(String),
}

/// Separate from the data queue so failure wakes an outstanding approval or
/// user-input wait even when that queue is full.
#[derive(Clone)]
pub(super) struct OutputHealth(watch::Receiver<ReaderState>);

impl OutputHealth {
    pub(super) fn is_running(&self) -> bool {
        matches!(*self.0.borrow(), ReaderState::Running)
    }

    pub(super) fn check(&self) -> Result<()> {
        if let ReaderState::Failed(message) = &*self.0.borrow() {
            bail!("{message}");
        }
        Ok(())
    }

    pub(super) async fn stopped(&self) -> anyhow::Error {
        let mut state = self.0.clone();
        let _ = state
            .wait_for(|value| !matches!(value, ReaderState::Running))
            .await;
        match &*state.borrow() {
            ReaderState::Failed(message) => anyhow!(message.clone()),
            _ => anyhow!("subagent child stdout closed"),
        }
    }
}

pub(super) struct ChildOutputs {
    queue: mpsc::Receiver<BufferedOutput>,
    health: OutputHealth,
    reader: JoinHandle<()>,
}

impl ChildOutputs {
    pub(super) fn spawn(stdout: impl AsyncRead + Unpin + Send + 'static) -> Self {
        let (sender, queue) = mpsc::channel(DEFAULT_MAX_BUFFERED_FRAMES);
        let (state, health) = watch::channel(ReaderState::Running);
        let reader = tokio::spawn(async move {
            let result = read_outputs(stdout, &sender).await;
            // Publish the failure before dropping the data sender and waking
            // a receiver waiting on an empty queue.
            state.send_replace(match result {
                Ok(()) => ReaderState::Closed,
                Err(error) => ReaderState::Failed(format!("{error:#}")),
            });
        });
        Self {
            queue,
            health: OutputHealth(health),
            reader,
        }
    }

    pub(super) fn health(&self) -> OutputHealth {
        self.health.clone()
    }

    pub(super) async fn next(&mut self) -> Result<Option<StdioOutput>> {
        self.health.check()?;
        let output = self.queue.recv().await;
        // The failed reader drops its sender. Never turn buffered responses
        // into success after an overflow has invalidated the peer stream.
        self.health.check()?;
        Ok(output.map(|buffered| buffered.output))
    }

    pub(super) fn drain(&mut self, mut observe: impl FnMut(&StdioOutput)) -> Result<()> {
        self.health.check()?;
        // Bounded work even if an idle peer keeps producing output.
        for _ in 0..DEFAULT_MAX_BUFFERED_FRAMES {
            match self.queue.try_recv() {
                Ok(buffered) => observe(&buffered.output),
                Err(_) => break,
            }
        }
        self.health.check()
    }
}

impl Drop for ChildOutputs {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

async fn read_outputs(
    stdout: impl AsyncRead + Unpin,
    sender: &mpsc::Sender<BufferedOutput>,
) -> Result<()> {
    let bytes = Arc::new(Semaphore::new(DEFAULT_MAX_BUFFERED_BYTES));
    let mut reader = BufReader::new(stdout);
    let mut line = Vec::new();
    while read_line(&mut reader, &mut line).await? {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let permit = bytes
            .clone()
            .try_acquire_many_owned(line.len() as u32)
            .map_err(|_| {
                anyhow!("subagent stdout exceeded {DEFAULT_MAX_BUFFERED_BYTES} buffered bytes")
            })?;
        let output =
            serde_json::from_slice(&line).context("invalid subagent stdout JSONL output")?;
        match sender.try_send(BufferedOutput {
            output,
            _bytes: permit,
        }) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Closed(_)) => return Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                bail!("subagent stdout exceeded {DEFAULT_MAX_BUFFERED_FRAMES} buffered outputs");
            }
        }
    }
    Ok(())
}

/// Check the wire limit before growing the frame, including unterminated
/// lines. BufReader::lines() could allocate without bound before enqueue.
async fn read_line(reader: &mut (impl AsyncBufRead + Unpin), line: &mut Vec<u8>) -> Result<bool> {
    // Reuse storage for ordinary progress frames, but do not keep a large
    // transient reply resident while an idle subagent waits for its next turn.
    const MAX_RETAINED_LINE_BYTES: usize = 16 * 1024;
    if line.capacity() > MAX_RETAINED_LINE_BYTES {
        *line = Vec::new();
    } else {
        line.clear();
    }
    loop {
        let chunk = reader.fill_buf().await.context("read subagent stdout")?;
        if chunk.is_empty() {
            return Ok(!line.is_empty());
        }
        let end = if !line.is_empty() && chunk.len() >= 1024 && !chunk.contains(&b'\n') {
            None
        } else {
            chunk.iter().position(|byte| *byte == b'\n')
        };
        let take = end.map_or(chunk.len(), |end| end + 1);
        if take > DEFAULT_MAX_FRAME_BYTES - line.len() {
            bail!("subagent stdout frame exceeded {DEFAULT_MAX_FRAME_BYTES} bytes");
        }
        let needed = line.len() + take;
        if needed >= 128 * 1024 && needed > line.capacity() {
            // Use an intermediate step in a large geometric band, and don't
            // reserve beyond the frame ceiling. When its terminator is already
            // visible, there is no benefit to reserving any trailing space.
            let band = needed.next_power_of_two().min(DEFAULT_MAX_FRAME_BYTES);
            let middle = band - band / 4;
            let target = if end.is_some() {
                needed
            } else if needed <= middle {
                middle
            } else {
                band
            };
            line.reserve_exact(target - line.len());
        }
        line.extend_from_slice(&chunk[..take]);
        reader.consume(take);
        if end.is_some() {
            return Ok(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stdout_line_storage_reuses_small_frames_but_releases_large_frames_at_eof() {
        let large = "x".repeat(32 * 1024);
        let input = format!("alpha\nbeta\n{large}");
        let mut source = BufReader::with_capacity(4, input.as_bytes());
        let mut line = Vec::new();
        assert!(read_line(&mut source, &mut line).await.unwrap());
        assert_eq!(line, b"alpha\n");
        let small_capacity = line.capacity();

        assert!(read_line(&mut source, &mut line).await.unwrap());
        assert_eq!(line, b"beta\n");
        assert_eq!(line.capacity(), small_capacity);

        // A final frame without a newline is still delivered exactly once.
        assert!(read_line(&mut source, &mut line).await.unwrap());
        assert_eq!(line, large.as_bytes());
        assert!(!read_line(&mut source, &mut line).await.unwrap());
        assert_eq!(line.capacity(), 0);
    }
}

#[cfg(test)]
mod large_line_tests {
    use super::*;

    #[tokio::test]
    async fn fragmented_large_stdout_keeps_bytes_bounds_and_next_frame() {
        for width in [1023, 4096, 8192, 17_000] {
            let mut raw = vec![b'a'; 4 * 1024 * 1024 + 17];
            // A multibyte character may straddle a transport buffer boundary.
            raw[width - 1..width + 3].copy_from_slice("🦀".as_bytes());
            let first = raw.len();
            raw.extend_from_slice(b"\nsecond\nthird");
            let mut input = BufReader::with_capacity(width, raw.as_slice());
            let mut line = Vec::new();
            assert!(read_line(&mut input, &mut line).await.unwrap());
            assert!(line == raw[..first + 1]);
            assert!(line.capacity() <= 6 * 1024 * 1024);
            assert!(read_line(&mut input, &mut line).await.unwrap());
            assert_eq!(line, b"second\n");
            assert!(read_line(&mut input, &mut line).await.unwrap());
            assert_eq!(line, b"third");
            assert!(!read_line(&mut input, &mut line).await.unwrap());
        }
    }

    #[tokio::test]
    async fn limit_still_counts_newline_but_allowed_eof_is_a_complete_frame() {
        for (data, newline, accepted) in [
            (DEFAULT_MAX_FRAME_BYTES - 1, true, true),
            (DEFAULT_MAX_FRAME_BYTES, true, false),
            (DEFAULT_MAX_FRAME_BYTES, false, true),
            (DEFAULT_MAX_FRAME_BYTES + 1, false, false),
        ] {
            let mut raw = vec![b'a'; data];
            if newline {
                raw.push(b'\n');
            }
            let mut input = BufReader::with_capacity(8192, raw.as_slice());
            let mut line = Vec::new();
            let result = read_line(&mut input, &mut line).await;
            if accepted {
                assert!(result.unwrap());
                assert!(line == raw);
                assert!(!read_line(&mut input, &mut line).await.unwrap());
            } else {
                assert_eq!(
                    result.unwrap_err().to_string(),
                    format!("subagent stdout frame exceeded {DEFAULT_MAX_FRAME_BYTES} bytes")
                );
            }
            assert!(line.capacity() <= DEFAULT_MAX_FRAME_BYTES);
        }
    }
}
