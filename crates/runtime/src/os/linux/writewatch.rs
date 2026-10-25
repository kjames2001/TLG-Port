//! `MEM_WRITE_WATCH` on Linux: a user-mode-only userfaultfd in asynchronous
//! write-protect mode (`UFFD_FEATURE_WP_ASYNC`: the kernel resolves the
//! write-protect faults itself, no handler thread) plus `PAGEMAP_SCAN` on
//! `/proc/self/pagemap`, which reports the pages written since they were last
//! write-protected and write-protects them again: the `GetWriteWatch(RESET)`
//! contract `crate::mem::harvest_writes` relies on.
//!
//! Registering alone allocates no page tables (probed on 6.14: VmPTE
//! unchanged for a 64 GiB registration), so `init` registers the guest
//! ranges only and `protect` write-protects individual ranges when they are
//! committed. Probed semantics: committing (mprotect PROT_NONE -> RW) of a
//! write-protected range reports nothing; writes to pages protected since
//! the last reset are reported; `MADV_DONTNEED` + PROT_NONE followed by a
//! recommit reports clean, so the decommit path needs no range reset; a
//! second scan without new writes reports nothing.
//!
//! Locking is the caller's (`crate::mem::HARVEST_LOCK`).

use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::Once;

/// The userfaultfd (-1 until init succeeds). Never closed: closing it would
/// drop the write-protect state of every registered range.
static UFFD: AtomicI32 = AtomicI32::new(-1);
/// /proc/self/pagemap, opened once at init.
static PAGEMAP: AtomicI32 = AtomicI32::new(-1);
/// True only after a fully successful init.
static OK: AtomicBool = AtomicBool::new(false);
static INIT: Once = Once::new();
/// The first failed `UFFDIO_WRITEPROTECT` is logged once (afterwards the
/// range reads as dirty once, at most).
static WP_WARNED: AtomicBool = AtomicBool::new(false);

// userfaultfd.h
const UFFD_API: u64 = 0xAA;
const UFFD_USER_MODE_ONLY: libc::c_int = 1;
const _UFFDIO: libc::c_ulong = 0xAA;
const fn iowr(ty: libc::c_ulong, nr: libc::c_ulong, size: usize) -> libc::c_ulong {
    (3 << 30) | ((size as libc::c_ulong) << 16) | (ty << 8) | nr
}
const UFFDIO_API: libc::c_ulong = iowr(_UFFDIO, 0x3F, std::mem::size_of::<UffdioApi>());
const UFFDIO_REGISTER: libc::c_ulong = iowr(_UFFDIO, 0x00, std::mem::size_of::<UffdioRegister>());
const UFFDIO_WRITEPROTECT: libc::c_ulong = iowr(_UFFDIO, 0x06, std::mem::size_of::<UffdioWriteprotect>());

#[repr(C)]
struct UffdioApi {
    api: u64,
    features: u64,
    ioctls: u64,
}
#[repr(C)]
struct UffdioRange {
    start: u64,
    len: u64,
}
#[repr(C)]
struct UffdioRegister {
    range: UffdioRange,
    mode: u64,
    ioctls: u64,
}
#[repr(C)]
struct UffdioWriteprotect {
    range: UffdioRange,
    mode: u64,
}

const UFFD_FEATURE_WP_UNPOPULATED: u64 = 1 << 13;
const UFFD_FEATURE_WP_ASYNC: u64 = 1 << 15;
const UFFDIO_REGISTER_MODE_WP: u64 = 1 << 1;
const UFFDIO_WRITEPROTECT_MODE_WP: u64 = 1 << 0;

