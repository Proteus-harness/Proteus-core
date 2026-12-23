//! Direct HTTP/1 and SSE over the supervisor's loopback address. Never consult
//! a proxy, follow redirects or let a provider-controlled string choose a host.
use std::{net::SocketAddr, path::Path, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Request, body::Incoming, client::conn::http1};
use hyper_util::rt::TokioIo;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use proteus_contracts::app_protocol::{
    AppBootstrap, AppServerEvent, AppTranscriptPage, MAX_HISTORY_PAGE_ROWS, StdioOutput,
    StdioRequest,
    config::ConfigSummary,
    http::{NewSessionRequest, ResumeSessionRequest, SessionOpened, SetSessionSettingRequest},
    settings::SessionSettingUpdate,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use tokio::{net::TcpStream, time::timeout};

const MAX_BYTES: usize = 128 * 1024 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(90);

fn encode(value: &str) -> impl std::fmt::Display + '_ {
    utf8_percent_encode(value, NON_ALPHANUMERIC)
}

fn route(path: &str, dir: &Path) -> Result<String> {
    Ok(format!(
        "{path}?session_dir={}",
        encode(dir.to_str().context("путь сессии не в UTF-8")?)
    ))
}

#[derive(Clone)]
pub(crate) struct Client {
    addr: SocketAddr,
    token: Arc<str>,
}

impl Client {
    pub fn new(addr: SocketAddr, token: String) -> Self {
        Self {
            addr,
            token: token.into(),
        }
    }

    async fn request(&self, path: &str, body: Option<Vec<u8>>) -> Result<Incoming> {
        let io = timeout(Duration::from_secs(5), TcpStream::connect(self.addr)).await??;
        let (mut sender, connection) = http1::handshake(TokioIo::new(io)).await?;
        tokio::spawn(async move {
            let _ = connection.await;
        });
        let request = Request::builder()
            .method(if body.is_some() { "POST" } else { "GET" })
            .uri(path)
            .header("host", self.addr.to_string())
            .header("authorization", format!("Bearer {}", self.token))
            .header("content-type", "application/json")
            .header("connection", "close")
            .body(Full::new(Bytes::from(body.unwrap_or_default())))?;
        let response = sender.send_request(request).await?;
        let status = response.status();
        let body = response.into_body();
        if !status.is_success() {
            let bytes = read(body).await?;
            let message = serde_json::from_slice::<Value>(&bytes)
                .ok()
                .and_then(|value| value.get("error")?.as_str().map(String::from))
                .unwrap_or_else(|| "ошибка HTTP".into());
            bail!("{status} · {message}");
        }
        Ok(body)
    }

