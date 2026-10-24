//! Linux gamepads read from `/dev/input/event*` (evdev), presented to the
//! shared input code as a host-neutral `XINPUT_STATE`/`XINPUT_GAMEPAD`
//! (Windows field names, so `input.rs` stays shared): `wButtons` holds the
//! `XINPUT_GAMEPAD_*` bits, the sticks are i16 with +Y up, the triggers
//! 0..255.
//!
//! A background thread (started by the first `state()` call) scans the event
//! nodes every 2 s for a gamepad (`BTN_SOUTH` plus `ABS_X`) and reads the
//! first one found. Mapping follows the kernel's gamepad conventions
//! (Documentation/input/gamepad.rst), which xpad, hid-sony, hid-playstation
//! and hid-nintendo follow: `BTN_SOUTH` bottom = A, `BTN_EAST` right = B,
//! `BTN_WEST` left = X, `BTN_NORTH` top = Y; `BTN_TL`/`BTN_TR` shoulders;
//! `ABS_Z`/`ABS_RZ` analog triggers (else the `BTN_TL2`/`BTN_TR2` keys);
//! `ABS_RX`/`ABS_RY` right stick; d-pad from `ABS_HAT0X/Y` or the
//! `BTN_DPAD_*` keys. Sony pads are left to `padhid` (hidraw) while it holds
//! one, as on Windows, where the HID reader takes precedence.
//!
//! Rumble (`set_state`, XInputSetState) uploads one `FF_RUMBLE` effect on a
//! read-write handle and replays it; best effort (a read-only node or a
//! device without force feedback disables it, logged once).

use super::last_error;
use parking_lot::Mutex;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

// Event types and codes (linux/input-event-codes.h).
const EV_KEY: u16 = 0x01;
const EV_ABS: u16 = 0x03;
const EV_FF: u16 = 0x15;
const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const ABS_Z: u16 = 0x02;
const ABS_RX: u16 = 0x03;
const ABS_RY: u16 = 0x04;
const ABS_RZ: u16 = 0x05;
const ABS_HAT0X: u16 = 0x10;
const ABS_HAT0Y: u16 = 0x11;
const ABS_CNT: usize = 0x40;
const BTN_SOUTH: u16 = 0x130;
const BTN_EAST: u16 = 0x131;
const BTN_NORTH: u16 = 0x133;
const BTN_WEST: u16 = 0x134;
const BTN_TL: u16 = 0x136;
const BTN_TR: u16 = 0x137;
const BTN_TL2: u16 = 0x138;
const BTN_TR2: u16 = 0x139;
const BTN_SELECT: u16 = 0x13a;
const BTN_START: u16 = 0x13b;
const BTN_THUMBL: u16 = 0x13d;
const BTN_THUMBR: u16 = 0x13e;
const BTN_DPAD_UP: u16 = 0x220;
const BTN_DPAD_DOWN: u16 = 0x221;
const BTN_DPAD_LEFT: u16 = 0x222;
const BTN_DPAD_RIGHT: u16 = 0x223;
const KEY_CNT: usize = 0x300;
const FF_RUMBLE: u16 = 0x50;
const SONY: u16 = 0x054c;

// XInput gamepad button bits (XINPUT_GAMEPAD_*).
pub const XINPUT_GAMEPAD_DPAD_UP: u16 = 0x0001;
pub const XINPUT_GAMEPAD_DPAD_DOWN: u16 = 0x0002;
pub const XINPUT_GAMEPAD_DPAD_LEFT: u16 = 0x0004;
pub const XINPUT_GAMEPAD_DPAD_RIGHT: u16 = 0x0008;
pub const XINPUT_GAMEPAD_START: u16 = 0x0010;
pub const XINPUT_GAMEPAD_BACK: u16 = 0x0020;
pub const XINPUT_GAMEPAD_LEFT_THUMB: u16 = 0x0040;
pub const XINPUT_GAMEPAD_RIGHT_THUMB: u16 = 0x0080;
pub const XINPUT_GAMEPAD_LEFT_SHOULDER: u16 = 0x0100;
pub const XINPUT_GAMEPAD_RIGHT_SHOULDER: u16 = 0x0200;
pub const XINPUT_GAMEPAD_A: u16 = 0x1000;
pub const XINPUT_GAMEPAD_B: u16 = 0x2000;
pub const XINPUT_GAMEPAD_X: u16 = 0x4000;
pub const XINPUT_GAMEPAD_Y: u16 = 0x8000;

