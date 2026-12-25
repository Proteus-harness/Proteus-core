//! Lifecycle дочернего процесса `proteus server stdio`: spawn с piped
//! stdio, ограниченный reader stdout, запись JSONL-запросов
//! в stdin, kill по требованию.
//!
//! Reader-таск декаплит чтение от turn-логики: пока родитель ждёт approval
//! у пользователя, события ребёнка буферизуются до явного лимита. stderr ребёнка
//! уходит в null — диагностика ребёнка живёт в его собственном event log.

use std::{path::Path, process::Stdio};

use anyhow::{Context, Result, anyhow, bail, ensure};
use proteus_contracts::app_protocol::{
    AppServerEvent, AppSubagentSession, StdioOutput, StdioRequest,
};
use serde_json::Value;
use tokio::{
    io::AsyncWriteExt,
    process::{Child, ChildStdin, Command},
};

use super::output::{ChildOutputs, OutputHealth};
use crate::{
    contracts::CancellationToken,
    domain::{PermissionMode, RunOptions, ThreadId},
};
use tokio::time::Instant;

pub(super) struct ChildProcess {
    child: Child,
    stdin: ChildStdin,
    outputs: ChildOutputs,
    deadline: Option<Instant>,
    cancellation: Option<CancellationToken>,
    // Durable session and its physical root thread are one bound identity.
    session: Option<(AppSubagentSession, ThreadId)>,
    // Remains set if an outer deadline drops send before a complete JSONL frame.
    write_in_flight: bool,
}

