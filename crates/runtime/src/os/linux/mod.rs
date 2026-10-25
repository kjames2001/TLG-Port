//! Linux implementation of the host OS layer (see `os/mod.rs`, PLAN.md).

pub mod context;
pub mod evdev;
pub mod hidraw;
pub mod keymap;
pub mod signals;
pub mod teb;
pub mod vm;
pub mod writewatch;

pub use context::Context;

/// The calling thread's kernel thread id (Windows: GetCurrentThreadId).
pub fn current_tid() -> u64 {
    unsafe { libc::gettid() as u64 }
}

/// Last OS error number (Windows: GetLastError), for log messages.
pub fn last_error() -> u32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0) as u32
}

/// Per-thread setup every host thread that may run guest code, or call an
/// HLE entry stub, must do first: the GS-based TEB block and an alternate
/// signal stack. Idempotent.
pub fn thread_init() {
    teb::ensure();
    signals::ensure_altstack();
}
