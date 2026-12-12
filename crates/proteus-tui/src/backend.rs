//! Lifetime of the one app-server owned by this terminal, including failures
//! before bootstrap. Stdout and stderr must never write through the TTY.
use std::{
    net::{Ipv4Addr, SocketAddr},
    process::{Command, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::Child,
    time::timeout,
};

use crate::{text::printable, transport::Client};

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Ready {
    HttpReady { origin: String },
}

fn parse_origin(line: &str) -> Result<SocketAddr> {
    let Ready::HttpReady { origin } = serde_json::from_str(line)?;
    let addr: SocketAddr = origin
        .strip_prefix("http://")
        .context("ожидался локальный HTTP-сервер")?
        .parse()?;
    ensure!(
        addr.ip() == Ipv4Addr::LOCALHOST && addr.port() != 0,
        "неверный адрес локального Core"
    );
    Ok(addr)
}

pub(crate) struct Server {
    pub child: Child,
    pub api: Client,
    // Child::wait closes its own stdin immediately, including when polled
    // by select!. Keep supervision independent of process-exit detection.
    _owner: tokio::process::ChildStdin,
}

impl Server {
    pub async fn launch(command: Command) -> Result<Self> {
        let mut command = tokio::process::Command::from(command);
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("запуск локального Core")?;
        let mut stderr = child.stderr.take().expect("piped stderr");
        let diagnostics = tokio::spawn(async move {
            let mut buf = [0; 4096];
            let mut tail = Vec::new();
            while let Ok(n @ 1..) = stderr.read(&mut buf).await {
                tail.extend_from_slice(&buf[..n]);
                tail.drain(..tail.len().saturating_sub(buf.len()));
            }
            printable(&String::from_utf8_lossy(&tail))
        });
        let token = uuid::Uuid::new_v4().simple().to_string();
        let mut stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
        let mut owner = child.stdin.take().expect("piped stdin");
        let ready = async {
            owner.write_all(token.as_bytes()).await?;
            let mut line = String::new();
            ensure!(
                stdout.read_line(&mut line).await? != 0,
                "Core завершился до запуска"
            );
            parse_origin(&line)
        };
        let addr = match timeout(Duration::from_secs(90), ready).await {
            Ok(Ok(addr)) => addr,
            result => {
                let _ = child.kill().await;
                let message = timeout(Duration::from_secs(1), diagnostics)
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or_default()
                    .replace(&token, "[скрыто]");
                let reason = match result {
                    Err(_) => "Core не ответил за 90 секунд".into(),
                    Ok(Err(error)) => format!("{error:#}"),
                    Ok(Ok(_)) => unreachable!(),
                };
                bail!("{reason}\n{}", message.trim());
            }
        };
        tokio::spawn(async move {
            let _ = tokio::io::copy(&mut stdout, &mut tokio::io::sink()).await;
        });
        Ok(Self {
            child,
            api: Client::new(addr, token),
            _owner: owner,
        })
    }

    pub async fn shutdown(mut self) -> Result<()> {
        let closing = async {
            // The listener may close before flushing its reply. A successful
            // process exit is the acknowledgement of finished session cleanup.
            let _ = self.api.shutdown().await;
            let status = self.child.wait().await?;
            ensure!(status.success(), "Core завершился с ошибкой ({status})");
            Ok(())
        };
        match timeout(Duration::from_secs(5), closing).await {
            Ok(result) => result,
            Err(_) => {
                let _ = self.child.kill().await;
                bail!("Core не завершил работу за 5 секунд");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_the_expected_loopback_ready_record() {
        for (origin, expected) in [
            ("http://127.0.0.1:43210", true),
            ("http://127.0.0.1:0", false),
            ("http://192.0.2.1:1234", false),
            ("http://127.0.0.1:80/path", false),
            ("https://127.0.0.1:80", false),
        ] {
            let line = serde_json::json!({"type":"http_ready","origin": origin}).to_string();
            assert_eq!(parse_origin(&line).is_ok(), expected);
        }
    }
}
