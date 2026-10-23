//! A register context with the Win32 x64 `CONTEXT` field names, so the shared
//! fault-handling code (exception.rs, sse4a.rs, the GPU write watches) reads
//! and edits registers the same way on both hosts. Filled from a signal's
//! `ucontext_t` and written back to it before the handler returns.

#![allow(non_snake_case)]

#[derive(Clone, Copy, Default, Debug)]
pub struct M128A {
    pub Low: u64,
    pub High: i64,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct FltSave {
    pub XmmRegisters: [M128A; 16],
    pub MxCsr: u32,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Anonymous {
    pub FltSave: FltSave,
}

/// Win32 `CONTEXT` subset used by the runtime.
#[derive(Clone, Copy, Default, Debug)]
pub struct Context {
    pub ContextFlags: u32,
    pub EFlags: u32,
    pub Dr0: u64,
    pub Dr6: u64,
    pub Dr7: u64,
    pub Rax: u64,
    pub Rcx: u64,
    pub Rdx: u64,
    pub Rbx: u64,
    pub Rsp: u64,
    pub Rbp: u64,
    pub Rsi: u64,
    pub Rdi: u64,
    pub R8: u64,
    pub R9: u64,
    pub R10: u64,
    pub R11: u64,
    pub R12: u64,
    pub R13: u64,
    pub R14: u64,
    pub R15: u64,
    pub Rip: u64,
    pub Anonymous: Anonymous,
}

impl Context {
    /// Reads the interrupted thread's registers from a signal's ucontext.
    ///
    /// # Safety
    /// `uc` must be the `ucontext_t` passed to an `SA_SIGINFO` handler.
    pub unsafe fn from_ucontext(uc: *const libc::ucontext_t) -> Context {
        let uc = unsafe { &*uc };
        let g = &uc.uc_mcontext.gregs;
        let r = |i: libc::c_int| g[i as usize] as u64;
        let mut c = Context {
            EFlags: r(libc::REG_EFL) as u32,
            Rax: r(libc::REG_RAX),
            Rcx: r(libc::REG_RCX),
            Rdx: r(libc::REG_RDX),
            Rbx: r(libc::REG_RBX),
            Rsp: r(libc::REG_RSP),
            Rbp: r(libc::REG_RBP),
            Rsi: r(libc::REG_RSI),
            Rdi: r(libc::REG_RDI),
            R8: r(libc::REG_R8),
            R9: r(libc::REG_R9),
            R10: r(libc::REG_R10),
            R11: r(libc::REG_R11),
            R12: r(libc::REG_R12),
            R13: r(libc::REG_R13),
            R14: r(libc::REG_R14),
            R15: r(libc::REG_R15),
            Rip: r(libc::REG_RIP),
            ..Default::default()
        };
        let fp = uc.uc_mcontext.fpregs;
        if !fp.is_null() {
            let fp = unsafe { &*fp };
            c.Anonymous.FltSave.MxCsr = fp.mxcsr;
            for (i, x) in fp._xmm.iter().enumerate() {
                let e = &x.element;
                c.Anonymous.FltSave.XmmRegisters[i] = M128A { Low: e[0] as u64 | (e[1] as u64) << 32, High: (e[2] as u64 | (e[3] as u64) << 32) as i64 };
            }
        }
        c
    }

    /// Writes the (possibly edited) registers back into the ucontext, so the
    /// thread resumes with them when the handler returns.
    ///
    /// # Safety
    /// As for [`Context::from_ucontext`].
    pub unsafe fn to_ucontext(&self, uc: *mut libc::ucontext_t) {
        let uc = unsafe { &mut *uc };
        let g = &mut uc.uc_mcontext.gregs;
        let mut w = |i: libc::c_int, v: u64| g[i as usize] = v as libc::greg_t;
        w(libc::REG_EFL, self.EFlags as u64);
        w(libc::REG_RAX, self.Rax);
        w(libc::REG_RCX, self.Rcx);
        w(libc::REG_RDX, self.Rdx);
        w(libc::REG_RBX, self.Rbx);
        w(libc::REG_RSP, self.Rsp);
        w(libc::REG_RBP, self.Rbp);
        w(libc::REG_RSI, self.Rsi);
        w(libc::REG_RDI, self.Rdi);
        w(libc::REG_R8, self.R8);
        w(libc::REG_R9, self.R9);
        w(libc::REG_R10, self.R10);
        w(libc::REG_R11, self.R11);
        w(libc::REG_R12, self.R12);
        w(libc::REG_R13, self.R13);
        w(libc::REG_R14, self.R14);
        w(libc::REG_R15, self.R15);
        w(libc::REG_RIP, self.Rip);
        let fp = uc.uc_mcontext.fpregs;
        if !fp.is_null() {
            let fp = unsafe { &mut *fp };
            fp.mxcsr = self.Anonymous.FltSave.MxCsr;
            for (i, x) in fp._xmm.iter_mut().enumerate() {
                let m = self.Anonymous.FltSave.XmmRegisters[i];
                let h = m.High as u64;
                x.element = [m.Low as u32, (m.Low >> 32) as u32, h as u32, (h >> 32) as u32];
            }
        }
    }
}
