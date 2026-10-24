//! Linux host side of `crate::padhid`: DualShock 4 / DualSense over
//! `/dev/hidraw*`, mirroring the Windows `padhid::win` module (same function
//! names so the shared `reader()` loop works on both hosts).
//!
//! `open_first` scans the hidraw nodes, asks each one for its raw info
//! (`HIDIOCGRAWINFO`: bustype, vendor, product) and opens the first Sony
//! controller that `padhid::model` recognises. `usb` = `bustype ==
//! BUS_USB` (3) - USB reports are 64 bytes, Bluetooth ones 78 or more
//! (the shared `parse` handles both). `read_loop` then does a blocking
//! read loop of input reports (the device is opened without `O_NONBLOCK`
//! so it parks in `read(2)`; no reports arrive between scans) into the
//! same `parse(model, usb, report)` function and `LATEST`.
//!
//! Permission: `/dev/hidraw*` is usually root-only. EACCES is logged once
//! with a hint about the udev rule:
//! `/etc/udev/rules.d/70-tlg-ds.rules` with
//! `KERNEL=="hidraw*", ATTRS{idVendor}=="054c", MODE="0666"`.
//! `held()`/`release_sony` tell evdev which pad this module owns so
//! padhid keeps its priority.

use super::last_error;
use parking_lot::Mutex;
use std::ffi::CString;
use std::path::{Path, PathBuf};

const BUS_USB: u16 = 3;

/// The `struct hid_raw_info` from `HIDIOCGRAWINFO` (readable via the kernel
/// ioctl; the size is what `sizeof` reports on a 64-bit host).
#[derive(Clone, Copy)]
#[repr(C)]
struct HidRawInfo {
    bustype: u16,
    vend: u16,
    prod: u16,
    #[allow(non_snake_case)]
    in_len: u16,
    #[allow(non_snake_case)]
    out_len: u16,
    #[allow(non_snake_case)]
    feature_len: u16,
}

const HID_IOC_DIR_READ: u32 = 2;
const HID_IOC_TYPE: u32 = b'H' as u32;
/// HIDIOCGRAWINFO (IOR, 'H', 3, struct hid_raw_info).
fn hidcgrawinfo() -> u64 {
((HID_IOC_DIR_READ << 30) | ((std::mem::size_of::<HidRawInfo>() as u32) << 16) | (HID_IOC_TYPE << 8) | 3) as u64
}

/// The host device: an open (blocking) fd, the model and report shape.
pub struct Device {
    pub path: PathBuf,
    pub fd: i32,
    pub model: crate::padhid::Model,
    pub pid: u16,
    pub usb: bool,
    pub report_len: usize,
}

impl Drop for Device {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.fd);
        }
    }
}

/// The pad this module currently owns (evdev skips it).
static HELD: Mutex<Option<PathBuf>> = Mutex::new(None);

pub fn held() -> Option<PathBuf> {
    HELD.lock().clone()
}

/// Clears `HELD` when the evdev thread takes over a pad (should not happen
/// while hidraw owns it, but the reader threads race on scans).
pub fn release_sony(path: &Path, vid: u16) {
    if vid != 0x054c {
        return;
    }
    if HELD.lock().as_deref() == Some(path) {
        *HELD.lock() = None;
    }
}

/// Opens the first present Sony controller (USB or Bluetooth).
pub unsafe fn open_first() -> Option<Device> {
    unsafe {
        let entries = std::fs::read_dir("/dev").ok()?;
        let mut warned = false;
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if !name.starts_with("hidraw") {
                continue;
            }
            let path = e.path();
            let cpath = match CString::new(path.as_os_str().as_encoded_bytes().as_ref()) {
                Ok(c) => c,
                Err(_) => continue,
            };
            let fd = libc::open(cpath.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
            if fd < 0 {
                if last_error() == libc::EACCES as u32 {
                    if !warned {
                        warned = true;
                        crate::warn!(
                            "padhid: no permission on {} (add /etc/udev/rules.d/70-tlg-ds.rules: KERNEL==\"hidraw*\", ATTRS{{idVendor}}==\"054c\", MODE=\"0666\")",
                            path.display()
                        );
                    }
                }
                continue;
            }
            let mut info: HidRawInfo = std::mem::zeroed();
            if libc::ioctl(fd, hidcgrawinfo(), &mut info as *mut HidRawInfo as *mut libc::c_void) != 0 {
                libc::close(fd);
                continue;
            }
            let Some(model) = crate::padhid::model(info.vend, info.prod) else {
                libc::close(fd);
                continue;
            };
            libc::close(fd);
            // Reopen blocking (the probe fd was non-blocking-free already,
            // but keep it explicit: no O_NONBLOCK, so read parks in poll).
            let fd = libc::open(cpath.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
            if fd < 0 {
                crate::debug!("padhid: reopen {} failed ({})", path.display(), last_error());
                continue;
            }
            *HELD.lock() = Some(path.clone());
            let dev = Device {
                path,
                fd,
                model,
                pid: info.prod,
                usb: info.bustype == BUS_USB,
                report_len: (info.in_len as usize).max(80),
            };
            return Some(dev);
        }
        None
    }
}

/// Reads reports until the device goes away (same shape as the Windows
/// `win::read_loop`).
pub unsafe fn read_loop(dev: &Device) {
    unsafe {
        let mut buf = vec![0u8; dev.report_len.max(80)];
        loop {
            let mut pfd = libc::pollfd { fd: dev.fd, events: libc::POLLIN, revents: 0 };
            // The fd is blocking; poll first so a quiet Bluetooth pad
            // (no reports for a while) does not wedge the thread, and so a
            // removed device (POLLHUP) is seen without a read.
            let n = libc::poll(&mut pfd, 1, 1000);
            if n < 0 {
                if last_error() == libc::EINTR as u32 {
                    continue;
                }
                break;
            }
            if n == 0 {
                // (A controller with nothing to report sends nothing over
                // Bluetooth for a while: poll only, the fd stays open.)
                continue;
            }
            if pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                break;
            }
            let n = libc::read(dev.fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len());
            if n < 0 {
                if last_error() != (libc::EINTR as u32) && last_error() != (libc::EAGAIN as u32) {
                    break;
                }
                continue;
            }
            if n == 0 {
                break;
            }
            if let Some(s) = crate::padhid::parse(dev.model, dev.usb, &buf[..n as usize]) {
                *crate::padhid::LATEST.lock() = Some((s, std::time::Instant::now()));
            }
        }
    }
}
