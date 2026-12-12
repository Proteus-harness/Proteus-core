//! Bridges the public OpenCode v2 native terminal protocol to the local
//! Proteus app-server. Core owns history, inference, policy and approvals.
//! The terminal owns the renderer, editing, scrolling, menus and tabs.
mod api;
mod attachments;
mod backend;
mod bridge;
mod catalog;
mod children;
mod conversation;
mod events;
mod frontend;
mod history;
mod interrupt;
mod live;
mod pending;
mod text;
mod transcript;
mod transport;

use anyhow::{Context, Result, ensure};
use backend::Server;
use bridge::Bridge;
use std::{net::Ipv4Addr, process::Command, time::Duration};
use tokio::{net::TcpListener, time::timeout};

/// The path-based form is resolved by the caller's Core server. Opaque
/// terminal IDs always go through the current workspace catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start<'a> {
    New,
    Resumed,
    Latest,
    ById(&'a str),
}
impl<'a> Start<'a> {
    pub fn session(id: &'a str) -> Result<Self> {
        ensure!(
            bridge::session_id(id),
            "Неверный идентификатор чата. Ожидается ses_…"
        );
        Ok(Self::ById(id))
    }
}

pub async fn run(command: Command, start: Start<'_>) -> Result<()> {
    let mut core = Server::launch(command).await?;
    let result = run_client(&mut core, start).await;
    let shutdown = core.shutdown().await;
    result.and(shutdown)
}

async fn run_client(core: &mut Server, start: Start<'_>) -> Result<()> {
    let app = Bridge::start(core.api.clone(), start == Start::Resumed).await?;
    let resume = app.resolve_start(start).await?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let addr = listener.local_addr()?;
    // This credential is independent of Core's private control pipe.
    let password = uuid::Uuid::new_v4().simple().to_string();
    let launcher = frontend::command(addr, &password, &app.root, resume.as_deref())?;
    let mut child = tokio::process::Command::from(launcher)
        .kill_on_drop(true)
        .spawn()
        .context("не удалось запустить нативный терминал Proteus")?;
    let result = tokio::select! {
        status = child.wait() => {
            let status = status?;
            ensure!(status.success(),"Терминал завершился с ошибкой ({status})");
            return Ok(());
        }
        result = api::serve(listener, app, password) => result,
        result = interrupt::interrupted() => result,
        _ = core.child.wait() => Err(anyhow::anyhow!("Сервер Proteus завершил работу")),
    };
    // Give OpenTUI the opportunity to restore the tty before enforcing exit.
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        // SAFETY: the direct child has not been reaped and its PID is positive.
        unsafe {
            libc::kill(pid as i32, libc::SIGTERM);
        }
    }
    if timeout(Duration::from_secs(3), child.wait()).await.is_err() {
        child.kill().await?;
    }
    result
}
