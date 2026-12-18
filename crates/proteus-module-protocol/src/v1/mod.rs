//! Strict wire v1 and, with the host feature, the process-component broker.
#[doc(hidden)]
pub mod history;

#[cfg(feature = "host")]
mod broker;
#[cfg(feature = "host")]
mod callback_ids;
#[cfg(feature = "host")]
mod config;
#[cfg(feature = "host")]
mod failure;
mod frame;
#[cfg(feature = "host")]
mod handshake;
#[cfg(feature = "host")]
mod invocation;
mod json_size;
#[cfg(feature = "host")]
mod notification;
#[cfg(feature = "host")]
mod pending;
#[cfg(feature = "host")]
mod routing;
#[cfg(feature = "host")]
mod runtime;
#[cfg(feature = "host")]
mod signal;
mod transport_config;
#[cfg(feature = "host")]
mod wire;
mod wire_id;

#[cfg(feature = "host")]
pub use broker::{ComponentBroker, ComponentBrokerSnapshot, WeakComponentBroker};
#[cfg(feature = "host")]
pub use config::ComponentBrokerOptions;
pub use frame::{ComponentFrame, parse_component_frame};
#[cfg(feature = "host")]
pub use invocation::{
    AsyncHostRequestDispatcher, CancelCause, ComponentBrokerError, ComponentBrokerErrorKind,
    ComponentFailure, ComponentHostRequest, HostRequestFuture, InvocationCancelHandle,
    InvocationHandle, InvocationRef, InvocationTerminal, NoAsyncHostRequests,
};
#[cfg(feature = "host")]
pub use notification::{InvocationNotification, InvocationNotificationReceiver};
pub use proteus_kernel_contracts::process_module::PROCESS_COMPONENT_PROTOCOL_VERSION as COMPONENT_PROTOCOL_V3;
pub use transport_config::{
    COMPONENT_MAX_FRAME_BYTES_ENV, ComponentTransportConfig, MAX_COMPONENT_FRAME_BYTES,
};
pub use wire_id::{WireDirection, WireId, parse_wire_id};
