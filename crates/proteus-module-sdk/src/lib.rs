//! Experimental Rust SDK for out-of-process Proteus modules.
//!
//! This release implements component wire v1. [`tool::ToolExport`] adapts tool/v1;
//! the general [`Export`] surface keeps other slot implementations outside Core.
//! SDK versions are independent from wire/slot versions. Pin an exact release or
//! Git revision: alpha API compatibility is not promised across releases.
//!
//! The worker remains an executable with its configured OS permissions. Host
//! callbacks retain the active invocation's authority; SDK use grants no rights.

mod runtime;
mod transport;

pub mod aggregate;
pub mod hosts;
pub mod process_memory;
pub mod session_storage;
pub mod tool;

pub use proteus_contracts as contracts;
pub use proteus_module_protocol as protocol;
#[cfg(feature = "local-aggregate-lab")]
#[doc(hidden)]
pub use runtime::run_local_aggregate;
pub use runtime::{run, run_unary_family, serve, serve_with_transport};
#[doc(hidden)]
pub use runtime::{
    run_conversation_store, run_jsonl_execution_log, run_jsonl_record_store, run_record_store,
    run_sqlite_execution_log,
};

/// An implementation already bound to one explicitly requested slot/module id.
/// Construct it inside [`run`]'s factory; unsupported identities must fail there.
///
/// Concurrent invocations may call the same export. Shared state must therefore
/// be synchronized by the implementation. No direct cross-export calls are made.
pub trait Export: Send + Sync {
    /// The SDK reads and validates this once before acknowledging initialization.
    fn manifest(&self) -> contracts::contracts::ProcessComponentExportManifest;

    fn invoke(
        &self,
        method: &str,
        params: serde_json::Value,
        host: &hosts::HostBridge,
    ) -> anyhow::Result<serde_json::Value>;
}
