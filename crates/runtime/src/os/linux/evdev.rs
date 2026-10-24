//! Linux gamepads read from `/dev/input/event*` (evdev), presented to the
//! shared input code as a host-neutral `XINPUT_STATE`/`XINPUT_GAMEPAD`
//! (Windows field names, so `input.rs` stays shared): the `wButtons` values
//! are the `XINPUT_GAMEPAD_*` bits, the sticks are i16 with +Y up and the
//! triggers the 0..255 `bLeftTrigger`/`bRightTrigger` values.
//!
//! A background thread (started on the first `state()` call) scans the
//! event nodes every 2 s for a gamepad (it must report a left stick,
//! `ABS_X`, and a face button) and opens the first one `O_RDONLY`
//! (non-blocking, plus an `O_RDWR` handle for rumble when the device allows
//! it). The thread polls it and fills `state()`, normalising each axis from
//! its `absinfo` min/max into the XInput range. Button mapping follows the
//! kernel's gamepad conventions (Documentation/input/gamepad.rst):
//! `BTN_SOUTH` (right face) is XInput A, `BTN_EAST` (bottom) is B,
//! `BTN_NORTH` (top face) is Y, `BTN_WEST` (left face) is X; the shoulders
//! are the `BTN_TL`/`BTN_TR` keys (analog triggers from `ABS_Z`/`ABS_RZ`,
//! falling back to the `ABS_GAS`/`ABS_BRAKE` axis names), `BTN_SELECT` is
//! Back, `BTN_START` is Start, `KEY_MODE` is ignored, `BTN_THUMBL/R` are
//! the stick clicks and the d-pad comes from the `ABS_HAT0X/Y` switch or
//! the `BTN_DPAD_*` keys. Sony pads (vendor 0x054c) are skipped while
//! `hidraw` owns one of them (padhid has priority, like on Windows); if
//! hidraw did not take one, evdev does.
//!
//! Rumble (`set_state`, the XInputSetState equivalent) uploads one
//! `FF_RUMBLE` effect (`strong` = low-frequency motor, `weak` = high) on
//! the rw handle and triggers it with an `EV_FF` input_event. Best effort:
//! a read-only `/dev/input` (often root:input 660:60) or a device without
//! FF support just disables it, logged once at debug.

use super::last_error;
use parking_lot::Mutex;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

// Linux input event types (input-event-c.h / input.h).
pub const EV_KEY: u16 = 0x01;
pub const EV_ABS: u16 = 0x03;
pub const EV_FF: u16 = 0x15;
pub const INPUT_EVENT_SIZE: usize = 16; // struct input_event, x86_64 (old timeval)

// Absolute axes.
const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;
const ABS_Z: u16 = 0x02;
const ABS_RZ: u16 = 0x03;
const ABS_THUMBL: u16 = 0x06;
const ABS_THUMBR: u16 = 0x07;
const ABS_HAT0X: u16 = 0x10;
const ABS_HAT0Y: u16 = 0x11;
const ABS_GAS: u16 = 0x19;
const ABS_BRAKE: u16 = 0x1a;

// Keys.
const KEY_OK: u16 = 0x00e8;
const KEY_MODE: u16 = 0x00e9;
const KEY_DPAD_UP: u16 = 0x0101;
const KEY_DPAD_DOWN: u16 = 0x0102;
const KEY_DPAD_LEFT: u16 = 0x0103;
const KEY_DPAD_RIGHT: u16 = 0x0104;
const BTN_SOUTH: u16 = 0x0130; // right face -> XInput A
const BTN_EAST: u16 = 0x0131; // bottom face -> XInput B
const BTN_C_WEST: u16 = 0x0133; // left face -> XInput X
const BTN_NORTH: u16 = 0x0135; // top face -> XInput Y
const BTN_TL: u16 = 0x0136;
const BTN_TR: u16 = 0x0137;
const BTN_SELECT: u16 = 0x013a; // -> XInput Back
const BTN_START: u16 = 0x013c; // -> XInput Start
const BTN_THUMBL: u16 = 0x013d;
const BTN_THUMBR: u16 = 0x013e;
const BTN_DPAD_UP: u16 = 0x0220;
const BTN_DPAD_DOWN: u16 = 0x0221;
const BTN_DPAD_LEFT: u16 = 0x0222;
const BTN_DPAD_RIGHT: u16 = 0x0223;

