use bytes::Bytes;
use futures_core::Stream;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::{
    Request, Response, StatusCode,
    body::Frame,
    header::{CONTENT_TYPE, HeaderValue},
};

use super::{HttpResponse, Infallible};

pub(super) fn options_response<B>(
    request: &Request<B>,
    cors_origin: Option<HeaderValue>,
) -> HttpResponse {
    let mut response = if request
        .headers()
        .get("access-control-request-method")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|method| !matches!(method, "GET" | "POST" | "OPTIONS"))
    {
        error_response(StatusCode::METHOD_NOT_ALLOWED, "HTTP method is not allowed")
    } else {
        empty_response(StatusCode::NO_CONTENT)
    };
    add_cors_headers(&mut response, cors_origin.as_ref());
    response
}

pub(super) fn json_response<T: serde::Serialize>(status: StatusCode, body: &T) -> HttpResponse {
    encoded_json_response(status, serde_json::to_vec(body))
}

pub(super) fn encoded_json_response(
    status: StatusCode,
    body: serde_json::Result<Vec<u8>>,
) -> HttpResponse {
    match body {
        Ok(body) => response_with_body(status, "application/json", Bytes::from(body)),
        Err(error) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &format!("{error:#}")),
    }
}

pub(super) fn ndjson_line(value: &impl serde::Serialize) -> serde_json::Result<Bytes> {
    let mut line = serde_json::to_vec(value)?;
    line.push(b'\n');
    Ok(line.into())
}

// Producers keep their own order and error handling. Never buffer the stream here.
pub(super) fn ndjson_response(
    frames: impl Stream<Item = Result<Frame<Bytes>, Infallible>> + Send + 'static,
) -> HttpResponse {
    Response::builder()
        .header(CONTENT_TYPE, "application/x-ndjson")
        .header(hyper::header::CACHE_CONTROL, "no-store")
        .body(StreamBody::new(frames).boxed_unsync())
        .expect("valid NDJSON response headers")
}

pub(super) fn health_response() -> HttpResponse {
    response_with_body(
        StatusCode::OK,
        "application/json",
        Bytes::from_static(br#"{"ok":true}"#),
    )
}

pub(super) fn error_response(status: StatusCode, message: &str) -> HttpResponse {
    // Keep the previous JSON insertion order; the message is borrowed until
    // the serializer writes its escaped representation into the body.
    #[derive(serde::Serialize)]
    struct ErrorBody<'a> {
        ok: bool,
        error: &'a str,
    }

    let body = serde_json::to_vec(&ErrorBody {
        ok: false,
        error: message,
    })
    .expect("error response serializes");
    response_with_body(status, "application/json", Bytes::from(body))
}

fn empty_response(status: StatusCode) -> HttpResponse {
    response_with_body(status, "text/plain; charset=utf-8", Bytes::new())
}

pub(super) fn text_response(status: StatusCode, body: String) -> HttpResponse {
    response_with_body(status, "text/plain; charset=utf-8", Bytes::from(body))
}

pub(super) fn response_with_body(
    status: StatusCode,
    content_type: &'static str,
    body: Bytes,
) -> HttpResponse {
    let body = Full::new(body).boxed_unsync();
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, content_type)
        .body(body)
        .expect("HTTP response is valid")
}

pub(super) fn add_cors_headers(response: &mut HttpResponse, origin: Option<&HeaderValue>) {
    let Some(origin) = origin else {
        return;
    };
    let headers = response.headers_mut();
    headers.insert("access-control-allow-origin", origin.clone());
    headers.insert(
        "access-control-allow-methods",
        "GET, POST, OPTIONS".parse().expect("valid header"),
    );
    headers.insert(
        "access-control-allow-headers",
        "authorization, content-type".parse().expect("valid header"),
    );
    headers.insert(
        "access-control-allow-credentials",
        "true".parse().expect("valid header"),
    );
    headers.insert("vary", "origin".parse().expect("valid header"));
}
