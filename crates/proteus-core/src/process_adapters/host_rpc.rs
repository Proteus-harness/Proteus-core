//! Common JSON handling for invocation-scoped host callbacks.
//! Adapters select the error envelope and retain ownership of dispatch.

use proteus_module_protocol::ProcessModuleRpcError;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

const HOST_CALLBACK_ERROR: i64 = -32_100;

pub(super) fn decode<T: DeserializeOwned>(
    params: Value,
    method: &str,
) -> Result<T, ProcessModuleRpcError> {
    serde_json::from_value(params).map_err(|error| {
        ProcessModuleRpcError::new(-32602, format!("invalid {method} params: {error}"))
    })
}

pub(super) fn encode<T: Serialize>(value: T, method: &str) -> Result<Value, ProcessModuleRpcError> {
    serde_json::to_value(value).map_err(|error| {
        ProcessModuleRpcError::new(
            -32603,
            format!("failed to serialize {method} response: {error}"),
        )
    })
}

pub(super) fn callback_error(method: &str, error: &anyhow::Error) -> ProcessModuleRpcError {
    ProcessModuleRpcError::new(HOST_CALLBACK_ERROR, format!("{method} failed: {error:#}"))
}

/// Only the workflow and operation callbacks carry typed model failures.
/// Context providers and other plain callbacks must not acquire that payload.
pub(super) fn encode_operation<T: Serialize>(
    result: anyhow::Result<T>,
    method: &str,
    failure_context: &'static str,
) -> Result<Value, ProcessModuleRpcError> {
    encode_operation_with(result, method, failure_context, encode)
}

pub(super) fn encode_operation_with<T>(
    result: anyhow::Result<T>,
    method: &str,
    failure_context: &'static str,
    encode: impl FnOnce(T, &str) -> Result<Value, ProcessModuleRpcError>,
) -> Result<Value, ProcessModuleRpcError> {
    let value = result.map_err(|error| {
        let rpc = callback_error(method, &error);
        if let Some(failure) = error.downcast_ref::<crate::model_standard::ModelFailure>() {
            rpc.with_data(serde_json::to_value(failure).expect(failure_context))
        } else {
            rpc
        }
    })?;
    encode(value, method)
}