// XInput gamepad button bits (Windows XINPUT_GAMEPAD_*).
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

/// The host-neutral XInput state the shared input code consumes
/// (`input::xinput_state` on Linux); the Windows field names keep that file
/// shared.
#[allow(non_snake_case, non_camel_case_types)]
#[derive(Clone, Copy, Debug)]
pub struct XINPUT_GAMEPAD {
    pub wButtons: u16,
    pub bLeftTrigger: u8,
    pub bRightTrigger: u8,
    pub sThumbLX: i16,
    pub sThumbLY: i16,
    pub sThumbRX: i16,
    pub sThumbRY: i16,
}

impl Default for XINPUT_GAMEPAD {
    fn default() -> Self {
        XINPUT_GAMEPAD {
            wButtons: 0,
            bLeftTrigger: 0,
            bRightTrigger: 0,
            sThumbLX: 0,
            sThumbLY: 0,
            sThumbRX: 0,
            sThumbRY: 0,
        }
    }
}

#[allow(non_snake_case, non_camel_case_types)]
#[derive(Clone, Copy, Debug)]
pub struct XINPUT_STATE {
    pub dwPacketNumber: u32,
    pub Gamepad: XINPUT_GAMEPAD,
}

/// The kernel's `struct input_event` (`__kernel_old_timeval` = two i32s on
/// x86-64: 16 bytes, naturally aligned).
#[derive(Clone, Copy)]
#[repr(C)]
struct InputEvent {
    tv_sec: i32,
    tv_usec: i32,
    #[allow(non_snake_case)]
    type_: u16,
    #[allow(non_snake_case)]
    code: u16,
    value: i32,
}

#[derive(Clone, Copy)]
#[repr(C)]
struct AbsInfo {
    value: i32,
    minimum: i32,
    maximum: i32,
    fuzz: i32,
    flat: i32,
    resolution: i32,
}

/// `ff_rumble_effect`: the first 4 bytes of the `ff_effect` union
/// (strong_magnitude, weak_magnitude).
#[derive(Clone, Copy)]
#[repr(C, packed)]
struct FfRumble {
    magnitude: [u16; 2],
}

/// `struct ff_effect`, packed, as in the kernel uapi (58 bytes on x86-64:
/// the union is sized by its widest member, `ff_upload`).
#[derive(Clone, Copy)]
#[repr(C, packed)]
struct FfEffect {
    #[allow(non_snake_case)]
    type_: u16,
    #[allow(non_snake_case)]
    id: i16,
    direction: u16,
    #[allow(non_snake_case)]
    sw: u16, // ff_trigger.switch
    interval: u16,
    cu_period: u32,
    cu_duration: u32,
    #[allow(non_snake_case)]
    cu_dead_zone: u16,
    #[allow(non_snake_case)]
    cu_gain: u16,
    u: [u8; 36],
}

const FF_RUMBLE: u16 = 0x50;

/// The kernel's `_IOC`/`_IOR`/`_IOW` encodings, in code (dir at bit 30).
fn ioc(dir: u32, ty: u32, nr: u32, size: u32) -> u64 {
    ((dir << 30) | (size << 16) | (ty << 8) | nr) as u64
}
const IOC_READ: u32 = 2;
const IOC_WRITE: u32 = 1;
const IOC_TYPE: u32 = b'E' as u32;

