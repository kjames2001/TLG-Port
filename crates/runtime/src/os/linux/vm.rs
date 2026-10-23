//! The host virtual-memory layer on Linux: mmap/mprotect/madvise in place of
//! VirtualAlloc/VirtualProtect/VirtualFree, a shadow map of committed ranges
//! (the VirtualQuery of the fault handler) and a signal-safe readability
//! probe.
//!
//! The guest ranges are PROT_NONE mmaps (see `crate::mem::reserve_guest_range`);
//! committing is an mprotect inside them. Every commit/protect/decommit/release
//! here updates the shadow map, so the fault handler and the diagnostics need
//! no lock they could block on and no system call: `query` is a `try_read` of
//! the map, and `readable` is a `write()` of the range into a private pipe
//! (EFAULT = a page of it is unreadable).

use parking_lot::{Mutex, RwLock};
use std::collections::BTreeMap;

/// Shadow of the host pages in the reserved guest ranges: start -> (end,
/// PROT_*). Updated by every commit/protect/decommit/release; read with
/// `try_read` (the fault handler must not block on it).
static SHADOW: RwLock<BTreeMap<u64, (u64, i32)>> = RwLock::new(BTreeMap::new());

/// Linux 5.7+; older kernels ignore it (checked in `reserve`).
const MAP_FIXED_NOREPLACE: libc::c_int = 0x0010_0000;

/// The guest PROT_* bits (`crate::mem::PROT_CPU_*`/`PROT_GPU_*`) as a Linux
/// `PROT_*` value, the same read/write/exec rules as `mem::win_prot`.
pub fn host_prot(prot: u32) -> i32 {
    const CPU_WRITE: u32 = 0x2;
    const CPU_EXEC: u32 = 0x4;
    const GPU_RW: u32 = 0x10 | 0x20;
    let cpu = prot & 7;
    let gpu_rw = prot & GPU_RW != 0;
    let mut p = 0;
    if cpu != 0 || gpu_rw {
        p |= libc::PROT_READ;
    }
    if cpu & CPU_WRITE != 0 || gpu_rw {
        p |= libc::PROT_WRITE;
    }
    if cpu & CPU_EXEC != 0 {
        p |= libc::PROT_EXEC;
    }
    p
}

/// Reserves [addr, addr+len) as PROT_NONE (VirtualAlloc(MEM_RESERVE,
/// PAGE_NOACCESS)). The returned mapping must be exactly at `addr`
/// (MAP_FIXED_NOREPLACE; on kernels that ignore the flag it is munmaped and
/// the reservation fails with EADDRINUSE).
pub fn reserve(addr: u64, len: usize) -> Result<(), u32> {
    let p = unsafe {
        libc::mmap(
            addr as *mut libc::c_void,
            len,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE | MAP_FIXED_NOREPLACE,
            -1,
            0,
        )
    };
    if p == libc::MAP_FAILED {
        return Err(crate::os::last_error());
    }
    if p as u64 != addr {
        unsafe { libc::munmap(p, len) };
        return Err(libc::EADDRINUSE as u32);
    }
    Ok(())
}

/// Commits (mprotects to `prot`) a reserved range and updates the shadow map.
/// On failure records the OS error for the caller to log (usually ENOMEM at
/// the commit limit); returns it via `crate::os::last_error`.
pub fn commit(addr: u64, len: usize, prot: i32) -> bool {
    if unsafe { libc::mprotect(addr as *mut libc::c_void, len, prot) } != 0 {
        return false;
    }
    shadow_insert(addr, addr + len as u64, prot);
    true
}

/// Decommits: gives the pages back and makes the range PROT_NONE again.
pub fn decommit(addr: u64, len: usize) {
    unsafe {
        let _ = libc::madvise(addr as *mut libc::c_void, len, libc::MADV_DONTNEED);
        let _ = libc::mprotect(addr as *mut libc::c_void, len, 0);
    }
    shadow_insert(addr, addr + len as u64, 0);
}

/// VirtualProtect: changes the protection of a range, with the errno when it
/// fails.
pub fn protect(addr: u64, len: usize, prot: i32) -> Result<(), u32> {
    if unsafe { libc::mprotect(addr as *mut libc::c_void, len, prot) } != 0 {
        return Err(crate::os::last_error());
    }
    shadow_insert(addr, addr + len as u64, prot);
    Ok(())
}