#[allow(non_snake_case, non_camel_case_types)]
#[derive(Clone, Copy, Debug, Default)]
pub struct XINPUT_GAMEPAD {
    pub wButtons: u16,
    pub bLeftTrigger: u8,
    pub bRightTrigger: u8,
    pub sThumbLX: i16,
    pub sThumbLY: i16,
    pub sThumbRX: i16,
    pub sThumbRY: i16,
}

#[allow(non_snake_case, non_camel_case_types)]
#[derive(Clone, Copy, Debug, Default)]
pub struct XINPUT_STATE {
    pub dwPacketNumber: u32,
    pub Gamepad: XINPUT_GAMEPAD,
}

/// `struct input_event` on x86-64: a `struct timeval` of two longs, then
/// type, code, value (24 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
struct InputEvent {
    tv_sec: i64,
    tv_usec: i64,
    type_: u16,
    code: u16,
    value: i32,
}
const _: () = assert!(std::mem::size_of::<InputEvent>() == 24);

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct AbsInfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

/// `struct ff_effect` (x86-64): type, id, direction, ff_trigger, ff_replay,
/// then the union, 8-byte aligned (ff_periodic_effect holds a pointer) and
/// 32 bytes; 48 bytes in all. Only the rumble member is used.
#[repr(C)]
#[derive(Clone, Copy)]
struct FfEffect {
    type_: u16,
    id: i16,
    direction: u16,
    trigger_button: u16,
    trigger_interval: u16,
    replay_length: u16,
    replay_delay: u16,
    _pad: u16,
    /// ff_rumble_effect: strong_magnitude, weak_magnitude.
    rumble: [u16; 2],
    _union_tail: u32,
    _union_rest: [u64; 3],
}
const _: () = assert!(std::mem::size_of::<FfEffect>() == 48);

// ioctl request codes (asm-generic/ioctl.h: dir << 30 | size << 16 | type << 8 | nr).
const fn ioc(dir: u64, nr: u64, size: usize) -> u64 {
    (dir << 30) | ((size as u64) << 16) | ((b'E' as u64) << 8) | nr
}
const IOC_WRITE: u64 = 1;
const IOC_READ: u64 = 2;
/// EVIOCGBIT(ev, len): `nr = 0x20 + ev`.
const fn eviocgbit(ev: u16, len: usize) -> u64 {
    ioc(IOC_READ, 0x20 + ev as u64, len)
}
const fn eviocgabs(abs: u16) -> u64 {
    ioc(IOC_READ, 0x40 + abs as u64, std::mem::size_of::<AbsInfo>())
}
const EVIOCSFF: u64 = ioc(IOC_WRITE, 0x80, std::mem::size_of::<FfEffect>());
const EVIOCGID: u64 = ioc(IOC_READ, 0x02, 8);

fn bit(bits: &[u8], code: u16) -> bool {
    bits.get(code as usize / 8).is_some_and(|b| b & (1 << (code % 8)) != 0)
}

/// The open gamepad and its probed capabilities.
struct Pad {
    fd: i32,
    /// Read-write handle for force feedback (-1: none).
    ff_fd: i32,
    rumble_id: i16,
    vendor: u16,
    product: u16,
    abs: [Option<AbsInfo>; ABS_CNT],
    analog_l2: bool,
    analog_r2: bool,
    hat: [i32; 2],
    dpad_keys: u16,
}

impl Drop for Pad {
    fn drop(&mut self) {
        unsafe {
            if self.fd >= 0 {
                libc::close(self.fd);
            }
            if self.ff_fd >= 0 {
                libc::close(self.ff_fd);
            }
        }
    }
}

fn cpath(path: &Path) -> Option<std::ffi::CString> {
    std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).ok()
}

