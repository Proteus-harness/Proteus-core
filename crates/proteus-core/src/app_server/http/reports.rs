//! Stream verified execution rows. Response ownership also owns the FIFO pump.
use bytes::Bytes;
use http_body_util::{BodyExt, StreamBody};
use hyper::{Response, StatusCode, body::Frame, header};
use proteus_contracts::app_protocol::execution::CreateExecutionReport;
use uuid::Uuid;

use super::{
    HttpResponse, error_response, executions::operation_error, json_response, state::HttpAppState,
};
use crate::standalone_operations::{
    OperationError,
    reports::{self, ReportStream},
};

pub(super) const MAX_REQUEST_BYTES: usize = 8 * 1024;

pub(super) fn get(state: &HttpAppState, id: &str) -> HttpResponse {
    let Ok(id) = Uuid::parse_str(id) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid report ID");
    };
    match reports::get(
        state.operations.snapshot(),
        state.launch.config_path.as_deref(),
        id,
    ) {
        Ok(Some(report)) => {
            let mut response = json_response(StatusCode::OK, &report);
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("no-store"),
            );
            response
        }
        Ok(None) => error_response(StatusCode::NOT_FOUND, "execution report not found"),
        Err(error) => operation_error(error),
    }
}

pub(super) fn create(state: &HttpAppState, input: CreateExecutionReport) -> HttpResponse {
    let mut stream = match ReportStream::start(
        state.operations.snapshot(),
        state.launch.config_path.as_deref(),
        input,
    ) {
        Ok(stream) => stream,
        Err(OperationError::Conflict) => {
            return error_response(
                StatusCode::CONFLICT,
                "report ID is already bound to different execution IDs",
            );
        }
        Err(error) => return operation_error(error),
    };
    let mut shutdown = state.shutdown.subscribe();
    let body = StreamBody::new(async_stream::stream! {
        loop {
            let update = tokio::select! {
                biased;
                _ = shutdown.recv() => break,
                update = stream.next() => update,
            };
            let Some(update) = update else { break; };
            let mut line = serde_json::to_vec(&update).expect("execution report update serializes");
            line.push(b'\n');
            yield Ok(Frame::data(Bytes::from(line)));
        }
    })
    .boxed_unsync();
    Response::builder()
        .header(header::CONTENT_TYPE, "application/x-ndjson")
        .header(header::CACHE_CONTROL, "no-store")
        .body(body)
        .expect("valid execution report stream headers")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_server::http::read_json_limited;
    use http_body_util::Full;
    use hyper::Request;

    #[tokio::test]
    async fn byte_budget_applies_even_to_a_well_formed_small_selection() {
        let mut bytes = serde_json::to_vec(&serde_json::json!({
            "report_id": Uuid::new_v4(), "execution_ids": [Uuid::new_v4()]
        }))
        .unwrap();
        bytes.resize(MAX_REQUEST_BYTES, b' ');
        let read = |bytes| {
            read_json_limited::<CreateExecutionReport, _>(
                Request::new(Full::new(Bytes::from(bytes))),
                MAX_REQUEST_BYTES,
            )
        };
        assert!(read(bytes.clone()).await.is_ok());
        bytes.push(b' ');
        assert!(read(bytes).await.is_err());
    }
}
