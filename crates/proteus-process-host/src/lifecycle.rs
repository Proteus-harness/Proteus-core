use std::{
    fmt,
    process::{Child, ExitStatus},
    sync::{Arc, Condvar, Mutex, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crate::ProcessWake;
use anyhow::{Result, anyhow};

mod monitor;
use monitor::MonitorWake;

/// Portable terminal status for one child-process generation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcessExit {
    code: Option<i32>,
    success: bool,
}

impl ProcessExit {
    fn from_status(status: ExitStatus) -> Self {
        Self {
            code: status.code(),
            success: status.success(),
        }
    }

    pub fn code(&self) -> Option<i32> {
        self.code
    }

    pub fn success(&self) -> bool {
        self.success
    }
}

impl fmt::Display for ProcessExit {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.success, self.code) {
            (true, Some(code)) => write!(formatter, "successfully with code {code}"),
            (true, None) => formatter.write_str("successfully"),
            (false, Some(code)) => write!(formatter, "with code {code}"),
            (false, None) => formatter.write_str("without an exit code"),
        }
    }
}

#[derive(Clone, Debug)]
enum LifecycleTerminal {
    Exited(ProcessExit),
    Failed(String),
}

impl LifecycleTerminal {
    fn into_result(self) -> Result<ProcessExit> {
        match self {
            Self::Exited(exit) => Ok(exit),
            Self::Failed(reason) => Err(anyhow!(reason)),
        }
    }
}

#[derive(Debug, Default)]
struct ExitSignal {
    terminal: Mutex<Option<LifecycleTerminal>>,
    changed: Condvar,
    wake: ProcessWake,
}

impl ExitSignal {
    fn record(&self, terminal: LifecycleTerminal) {
        let mut current = self
            .terminal
            .lock()
            .expect("process lifecycle mutex poisoned");
        if current.is_none() {
            *current = Some(terminal);
            self.changed.notify_all();
            self.wake.notify();
        }
    }

    fn current(&self) -> Option<LifecycleTerminal> {
        self.terminal
            .lock()
            .expect("process lifecycle mutex poisoned")
            .clone()
    }

    fn wait(&self) -> LifecycleTerminal {
        let mut current = self
            .terminal
            .lock()
            .expect("process lifecycle mutex poisoned");
        loop {
            if let Some(terminal) = current.clone() {
                return terminal;
            }
            current = self
                .changed
                .wait(current)
                .expect("process lifecycle mutex poisoned while waiting");
        }
    }

    fn wait_timeout(&self, timeout: Duration) -> Option<LifecycleTerminal> {
        let started = Instant::now();
        let mut current = self
            .terminal
            .lock()
            .expect("process lifecycle mutex poisoned");
        loop {
            if let Some(terminal) = current.clone() {
                return Some(terminal);
            }
            let remaining = timeout.checked_sub(started.elapsed())?;
            if remaining.is_zero() {
                return None;
            }
            let (next, wait) = self
                .changed
                .wait_timeout(current, remaining)
                .expect("process lifecycle mutex poisoned while waiting");
            current = next;
            if wait.timed_out() && current.is_none() {
                return None;
            }
        }
    }
}

#[derive(Debug)]
enum LifecycleCommand {
    Terminate,
}

#[derive(Debug)]
struct LifecycleInner {
    pid: u32,
    commands: mpsc::SyncSender<LifecycleCommand>,
    exit: Arc<ExitSignal>,
    commands_wake: Arc<MonitorWake>,
}

impl LifecycleInner {
    fn command_channel() -> (
        mpsc::SyncSender<LifecycleCommand>,
        mpsc::Receiver<LifecycleCommand>,
    ) {
        mpsc::sync_channel(1)
    }

    fn request_termination(&self) {
        // The monitor exits after the first command; a full slot already
        // represents that same intent. Wake even if full: the first caller
        // might not yet have sent its wake.
        let _ = self.commands.try_send(LifecycleCommand::Terminate);
        self.commands_wake.notify();
    }
}

impl Drop for LifecycleInner {
    fn drop(&mut self) {
        self.request_termination();
    }
}

#[cfg(test)]
mod shutdown_intent_tests;

/// Cloneable lifecycle handle for one concrete child-process generation.
///
/// Child ownership stays in a dedicated monitor thread. This lets another
/// thread terminate the process while the transport reader or writer is
/// blocked, and exposes exit as a signal independent from the frame queue.
#[derive(Clone)]
pub struct ProcessLifecycle {
    inner: Arc<LifecycleInner>,
}

impl fmt::Debug for ProcessLifecycle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProcessLifecycle")
            .field("pid", &self.pid())
            .field("exit", &self.inner.exit.current())
            .finish()
    }
}

impl ProcessLifecycle {
    pub(crate) fn spawn(child: Child, wake: ProcessWake) -> (Self, JoinHandle<()>) {
        let pid = child.id();
        let (command_tx, command_rx) = LifecycleInner::command_channel();
        let exit = Arc::new(ExitSignal {
            wake,
            ..ExitSignal::default()
        });
        let monitor_exit = Arc::clone(&exit);
        let commands_wake = Arc::new(MonitorWake::new(pid));
        let monitor_wake = Arc::clone(&commands_wake);
        let monitor =
            thread::spawn(move || monitor_child(child, command_rx, monitor_exit, monitor_wake));
        let lifecycle = Self {
            inner: Arc::new(LifecycleInner {
                pid,
                commands: command_tx,
                exit,
                commands_wake,
            }),
        };
        (lifecycle, monitor)
    }

