//! Optional process-wide defaults for Linux/glibc executables. Call in main
//! before spawning threads, never when embedding a worker in another app.

/// Bound arena retention for multi-process workloads.
pub fn initialize() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    glibc::INITIALIZED.store(true, std::sync::atomic::Ordering::Relaxed);
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    if !overridden(&["arena_max"]) {
        set(M_ARENA_MAX, 2);
    }
}

/// A large history just gave way to a much smaller provider request or
/// reference frame. Reclaim staging space before waiting on network IO, not
/// while handling individual model events. An embedded SDK must not change
/// the host application's allocator policy.
pub fn after_history_projection(removed_rows: usize) {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    if removed_rows >= 128 && glibc::INITIALIZED.load(std::sync::atomic::Ordering::Relaxed) {
        glibc::release_if_due();
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    let _ = removed_rows;
}

/// History readers also cycle through multi-MiB staging buffers. glibc can
/// raise its adaptive mmap threshold after a single large restore, leaving
/// subsequent checkpoints in long-lived worker arenas. Keep those buffers
/// independently releasable, without trimming the heap after each request.
pub fn initialize_history() {
    initialize();
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    if !overridden(&["mmap_threshold", "mmap_max", "trim_threshold", "top_pad"]) {
        set(M_MMAP_THRESHOLD, 1024 * 1024);
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
use glibc::*;

#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod glibc {
    use std::{env, ffi::c_int};

    pub(super) static INITIALIZED: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);

    pub(super) fn release_if_due() {
        use std::{
            sync::Mutex,
            time::{Duration, Instant},
        };
        static LAST: Mutex<Option<Instant>> = Mutex::new(None);
        let Ok(mut last) = LAST.try_lock() else {
            return;
        };
        if last.is_some_and(|then| then.elapsed() < Duration::from_secs(1)) {
            return;
        }
        *last = Some(Instant::now());
        drop(last);
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> c_int;
        }
        // SAFETY: glibc synchronizes allocator access internally. This hint
        // only returns free pages and takes no application pointers.
        unsafe {
            malloc_trim(0);
        }
    }

    // glibc malloc.h, not portable to other C runtimes.
    pub(super) const M_ARENA_MAX: c_int = -8;
    pub(super) const M_MMAP_THRESHOLD: c_int = -3;

    pub(super) fn overridden(names: &[&str]) -> bool {
        let tunables = env::var("GLIBC_TUNABLES").unwrap_or_default();
        names.iter().any(|name| {
            let suffix = if *name == "arena_max" { "" } else { "_" };
            env::var_os(format!("MALLOC_{}{suffix}", name.to_ascii_uppercase())).is_some()
                || tunables.split(':').any(|entry| {
                    entry
                        .strip_prefix("glibc.malloc.")
                        .and_then(|v| v.split_once('='))
                        .is_some_and(|(key, _)| key == *name)
                })
        })
    }

    pub(super) fn set(option: c_int, value: c_int) {
        unsafe extern "C" {
            fn mallopt(parameter: c_int, value: c_int) -> c_int;
        }
        // SAFETY: integer-only allocator hints at process initialization. No
        // Rust memory or environment is modified through foreign pointers.
        unsafe {
            mallopt(option, value);
        }
    }
}