    pub async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        timeout(READ_TIMEOUT, async {
            let body = self.request(path, None).await?;
            Ok(serde_json::from_slice(&read(body).await?)?)
        })
        .await?
    }

    pub async fn post(&self, path: &str, request: &impl Serialize) -> Result<Value> {
        let body = self
            .request(path, Some(serde_json::to_vec(request)?))
            .await?;
        match serde_json::from_slice::<StdioOutput>(&read(body).await?)? {
            StdioOutput::Response {
                ok: true, output, ..
            } => Ok(output.unwrap_or_default()),
            StdioOutput::Response { error, .. } => {
                bail!("{}", error.unwrap_or_else(|| "ошибка Core".into()))
            }
            _ => bail!("ожидался ответ на запрос к Core"),
        }
    }

    pub async fn bootstrap(&self) -> Result<AppBootstrap> {
        self.get("/bootstrap").await
    }

    pub async fn scoped<T: DeserializeOwned>(&self, dir: &Path, path: &str) -> Result<T> {
        self.get(&route(path, dir)?).await
    }

    pub async fn command(&self, dir: &Path, request: &StdioRequest) -> Result<Value> {
        self.post(&route("/request", dir)?, request).await
    }

    /// Ask for structured config receipts on this bridge's owned connection.
    /// Older Core versions ignore the query flag and reply on the same POST.
    pub async fn config_command(&self, dir: &Path, request: &StdioRequest) -> Result<Value> {
        let path = format!("{}&tui_config=1", route("/request", dir)?);
        self.post(&path, request).await
    }

    pub async fn shutdown(&self) -> Result<()> {
        self.post("/shutdown", &()).await?;
        Ok(())
    }

    pub async fn new_session(&self, source: &Path, workspace: &Path) -> Result<SessionOpened> {
        Ok(serde_json::from_value(
            self.post(
                "/new-session",
                &NewSessionRequest {
                    id: None,
                    source_session_dir: Some(source.into()),
                    workspace: Some(workspace.into()),
                },
            )
            .await?,
        )?)
    }

    pub async fn resume(&self, dir: &Path) -> Result<SessionOpened> {
        Ok(serde_json::from_value(
            self.post(
                "/resume",
                &ResumeSessionRequest {
                    id: None,
                    session_dir: dir.into(),
                },
            )
            .await?,
        )?)
    }

    pub async fn setting(&self, dir: &Path, id: &str, value: Value) -> Result<ConfigSummary> {
        let body = SetSessionSettingRequest {
            id: None,
            session_dir: dir.into(),
            setting: SessionSettingUpdate {
                id: id.to_owned(),
                value,
            },
        };
        let mut result = self.post("/session/setting?catalog=local", &body).await?;
        Ok(serde_json::from_value(result["config"].take())?)
    }

    pub async fn latest(&self, dir: &Path, limit: usize) -> Result<AppTranscriptPage> {
        let path = format!("{}&limit={}", route("/history/page", dir)?, limit);
        let page: AppTranscriptPage = self.get(&path).await?;
        ensure!(
            page.start.checked_add(page.messages.len()) == Some(page.total),
            "Получена неполная история субагента"
        );
        Ok(page)
    }

    pub async fn older(
        &self,
        dir: &Path,
        revision: &str,
        before: usize,
        missing: usize,
    ) -> Result<AppTranscriptPage> {
        let limit = missing.min(MAX_HISTORY_PAGE_ROWS);
        let path = format!(
            "{}&revision={}&before={before}&limit={limit}",
            route("/history/page", dir)?,
            encode(revision)
        );
        let page: AppTranscriptPage = self.get(&path).await?;
        ensure!(
            page.revision == revision
                && page.start < before
                && page.start.checked_add(page.messages.len()) == Some(before),
            "получена несогласованная страница истории"
        );
        Ok(page)
    }

    pub fn events<'a>(
        &'a self,
        dir: &'a Path,
    ) -> impl futures_util::Stream<Item = Result<Box<AppServerEvent>>> + 'a {
        async_stream::try_stream! {
            let mut body = timeout(READ_TIMEOUT, self.request(&route("/events", dir)?, None)).await??;
            let mut decoder = Decoder::default();
            // The server emits a keep-alive every 15 seconds.
            while let Some(frame) = timeout(Duration::from_secs(45), body.frame()).await? {
                let Ok(data) = frame?.into_data() else {
                    continue;
                };
                for part in data.split_inclusive(|b| *b == b'\n') {
                    if let Some(event) = decoder.push(part)? {
                        let stop = matches!(*event, AppServerEvent::Shutdown);
                        yield event;
                        if stop {
                            return;
                        }
                    }
                }
            }
            Err(anyhow::anyhow!("поток Core закрыт"))?;
        }
    }
}

async fn read(body: Incoming) -> Result<Bytes> {
    Ok(Limited::new(body, MAX_BYTES)
        .collect()
        .await
        .map_err(anyhow::Error::from_boxed)?
        .to_bytes())
}

/// Core writes one JSON object per data line. A network frame can end even
/// inside a UTF-8 code point, so decode only after seeing the newline.
#[derive(Default)]
struct Decoder(Vec<u8>);

impl Decoder {
    fn push(&mut self, part: &[u8]) -> Result<Option<Box<AppServerEvent>>> {
        ensure!(
            self.0.len() + part.len() <= MAX_BYTES,
            "слишком большое событие Core"
        );
        self.0.extend_from_slice(part);
        if !part.ends_with(b"\n") {
            return Ok(None);
        }
        let event = if let Some(data) = self.0.strip_prefix(b"data:") {
            match serde_json::from_slice::<StdioOutput>(data).context("чтение события Core")?
            {
                StdioOutput::Event { event } => Some(event),
                StdioOutput::Response { error, .. } => {
                    bail!("{}", error.unwrap_or_else(|| "ошибка подписки".into()))
                }
            }
        } else {
            None
        };
        self.0.clear();
        if self.0.capacity() > 64 * 1024 {
            self.0 = Vec::new();
        }
        Ok(event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_survives_byte_splits_and_heartbeats() {
        let frame = "event: output\r\ndata: {\"type\":\"event\",\"event\":{\"type\":\"error\",\"message\":\"Привет 世界\"}}\r\n\r\n: keep-alive\n\n";
        let mut decoder = Decoder::default();
        let events = frame
            .as_bytes()
            .chunks(1)
            .filter_map(|part| decoder.push(part).unwrap())
            .collect::<Vec<_>>();
        assert!(
            matches!(events.as_slice(), [event] if matches!(&**event, AppServerEvent::Error { message } if message == "Привет 世界"))
        );
        assert!(decoder.push(b"data: broken\n").is_err());
    }

    #[test]
    fn path_is_a_single_query_parameter() {
        assert_eq!(
            route("/events", Path::new("/a b+/я?&")).unwrap(),
            "/events?session_dir=%2Fa%20b%2B%2F%D1%8F%3F%26"
        );
    }
}
