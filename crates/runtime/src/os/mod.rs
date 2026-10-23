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
//! * Guest TLS: patched guest code reads `gs:[0x1480 + slot*8]` (a Windows
//!   TEB TLS slot). On Linux every thread that may run guest code gets a
//!   private "TEB" block as its GS base (`arch_prctl(ARCH_SET_GS)`), so the
//!   same patched instructions and the same HLE entry stubs work unchanged.

#[cfg(windows)]
pub type Context = windows_sys::Win32::System::Diagnostics::Debug::CONTEXT;

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;