impl Pad {
    fn open(path: &Path) -> Option<Pad> {
        let c = cpath(path)?;
        let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC) };
        if fd < 0 {
            if last_error() == libc::EACCES as u32 {
                static ONCE: AtomicBool = AtomicBool::new(false);
                if !ONCE.swap(true, Ordering::Relaxed) {
                    crate::warn!("controller: no permission to read {} (add the user to the 'input' group)", path.display());
                }
            }
            return None;
        }
        let mut keys = [0u8; KEY_CNT / 8];
        let mut absb = [0u8; ABS_CNT / 8];
        unsafe {
            libc::ioctl(fd, eviocgbit(EV_KEY, keys.len()), keys.as_mut_ptr());
            libc::ioctl(fd, eviocgbit(EV_ABS, absb.len()), absb.as_mut_ptr());
        }
        if !(bit(&keys, BTN_SOUTH) && bit(&absb, ABS_X)) {
            unsafe { libc::close(fd) };
            return None;
        }
        let mut id = [0u16; 4]; // bustype, vendor, product, version
        unsafe { libc::ioctl(fd, EVIOCGID, id.as_mut_ptr()) };
        let mut abs = [None; ABS_CNT];
        for code in 0..ABS_CNT as u16 {
            if bit(&absb, code) {
                let mut a = AbsInfo::default();
                if unsafe { libc::ioctl(fd, eviocgabs(code), &mut a) } == 0 {
                    abs[code as usize] = Some(a);
                }
            }
        }
        let mut p = Pad {
            fd,
            ff_fd: -1,
            rumble_id: -1,
            vendor: id[1],
            product: id[2],
            analog_l2: abs[ABS_Z as usize].is_some(),
            analog_r2: abs[ABS_RZ as usize].is_some(),
            abs,
            hat: [0; 2],
            dpad_keys: 0,
        };
        p.open_rumble(&c);
        Some(p)
    }

    /// Uploads an (idle) FF_RUMBLE effect on a read-write handle.
    fn open_rumble(&mut self, c: &std::ffi::CStr) {
        let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC) };
        if fd < 0 {
            crate::debug!("controller: no force feedback handle ({})", last_error());
            return;
        }
        let mut ffb = [0u8; 16];
        unsafe { libc::ioctl(fd, eviocgbit(EV_FF, ffb.len()), ffb.as_mut_ptr()) };
        if !bit(&ffb, FF_RUMBLE) {
            unsafe { libc::close(fd) };
            return;
        }
        let mut e = rumble_effect(-1, 0, 0);
        if unsafe { libc::ioctl(fd, EVIOCSFF, &mut e) } < 0 {
            crate::debug!("controller: FF_RUMBLE upload failed ({})", last_error());
            unsafe { libc::close(fd) };
            return;
        }
        self.ff_fd = fd;
        self.rumble_id = e.id;
    }

    /// `v` from the axis range to -32768..32767.
    fn stick(&self, code: u16, v: i32, invert: bool) -> i16 {
        let Some(a) = self.abs[code as usize] else { return 0 };
        let span = (a.maximum - a.minimum).max(1) as f32;
        let f = (v - a.minimum) as f32 / span * 65535.0 - 32768.0;
        let f = if invert { -1.0 - f } else { f };
        f.round().clamp(-32768.0, 32767.0) as i16
    }

    fn trigger(&self, code: u16, v: i32) -> u8 {
        let Some(a) = self.abs[code as usize] else { return 0 };
        let span = (a.maximum - a.minimum).max(1) as f32;
        ((v - a.minimum) as f32 / span * 255.0).round().clamp(0.0, 255.0) as u8
    }

    fn apply(&mut self, e: &InputEvent, g: &mut XINPUT_GAMEPAD) {
        match e.type_ {
            EV_KEY => {
                let on = e.value != 0;
                let set = |g: &mut XINPUT_GAMEPAD, b: u16| if on { g.wButtons |= b } else { g.wButtons &= !b };
                match e.code {
                    BTN_SOUTH => set(g, XINPUT_GAMEPAD_A),
                    BTN_EAST => set(g, XINPUT_GAMEPAD_B),
                    BTN_WEST => set(g, XINPUT_GAMEPAD_X),
                    BTN_NORTH => set(g, XINPUT_GAMEPAD_Y),
                    BTN_TL => set(g, XINPUT_GAMEPAD_LEFT_SHOULDER),
                    BTN_TR => set(g, XINPUT_GAMEPAD_RIGHT_SHOULDER),
                    BTN_SELECT => set(g, XINPUT_GAMEPAD_BACK),
                    BTN_START => set(g, XINPUT_GAMEPAD_START),
                    BTN_THUMBL => set(g, XINPUT_GAMEPAD_LEFT_THUMB),
                    BTN_THUMBR => set(g, XINPUT_GAMEPAD_RIGHT_THUMB),
                    BTN_TL2 if !self.analog_l2 => g.bLeftTrigger = if on { 255 } else { 0 },
                    BTN_TR2 if !self.analog_r2 => g.bRightTrigger = if on { 255 } else { 0 },
                    BTN_DPAD_UP | BTN_DPAD_DOWN | BTN_DPAD_LEFT | BTN_DPAD_RIGHT => {
                        let b = match e.code {
                            BTN_DPAD_UP => XINPUT_GAMEPAD_DPAD_UP,
                            BTN_DPAD_DOWN => XINPUT_GAMEPAD_DPAD_DOWN,
                            BTN_DPAD_LEFT => XINPUT_GAMEPAD_DPAD_LEFT,
                            _ => XINPUT_GAMEPAD_DPAD_RIGHT,
                        };
                        if on {
                            self.dpad_keys |= b;
                        } else {
                            self.dpad_keys &= !b;
                        }
                        self.update_dpad(g);
                    }
                    _ => {}
                }
            }
            EV_ABS => match e.code {
                ABS_X => g.sThumbLX = self.stick(ABS_X, e.value, false),
                // (evdev Y grows downwards, XInput Y upwards.)
                ABS_Y => g.sThumbLY = self.stick(ABS_Y, e.value, true),
                ABS_RX => g.sThumbRX = self.stick(ABS_RX, e.value, false),
                ABS_RY => g.sThumbRY = self.stick(ABS_RY, e.value, true),
                ABS_Z => g.bLeftTrigger = self.trigger(ABS_Z, e.value),
                ABS_RZ => g.bRightTrigger = self.trigger(ABS_RZ, e.value),
                ABS_HAT0X => {
                    self.hat[0] = e.value.signum();
                    self.update_dpad(g);
                }
                ABS_HAT0Y => {
                    self.hat[1] = e.value.signum();
                    self.update_dpad(g);
                }
                _ => {}
            },
            _ => {}
        }
    }

    fn update_dpad(&self, g: &mut XINPUT_GAMEPAD) {
        let mut d = self.dpad_keys;
        match self.hat[0] {
            1 => d |= XINPUT_GAMEPAD_DPAD_RIGHT,
            -1 => d |= XINPUT_GAMEPAD_DPAD_LEFT,
            _ => {}
        }
        match self.hat[1] {
            1 => d |= XINPUT_GAMEPAD_DPAD_DOWN,
            -1 => d |= XINPUT_GAMEPAD_DPAD_UP,
            _ => {}
        }
        let all = XINPUT_GAMEPAD_DPAD_UP | XINPUT_GAMEPAD_DPAD_DOWN | XINPUT_GAMEPAD_DPAD_LEFT | XINPUT_GAMEPAD_DPAD_RIGHT;
        g.wButtons = (g.wButtons & !all) | d;
    }
}