    pub fn pid(&self) -> u32 {
        self.inner.pid
    }

    /// Returns the terminal status if the child monitor has observed it.
    pub fn try_exit(&self) -> Result<Option<ProcessExit>> {
        self.inner
            .exit
            .current()
            .map(LifecycleTerminal::into_result)
            .transpose()
    }

    /// Waits for the child to exit without consulting the frame channel.
    pub fn wait_for_exit(&self, timeout: Duration) -> Result<Option<ProcessExit>> {
        self.inner
            .exit
            .wait_timeout(timeout)
            .map(LifecycleTerminal::into_result)
            .transpose()
    }

    /// Terminates this exact generation and waits until its monitor records a
    /// terminal status. Repeated and concurrent calls are idempotent.
    pub fn terminate(&self) -> Result<ProcessExit> {
        if let Some(exit) = self.try_exit()? {
            return Ok(exit);
        }
        self.inner.request_termination();
        self.inner.exit.wait().into_result()
    }

    /// Compares owned generation identity, independently of reusable pids.
    pub fn same_generation(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    pub(crate) fn stopped_reason(&self) -> Option<String> {
        self.report_stopped(false)
    }

    pub(crate) fn stopped_reason_before_stdout_drained(&self) -> Option<String> {
        self.report_stopped(true)
    }

    fn report_stopped(&self, stdout_draining: bool) -> Option<String> {
        match self.inner.exit.current()? {
            // On Unix the monitor cleans up the process group before reporting
            // exit, so stdout can finish draining. The last response might
            // still be in a pipe or in the transport's reader thread.
            LifecycleTerminal::Exited(exit) if cfg!(unix) && stdout_draining && exit.success() => {
                None
            }
            LifecycleTerminal::Exited(exit) => {
                Some(format!("child process {} exited {exit}", self.pid()))
            }
            LifecycleTerminal::Failed(reason) => Some(reason),
        }
    }
}

fn monitor_child(
    mut child: Child,
    commands: mpsc::Receiver<LifecycleCommand>,
    exit: Arc<ExitSignal>,
    commands_wake: Arc<MonitorWake>,
) {
    loop {
        match observe_child(&mut child) {
            Ok(Some(status)) => {
                exit.record(LifecycleTerminal::Exited(ProcessExit::from_status(status)));
                return;
            }
            Ok(None) => {}
            Err(error) => {
                let terminal = match terminate_child(&mut child) {
                    Ok(status) => LifecycleTerminal::Exited(ProcessExit::from_status(status)),
                    Err(terminate_error) => LifecycleTerminal::Failed(format!(
                        "failed to inspect child process: {error}; termination also failed: {terminate_error}"
                    )),
                };
                exit.record(terminal);
                return;
            }
        }

        match commands_wake.receive(&commands) {
            Ok(LifecycleCommand::Terminate) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                let terminal = match terminate_child(&mut child) {
                    Ok(status) => LifecycleTerminal::Exited(ProcessExit::from_status(status)),
                    Err(error) => LifecycleTerminal::Failed(format!(
                        "failed to terminate child process {}: {error}",
                        child.id()
                    )),
                };
                exit.record(terminal);
                return;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

fn terminate_child(child: &mut Child) -> Result<ExitStatus> {
    #[cfg(unix)]
    {
        // Validate that the unreaped child still reserves this pid before
        // addressing its group. No path may signal a cached, reaped pid.
        let _ = child_exited_without_reaping(child)?;
        kill_child_process_group(child)?;
    }

    if let Some(status) = child.try_wait()? {
        return Ok(status);
    }
    if let Err(kill_error) = child.kill() {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        return Err(kill_error.into());
    }
    Ok(child.wait()?)
}

#[cfg(unix)]
fn observe_child(child: &mut Child) -> Result<Option<ExitStatus>> {
    if !child_exited_without_reaping(child)? {
        return Ok(None);
    }
    // Retain the zombie leader as the generation's identity lease until its
    // ordinary descendants have been stopped. try_wait would reap it before
    // this cleanup and permit its numeric pid/group id to be reused.
    kill_child_process_group(child)?;
    Ok(Some(child.wait()?))
}

#[cfg(not(unix))]
fn observe_child(child: &mut Child) -> Result<Option<ExitStatus>> {
    Ok(child.try_wait()?)
}

#[cfg(unix)]
fn child_exited_without_reaping(child: &Child) -> Result<bool> {
    // SAFETY: zeroed siginfo_t is valid storage for waitid's output. WNOWAIT
    // leaves the direct child unreaped; this monitor is its sole wait owner.
    loop {
        let mut status: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                child.id() as libc::id_t,
                &mut status,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if result == 0 {
            return Ok(unsafe { status.si_pid() } != 0);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error.into());
        }
    }
}

#[cfg(unix)]
fn kill_child_process_group(child: &Child) -> Result<()> {
    let process_group = i32::try_from(child.id())?;
    // `ProcessTransport` starts every Unix child in a fresh process group
    // whose id is its pid. Kill the group before reaping its leader so a
    // descendant cannot keep the inherited stdio pipes open while transport
    // shutdown joins its reader threads. If the group has already gone away,
    // there is nothing left to terminate.
    // SAFETY: `kill` is called with a negative, validated child pid, which
    // targets only that child generation's dedicated process group.
    if unsafe { libc::kill(-process_group, libc::SIGKILL) } == -1 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(error.into());
        }
    }
    Ok(())
}
