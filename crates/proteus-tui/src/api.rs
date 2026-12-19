//! Private loopback listener for a single child TUI. No generic forwarding,
//! user-selected addresses, filesystem routes or cross-origin requests.
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited, StreamBody, combinators::UnsyncBoxBody};
use hyper::{
    Request, Response, StatusCode,
    body::{Frame, Incoming},
    header,
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::{convert::Infallible, net::SocketAddr, sync::Arc, time::Duration};
use tokio::{net::TcpListener, sync::broadcast, task::JoinSet, time::timeout};

use crate::{bridge::Bridge, events::event};

type Body = UnsyncBoxBody<Bytes, Infallible>;
type Res = Response<Body>;

pub async fn serve(listener: TcpListener, app: Arc<Bridge>, password: String) -> Result<()> {
    let here = listener.local_addr()?;
    let expected: Arc<str> =
        format!("Basic {}", STANDARD.encode(format!("opencode:{password}"))).into();
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            socket = listener.accept(), if connections.len()<112 => {
                let (stream, from) = socket?;
                if !from.ip().is_loopback() { continue }
                let (app, expected) = (app.clone(),expected.clone());
                connections.spawn(async move {
                    let service=service_fn(move |request| {
                        let (app, expected)=(app.clone(),expected.clone());
                        async move {
                            let reply = match respond(app, here, &expected, request).await {
                                Ok(reply)=>reply,
                                Err(error)=>route_error(error),
                            };
                            Ok::<_,Infallible>(reply)
                        }
                    });
                    let _=http1::Builder::new()
                        .timer(hyper_util::rt::TokioTimer::new())
                        .header_read_timeout(Duration::from_secs(12))
                        .serve_connection(TokioIo::new(stream),service).await;
                });
            }
            _ = connections.join_next(), if !connections.is_empty() => {}
        }
    }
}

fn response(status: StatusCode, body: Value) -> Res {
    let bytes = if status == StatusCode::NO_CONTENT {
        Bytes::new()
    } else {
        Bytes::from(body.to_string())
    };
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Full::new(bytes).boxed_unsync())
        .unwrap()
}

fn error_reply(status: StatusCode, message: &str) -> Res {
    response(
        status,
        json!({"name":"ProteusError","message":message,"data":{"message":message}}),
    )
}

fn route_error(error: anyhow::Error) -> Res {
    if error.is::<crate::history::StaleCursor>() {
        let tag = crate::history::STALE_CURSOR_TAG;
        let message = error.to_string();
        return response(
            StatusCode::BAD_REQUEST,
            json!({
                "_tag": tag, "name": tag, "message": message, "data": {"message": message}
            }),
        );
    }
    error_reply(StatusCode::BAD_REQUEST, &format!("{error:#}"))
}

fn stream(app: Arc<Bridge>) -> Res {
    let mut rx = app.events.subscribe();
    let stream_id = app.stream_id.clone();
    let frames = async_stream::stream! {
        let start=event("server.connected",json!({"stream":stream_id}),None);
        yield Ok::<_,Infallible>(Frame::data(start));
        // Subscribe first: a confirmation during this snapshot can be seen
        // twice, under the same event identity, but cannot fall between them.
        let hints = app.archive_hints().await;
        drop(app);
        for hint in hints {
            yield Ok(Frame::data(hint));
        }
        loop {
            let buf=match timeout(Duration::from_secs(10),rx.recv()).await {
                Ok(Ok(buf))=>buf,
                Err(_)=>event("server.heartbeat",json!({}),None),
                // A reconnect makes the native store reload the authoritative
                // snapshot, rather than appending a delta after a dropped block.
                Ok(Err(broadcast::error::RecvError::Lagged(_)|broadcast::error::RecvError::Closed))=>break,
            };
            yield Ok(Frame::data(buf));
        }
    };
    Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-store")
        .body(StreamBody::new(frames).boxed_unsync())
        .unwrap()
}

fn authorized(headers: &hyper::HeaderMap, here: SocketAddr, expected: &str) -> bool {
    !headers.contains_key(header::ORIGIN)
        && headers
            .get(header::HOST)
            .is_some_and(|s| s.as_bytes() == here.to_string().as_bytes())
        && headers
            .get(header::AUTHORIZATION)
            .is_some_and(|s| s.as_bytes() == expected.as_bytes())
}

async fn respond(
    app: Arc<Bridge>,
    here: SocketAddr,
    expected: &str,
    request: Request<Incoming>,
) -> Result<Res> {
    if !authorized(request.headers(), here, expected) {
        return Ok(error_reply(StatusCode::UNAUTHORIZED, "Доступ закрыт"));
    }
    let (head, incoming) = request.into_parts();
    let Some(path) = head.uri.path().strip_prefix("/api/") else {
        return Ok(error_reply(StatusCode::NOT_FOUND, "Нет такого маршрута"));
    };
    let method = head.method.as_str();
    if method == "GET" && path == "event" {
        return Ok(stream(app));
    }
    let raw = timeout(
        Duration::from_secs(20),
        Limited::new(incoming, 12 * 1024 * 1024).collect(),
    )
    .await?
    .map_err(anyhow::Error::from_boxed)?
    .to_bytes();
    let input = if raw.is_empty() {
        json!({})
    } else {
        serde_json::from_slice::<Value>(&raw).context("ожидался JSON")?
    };
    ensure!(input.is_object(), "ожидался JSON-объект");
    let output = app
        .route(
            method,
            path,
            head.uri.query().unwrap_or_default(),
            input,
            here,
        )
        .await?;
    Ok(match output {
        Some(Value::Null) => response(StatusCode::NO_CONTENT, Value::Null),
        Some(body) => response(StatusCode::OK, body),
        None => error_reply(
            StatusCode::NOT_FOUND,
            "Действие недоступно в этом профиле Proteus",
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn stale_cursor_keeps_declared_status_and_private_tag() {
        let reply = route_error(crate::history::StaleCursor.into());
        assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
        let raw = reply.into_body().collect().await.unwrap().to_bytes();
        let value: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(value["_tag"], crate::history::STALE_CURSOR_TAG);
        assert_eq!(value["name"], crate::history::STALE_CURSOR_TAG);
        let generic = route_error(anyhow::anyhow!("ordinary paging error"));
        assert_eq!(generic.status(), StatusCode::BAD_REQUEST);
        let raw = generic.into_body().collect().await.unwrap().to_bytes();
        let value: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(value["name"], "ProteusError");
        assert!(value.get("_tag").is_none());
    }

    #[test]
    fn private_loopback_only() {
        let addr = "127.0.0.1:48884".parse().unwrap();
        let mut headers = hyper::HeaderMap::new();
        headers.insert(header::HOST, "127.0.0.1:48884".parse().unwrap());
        assert!(!authorized(&headers, addr, "test"));
        headers.insert(header::AUTHORIZATION, "test".parse().unwrap());
        assert!(authorized(&headers, addr, "test"));
        headers.insert(header::ORIGIN, "http://localhost".parse().unwrap());
        assert!(!authorized(&headers, addr, "test"));
    }
}