// fs.h (PAGEMAP_SCAN)
#[repr(C)]
struct PmScanArg {
    size: u64,
    flags: u64,
    start: u64,
    end: u64,
    /// Out: where the walk stopped (`end` unless `vec` filled up).
    walk_end: u64,
    vec: u64,
    /// Entries (not bytes) of `vec`.
    vec_len: u64,
    max_pages: u64,
    category_inverted: u64,
    category_mask: u64,
    category_anyof_mask: u64,
    return_mask: u64,
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PageRegion {
    start: u64,
    end: u64,
    categories: u64,
}
const PAGEMAP_SCAN: libc::c_ulong = iowr(b'f' as libc::c_ulong, 16, std::mem::size_of::<PmScanArg>());
/// Write-protect the pages reported (the reset).
const PM_SCAN_WP_MATCHING: u64 = 1 << 0;
/// Fail unless the range is registered in async write-protect mode.
const PM_SCAN_CHECK_WPASYNC: u64 = 1 << 1;
const PAGE_IS_WRITTEN: u64 = 1 << 1;

const _: () = assert!(std::mem::size_of::<UffdioApi>() == 24);
const _: () = assert!(std::mem::size_of::<UffdioRange>() == 16);
const _: () = assert!(std::mem::size_of::<UffdioRegister>() == 32);
const _: () = assert!(std::mem::size_of::<UffdioWriteprotect>() == 24);
const _: () = assert!(std::mem::size_of::<PmScanArg>() == 96);
const _: () = assert!(std::mem::size_of::<PageRegion>() == 24);

fn os_err() -> std::io::Error {
    std::io::Error::last_os_error()
}

/// Registers [lo, hi) with the userfaultfd in write-protect mode. Registering
/// alone allocates no page tables (measured: 64 GiB registered, VmPTE
/// unchanged), so it is cheap for the unpopulated guest ranges.
fn register_range(fd: i32, lo: u64, hi: u64) -> Result<(), String> {
    let mut reg = UffdioRegister { range: UffdioRange { start: lo, len: hi - lo }, mode: UFFDIO_REGISTER_MODE_WP, ioctls: 0 };
    if unsafe { libc::ioctl(fd, UFFDIO_REGISTER, &mut reg) } < 0 {
        return Err(format!("registering {lo:#x}-{hi:#x}: {}", os_err()));
    }
    Ok(())
}

fn open() -> Result<(i32, i32), String> {
    let fd = unsafe { libc::syscall(libc::SYS_userfaultfd, libc::O_CLOEXEC | UFFD_USER_MODE_ONLY) } as i32;
    if fd < 0 {
        return Err(format!("userfaultfd: {}", os_err()));
    }
    let need = UFFD_FEATURE_WP_ASYNC | UFFD_FEATURE_WP_UNPOPULATED;
    let mut api = UffdioApi { api: UFFD_API, features: need, ioctls: 0 };
    if unsafe { libc::ioctl(fd, UFFDIO_API, &mut api) } < 0 {
        let e = os_err();
        unsafe { libc::close(fd) };
        return Err(format!("UFFDIO_API (features {need:#x}): {e}"));
    }
    if api.features & need != need {
        unsafe { libc::close(fd) };
        return Err(format!("the kernel lacks userfaultfd features {:#x}", need & !api.features));
    }
    let pm = unsafe { libc::open(c"/proc/self/pagemap".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if pm < 0 {
        let e = os_err();
        unsafe { libc::close(fd) };
        return Err(format!("/proc/self/pagemap: {e}"));
    }
    Ok((fd, pm))
}

/// Turns write watching on for the page-aligned `ranges` (which must be
/// mapped; PROT_NONE reservations are fine). Opens the fds and REGISTERs
/// each range - registering alone costs no page tables - and leaves the
/// pages to write-protect lazily via `protect` as they are committed. Runs
/// once; on any failure it logs and leaves the feature off, and the callers
/// validate by hashing instead.
pub fn init(ranges: &[(u64, u64)]) {
    INIT.call_once(|| {
        let r = open().and_then(|(fd, pm)| {
            for &(lo, hi) in ranges {
                register_range(fd, lo, hi)?;
            }
            Ok((fd, pm))
        });
        match r {
            Ok((fd, pm)) => {
                UFFD.store(fd, Ordering::Release);
                PAGEMAP.store(pm, Ordering::Release);
                OK.store(true, Ordering::Release);
            }
            Err(e) => crate::warn!("write watching unavailable ({e}): textures are validated by hashing"),
        }
    });
}

/// Write-protects [lo, hi) (already registered) so writes to it are
/// harvested on the next scan. A page-protected range that is not
/// write-protected reads as dirty once (extra hashing, never stale), so on
/// failure the range is left unprotected and the failure logged once.
pub fn protect(lo: u64, hi: u64) {
    if !available() || hi <= lo {
        return;
    }
    let mut wp = UffdioWriteprotect { range: UffdioRange { start: lo, len: hi - lo }, mode: UFFDIO_WRITEPROTECT_MODE_WP };
    if unsafe { libc::ioctl(UFFD.load(Ordering::Acquire), UFFDIO_WRITEPROTECT, &mut wp) } < 0 {
        if WP_WARNED.swap(true, Ordering::Relaxed) {
            return;
        }
        crate::warn!("write watching: write-protecting {lo:#x}-{hi:#x} failed ({}): the range will read as dirty once", os_err());
    }
}

/// Registers one more range with the same userfaultfd.
pub(crate) fn init_region(lo: u64, hi: u64) -> bool {
    available() && register_range(UFFD.load(Ordering::Acquire), lo, hi).is_ok()
}

pub fn available() -> bool {
    OK.load(Ordering::Acquire)
}

/// One `PAGEMAP_SCAN` pass over [lo, hi): reports (into `vec`) and
/// write-protects the written pages; returns (entries, walk_end).
fn scan(lo: u64, hi: u64, vec: &mut [PageRegion]) -> Option<(usize, u64)> {
    let mut arg = PmScanArg {
        size: std::mem::size_of::<PmScanArg>() as u64,
        flags: PM_SCAN_WP_MATCHING | PM_SCAN_CHECK_WPASYNC,
        start: lo,
        end: hi,
        walk_end: 0,
        vec: vec.as_mut_ptr() as u64,
        vec_len: vec.len() as u64,
        max_pages: 0,
        category_inverted: 0,
        category_mask: PAGE_IS_WRITTEN,
        category_anyof_mask: 0,
        return_mask: PAGE_IS_WRITTEN,
    };
    let n = unsafe { libc::ioctl(PAGEMAP.load(Ordering::Acquire), PAGEMAP_SCAN, &mut arg) };
    if n < 0 { None } else { Some((n as usize, arg.walk_end)) }
}

/// Appends to `out` the address of every 4 KiB page of the page-aligned
/// [lo, hi) written since the last scan or reset (ascending), and resets
/// them. False when write watching is off or the scan failed.
pub fn scan_and_reset(lo: u64, hi: u64, out: &mut Vec<u64>) -> bool {
    if !available() {
        return false;
    }
    let mut vec = [PageRegion::default(); 64];
    let mut start = lo;
    while start < hi {
        // (A full `vec` ends the walk early at `walk_end`; the pages after it
        // are neither reported nor reset yet.)
        let Some((n, walk_end)) = scan(start, hi, &mut vec) else { return false };
        for r in &vec[..n.min(vec.len())] {
            out.extend((r.start..r.end).step_by(0x1000));
        }
        if walk_end <= start {
            return false;
        }
        start = walk_end;
    }
    true
}

/// Forgets the writes to the page-aligned [lo, hi) (`ResetWriteWatch`).
pub fn reset_range(lo: u64, hi: u64) {
    if !available() || hi <= lo {
        return;
    }
    let mut wp = UffdioWriteprotect { range: UffdioRange { start: lo, len: hi - lo }, mode: UFFDIO_WRITEPROTECT_MODE_WP };
    if unsafe { libc::ioctl(UFFD.load(Ordering::Acquire), UFFDIO_WRITEPROTECT, &mut wp) } < 0 {
        crate::warn!("write watching: resetting {lo:#x}-{hi:#x} failed ({})", os_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writewatch_ioctl_values() {
        // (The kernel's _IOWR encodings for these structs.)
        assert_eq!(UFFDIO_API, 0xC018_AA3F);
        assert_eq!(UFFDIO_REGISTER, 0xC020_AA00);
        assert_eq!(UFFDIO_WRITEPROTECT, 0xC018_AA06);
        assert_eq!(PAGEMAP_SCAN, 0xC060_6610);
    }

    #[test]
    fn writewatch_scan_and_reset() {
        init(&[]);
        if !available() {
            eprintln!("writewatch: kernel lacks async userfaultfd write-protect; skipped");
            return;
        }
        const PAGES: u64 = 512;
        let base = crate::os::vm::alloc((PAGES << 12) as usize, crate::os::vm::host_prot(3));
        assert_ne!(base, 0);
        // (The region is committed by `alloc`; protect it after registering,
        // as `mem::host_commit` does for guest ranges.)
        assert!(init_region(base, base + (PAGES << 12)));
        protect(base, base + (PAGES << 12));
        let page = |i: u64| base + (i << 12);
        let write = |i: u64| unsafe { std::ptr::write_volatile(page(i) as *mut u8, 1) };
        let harvest = || {
            let mut v = Vec::new();
            assert!(scan_and_reset(base, base + (PAGES << 12), &mut v));
            v
        };
        assert_eq!(harvest(), Vec::<u64>::new());
        for i in [3, 4, 40] {
            write(i);
        }
        assert_eq!(harvest(), vec![page(3), page(4), page(40)]);
        assert_eq!(harvest(), Vec::<u64>::new());
        write(10);
        assert_eq!(harvest(), vec![page(10)]);
        // (More separate ranges than one scan pass holds.)
        for i in (0..PAGES).step_by(2) {
            write(i);
        }
        assert_eq!(harvest(), (0..PAGES).step_by(2).map(page).collect::<Vec<_>>());
        write(50);
        reset_range(page(50), page(51));
        assert_eq!(harvest(), Vec::<u64>::new());
        crate::os::vm::free(base, (PAGES << 12) as usize);
    }
}
