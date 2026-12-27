pub(crate) use proteus_contracts::{contracts, domain, model_standard};

#[cfg(unix)]
#[doc(hidden)]
pub mod aggregate_execution;
pub mod app_server;
pub mod core;
mod diagnostic_table;
mod digest_hex;
pub mod domain_observers;
mod json_size;
mod json_wire;
#[cfg(feature = "local-aggregate-lab")]
#[doc(hidden)]
pub mod local_aggregate_lab;
#[cfg(feature = "memory-diagnostics")]
pub(crate) mod memory_diagnostics;
mod path_gates;
pub mod process_adapters;
mod resource_fifo;
mod standalone_operations;
pub(crate) mod stubs;
mod tool_diagnostics;
pub(crate) mod tools;
mod weak_registry;

pub(crate) fn release_unused_allocator_pages() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> std::ffi::c_int;
        }
        // SAFETY: this thread-safe glibc hint takes no pointers and releases
        // only unused pages without moving live allocations.
        unsafe { malloc_trim(0) };
    }
}

#[cfg(test)]
pub(crate) mod test_support;

#[cfg(test)]
extern crate self as proteus_core;
#[cfg(test)]
#[path = "../tests/support/model.rs"]
pub(crate) mod test_model;
