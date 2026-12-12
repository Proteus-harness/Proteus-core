//! Shared process-module wire types and optional host-side runtime.
//!
//! `proteus-process-host` owns only child lifecycle and framing. This crate
//! adds the versioned module handshake, contract authority, bidirectional
//! JSON-RPC dispatch, cancellation, and terminal classification without
//! depending on `proteus-core` internals.

mod binding;
#[cfg(feature = "host")]
mod handshake;
mod message;
mod unary;
pub mod v3;

pub use binding::*;
pub use message::*;
pub use proteus_kernel_contracts::process_authority::ProcessContractAuthority;
pub use unary::{UnaryProcessContract, UnaryProcessFamily};