fn rumble_effect(id: i16, strong: u16, weak: u16) -> FfEffect {
    FfEffect {
        type_: FF_RUMBLE,
        id,
        direction: 0,
        trigger_button: 0,
        trigger_interval: 0,
        // (0 = plays until stopped or replaced.)
        replay_length: 0,
        replay_delay: 0,
        _pad: 0,
        rumble: [strong, weak],
        _union_tail: 0,
        _union_rest: [0; 3],
    }
}

/// The connected pad's state (None while no pad is connected).
static STATE: Mutex<Option<XINPUT_STATE>> = Mutex::new(None);
/// The read-write force-feedback handle and effect id of the connected pad.
static FF: Mutex<Option<(i32, i16)>> = Mutex::new(None);
static STARTED: AtomicBool = AtomicBool::new(false);

/// XInputGetState for the first pad; starts the reader on the first call.
pub fn state() -> Option<XINPUT_STATE> {
    if !STARTED.swap(true, Ordering::Relaxed) && std::env::var("TLG_EVDEV").map(|v| v != "0").unwrap_or(true) {
        std::thread::Builder::new().name("pad-evdev".into()).spawn(reader).ok();
    }
    *STATE.lock()
}

/// XInputSetState: left = strong (low-frequency) motor, right = weak, 0..255.
pub fn set_state(left: u8, right: u8) {
    // (Held across the ioctl: the reader closes the fd only after taking it.)
    let ff = FF.lock();
    let Some((fd, id)) = *ff else { return };
    let mut e = rumble_effect(id, left as u16 * 257, right as u16 * 257);
    unsafe {
        // (Updating an uploaded effect keeps its id.)
        if libc::ioctl(fd, EVIOCSFF, &mut e) < 0 {
            static ONCE: AtomicBool = AtomicBool::new(false);
            if !ONCE.swap(true, Ordering::Relaxed) {
                crate::debug!("controller: rumble update failed ({})", last_error());
            }
            return;
        }
        let play = InputEvent { tv_sec: 0, tv_usec: 0, type_: EV_FF, code: id as u16, value: (left != 0 || right != 0) as i32 };
        libc::write(fd, &play as *const InputEvent as *const libc::c_void, std::mem::size_of::<InputEvent>());
    }
}