/// EVIOCGBIT(typ, `size` bytes of bits) - the kernel encodes
/// `nr = 0x1F + typ` (addition).
fn eviocgbit(typ: u16, size: usize) -> u64 {
    ioc(IOC_READ, IOC_TYPE, 0x1f + typ as u32, size as u32)
}
/// EVIOCGABS(code) -> struct absinfo.
fn eviocgabs(code: u16) -> u64 {
    ioc(IOC_READ, IOC_TYPE, 0x40 + code as u32, std::mem::size_of::<AbsInfo>() as u32)
}
/// EVIOCSFF (write a struct ff_effect).
fn evioctsff() -> u64 {
    ioc(IOC_READ | IOC_WRITE, IOC_TYPE, 0x80, std::mem::size_of::<FfEffect>() as u32)
}

const SONY: u16 = 0x054c;

/// The connected device: the non-blocking read fd, an rw fd for the rumble
/// effect (when the device allows it) and its probed capabilities.
struct Pad {
    path: PathBuf,
    vid: u16,
    rd: i32,
    rw: i32, // <0 = no rw handle (rumble off)
    rumble_id: i16, // <0 = no FF_RUMBLE capability
    has_hat: bool,
    ltrig: Option<u16>, // trigger axis code (ABS_Z / ABS_GAS), else the BTN_TL key
    rtrig: Option<u16>, // (ABS_RZ / ABS_BRAKE, else BTN_TR)
    abs: [Option<AbsInfo>; 64],
    hat: [i32; 2], // last ABS_HAT0X / ABS_HAT0Y value
}

