//! Shared canonical JSON callbacks. Slot invocation hosts retain their authority.
use super::host_rpc::{decode, encode_operation};
use crate::contracts::{
    HookHost, OPERATION_HOST_COMPLETE_MODEL_METHOD, OPERATION_HOST_EXECUTE_TOOL_METHOD,
    OperationCompleteModelRequest, OperationExecuteToolRequest, ToolHost,
};
use proteus_module_protocol::{
    ProcessModuleRpcError,
    v1::{AsyncHostRequestDispatcher, ComponentHostRequest, HostRequestFuture},
};
use std::sync::Arc;

const FAILURE_CONTEXT: &str = "canonical model failure serialization";

#[derive(Clone)]
pub(super) enum OperationHost {
    Hook(Arc<dyn HookHost>),
    Tool(Arc<dyn ToolHost>),
}
impl AsyncHostRequestDispatcher for OperationHost {
    fn dispatch(&self, request: ComponentHostRequest) -> HostRequestFuture {
        let host = self.clone();
        Box::pin(async move {
            let method = request.method;
            match method.as_str() {
                OPERATION_HOST_COMPLETE_MODEL_METHOD => {
                    let input: OperationCompleteModelRequest = decode(request.params, &method)?;
                    let result = match host {
                        Self::Hook(host) => host.complete_model(input.request).await,
                        Self::Tool(host) => host.complete_model(input.request).await,
                    };
                    encode_operation(result, &method, FAILURE_CONTEXT)
                }
                crate::contracts::HOOK_HOST_ESTIMATE_MODEL_INPUT_METHOD => {
                    let input: crate::contracts::ModelInputEstimateRequest =
                        decode(request.params, &method)?;
                    input
                        .validate()
                        .map_err(|error| ProcessModuleRpcError::new(-32602, error))?;
                    let result = match host {
                        Self::Hook(host) => host.estimate_model_input(input).await,
                        Self::Tool(_) => {
                            return Err(ProcessModuleRpcError::new(
                                -32601,
                                "input estimation is hook-only",
                            ));
                        }
                    };
                    encode_operation(result, &method, FAILURE_CONTEXT)
                }
                OPERATION_HOST_EXECUTE_TOOL_METHOD => {
                    let input: OperationExecuteToolRequest = decode(request.params, &method)?;
                    let result = match host {
                        Self::Hook(host) => host.execute_tool(input.call).await,
                        Self::Tool(host) => host.execute_tool(input.call).await,
                    };
                    encode_operation(result, &method, FAILURE_CONTEXT)
                }
                _ => Err(ProcessModuleRpcError::new(
                    -32601,
                    "unsupported extension host method",
                )),
            }
        })
    }
}
