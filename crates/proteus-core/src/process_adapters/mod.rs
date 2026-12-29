//! Adapters that expose host-configured stdio processes as module slots.

mod client;
mod config;
mod context;
mod history_runs;
mod hook;
mod host_rpc;
mod invocation_error;
mod invocation_scope;
mod mcp;
mod model;
mod policy;
mod ref_pages;
mod sandbox;
mod session_storage;
mod tool;
mod workflow;

pub use config::{ProcessComponentConfig, ProcessExportLaunchConfig};
pub use mcp::mcp_server_process_spec;

pub(crate) use client::*;
#[cfg(unix)]
#[doc(hidden)]
pub use config::ConversationClient;
#[cfg(unix)]
pub(crate) use config::RecordStoreClient;
pub(crate) use config::{ComponentConfigSchemas, ProcessComponentLauncher, ProcessExportConfig};
pub(crate) use context::*;
pub(crate) use hook::*;
pub(crate) use invocation_error::*;
pub(crate) use model::*;
pub(crate) use policy::*;
pub(crate) use session_storage::*;
pub(crate) use tool::*;
pub(crate) use workflow::*;

mod operation_host;