impl Pad {
    fn open(path: &Path) -> Option<Pad> {
        let cpath = match std::ffi::CString::new(path.as_os_str().as_encoded_bytes().as_ref()) {
            Ok(c) => c,
            Err(_) => return None,
        };
        let rd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDONLY | libc::O_NONBLOCK) };
        if rd < 0 {
            if last_error() == libc::EACCES as u32 {
                static ACCESS: Mutex<Vec<String>> = Mutex::new(Vec::new());
                let shown = {
                    let mut a = ACCESS.lock();
                    let sp = path.display().to_string();
                    if a.iter().any(|p| *p == sp) {
                        true
                    } else {
                        a.push(sp);
                        false
                    }
                };
                if !shown {
                    crate::warn!("evdev: no permission on {} (add an udev rule: KERNEL==\"input/event*\", MODE=\"0660\", GROUP=\"input\")", path.display());
                }
            }
            return None;
        }
        let mut rw = unsafe { libc::open(cpath.as_ptr(), libc::O_RDWR | libc::O_NONBLOCK) };
        if rw < 0 {
            crate::debug!("evdev: {} opened read-only (rumble off): {}", path.display(), last_error());
            rw = -1;
        }
        let mut p = Pad {
            path: path.to_path_buf(),
            vid: 0,
            rd,
            rw,
            rumble_id: -1,
            has_hat: false,
            ltrig: None,
            rtrig: None,
            abs: [None; 64],
            hat: [0; 2],
        };
        // The device's USB ids (non-USB buses: 0).
        let vid_path = format!("/sys/class/input/{}/device/idVendor", path.file_name()?.to_string_lossy());
        p.vid = std::fs::read_to_string(&vid_path)
            .ok()
            .and_then(|s| u16::from_str_radix(s.trim(), 16).ok())
            .unwrap_or(0);
        // Probe which keys/axes the device reports.
        let mut key_bits = [0u8; 512];
        let mut abs_bits = [0u8; 512];
        unsafe {
            libc::ioctl(rd, eviocgbit(EV_KEY, key_bits.len()), key_bits.as_mut_ptr() as *mut libc::c_void);
            libc::ioctl(rd, eviocgbit(EV_ABS, abs_bits.len()), abs_bits.as_mut_ptr() as *mut libc::c_void);
        }
        let bit = |bits: &[u8], code: u16| bits[code as usize / 8] & (1 << (code as usize % 8)) != 0;
        let has_face = [BTN_SOUTH, BTN_EAST, BTN_C_WEST, BTN_NORTH, KEY_OK].iter().any(|c| bit(&key_bits, *c));
        let has_stick = bit(&abs_bits, ABS_X) || bit(&abs_bits, ABS_THUMBL);
        let is_pad = has_face && has_stick;
        if !is_pad {
            unsafe {
                libc::close(rd);
                if rw >= 0 {
                    libc::close(rw);
                }
            }
            return None;
        }
        for code in 0u16..64 {
            if !bit(&abs_bits, code) {
                continue;
            }
            let mut info: AbsInfo = unsafe { std::mem::zeroed() };
            if unsafe { libc::ioctl(rd, eviocgabs(code), &mut info as *mut AbsInfo as *mut libc::c_void) } == 0 {
                p.abs[code as usize] = Some(info);
            }
        }
        p.has_hat = p.abs[ABS_HAT0X as usize].is_some() || p.abs[ABS_HAT0Y as usize].is_some();
        p.ltrig = if p.abs[ABS_Z as usize].is_some() {
            Some(ABS_Z)
        } else if p.abs[ABS_GAS as usize].is_some() {
            Some(ABS_GAS)
        } else if bit(&key_bits, BTN_TL) {
            Some(BTN_TL)
        } else {
            None
        };
        p.rtrig = if p.abs[ABS_RZ as usize].is_some() {
            Some(ABS_RZ)
        } else if p.abs[ABS_BRAKE as usize].is_some() {
            Some(ABS_BRAKE)
        } else if bit(&key_bits, BTN_TR) {
            Some(BTN_TR)
        } else {
            None
        };
        // FF_RUMBLE capability + effect upload (rw handle required).
        if rw >= 0 {
            let mut size: libc::c_int = 0;
            let ok = unsafe { libc::ioctl(rd, ioc(IOC_READ, IOC_TYPE, 0x2f, 4), &mut size as *mut libc::c_int as *mut libc::c_void) };
            if ok == 0 && size > 0 {
                let n = size as usize;
                let mut bits = vec![0u8; (n + 7) / 8];
                if unsafe { libc::ioctl(rd, eviocgbit(EV_FF, bits.len()), bits.as_mut_ptr() as *mut libc::c_void) } == 0
                    && bits[FF_RUMBLE as usize / 8] & (1 << (FF_RUMBLE as usize % 8)) != 0
                {
                    let mut eff = FfEffect { type_: FF_RUMBLE, id: 0, direction: 0, sw: 0, interval: 0, cu_period: 0, cu_duration: 0, cu_dead_zone: 0, cu_gain: 0, u: [0u8; 36] };
                    let rb = FfRumble { magnitude: [0, 0] };
                    unsafe { std::ptr::copy_nonoverlapping(&rb as *const FfRumble as *const u8, eff.u.as_mut_ptr(), std::mem::size_of::<FfRumble>()) };
                    if unsafe { libc::ioctl(rw, evioctsff(), &mut eff as *mut FfEffect as *mut libc::c_void) } == 0 {
                        p.rumble_id = eff.id;
                    } else {
                        crate::debug!("evdev: FF_RUMBLE upload failed on {} ({})", path.display(), last_error());
                    }
                }
            }
        }
        Some(p)
    }

    /// Normalises `v` from the axis's min/max into the XInput -32768..32767
    /// range; `invert` for Y (evdev +Y is up, XInput +Y is down).
    fn axis(&self, code: u16, v: i32, invert: bool) -> i16 {
        let Some(info) = self.abs[code as usize] else {
            return 0
        };
        let n = if info.minimum == 0 && info.maximum == 0 {
            v.clamp(i16::MIN as i32, i16::MAX as i32) as i16
        } else if info.maximum - info.minimum <= 1 {
            // hat-style range (-1..1)
            (v.clamp(-1, 1) as f32 * 32767.0) as i16
        } else {
            let f = (v as f32 - info.minimum as f32) / (info.maximum as f32 - info.minimum as f32);
            (f * 65535.0 - 32767.5) as i16
        };
        if invert {
            -n
        } else {
            n
        }
    }

    /// The trigger as a 0..255 value (axis: normalised, key: pressed or not).
    fn trig(&self, code: u16, v: i32) -> u8 {
        if let Some(info) = self.abs[code as usize] {
            if info.minimum == 0 && info.maximum == 0 {
                v.clamp(0, 255) as u8
            } else {
                let f = (v as f32 - info.minimum as f32) / (info.maximum as f32 - info.minimum as f32);
                (f * 255.0).round().clamp(0.0, 255.0) as u8
            }
        } else {
            (if v != 0 { 255 } else { 0 }) as u8
        }
    }

    /// Applies one input event to the state.
    fn apply(&mut self, e: &InputEvent, st: &mut XINPUT_STATE) {
        let g = &mut st.Gamepad;
        match e.type_ {
            EV_KEY => {
                let pressed = e.value != 0;
                let mut set = |bit: u16, on: bool| {
                    if on {
                        g.wButtons |= bit;
                    } else {
                        g.wButtons &= !bit;
                    }
                };
                let tr = |code: u16, dst: &mut u8| {
                    if Some(code) == self.ltrig {
                        *dst = self.trig(code, e.value);
                    } else if Some(code) == self.rtrig {
                        *dst = self.trig(code, e.value);
                    }
                };
                match e.code {
                    BTN_SOUTH | KEY_OK => set(XINPUT_GAMEPAD_A, pressed),
                    BTN_EAST => set(XINPUT_GAMEPAD_B, pressed),
                    BTN_C_WEST => set(XINPUT_GAMEPAD_X, pressed),
                    BTN_NORTH => set(XINPUT_GAMEPAD_Y, pressed),
                    BTN_TL => {
                        set(XINPUT_GAMEPAD_LEFT_SHOULDER, pressed);
                        tr(e.code, &mut g.bLeftTrigger);
                    }
                    BTN_TR => {
                        set(XINPUT_GAMEPAD_RIGHT_SHOULDER, pressed);
                        tr(e.code, &mut g.bRightTrigger);
                    }
                    BTN_SELECT => set(XINPUT_GAMEPAD_BACK, pressed),
                    BTN_START => set(XINPUT_GAMEPAD_START, pressed),
                    BTN_THUMBL => set(XINPUT_GAMEPAD_LEFT_THUMB, pressed),
                    BTN_THUMBR => set(XINPUT_GAMEPAD_RIGHT_THUMB, pressed),
                    BTN_DPAD_UP | KEY_DPAD_UP => set(XINPUT_GAMEPAD_DPAD_UP, pressed),
                    BTN_DPAD_DOWN | KEY_DPAD_DOWN => set(XINPUT_GAMEPAD_DPAD_DOWN, pressed),
                    BTN_DPAD_LEFT | KEY_DPAD_LEFT => set(XINPUT_GAMEPAD_DPAD_LEFT, pressed),
                    BTN_DPAD_RIGHT | KEY_DPAD_RIGHT => set(XINPUT_GAMEPAD_DPAD_RIGHT, pressed),
                    KEY_MODE => {} // ignored
                    _ => {}
                }
            }
            EV_ABS => match e.code {
                code if Some(code) == self.ltrig => g.bLeftTrigger = self.trig(code, e.value),
                code if Some(code) == self.rtrig => g.bRightTrigger = self.trig(code, e.value),
                ABS_X => g.sThumbLX = self.axis(ABS_X, e.value, false),
                ABS_Y => g.sThumbLY = self.axis(ABS_Y, e.value, true),
                ABS_Z if Some(ABS_Z) != self.ltrig => g.sThumbRX = self.axis(ABS_Z, e.value, false),
                ABS_RZ if Some(ABS_RZ) != self.rtrig => g.sThumbRY = self.axis(ABS_RZ, e.value, true),
                ABS_THUMBL => g.sThumbLX = self.axis(ABS_THUMBL, e.value, false),
                ABS_THUMBR => g.sThumbRX = self.axis(ABS_THUMBR, e.value, false),
                ABS_HAT0X => {
                    self.hat[0] = e.value;
                    self.hat_dpad(g);
                }
                ABS_HAT0Y => {
                    self.hat[1] = e.value;
                    self.hat_dpad(g);
                }
                _ => {}
            },
            _ => {}
        }
    }

    /// The ABS_HAT0X/Y switch as d-pad buttons (x: -1 left / 0 / 1 right,
    /// y: -1 up / 0 / 1 down).
    fn hat_dpad(&self, g: &mut XINPUT_GAMEPAD) {
        let rest = g.wButtons
            & !(XINPUT_GAMEPAD_DPAD_UP | XINPUT_GAMEPAD_DPAD_DOWN | XINPUT_GAMEPAD_DPAD_LEFT | XINPUT_GAMEPAD_DPAD_RIGHT);
        let mut dp = 0u16;
        if self.hat[0] > 0 {
            dp |= XINPUT_GAMEPAD_DPAD_RIGHT;
        } else if self.hat[0] < 0 {
            dp |= XINPUT_GAMEPAD_DPAD_LEFT;
        }
        if self.hat[1] > 0 {
            dp |= XINPUT_GAMEPAD_DPAD_DOWN;
        } else if self.hat[1] < 0 {
            dp |= XINPUT_GAMEPAD_DPAD_UP;
        }
        g.wButtons = rest | dp;
    }
}