fn find_pad() -> Option<(PathBuf, Pad)> {
    let mut nodes: Vec<PathBuf> = std::fs::read_dir("/dev/input")
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("event")))
        .collect();
    // (event0, event1, ..., event10: numeric order.)
    nodes.sort_by_key(|p| p.file_name().and_then(|n| n.to_string_lossy()[5..].parse::<u32>().ok()).unwrap_or(u32::MAX));
    let sony_held = super::hidraw::held().is_some();
    nodes.into_iter().find_map(|p| {
        let pad = Pad::open(&p)?;
        if pad.vendor == SONY && sony_held {
            return None;
        }
        Some((p, pad))
    })
}

fn reader() {
    crate::log::set_thread_name("pad-evdev");
    loop {
        let Some((path, mut pad)) = find_pad() else {
            std::thread::sleep(Duration::from_secs(2));
            continue;
        };
        crate::info!("controller: {:04x}:{:04x} over evdev ({}){}", pad.vendor, pad.product, path.display(), if pad.rumble_id >= 0 { ", rumble" } else { "" });
        let mut st = XINPUT_STATE::default();
        *STATE.lock() = Some(st);
        *FF.lock() = (pad.rumble_id >= 0).then_some((pad.ff_fd, pad.rumble_id));
        let mut buf = [InputEvent { tv_sec: 0, tv_usec: 0, type_: 0, code: 0, value: 0 }; 64];
        loop {
            // A Sony pad padhid has since taken over: hand it back.
            if pad.vendor == SONY && super::hidraw::held().is_some() {
                break;
            }
            let mut pfd = libc::pollfd { fd: pad.fd, events: libc::POLLIN, revents: 0 };
            let n = unsafe { libc::poll(&mut pfd, 1, 1000) };
            if n < 0 && last_error() != libc::EINTR as u32 {
                break;
            }
            if pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                break;
            }
            if n <= 0 {
                continue;
            }
            // (The kernel returns whole events only.)
            let r = unsafe { libc::read(pad.fd, buf.as_mut_ptr() as *mut libc::c_void, std::mem::size_of_val(&buf)) };
            if r < 0 {
                if matches!(last_error() as i32, libc::EAGAIN | libc::EINTR) {
                    continue;
                }
                break;
            }
            if r == 0 {
                break;
            }
            for e in &buf[..r as usize / std::mem::size_of::<InputEvent>()] {
                pad.apply(e, &mut st.Gamepad);
            }
            st.dwPacketNumber = st.dwPacketNumber.wrapping_add(1);
            *STATE.lock() = Some(st);
        }
        *FF.lock() = None;
        *STATE.lock() = None;
        crate::info!("controller: {:04x}:{:04x} disconnected (evdev)", pad.vendor, pad.product);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ioctl_codes_match_the_kernel() {
        // Values of the C macros on x86-64.
        assert_eq!(eviocgbit(EV_KEY, 96), 0x8060_4521);
        assert_eq!(eviocgabs(ABS_X), 0x8018_4540);
        assert_eq!(EVIOCSFF, 0x4030_4580);
        assert_eq!(EVIOCGID, 0x8008_4502);
    }

    #[test]
    fn stick_and_face_mapping() {
        let mut abs = [None; ABS_CNT];
        abs[ABS_Y as usize] = Some(AbsInfo { minimum: 0, maximum: 255, ..Default::default() });
        let mut p = Pad { fd: -1, ff_fd: -1, rumble_id: -1, vendor: 0, product: 0, abs, analog_l2: false, analog_r2: false, hat: [0; 2], dpad_keys: 0 };
        let mut g = XINPUT_GAMEPAD::default();
        let ev = |type_, code, value| InputEvent { tv_sec: 0, tv_usec: 0, type_, code, value };
        p.apply(&ev(EV_ABS, ABS_Y, 0), &mut g);
        assert_eq!(g.sThumbLY, 32767); // pushed up
        p.apply(&ev(EV_ABS, ABS_Y, 255), &mut g);
        assert_eq!(g.sThumbLY, -32768);
        p.apply(&ev(EV_KEY, BTN_NORTH, 1), &mut g);
        p.apply(&ev(EV_KEY, BTN_TR2, 1), &mut g);
        p.apply(&ev(EV_ABS, ABS_HAT0Y, -1), &mut g);
        assert_eq!(g.wButtons, XINPUT_GAMEPAD_Y | XINPUT_GAMEPAD_DPAD_UP);
        assert_eq!(g.bRightTrigger, 255);
    }
}
