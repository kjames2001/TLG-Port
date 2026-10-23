//! Signals in the role of the Windows vectored exception handler.
//!
//! SIGSEGV/SIGBUS/SIGILL/SIGTRAP/SIGFPE are translated into a Win32-style
//! exception (code + `ExceptionInformation`) and a [`Context`], and handed to
//! the one shared handler (`exception::dispatch`). When it handles the fault
//! the edited context is written back and the thread resumes; otherwise the
//! default disposition is restored and the fault re-raised (core dump/exit).

use super::Context;
use std::sync::atomic::{AtomicUsize, Ordering};

pub const EXCEPTION_ACCESS_VIOLATION: u32 = 0xC000_0005;
pub const EXCEPTION_ILLEGAL_INSTRUCTION: u32 = 0xC000_001D;
pub const EXCEPTION_PRIV_INSTRUCTION: u32 = 0xC000_0096;
pub const EXCEPTION_INT_DIVIDE_BY_ZERO: u32 = 0xC000_0094;
pub const EXCEPTION_BREAKPOINT: u32 = 0x8000_0003;
pub const EXCEPTION_SINGLE_STEP: u32 = 0x8000_0004;

/// Win32 `EXCEPTION_RECORD` essentials. For access violations
/// `info[0]` is 0 read / 1 write / 8 execute and `info[1]` the address.
#[derive(Clone, Copy, Debug)]
pub struct Exception {
    pub code: u32,
    pub info: [u64; 2],
    pub params: u32,
}

/// The shared handler: true = continue execution with the edited context.
pub type Handler = unsafe fn(&Exception, &mut Context) -> bool;

static HANDLER: AtomicUsize = AtomicUsize::new(0);
const ALTSTACK: usize = 256 << 10;

thread_local! {
    static ALT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Gives the calling thread an alternate signal stack (guest stacks may be
/// small or be what faulted). Idempotent.
pub fn ensure_altstack() {
    ALT.with(|a| {
        if a.get() {
            return;
        }
        let p = unsafe { libc::mmap(std::ptr::null_mut(), ALTSTACK, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS, -1, 0) };
        assert!(p != libc::MAP_FAILED, "signal stack allocation failed");
        let ss = libc::stack_t { ss_sp: p, ss_flags: 0, ss_size: ALTSTACK };
        unsafe { libc::sigaltstack(&ss, std::ptr::null_mut()) };
        a.set(true);
    });
}

/// Installs `h` for the fault signals (Windows: AddVectoredExceptionHandler).
pub fn install(h: Handler) {
    HANDLER.store(h as usize, Ordering::SeqCst);
    ensure_altstack();
    for sig in [libc::SIGSEGV, libc::SIGBUS, libc::SIGILL, libc::SIGTRAP, libc::SIGFPE] {
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_signal as usize;
            sa.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    }
}

const TRAP_TRACE: i32 = 2;
const TRAP_HWBKPT: i32 = 4;
const SI_KERNEL: i32 = 0x80;
const ILL_PRVOPC: i32 = 5;
const PF_WRITE: u64 = 1 << 1;
const PF_INSTR: u64 = 1 << 4;

fn translate(sig: i32, si: &libc::siginfo_t, uc: &libc::ucontext_t, ctx: &mut Context) -> Exception {
    let addr = unsafe { si.si_addr() } as u64;
    let code = si.si_code;
    match sig {
        libc::SIGSEGV | libc::SIGBUS => {
            let err = uc.uc_mcontext.gregs[libc::REG_ERR as usize] as u64;
            let kind = if err & PF_INSTR != 0 { 8 } else if err & PF_WRITE != 0 { 1 } else { 0 };
            // (A #GP - e.g. a non-canonical address - arrives as SIGSEGV with
            // si_code SI_KERNEL and address 0, as Windows reports ~0.)
            let a = if code == SI_KERNEL { u64::MAX } else { addr };
            Exception { code: EXCEPTION_ACCESS_VIOLATION, info: [kind, a], params: 2 }
        }
        libc::SIGILL => {
            let c = if code == ILL_PRVOPC { EXCEPTION_PRIV_INSTRUCTION } else { EXCEPTION_ILLEGAL_INSTRUCTION };
            Exception { code: c, info: [0, 0], params: 0 }
        }
        libc::SIGFPE => Exception { code: EXCEPTION_INT_DIVIDE_BY_ZERO, info: [0, 0], params: 0 },
        _ => {
            // SIGTRAP: int3 reports rip after the 0xCC; Windows reports the
            // breakpoint's address. Single steps and hardware hits keep rip.
            if code == TRAP_TRACE || code == TRAP_HWBKPT {
                Exception { code: EXCEPTION_SINGLE_STEP, info: [0, 0], params: 0 }
            } else {
                ctx.Rip = ctx.Rip.wrapping_sub(1);
                Exception { code: EXCEPTION_BREAKPOINT, info: [0, 0], params: 0 }
            }
        }
    }
}

extern "C" fn on_signal(sig: i32, si: *mut libc::siginfo_t, ucv: *mut libc::c_void) {
    let uc = ucv as *mut libc::ucontext_t;
    unsafe {
        let mut ctx = Context::from_ucontext(uc);
        let exc = translate(sig, &*si, &*uc, &mut ctx);
        let h = HANDLER.load(Ordering::SeqCst);
        if h != 0 {
            let h: Handler = std::mem::transmute(h);
            if h(&exc, &mut ctx) {
                ctx.to_ucontext(uc);
                return;
            }
        }
        // Unhandled: default action on return (the instruction faults again).
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = libc::SIG_DFL;
        libc::sigaction(sig, &sa, std::ptr::null_mut());
        if sig == libc::SIGTRAP {
            libc::raise(sig);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    static SEEN: AtomicU64 = AtomicU64::new(0);

    unsafe fn skip_ud2(e: &Exception, c: &mut Context) -> bool {
        if e.code == EXCEPTION_ILLEGAL_INSTRUCTION {
            SEEN.store(c.Rip, Ordering::SeqCst);
            c.Rip += 2;
            c.Rax = 77;
            return true;
        }
        false
    }

    #[test]
    fn ud2_is_resumed_with_edited_context() {
        install(skip_ud2);
        let rax: u64;
        unsafe { std::arch::asm!("xor eax, eax", "ud2", out("rax") rax) };
        assert_eq!(rax, 77);
        assert_ne!(SEEN.load(Ordering::SeqCst), 0);
    }
}