impl ChildProcess {
    pub fn spawn(
        binary: &Path,
        config_ref: &str,
        extra_args: &[String],
        cwd: &Path,
        parent_session_id: crate::domain::SessionId,
        depth_budget: u64,
    ) -> Result<Self> {
        let mut command = Command::new(binary);
        command
            .arg("--config")
            .arg(config_ref)
            .arg("--cwd")
            .arg(cwd)
            .arg("--new-session")
            .arg("--parent-session-id")
            .arg(parent_session_id.to_string())
            .args(extra_args)
            .arg("server")
            .arg("stdio")
            .env(super::PROCESS_PEER_EVENTS_ENV, "1")
            .env(super::config::DEPTH_BUDGET_ENV, depth_budget.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = command.spawn().with_context(|| {
            format!(
                "failed to spawn subagent child process {} (config {config_ref})",
                binary.display()
            )
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("subagent child stdin is not piped"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("subagent child stdout is not piped"))?;

        let outputs = ChildOutputs::spawn(stdout);

        Ok(Self {
            child,
            stdin,
            outputs,
            deadline: None,
            cancellation: None,
            session: None,
            write_in_flight: false,
        })
    }

    /// Ask the leased peer, not the source on disk: a pooled process can still
    /// be running an older profile or have a restrictive CLI override.
    pub(super) async fn permission_mode(&mut self) -> Result<PermissionMode> {
        let id = crate::domain::new_call_id();
        self.send(&StdioRequest::ConfigSummary {
            id: Some(id.clone()),
        })
        .await?;
        let summary = self
            .control_response(&id, "permission mode")
            .await?
            .context("missing peer configuration")?;
        let mode = summary["session_settings"]
            .as_array()
            .and_then(|settings| settings.iter().find(|setting| setting["id"] == "mode"))
            .context("missing peer permission mode")?;
        serde_json::from_value(mode["control"]["value"].clone())
            .context("invalid peer permission mode")
    }

    pub(super) async fn send_text(
        &mut self,
        id: &str,
        text: String,
        permission_mode: Option<PermissionMode>,
    ) -> Result<()> {
        self.send(&StdioRequest::Send {
            id: Some(id.to_owned()),
            text,
            images: Vec::new(),
            options: RunOptions {
                permission_mode,
                ..Default::default()
            },
        })
        .await
    }

    pub async fn send(&mut self, request: &StdioRequest) -> Result<()> {
        self.outputs.health().check()?;
        let mut line = serde_json::to_string(request).context("serialize child stdio request")?;
        line.push('\n');
        let health = self.outputs.health();
        let deadline = self.deadline;
        let cancellation = self.cancellation.clone();
        self.write_in_flight = true;
        let result = tokio::select! {
            biased;
            _ = async {
                match cancellation { Some(token) => token.cancelled().await, None => std::future::pending().await }
            } => Err(anyhow!("subagent stdin write cancelled")),
            _ = async {
                match deadline { Some(deadline) => tokio::time::sleep_until(deadline).await, None => std::future::pending().await }
            } => Err(anyhow!("subagent stdin write deadline exceeded")),
            error = health.stopped() => Err(error),
            result = async {
                self.stdin.write_all(line.as_bytes()).await.context("write to subagent child stdin")?;
                self.stdin.flush().await.context("flush subagent child stdin")
            } => result,
        };
        // A failed or interrupted write may leave a partial JSONL frame.
        // Such a connection must never be returned to the process pool.
        if result.is_err() {
            self.kill().await;
        } else {
            self.write_in_flight = false;
        }
        result
    }

    pub(super) fn has_complete_write(&self) -> bool {
        !self.write_in_flight
    }

    pub(super) fn set_write_budget(
        &mut self,
        deadline: Option<Instant>,
        cancellation: Option<CancellationToken>,
    ) {
        self.deadline = deadline;
        self.cancellation = cancellation;
    }

    /// Следующий output ребёнка. `None` — stdout закрыт (ребёнок умер).
    pub async fn next_output(&mut self) -> Result<Option<StdioOutput>> {
        let output = self.outputs.next().await?;
        if let Some(output) = &output {
            observe_session(&mut self.session, output);
        }
        Ok(output)
    }

    pub fn output_health(&self) -> OutputHealth {
        self.outputs.health()
    }

    /// Выгребает накопившиеся с прошлого turn-а outputs, не блокируясь.
    pub fn drain_stale_outputs(&mut self) -> Result<()> {
        self.outputs
            .drain(|output| observe_session(&mut self.session, output))
    }

    pub(super) fn session(&self) -> Option<&AppSubagentSession> {
        self.session.as_ref().map(|(session, _)| session)
    }

    pub(super) fn project_thread(&self, source: ThreadId, logical_child: ThreadId) -> ThreadId {
        if self
            .session
            .as_ref()
            .is_some_and(|(_, root)| *root == source)
        {
            logical_child
        } else {
            source
        }
    }

    /// Every setup wait observes SessionStarted in next_output and shares the Send budget.
    async fn next_control_output(&mut self, operation: &str) -> Result<StdioOutput> {
        let cancellation = self.cancellation.clone();
        let deadline = self.deadline;
        let output = tokio::select! {
            biased;
            _ = async { match cancellation { Some(token) => token.cancelled().await, None => std::future::pending().await } } => bail!("subagent session setup cancelled"),
            _ = async { match deadline { Some(deadline) => tokio::time::sleep_until(deadline).await, None => std::future::pending().await } } => bail!("subagent session setup deadline exceeded"),
            output = self.next_output() => output?.ok_or_else(|| anyhow!("subagent child exited during session setup"))?,
        };
        if let StdioOutput::Event { event } = &output
            && matches!(**event, AppServerEvent::Shutdown)
        {
            bail!("subagent child shut down during {operation}");
        }
        Ok(output)
    }

    /// Only an acknowledgement for this exact request can finish a setup command.
    async fn control_response(
        &mut self,
        request_id: &str,
        operation: &str,
    ) -> Result<Option<Value>> {
        loop {
            if let StdioOutput::Response {
                id: Some(id),
                ok,
                output,
                error,
            } = self.next_control_output(operation).await?
                && id == request_id
            {
                ensure!(
                    ok,
                    "subagent {operation} failed: {}",
                    error.unwrap_or_else(|| "unknown error".into())
                );
                return Ok(output);
            }
        }
    }

    pub(super) async fn ensure_session(&mut self) -> Result<AppSubagentSession> {
        while self.session.is_none() {
            self.next_control_output("session setup").await?;
        }
        Ok(self.session().cloned().expect("session checked"))
    }

    /// A transient parent choice must be acknowledged before any task prompt.
    /// All fresh sessions, including pooled rotations, take this same path.
    pub(super) async fn set_model_configuration(
        &mut self,
        model: &crate::core::ModelConfig,
    ) -> Result<()> {
        let request_id = crate::domain::new_call_id();
        self.send(&StdioRequest::SetModelConfiguration {
            id: Some(request_id.clone()),
            model: crate::domain::ModelRef::new(&model.provider, &model.model),
            reasoning: model.reasoning.clone(),
            stream: model.stream,
        })
        .await?;
        self.control_response(&request_id, "model selection")
            .await?;
        Ok(())
    }

    pub(super) async fn new_session(&mut self) -> Result<AppSubagentSession> {
        let request_id = crate::domain::new_call_id();
        let previous = self.session.take();
        self.send(&StdioRequest::NewSession {
            id: Some(request_id.clone()),
        })
        .await?;
        let output = self
            .control_response(&request_id, "session rotation")
            .await?;
        let session: AppSubagentSession =
            serde_json::from_value(output.context("new session response has no identity")?)
                .context("invalid new session identity")?;
        ensure!(
            self.session() == Some(&session),
            "new session response disagrees with SessionStarted"
        );
        ensure!(
            previous
                .as_ref()
                .is_none_or(|(old, _)| old.session_id != session.session_id),
            "new session reused the previous identity"
        );
        Ok(session)
    }

    pub fn is_alive(&mut self) -> bool {
        self.outputs.health().is_running() && matches!(self.child.try_wait(), Ok(None))
    }

    pub async fn kill(&mut self) {
        let _ = self.child.kill().await;
    }

    #[cfg(test)]
    pub(super) fn test_fixture() -> Self {
        let mut child = Command::new("sh")
            .arg("-c")
            .arg("while read -r _line; do :; done")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn child fixture");
        let stdin = child.stdin.take().expect("fixture stdin");
        let outputs = ChildOutputs::spawn(child.stdout.take().expect("fixture stdout"));
        Self {
            child,
            stdin,
            outputs,
            deadline: None,
            cancellation: None,
            session: None,
            write_in_flight: false,
        }
    }
}

fn observe_session(session: &mut Option<(AppSubagentSession, ThreadId)>, output: &StdioOutput) {
    if let StdioOutput::Event { event } = output
        && let AppServerEvent::Runtime { envelope } = event.as_ref()
        && let crate::domain::Event::SessionStarted {
            session_id,
            session_dir: Some(session_dir),
            ..
        } = &envelope.event
    {
        *session = Some((
            AppSubagentSession {
                session_id: *session_id,
                session_dir: session_dir.clone(),
            },
            envelope.thread_id,
        ));
    }
}
