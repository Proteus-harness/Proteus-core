//! Execution primitives shared by Core and its compatibility contracts.
//! The scope contains no assembly state, domain context or service authority.

#![forbid(unsafe_code)]

mod cancellation;
mod execution_scope;

pub use cancellation::CancellationToken;
pub use execution_scope::{AcceptanceError, AdmittedExecution, ExecutionScope};