/// The shared state (`state()` reads it; the reader thread fills it).
static STATE: Mutex<XINPUT_STATE> = Mutex::new(XINPUT_STATE { dwPacketNumber: 0, Gamepad: XINPUT_GAMEPAD { wButtons: 0, bLeftTrigger: 0, bRightTrigger: 0, sThumbLX: 0, sThumbLY: 0, sThumbRX: 0, sThumbRY: 0 } });
static PAD: Mutex<Option<Pad>> = Mutex::new(None);
static STARTED: AtomicUsize = AtomicUsize::new(0);

/// True for Sony pads (0x054c): evdev skips those while `hidraw` owns one
/// (padhid priority, like on Windows).
pub fn skip_vid(vid: u16) -> bool {
    vid == SONY
}

/// The XInput-equivalent state of the first connected gamepad, or None when
/// none (a connected pad keeps reporting until it is removed). The first
/// call starts the reader thread.
pub fn state() -> Option<XINPUT_STATE> {
    if STARTED.swap(1, Ordering::Relaxed) == 0 {
        std::thread::Builder::new().name("pad-evdev".into()).spawn(reader).ok();
    }
    if PAD.lock().is_none() {
        return None;
    }
    Some(*STATE.lock())
}

/// The Sony pad `hidraw` currently owns (evdev skips Sony pads while some
/// is held: padhid has priority, like on Windows).
fn sony_held() -> Option<PathBuf> {
    super::hidraw::held()
}

