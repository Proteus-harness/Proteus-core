//! Публичные trait'ы, DTO и canonical model standard для proteus-core.
//!
//! Этот crate содержит canonical contracts, общие для host и process workers.
//! Внешние workers не зависят от `proteus-core`.

#[cfg(feature = "local-aggregate-lab")]
pub mod aggregate_lab;
pub mod app_protocol;
pub mod contracts;
pub mod domain;
pub mod extension_metadata;
pub mod git_support;
pub mod model_standard;
pub mod process_module;
pub mod standard_process_authority;
pub mod storage;
pub mod tool_support;

#[cfg(test)]
mod test_alloc;

// Compiled private host and Modules worker contract, not a standard family.
pub mod record_store;
