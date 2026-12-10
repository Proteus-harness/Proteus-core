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
        &launch.config,
        launch.config_path.as_deref(),
        input,
        state.observers.clone(),
    )
    .await
    {
        Ok(result) => json_response(StatusCode::OK, &result),
        Err(error) => operation_error(error),
    }
}

pub(super) async fn get(state: &HttpAppState, id: &str) -> HttpResponse {
    let Ok(id) = uuid::Uuid::parse_str(id) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid execution ID");
    };
    let launch = &state.launch;
    match standalone_operations::read(
        &launch.config,
        launch.config_path.as_deref(),
        ExecutionId::from_uuid(id),
    )
    .await
    {
        Ok(Some(result)) => json_response(StatusCode::OK, &result),
        Ok(None) => error_response(StatusCode::NOT_FOUND, "execution not found"),
        Err(error) => operation_error(error),
    }
}

fn operation_error(error: OperationError) -> HttpResponse {
    match error {
        OperationError::Disabled => {
            error_response(StatusCode::NOT_FOUND, "standalone operations are disabled")
        }
        OperationError::InvalidInput(message) => error_response(StatusCode::BAD_REQUEST, &message),
        OperationError::Conflict => error_response(
            StatusCode::CONFLICT,
            "submission ID is already bound to different input",
        ),
        OperationError::Storage(error) => {
            eprintln!("standalone operation storage error: {error:#}");
            error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "execution storage unavailable",
            )
        }
    }
}