fn scan() -> Option<(PathBuf, u16)> {
    let entries = std::fs::read_dir("/dev/input").ok()?;
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !name.starts_with("event") {
            continue;
        }
        let path = e.path();
        let vid = std::fs::read_to_string(format!("/sys/class/input/{name}/device/idVendor"))
            .ok()
            .and_then(|s| u16::from_str_radix(s.trim(), 16).ok())
            .unwrap_or(0);
        if vid == SONY && sony_held().is_some() {
            continue; // padhid (hidraw) handles it
        }
        if Pad::open(&path).is_some() {
            return Some((path, vid));
        }
    }
    None
}

fn reader() {
    crate::log::set_thread_name("pad-evdev");
    loop {
        let Some((path, vid)) = scan() else {
            std::thread::sleep(Duration::from_secs(2));
            continue;
        };
        let pad = match Pad::open(&path) {
            Some(p) => p,
            None => {
                std::thread::sleep(Duration::from_secs(2));
                continue;
            }
        };
        let pid = std::fs::read_to_string(format!("/sys/class/input/{}/device/idProduct", path.file_name().unwrap().to_string_lossy()))
            .ok()
            .and_then(|s| u16::from_str_radix(s.trim(), 16).ok())
            .unwrap_or(0);
        if skip_vid(vid) {
            crate::info!("controller: {:04x}:{:04x} over evdev (Sony pad, hidraw did not take it)", vid, pid);
        } else {
            crate::info!("controller: {:04x}:{:04x} over evdev", vid, pid);
        }
        *STATE.lock() = XINPUT_STATE { dwPacketNumber: 0, Gamepad: XINPUT_GAMEPAD::default() };
        *PAD.lock() = Some(pad);
        read_loop();
        *PAD.lock() = None;
        crate::info!("controller: {:04x}:{:04x} disconnected (evdev)", vid, pid);
    }
}

