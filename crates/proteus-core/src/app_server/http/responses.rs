use std::cell::Cell;

use bytes::Bytes;
use futures_core::Stream;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::{
    Request, Response, StatusCode,
    body::Frame,
    header::{CONTENT_TYPE, HeaderValue},
};

use super::{HttpResponse, Infallible};
use crate::json_wire::JsonWireBuffer;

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

/// A validated, owned response sequence can release each row after it is written.
/// The enclosing HTTP JSON response still publishes only a complete buffer.
pub(super) struct OwnedRows<T>(Cell<Option<Vec<T>>>);

impl<T> OwnedRows<T> {
    pub(super) fn new(rows: Vec<T>) -> Self {
        Self(Cell::new(Some(rows)))
    }
}

impl<T: serde::Serialize> serde::Serialize for OwnedRows<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let rows = self
            .0
            .take()
            .ok_or_else(|| serde::ser::Error::custom("owned response rows encoded twice"))?;
        serializer.collect_seq(rows)
    }
}

pub(super) fn json_response<T: serde::Serialize>(status: StatusCode, body: &T) -> HttpResponse {
    let mut wire = JsonWireBuffer::new();
    let encoded = serde_json::to_writer(&mut wire, body).map(|()| wire.into_vec());
    encoded_json_response(status, encoded)
}

#[cfg(test)]
#[test]
fn large_json_string_and_its_suffix_fit_without_doubling_the_wire_buffer() {
    let text = "x".repeat(4 * 1024 * 1024);
    let body = serde_json::json!({"text":text,"metadata":["я", "\n", 1]});
    let expected = serde_json::to_vec(&body).unwrap();
    let mut wire = JsonWireBuffer::new();
    serde_json::to_writer(&mut wire, &body).unwrap();
    let wire = wire.into_vec();
    assert_eq!(wire, expected);
    assert!(wire.capacity() - wire.len() <= 4 * 1024);
}

pub(super) fn encoded_json_response(
    status: StatusCode,
    body: serde_json::Result<Vec<u8>>,
) -> HttpResponse {
    match body {
        Ok(mut body) => {
            trim_large_wire_buffer(&mut body);
            response_with_body(status, "application/json", Bytes::from(body))
        }
        Err(error) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &format!("{error:#}")),
    }
}

pub(super) fn ndjson_line(value: &impl serde::Serialize) -> serde_json::Result<Bytes> {
    let mut line = serde_json::to_vec(value)?;
    // A delimiter must not double a full history buffer before queuing it.
    line.reserve_exact(1);
    line.push(b'\n');
    trim_large_wire_buffer(&mut line);
    Ok(line.into())
}

fn trim_large_wire_buffer(buffer: &mut Vec<u8>) {
    // Includes both regular history responses and streamed resume pages.
    // A slow client should not hold large unused serialization headroom.
    if buffer.capacity() - buffer.len() >= (buffer.len() / 2).max(64 * 1024) {
        buffer.shrink_to_fit();
    }
}

#[cfg(test)]
mod ndjson_tests {
    use super::*;

    #[test]
    fn resume_frame_keeps_wire_bytes_but_not_large_spare_capacity() {
        // Escaped line breaks cause many small writes by the real serializer.
        // This history fills the 256 KiB geometric bucket exactly as JSON.
        let value = "\n".repeat(131_071);
        let mut expected = serde_json::to_vec(&value).unwrap();
        expected.push(b'\n');
        let line = ndjson_line(&value).unwrap();
        assert_eq!(line.as_ref(), expected);
        let line = line.try_into_mut().unwrap();
        assert_eq!(line.len(), 262_145);
        assert_eq!(line.capacity(), line.len());

        // A frame that is already over capacity before its newline is trimmed
        // only when that spare capacity is large, as for ordinary HTTP JSON.
        let value = "\n".repeat(140_000);
        let mut expected = serde_json::to_vec(&value).unwrap();
        expected.push(b'\n');
        let line = ndjson_line(&value).unwrap();
        assert_eq!(line.as_ref(), expected);
        let line = line.try_into_mut().unwrap();
        assert_eq!(line.capacity(), line.len());

        let small = "control response";
        let line = ndjson_line(&small).unwrap();
        assert_eq!(line.as_ref(), b"\"control response\"\n");
    }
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