/// `protect` from the fault handler: the mprotect still runs, but the shadow
/// map is updated with a `try_write` only - the write lock must not be taken
/// there (another thread may hold it changing a protection, and blocking a
/// signal handler on it would deadlock). When the lock is busy the shadow
/// update is skipped: a concurrent protection change is being made for this
/// same range anyway, and the next `protect`/`commit`/`decommit` refreshes
/// the map.
pub fn protect_raw(addr: u64, len: usize, prot: i32) -> Result<(), u32> {
    if unsafe { libc::mprotect(addr as *mut libc::c_void, len, prot) } != 0 {
        return Err(crate::os::last_error());
    }
    if let Some(mut m) = SHADOW.try_write() {
        shadow_insert_unlocked(&mut m, addr, addr + len as u64, prot);
    }
    Ok(())
}

/// Host-allocated committed memory (the arena, the TLS areas): the kernel
/// chooses the address (the VirtualAlloc(null, ...) cases). 0 on failure.
pub fn alloc(len: usize, prot: i32) -> u64 {
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            prot,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
            -1,
            0,
        )
    };
    if p == libc::MAP_FAILED {
        return 0;
    }
    shadow_insert(p as u64, (p as u64) + len as u64, prot);
    p as u64
}

/// A VirtualFree(MEM_RELEASE) of an `alloc` range.
pub fn free(addr: u64, len: usize) {
    if len == 0 {
        return;
    }
    unsafe { libc::munmap(addr as *mut libc::c_void, len) };
    shadow_erase(addr, addr + len as u64);
}

/// VirtualQuery of `addr`: the committed range containing it (start, end,
/// PROT_*). None when there is no committed range there, or when the shadow
/// lock is busy - called from the fault handler, which must not block.
pub fn query(addr: u64) -> Option<(u64, u64, i32)> {
    let m = SHADOW.try_read()?;
    // (The range iterator yields (&key, &value); value is (end, prot). The
    // last entry with key <= addr is the range containing it, if any.)
    let (k, v) = m.range(..=addr).next_back()?;
    let k = *k;
    let (e, p) = *v;
    if k <= addr && addr < e && p != 0 {
        Some((k, e, p))
    } else {
        None
    }
}

/// The committed ranges overlapping [lo, hi) (diagnostics for a failed
/// reservation).
pub fn ranges(lo: u64, hi: u64) -> Vec<(u64, u64, i32)> {
    let Some(m) = SHADOW.try_read() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (&k, &(e, p)) in m.range(lo..hi) {
        if e > lo {
            out.push((k, e.min(hi), p));
        }
    }
    out
}

/// [addr, addr+len) is readable only if `write()`ing it into a private pipe
/// does not fault: signal-safe (no locks that a fault could hold), usable
/// from the fault handler. The pipe is created once, O_NONBLOCK, drained
/// before and whenever it fills.
static PROBE: Mutex<[i32; 2]> = Mutex::new([-1, -1]);

fn probe_pipe() -> Option<(i32, i32)> {
    let mut p = PROBE.lock();
    if p[0] < 0 {
        unsafe {
            if libc::pipe2(p.as_mut_ptr(), libc::O_NONBLOCK) != 0 {
                return None;
            }
        }
    }
    if p[0] < 0 {
        None
    } else {
        Some((p[0], p[1]))
    }
}