/// Reads `struct input_event` records until the device goes away.
fn read_loop() {
    let fd = {
        let pad = PAD.lock();
        match pad.as_ref() {
            Some(p) => p.rd,
            None => return,
        }
    };
    let mut carry = Vec::new();
    loop {
        let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        let n = unsafe { libc::poll(&mut pfd, 1, 200) };
        if n < 0 {
            if last_error() == libc::EINTR as u32 {
                continue;
            }
            break;
        }
        if n == 0 {
            continue;
        }
        if pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            // The device node went away.
            break;
        }
        let mut buf = [0u8; 4096];
        let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n <= 0 {
            if n < 0 && last_error() != libc::EAGAIN as u32 {
                break;
            }
            continue;
        }
        carry.extend_from_slice(&buf[..n as usize]);
        // Whole input_events only (a partial one is carried over).
        let n_events = carry.len() / INPUT_EVENT_SIZE;
        let whole = n_events * INPUT_EVENT_SIZE;
        let evs = &carry[..whole];
        let mut pad = PAD.lock();
        let mut st = STATE.lock();
        st.dwPacketNumber += 1;
        let Some(pad) = pad.as_mut() else {
            break
        };
        let mut i = 0;
        while i < n_events {
            let e = unsafe { std::ptr::read_unaligned(evs[i * INPUT_EVENT_SIZE..].as_ptr() as *const InputEvent) };
            pad.apply(&e, &mut st);
            i += 1;
        }
        if whole > 0 {
            carry.drain(..whole);
        }
    }
}

/// XInputSetState equivalent: `l`/`r` (0..255) drive the FF_RUMBLE effect
/// (strong = low-frequency motor, weak = high). No-op when there is no pad
/// or no rumble capability.
pub fn set_state(l: u8, r: u8) {
    let pad = PAD.lock();
    let Some(pad) = pad.as_ref() else {
        return
    };
    if pad.rumble_id < 0 || pad.rw < 0 {
        static ONCE: AtomicUsize = AtomicUsize::new(0);
        if ONCE.swap(1, Ordering::Relaxed) == 0 {
            crate::debug!("evdev: no FF_RUMBLE on {} (rumble disabled; check /dev/input permissions)", pad.path.display());
        }
        return;
    }
    let mut eff = FfEffect { type_: FF_RUMBLE, id: pad.rumble_id, direction: 0, sw: 0, interval: 0, cu_period: 0, cu_duration: 0, cu_dead_zone: 0, cu_gain: 0, u: [0u8; 36] };
    let rb = FfRumble { magnitude: [l as u16, r as u16] };
    unsafe { std::ptr::copy_nonoverlapping(&rb as *const FfRumble as *const u8, eff.u.as_mut_ptr(), std::mem::size_of::<FfRumble>()) };
    if unsafe { libc::ioctl(pad.rw, evioctsff(), &mut eff as *mut FfEffect as *mut libc::c_void) } < 0 {
        crate::debug!("evdev: FF_RUMBLE upload failed ({})", last_error());
    }
    let play = InputEvent { tv_sec: 0, tv_usec: 0, type_: EV_FF, code: pad.rumble_id as u16, value: 1 };
    if unsafe { libc::write(pad.rw, &play as *const InputEvent as *const libc::c_void, std::mem::size_of::<InputEvent>()) } < 0 {
        crate::debug!("evdev: FF_RUMBLE play failed ({})", last_error());
    }
}

impl Drop for Pad {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.rd);
            if self.rw >= 0 {
                libc::close(self.rw);
            }
        }
    }
}
