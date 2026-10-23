//! Host operating-system layer for the Linux build (see PLAN.md).
//!
//! The Windows build keeps calling Win32 directly at its call sites; every
//! such call site is `#[cfg(windows)]`, with a `#[cfg(target_os = "linux")]`
//! sibling that calls into this module. Shared logic (exception dispatch,
//! renderer, HLE) stays in one copy and sees the same types on both hosts:
//!
//! * `Context`: the Win32 x64 `CONTEXT` on Windows; on Linux a struct with the
//!   same field names (`Rip`, `Rsp`, `EFlags`, `Anonymous.FltSave.XmmRegisters`,
//!   ...) filled from and written back to the signal's `ucontext_t`.
//! * `Exception`: the Win32 `EXCEPTION_RECORD` essentials on both hosts
//!   (`code`, `info = [ExceptionInformation[0], [1]]`, `params =
//!   NumberParameters`), the shape `exception::dispatch` consumes. On Windows
//!   the handler builds it from the `EXCEPTION_RECORD`; on Linux it comes
//!   straight from `linux::signals`.
//! * Guest TLS: patched guest code reads `gs:[0x1480 + slot*8]` (a Windows
//!   TEB TLS slot). On Linux every thread that may run guest code gets a
//!   private "TEB" block as its GS base (`arch_prctl(ARCH_SET_GS)`), so the
//!   same patched instructions and the same HLE entry stubs work unchanged.

#[cfg(windows)]
pub type Context = windows_sys::Win32::System::Diagnostics::Debug::CONTEXT;

/// The Win32 `EXCEPTION_RECORD` essentials, host-neutral: the exception `code`,
/// the first two `ExceptionInformation` words and the parameter count. For an
/// access violation `info[0]` is 0 read / 1 write / 8 execute and `info[1]`
/// the faulting address (the same shape on both hosts).
#[cfg(windows)]
#[derive(Clone, Copy, Debug)]
pub struct Exception {
    pub code: u32,
    pub info: [u64; 2],
    pub params: u32,
}

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;
/// The shared exception data (`exception::dispatch` sees it on both hosts).
#[cfg(target_os = "linux")]
pub use linux::signals::Exception;