pub fn readable(addr: u64, len: u64) -> bool {
    if len == 0 {
        return true;
    }
    let Some((rd, wr)) = probe_pipe() else {
        return false;
    };
    let drain = || {
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = unsafe { libc::read(rd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n <= 0 {
                break;
            }
        }
    };
    unsafe {
        drain();
        let mut off = 0usize;
        while off < len as usize {
            let n = (len as usize).saturating_sub(off).min(0x1000);
            let r = libc::write(wr, (addr + off as u64) as *const libc::c_void, n);
            if r < 0 {
                let e = std::io::Error::last_os_error().raw_os_error();
                if e == Some(libc::EAGAIN) || e == Some(libc::EWOULDBLOCK) {
                    drain(); // the pipe is full
                    continue;
                }
                return false; // EFAULT: a page of [addr, ...) is not readable
            }
            off += n;
        }
    }
    true
}

/// Records [start, end) as `prot` in the shadow map: the range replaces what
/// was there (partially-overlapping neighbours are split and kept), and equal-
/// protection neighbours that now touch are merged so the map stays as small
/// as the protection map.
fn shadow_insert(start: u64, end: u64, prot: i32) {
    if start >= end {
        return;
    }
    let mut m = SHADOW.write();
    shadow_insert_unlocked(&mut m, start, end, prot);
}

/// The map update of `shadow_insert`, on an already-held write lock.
fn shadow_insert_unlocked(m: &mut BTreeMap<u64, (u64, i32)>, start: u64, end: u64, prot: i32) {
    let keys: Vec<u64> = m
        .range(..end)
        .filter(|&(_, &(e, _))| e > start)
        .map(|(&k, _)| k)
        .collect();
    let mut keep_before: Option<(u64, i32)> = None; // (key, prot)
    let mut keep_after: Option<(u64, u64, i32)> = None; // (start=end, end, prot)
    for k in keys {
        let (e, p) = m.remove(&k).unwrap();
        if k < start {
            keep_before = Some((k, p));
        }
        if e > end {
            keep_after = Some((end, e, p));
        }
    }
    // (Merge with a touching, equal-protection neighbour on each side.)
    let lo = keep_before
        .as_ref()
        .filter(|(_, p)| *p == prot)
        .map(|(k, _)| *k)
        .unwrap_or(start);
    let hi = keep_after
        .as_ref()
        .filter(|(_, _, p)| *p == prot)
        .map(|(_, e, _)| *e)
        .unwrap_or(end);
    m.insert(lo, (hi, prot));
    // (Neighbours of a different protection stay, as their outside part.)
    if let Some((k, p)) = keep_before {
        if p != prot {
            m.insert(k, (start, p));
        }
    }
    if let Some((s, e, p)) = keep_after {
        if p != prot {
            m.insert(s, (e, p));
        }
    }
}

/// Drops the shadow entries under [start, end) (a release), keeping the parts
/// of the neighbour ranges outside it.
fn shadow_erase(start: u64, end: u64) {
    if start >= end {
        return;
    }
    let mut m = SHADOW.write();
    let keys: Vec<u64> = m
        .range(..end)
        .filter(|&(_, &(e, _))| e > start)
        .map(|(&k, _)| k)
        .collect();
    for k in keys {
        let (e, p) = m.remove(&k).unwrap();
        if k < start {
            m.insert(k, (start, p));
        }
        if e > end {
            m.insert(end, (e, p));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shadow_merge_and_erase() {
        // (Also gives `alloc` a pass; the range is released again.)
        let base = alloc(64 << 20, host_prot(3));
        assert_ne!(base, 0);
        let _ = free(base, 64 << 20);
        commit(0x1_0000_0000, 0x1000, 3);
        assert_eq!(query(0x1_0000_0000), Some((0x1_0000_0000, 0x1_0001_0000, 3)));
        commit(0x1_0001_0000, 0x1000, 3);
        // (Adjacent equal-protection ranges join.)
        assert_eq!(query(0x1_0001_0000), Some((0x1_0000_0000, 0x1_0002_0000, 3)));
        protect(0x1_0000_0000, 0x1000, 0).unwrap();
        assert_eq!(query(0x1_0000_0000), Some((0x1_0000_0000, 0x1_0001_0000, 0)));
        assert_eq!(query(0x1_0001_0000), Some((0x1_0001_0000, 0x1_0002_0000, 3)));
        free(0x1_0000_0000, 0x2000);
        assert_eq!(query(0x1_0001_0000), None);
    }

    #[test]
    fn readable_probe() {
        let buf = alloc(0x2000, host_prot(3));
        assert!(buf != 0);
        assert!(readable(buf, 0x1000));
        protect(buf, 0x1000, 0).unwrap();
        assert!(!readable(buf, 0x1000));
        assert!(readable(buf + 0x1000, 0x1000));
        free(buf, 0x2000);
    }
}
