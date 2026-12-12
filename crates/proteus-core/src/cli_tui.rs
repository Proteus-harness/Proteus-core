//! CLI wiring only. The terminal client knows the public app protocol, never
//! AppConfig, the storage layout, module implementations or the agent runtime.
use std::{
    io::{self, IsTerminal, Read},
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, ensure};
use proteus_contracts::domain::PermissionMode;
use proteus_core::{
    app_server::http::{HttpServerConfig, run_http_app_server},
    core::AppConfig,
};

pub(crate) const HELP: &str = "\
usage: proteus [options] tui

Полноэкранный терминальный клиент Proteus. Требуется интерактивный терминал.
Новый чат по умолчанию. Для продолжения используйте Ctrl+O или --resume-session.

  proteus --config codex --cwd /path/to/project tui
  proteus --config codex --resume-session /path/to/session tui

Enter отправляет сообщение, Alt+Enter добавляет строку, Ctrl+C останавливает ход.
F1 открывает справку, Ctrl+N создаёт чат, Ctrl+P открывает команды, Ctrl+Q выходит.
Параметры --config, --cwd, --permission-mode и --resume-session ставьте перед tui.";

pub(crate) async fn run(
    config: Option<&Path>,
    cwd: &Path,
    resume: Option<&Path>,
    permissions: PermissionMode,
) -> Result<()> {
    let executable = std::env::current_exe()?;
    let mut command = Command::new(&executable);
    // A portable bundle keeps its process modules next to the Core binary.
    if let Some(dir) = executable.parent() {
        let inherited = std::env::var_os("PATH").unwrap_or_default();
        command.env(
            "PATH",
            std::env::join_paths(
                std::iter::once(dir.to_owned()).chain(std::env::split_paths(&inherited)),
            )?,
        );
    }
    if let Some(path) = config {
        command.arg("--config").arg(path);
    }
    if let Some(path) = resume {
        command.arg("--resume-session").arg(path);
    } else {
        command.arg("--new-session");
    }
    command
        .env_remove("PROTEUS_HTTP_PREFERRED_SESSION")
        .arg("--cwd")
        .arg(cwd)
        .arg("--permission-mode")
        .arg(permissions.as_str())
        .args(["server", "http", "--managed-stdio"]);
    proteus_tui::run(command).await
}

/// Private launch mode for a local client. Only the parent has the input
/// pipe. Keep the bearer token out of both argv and the module environment.
/// EOF also settles a child whose supervisor disappeared ungracefully.
pub(crate) async fn serve(
    config: AppConfig,
    cwd: PathBuf,
    config_path: Option<PathBuf>,
    resume: Option<PathBuf>,
    fresh: bool,
) -> Result<()> {
    ensure!(
        !io::stdin().is_terminal(),
        "--managed-stdio requires a pipe"
    );
    let mut token = [0; 32];
    io::stdin()
        .read_exact(&mut token)
        .context("read app-server token")?;
    ensure!(
        token.iter().all(u8::is_ascii_hexdigit),
        "invalid app-server token"
    );
    let mut http = HttpServerConfig {
        session_token: String::from_utf8(token.into())?,
        require_session_token: true,
        ready_stdout: true,
        ..Default::default()
    };
    http.bind.set_port(0);
    let (closed, disconnected) = tokio::sync::oneshot::channel();
    // Tokio's stdin waits for its blocking reader on runtime shutdown. This
    // watcher must never delay a regular POST /shutdown while the pipe is open.
    std::thread::Builder::new()
        .name("tui-supervisor".into())
        .spawn(move || {
            let _ = io::stdin().read(&mut [0]);
            let _ = closed.send(());
        })?;
    tokio::select! {
        result = run_http_app_server(config, cwd, config_path, resume, fresh, http) => result,
        _ = disconnected => Ok(()),
    }
}
