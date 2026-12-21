use hyper::StatusCode;
use proteus_contracts::app_protocol::execution::SubmitAggregateExecution;

use crate::{
    domain::ExecutionId,
    standalone_operations::{self, OperationError},
};

use super::{HttpResponse, error_response, json_response, state::HttpAppState};

pub(super) async fn submit(state: &HttpAppState, input: SubmitAggregateExecution) -> HttpResponse {
    let launch = &state.launch;
    match standalone_operations::submit(
        state.operations.snapshot(),
        launch.config_path.as_deref(),
        input,
    )
    .await
    {
        Ok(result) => json_response(StatusCode::OK, &result),
        Err(error) => operation_error(error),
    }
}

pub(super) async fn get(state: &HttpAppState, id: &str) -> HttpResponse {
    #[cfg(unix)]
    if let Some(report_id) = id.strip_prefix("reports/") {
        return super::reports::get(state, report_id);
    }
    let Ok(id) = uuid::Uuid::parse_str(id) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid execution ID");
    };
    let launch = &state.launch;
    match standalone_operations::read(
        state.operations.snapshot(),
        launch.config_path.as_deref(),
        ExecutionId::from_uuid(id),
        (),
    )
    .await
    {
        Ok(Some(result)) => json_response(StatusCode::OK, &result),
        Ok(None) => error_response(StatusCode::NOT_FOUND, "execution not found"),
        Err(error) => operation_error(error),
    }
}

pub(super) fn operation_error(error: OperationError) -> HttpResponse {
    match error {
        OperationError::Disabled => {
            error_response(StatusCode::NOT_FOUND, "standalone operations are disabled")
        }
        OperationError::InvalidInput(message) => error_response(StatusCode::BAD_REQUEST, &message),
        OperationError::Conflict => error_response(
            StatusCode::CONFLICT,
            "submission ID is already bound to different input",
        ),
        OperationError::Unavailable(error) => {
            eprintln!("standalone operation unavailable: {error:#}");
            error_response(StatusCode::SERVICE_UNAVAILABLE, "execution unavailable")
        }
    }
}
