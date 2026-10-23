//! A Windows-TEB-shaped block per thread, addressed through GS.
//!
//! Guest code is patched to load the guest thread pointer with
//! `mov reg, gs:[0x1480 + slot*8]` (`patch.rs`), the HLE entry stubs store the
//! guest return address at `gs:[0x1480 + HLE_RET_SLOT*8]` (`hle/mod.rs`), and
//! fibers save/restore `gs:[8]`/`gs:[16]` (TEB stack base/limit,
//! `hle/libs/fiber.rs`). On Linux, user space owns the GS base: glibc and Rust
//! use FS for their TLS. Each thread gets a zeroed block whose layout matches
//! those offsets and installs it with `arch_prctl(ARCH_SET_GS)`; the kernel
//! saves and restores the base on context switches and across signal delivery.

use std::cell::Cell;

/// Offset of `TlsSlots[0]` in the x64 TEB.
pub const TLS_SLOTS: usize = 0x1480;
/// Direct TLS slots (the TEB has 64).
pub const SLOT_COUNT: usize = 64;
/// Fixed slot assignment (Windows hands these out with TlsAlloc).
pub const GUEST_TP_SLOT: u32 = 0;
pub const HLE_RET_SLOT: u32 = 1;

const BLOCK_SIZE: usize = 0x2000; // >= TLS_SLOTS + SLOT_COUNT * 8, page multiple
const ARCH_SET_GS: libc::c_int = 0x1001;

thread_local! {
    static BLOCK: Cell<usize> = const { Cell::new(0) };
}

/// Gives the calling thread its TEB block (once).
pub fn ensure() {
    BLOCK.with(|b| {
        if b.get() != 0 {
            return;
        }
        let p = unsafe { libc::mmap(std::ptr::null_mut(), BLOCK_SIZE, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS, -1, 0) };
        assert!(p != libc::MAP_FAILED, "TEB block allocation failed");
        let r = unsafe { libc::syscall(libc::SYS_arch_prctl, ARCH_SET_GS, p as libc::c_ulong) };
        assert!(r == 0, "arch_prctl(ARCH_SET_GS) failed: {}", std::io::Error::last_os_error());
        b.set(p as usize);
        // (Freed with the thread: blocks are small and threads few; a guest
        // thread's block is kept until process exit, like its GuestThread.)
    });
}

fn slot_ptr(slot: u32) -> *mut u64 {
    debug_assert!((slot as usize) < SLOT_COUNT);
    let base = BLOCK.with(|b| b.get());
    assert!(base != 0, "thread has no TEB block (os::thread_init not called)");
    (base + TLS_SLOTS + slot as usize * 8) as *mut u64
}

/// TlsGetValue for a direct slot.
pub fn get(slot: u32) -> u64 {
    let base = BLOCK.with(|b| b.get());
    if base == 0 {
        return 0;
    }
    unsafe { slot_ptr(slot).read_volatile() }
}

/// TlsSetValue for a direct slot (sets up the block if the thread lacks one).
pub fn set(slot: u32, v: u64) {
    ensure();
    unsafe { slot_ptr(slot).write_volatile(v) }
}

#[cfg(test)]
mod tests {
    #[test]
    fn gs_reads_slot() {
        std::thread::spawn(|| {
            super::set(super::GUEST_TP_SLOT, 0x1234_5678_9abc);
            super::set(super::HLE_RET_SLOT, 42);
            let (a, b): (u64, u64);
            unsafe {
                std::arch::asm!("mov {0}, gs:[0x1480]", "mov {1}, gs:[0x1488]", out(reg) a, out(reg) b);
            }
            assert_eq!(a, 0x1234_5678_9abc);
            assert_eq!(b, 42);
        })
        .join()
        .unwrap();
    }
}
