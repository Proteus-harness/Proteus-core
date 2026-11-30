//! Shared process-module wire types and optional host-side runtime.
//!
//! `proteus-process-host` owns only child lifecycle and framing. This crate
//! adds the versioned module handshake, contract authority, bidirectional
//! JSON-RPC dispatch, cancellation, and terminal classification without
//! depending on `proteus-core` internals.

mod authority;
mod binding;
#[cfg(feature = "host")]
mod handshake;
mod message;
pub mod v3;

pub use authority::*;
pub use binding::*;
pub use message::*;
