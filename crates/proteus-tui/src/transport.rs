//! Direct HTTP/1 and SSE over the supervisor's loopback address. Never consult
//! a proxy, follow redirects or let a provider-controlled string choose a host.
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Request, body::Incoming, client::conn::http1};
use hyper_util::rt::TokioIo;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use proteus_contracts::app_protocol::{
    AppBootstrap, AppServerEvent, AppTranscriptPage, StdioOutput, StdioRequest,
    commands::CommandOutput,
    config::ConfigSummary,
    http::{
        NewSessionRequest, ResendRetainedMessageRequest, ResumeSessionRequest, SendRequest,
        SessionOpened, SetSessionSettingRequest,
    },
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use tokio::{net::TcpStream, sync::mpsc, time::timeout};

use crate::{
    queue::Change,
    state::{Action, Opened, Reply},
};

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

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        timeout(READ_TIMEOUT, async {
            let body = self.request(path, None).await?;
            Ok(serde_json::from_slice(&read(body).await?)?)
        })
        .await?
    }

    async fn post(&self, path: &str, request: &impl Serialize) -> Result<Value> {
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

    async fn open(&self, dir: PathBuf) -> Result<Opened> {
        let config = self.get(&route("/config/local", &dir)?).await?;
        Ok(Opened { dir, config })
    }

    pub async fn bootstrap(&self) -> Result<Opened> {
        let bootstrap: AppBootstrap = self.get("/bootstrap").await?;
        self.open(bootstrap.session_dir.context("Core не открыл сессию")?)
            .await
    }

    pub async fn shutdown(&self) -> Result<()> {
        self.post("/shutdown", &()).await?;
        Ok(())
    }

    pub async fn execute(&self, dir: &Path, action: Action) -> Result<Reply> {
        // A model turn or a tool-backed command can wait for user input for
        // much longer than any control request. Never retry a mutation.
        if let Action::Submit {
            run_id,
            text,
            command,
        } = action
        {
            let path = route("/request", dir)?;
            let text = if command {
                let request = StdioRequest::ExecuteCommand {
                    id: Some(run_id.clone()),
                    text,
                };
                match serde_json::from_value(self.post(&path, &request).await?)? {
                    CommandOutput::Prompt { text } => text,
                    CommandOutput::Display { text } => {
                        let config = self.get(&route("/config/local", dir)?).await?;
                        return Ok(Reply::Display(text, config));
                    }
                }
            } else {
                text
            };
            self.post(
                &path,
                &StdioRequest::Send {
                    id: Some(run_id),
                    text,
                    images: vec![],
                    options: Default::default(),
                },
            )
            .await?;
            return Ok(Reply::Sent);
        }
        timeout(READ_TIMEOUT, self.control(dir, action)).await?
    }

    async fn control(&self, dir: &Path, action: Action) -> Result<Reply> {
        Ok(match action {
            Action::Commands => Reply::Commands(serde_json::from_value(
                self.post(
                    &route("/request", dir)?,
                    &StdioRequest::CommandCatalog { id: None },
                )
                .await?,
            )?),
            Action::Sessions => Reply::Sessions(self.get(&route("/sessions/current", dir)?).await?),
            Action::Catalog(kind) => Reply::Catalog(kind, self.get(&route("/config", dir)?).await?),
            Action::Setting(setting) => {
                let body = SetSessionSettingRequest {
                    id: None,
                    session_dir: dir.into(),
                    setting,
                };
                let mut value = self.post("/session/setting?catalog=local", &body).await?;
                let config: ConfigSummary = serde_json::from_value(value["config"].take())?;
                Reply::Configured(config)
            }
            Action::New | Action::Resume(_) => {
                let value = if let Action::Resume(session_dir) = action {
                    self.post(
                        "/resume",
                        &ResumeSessionRequest {
                            id: None,
                            session_dir,
                        },
                    )
                    .await?
                } else {
                    self.post(
                        "/new-session",
                        &NewSessionRequest {
                            id: None,
                            source_session_dir: Some(dir.into()),
                            workspace: None,
                        },
                    )
                    .await?
                };
                let opened: SessionOpened = serde_json::from_value(value)?;
                Reply::Opened(self.open(opened.session_dir).await?)
            }
            Action::Older(cursor) => {
                let path = format!(
                    "{}&revision={}&before={}",
                    route("/history/page", dir)?,
                    encode(&cursor.revision),
                    cursor.before
                );
                let page: AppTranscriptPage = self.get(&path).await?;
                ensure!(
                    page.revision == cursor.revision
                        && page.start < cursor.before
                        && page.start + page.messages.len() == cursor.before,
                    "получена несогласованная страница истории"
                );
                Reply::Older(cursor, page)
            }
            Action::Queue(change) => {
                match change {
                    Change::Add(text) => {
                        let body = SendRequest {
                            id: None,
                            session_dir: dir.into(),
                            text,
                            images: vec![],
                            options: Default::default(),
                        };
                        self.post("/send-async", &body).await?;
                    }
                    Change::Resend(message_id) => {
                        let body = ResendRetainedMessageRequest {
                            id: None,
                            session_dir: dir.into(),
                            message_id,
                        };
                        self.post("/queue/resend", &body).await?;
                    }
                    Change::Edit(message_id, text) => {
                        self.post(
                            &route("/request", dir)?,
                            &StdioRequest::EditQueuedMessage {
                                id: None,
                                message_id,
                                text,
                            },
                        )
                        .await?;
                    }
                    Change::Delete(message_id) => {
                        self.post(
                            &route("/request", dir)?,
                            &StdioRequest::DeleteQueuedMessage {
                                id: None,
                                message_id,
                            },
                        )
                        .await?;
                    }
                }
                Reply::QueueUpdated
            }
            Action::Respond(request) => {
                self.post(&route("/request", dir)?, &request).await?;
                Reply::Responded
            }
            Action::Cancel(target_id) => {
                self.post(
                    &route("/request", dir)?,
                    &StdioRequest::Cancel {
                        id: None,
                        target_id,
                    },
                )
                .await?;
                Reply::Canceled
            }
            Action::Submit { .. } => unreachable!(),
        })
    }

    pub async fn events(
        &self,
        dir: &Path,
        tx: &mpsc::Sender<Result<Box<AppServerEvent>>>,
    ) -> Result<()> {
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
                    if tx.send(Ok(event)).await.is_err() || stop {
                        return Ok(());
                    }
                }
            }
        }
        bail!("поток Core закрыт");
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
