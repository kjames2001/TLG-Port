//! Output window running its own message-pump thread: Win32 on Windows, X11
//! via `x11-dl` on Linux (Wayland desktops serve it through XWayland).
//!
//! Display modes (settings.txt, `config`): windowed (resizable), borderless
//! (the monitor's whole area, no mode change) and fullscreen (exclusive on
//! Windows: the monitor switches to the chosen resolution and refresh rate
//! while the window is active, and the desktop mode comes back on Alt+Tab
//! and at exit; on Linux it is borderless at the desktop resolution - no
//! Xrandr mode switch). Alt+Enter or F11 switches between windowed and full
//! screen (borderless, or exclusive when that is the configured mode); the
//! choice is kept in settings.txt. Display changes (resolution, monitors
//! added or removed) refit full-screen windows to their monitor.
//!
//! Keyboard state comes from key messages (left/right modifiers kept apart).
//! The mouse is read as raw input (relative counts, no pointer acceleration)
//! while it is captured: a click into the window captures it (cursor hidden
//! and confined), losing focus or the release key (`input.txt`) frees it.

use crate::config::DisplayMode;
use parking_lot::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU32, Ordering};

#[cfg(windows)]
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
#[cfg(windows)]
use windows_sys::Win32::Graphics::Gdi::*;
#[cfg(windows)]
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
#[cfg(windows)]
use windows_sys::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
#[cfg(windows)]
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{MAPVK_VSC_TO_VK_EX, MapVirtualKeyW};
#[cfg(windows)]
use windows_sys::Win32::UI::Input::{GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RID_INPUT, RIM_TYPEMOUSE, RegisterRawInputDevices};
#[cfg(windows)]
use windows_sys::Win32::UI::WindowsAndMessaging::*;

pub struct Window {
    #[cfg(windows)]
    pub hwnd: isize,
    #[cfg(windows)]
    pub hinstance: isize,
    /// The X display connection (owned by the ui thread), as an address.
    #[cfg(target_os = "linux")]
    pub dpy: usize,
    /// The output window id (the Xlib Vulkan surface).
    #[cfg(target_os = "linux")]
    pub xwin: u64,
}

static WINDOW: OnceLock<Window> = OnceLock::new();
pub static CLOSED: AtomicBool = AtomicBool::new(false);
pub static RESIZED: AtomicBool = AtomicBool::new(false);
pub static CLIENT_W: AtomicU32 = AtomicU32::new(1280);
pub static CLIENT_H: AtomicU32 = AtomicU32::new(720);
/// Virtual-key states (true = down). Shift, Ctrl and Alt are recorded as
/// their left/right codes (VK_LSHIFT...); the generic codes are set too.
pub static KEYS: [AtomicBool; 256] = [const { AtomicBool::new(false) }; 256];

/// The mouse is captured (raw counts and buttons go to the game).
pub static CAPTURED: AtomicBool = AtomicBool::new(false);
/// Raw mouse counts accumulated while captured (taken by `take_mouse`).
static MOUSE_DX: AtomicI64 = AtomicI64::new(0);
static MOUSE_DY: AtomicI64 = AtomicI64::new(0);
/// Wheel notches (WHEEL_DELTA units / 120) accumulated while captured.
static WHEEL: AtomicI32 = AtomicI32::new(0);
/// Mouse buttons down while captured: bit 0 left, 1 right, 2 middle, 3/4 side buttons.
pub static MOUSE_BUTTONS: AtomicU32 = AtomicU32::new(0);
/// Virtual key that releases the captured mouse (set from `input.txt`).
pub static RELEASE_KEY: AtomicU32 = AtomicU32::new(0x70); // F1

/// The window's display state (the ui thread changes it).
struct Display {
    mode: DisplayMode,
    /// The full-screen mode Alt+Enter switches to.
    full: DisplayMode,
    /// The windowed placement to return to from full screen: (x, y, w, h).
    #[cfg(target_os = "linux")]
    windowed: Option<(i32, i32, i32, i32)>,
    /// The windowed placement to return to from full screen (a rect).
    #[cfg(windows)]
    windowed: Option<RECT>,
    /// Exclusive mode: (width, height, refresh Hz; 0 = current).
    exclusive: (u32, u32, u32),
}

static DISPLAY: Mutex<Display> = Mutex::new(Display {
    mode: DisplayMode::Windowed,
    full: DisplayMode::Borderless,
    #[cfg(target_os = "linux")]
    windowed: None,
    #[cfg(windows)]
    windowed: None,
    exclusive: (0, 0, 0),
});

/// Switches the display mode from another thread (control `display`):
/// None toggles as Alt+Enter does.
pub fn request_mode(m: Option<DisplayMode>) -> Result<(), String> {
    let code = match m {
        None => 0,
        Some(DisplayMode::Windowed) => 1,
        Some(DisplayMode::Borderless) => 2,
        Some(DisplayMode::Fullscreen) => 3,
    };
    #[cfg(windows)]
    {
        let w = WINDOW.get().ok_or("no window (headless run)")?;
        unsafe { PostMessageW(w.hwnd as HWND, WM_APP_DISPLAY, code, 0) };
    }
    #[cfg(target_os = "linux")]
    {
        let _ = WINDOW.get().ok_or("no window (headless run)")?;
        // The ui thread owns the display connection: it polls this on its
        // loop (the PostMessageW equivalent).
        MODE_REQ.store(code, Ordering::SeqCst);
    }
    Ok(())
}

/// Pending display-mode request for the ui thread (Linux; 0 toggle, 1
/// windowed, 2 borderless, 3 fullscreen; 4 = nothing pending).
#[cfg(target_os = "linux")]
static MODE_REQ: AtomicI32 = AtomicI32::new(4);

#[cfg(windows)]
/// Posted to the window: switch the display mode (WPARAM 0 toggle, 1
/// windowed, 2 borderless, 3 fullscreen).
const WM_APP_DISPLAY: u32 = WM_APP + 10;
#[cfg(windows)]
/// Windows' folder picker over the game's window (the PC Settings pages'
/// save folder); None when cancelled. Exclusive full screen gives way to
/// borderless meanwhile. The caller waits until it is closed.
pub fn pick_folder(title: &str) -> Option<std::path::PathBuf> {
    let owner = WINDOW.get()?.hwnd;
    let full = current_mode() == DisplayMode::Fullscreen;
    if full {
        let _ = request_mode(Some(DisplayMode::Borderless));
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    let title = title.to_string();
    // (On a thread of its own: the dialog wants a single-threaded COM apartment.)
    let r = std::thread::spawn(move || unsafe {
        use windows::Win32::System::Com::*;
        use windows::Win32::UI::Shell::*;
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        let r = (|| -> windows::core::Result<std::path::PathBuf> {
            let dlg: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
            dlg.SetOptions(dlg.GetOptions()? | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST)?;
            dlg.SetTitle(&windows::core::HSTRING::from(title.as_str()))?;
            dlg.Show(Some(windows::Win32::Foundation::HWND(owner as _)))?;
            let p = dlg.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
            let s = p.to_string().unwrap_or_default();
            CoTaskMemFree(Some(p.0 as _));
            Ok(std::path::PathBuf::from(s))
        })();
        CoUninitialize();
        r.ok().filter(|p| p.is_absolute())
    })
    .join()
    .ok()
    .flatten();
    if full {
        let _ = request_mode(Some(DisplayMode::Fullscreen));
    }
    r
}

/// The folder picker on Linux (the PC Settings pages' save folder): the
/// desktop's own dialog through `zenity` or `kdialog` when one is installed;
/// None when cancelled or when neither is. Exclusive full screen gives way
/// to borderless meanwhile. The caller waits until it is closed.
#[cfg(target_os = "linux")]
pub fn pick_folder(title: &str) -> Option<std::path::PathBuf> {
    let full = current_mode() == DisplayMode::Fullscreen;
    if full {
        let _ = request_mode(Some(DisplayMode::Borderless));
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    let tries: [(&str, Vec<&str>); 2] = [
        ("zenity", vec!["--file-selection", "--directory", "--title", title]),
        ("kdialog", vec!["--getexistingdirectory", ".", "--title", title]),
    ];
    let mut r = None;
    for (prog, args) in tries {
        match std::process::Command::new(prog).args(&args).output() {
            Ok(out) => {
                if out.status.success() {
                    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    r = Some(std::path::PathBuf::from(s)).filter(|p| p.is_absolute());
                }
                break;
            }
            // (Not installed: the next one.)
            Err(_) => continue,
        }
    }
    if r.is_none() {
        crate::debug!("folder picker: none chosen (zenity or kdialog is needed for the dialog on Linux)");
    }
    if full {
        let _ = request_mode(Some(DisplayMode::Fullscreen));
    }
    r
}

/// The monitor whose display mode was switched (device name, NUL-terminated).
#[cfg(windows)]
static SWITCHED: Mutex<Option<Vec<u16>>> = Mutex::new(None);

/// The window's display mode now.
pub fn current_mode() -> DisplayMode {
    DISPLAY.lock().mode
}

pub fn get() -> Option<&'static Window> {
    WINDOW.get()
}

pub fn key_down(vk: u8) -> bool {
    KEYS[vk as usize].load(Ordering::Relaxed)
}

/// Raw mouse counts and wheel notches since the previous call.
pub fn take_mouse() -> (i64, i64, i32) {
    (MOUSE_DX.swap(0, Ordering::Relaxed), MOUSE_DY.swap(0, Ordering::Relaxed), WHEEL.swap(0, Ordering::Relaxed))
}

/// Until when (process ms) injected motion counts as captured mouse input.
static INJECTED_UNTIL: AtomicI64 = AtomicI64::new(0);

/// Debug (control `mouse <dx> <dy> [ms]`): raw counts as if the captured
/// mouse had moved, spread evenly over `ms` (5 ms steps).
pub fn inject_mouse(dx: i64, dy: i64, ms: u64) {
    let steps = (ms / 5).max(1) as i64;
    INJECTED_UNTIL.store(crate::log::elapsed_ms() as i64 + ms as i64 + 500, Ordering::Relaxed);
    let _ = std::thread::Builder::new().name("mouse-inject".into()).spawn(move || {
        let (mut sx, mut sy) = (0i64, 0i64);
        for i in 1..=steps {
            let (tx, ty) = (dx * i / steps, dy * i / steps);
            if crate::pc_menu::is_open() {
                crate::pc_menu::mouse(tx - sx, ty - sy, PC_BUTTONS.load(Ordering::Relaxed), 0);
            } else if !crate::input::mouse_motion(tx - sx, ty - sy) {
                MOUSE_DX.fetch_add(tx - sx, Ordering::Relaxed);
                MOUSE_DY.fetch_add(ty - sy, Ordering::Relaxed);
            }
            (sx, sy) = (tx, ty);
            if i < steps {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
    });
}

/// Debug (control `mousebtn <mask> [wheel]`): a PC page's mouse buttons
/// held (bit 0 left, 1 right) and wheel notches, as if the mouse did that.
pub fn inject_mouse_buttons(mask: u32, wheel: i32) {
    if crate::pc_menu::is_open() {
        PC_BUTTONS.store(mask, Ordering::Relaxed);
        crate::pc_menu::mouse(0, 0, mask, wheel);
    } else {
        // (The game's: its menus and bindings.)
        MOUSE_BUTTONS.store(mask, Ordering::Relaxed);
        INJECTED_UNTIL.store(crate::log::elapsed_ms() as i64 + 1000, Ordering::Relaxed);
        if wheel != 0 {
            WHEEL.fetch_add(wheel, Ordering::Relaxed);
        }
    }
}

/// The mouse buttons a PC settings page has seen held (bit 0 left, 1 right).
static PC_BUTTONS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Mouse input is live: captured, or injected motion pending.
pub fn mouse_live() -> bool {
    CAPTURED.load(Ordering::Relaxed) || crate::log::elapsed_ms() as i64 <= INJECTED_UNTIL.load(Ordering::Relaxed)
}

/// Returns a monitor switched for exclusive fullscreen to its desktop mode
/// (any thread; also at exit and after a crash). True if one was switched.
#[cfg(windows)]
pub fn restore_display() -> bool {
    let dev = SWITCHED.lock().take();
    let Some(dev) = dev else { return false };
    unsafe { ChangeDisplaySettingsExW(dev.as_ptr(), std::ptr::null(), std::ptr::null_mut(), 0, std::ptr::null()) };
    crate::info!("display: desktop mode restored");
    true
}

/// Linux keeps the desktop mode (fullscreen is borderless at the resolution
/// the compositor gives): there is nothing to switch back from.
#[cfg(target_os = "linux")]
pub fn restore_display() -> bool {
    false
}

#[cfg(windows)]
const VK_SHIFT: usize = 0x10;
#[cfg(windows)]
const VK_CONTROL: usize = 0x11;
#[cfg(windows)]
const VK_MENU: usize = 0x12;
#[cfg(windows)]
const VK_RETURN: u32 = 0x0D;
#[cfg(windows)]
const VK_F4: u32 = 0x73;
#[cfg(windows)]
const VK_F10: u32 = 0x79;
#[cfg(windows)]
const VK_F11: u32 = 0x7A;

/// The left/right-specific key of a key message (Shift by scan code, Ctrl
/// and Alt by the extended-key flag).
#[cfg(windows)]
fn specific_vk(wp: WPARAM, lp: LPARAM) -> usize {
    let vk = wp & 0xFF;
    let extended = (lp >> 24) & 1 != 0;
    match vk {
        VK_SHIFT => {
            let sc = ((lp >> 16) & 0xFF) as u32;
            let v = unsafe { MapVirtualKeyW(sc, MAPVK_VSC_TO_VK_EX) } as usize;
            if v == 0xA1 { 0xA1 } else { 0xA0 }
        }
        VK_CONTROL => {
            if extended {
                0xA3
            } else {
                0xA2
            }
        }
        VK_MENU => {
            if extended {
                0xA5
            } else {
                0xA4
            }
        }
        v => v,
    }
}

/// Debug (control `key <vk hex> [ms]`): a keyboard key held for `ms`
/// (default 100), as if pressed in the window.
pub fn inject_key(vk: u8, ms: u64) {
    KEYS[vk as usize].store(true, Ordering::Relaxed);
    let _ = std::thread::Builder::new().name("key-inject".into()).spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(ms.max(1)));
        KEYS[vk as usize].store(false, Ordering::Relaxed);
    });
}

/// Stores a key state and keeps the generic modifier (VK_SHIFT/Ctrl/Alt)
/// down while either side is.
fn store_key(vk: u8, down: bool) {
    let vk = vk as usize;
    KEYS[vk].store(down, Ordering::Relaxed);
    let generic = match vk {
        0xA0 | 0xA1 => Some((0x10, 0xA0, 0xA1)),
        0xA2 | 0xA3 => Some((0x11, 0xA2, 0xA3)),
        0xA4 | 0xA5 => Some((0x12, 0xA4, 0xA5)),
        _ => None,
    };
    if let Some((g, l, r)) = generic {
        KEYS[g].store(KEYS[l].load(Ordering::Relaxed) || KEYS[r].load(Ordering::Relaxed), Ordering::Relaxed);
    }
}

/// Records a key message (Windows).
#[cfg(windows)]
fn set_key(wp: WPARAM, lp: LPARAM, down: bool) {
    store_key(specific_vk(wp, lp) as u8, down);
}

fn clear_input() {
    for k in KEYS.iter() {
        k.store(false, Ordering::Relaxed);
    }
    MOUSE_BUTTONS.store(0, Ordering::Relaxed);
    MOUSE_DX.store(0, Ordering::Relaxed);
    MOUSE_DY.store(0, Ordering::Relaxed);
    WHEEL.store(0, Ordering::Relaxed);
}

/// A monitor: its handle, whole area, work area (without the taskbar) and
/// device name (NUL-terminated).
#[cfg(windows)]
struct Monitor {
    handle: windows_sys::Win32::Graphics::Gdi::HMONITOR,
    rect: RECT,
    work: RECT,
    device: Vec<u16>,
}

#[cfg(windows)]
unsafe fn monitor_info(h: windows_sys::Win32::Graphics::Gdi::HMONITOR) -> Option<Monitor> {
    let mut mi: MONITORINFOEXW = unsafe { std::mem::zeroed() };
    mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    if unsafe { GetMonitorInfoW(h, &mut mi as *mut MONITORINFOEXW as *mut MONITORINFO) } == 0 {
        return None;
    }
    let n = mi.szDevice.iter().position(|&c| c == 0).unwrap_or(mi.szDevice.len());
    let mut device = mi.szDevice[..n].to_vec();
    device.push(0);
    Some(Monitor { handle: h, rect: mi.monitorInfo.rcMonitor, work: mi.monitorInfo.rcWork, device })
}

#[cfg(windows)]
unsafe extern "system" fn enum_monitor(h: windows_sys::Win32::Graphics::Gdi::HMONITOR, _dc: windows_sys::Win32::Graphics::Gdi::HDC, _r: *mut RECT, data: LPARAM) -> windows_sys::core::BOOL {
    let v = unsafe { &mut *(data as *mut Vec<windows_sys::Win32::Graphics::Gdi::HMONITOR>) };
    v.push(h);
    1
}

/// The monitor named in settings (a device name such as \\\\.\\DISPLAY2), or
/// the primary one.
#[cfg(windows)]
unsafe fn find_monitor(name: &str) -> Option<Monitor> {
    let mut hs: Vec<windows_sys::Win32::Graphics::Gdi::HMONITOR> = Vec::new();
    unsafe { EnumDisplayMonitors(std::ptr::null_mut(), std::ptr::null(), Some(enum_monitor), &mut hs as *mut Vec<windows_sys::Win32::Graphics::Gdi::HMONITOR> as LPARAM) };
    let all: Vec<Monitor> = hs.into_iter().filter_map(|h| unsafe { monitor_info(h) }).collect();
    let dev = |m: &Monitor| String::from_utf16_lossy(&m.device[..m.device.len() - 1]);
    if !name.eq_ignore_ascii_case("primary") {
        if let Some(i) = all.iter().position(|m| dev(m).eq_ignore_ascii_case(name)) {
            return all.into_iter().nth(i);
        }
        crate::warn!("display: monitor '{name}' not found; using the primary monitor");
    }
    let primary = unsafe { MonitorFromWindow(std::ptr::null_mut(), MONITOR_DEFAULTTOPRIMARY) };
    unsafe { monitor_info(primary) }
}

#[cfg(windows)]
unsafe fn window_monitor(hwnd: HWND) -> Option<Monitor> {
    unsafe { monitor_info(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST)) }
}

#[cfg(windows)]
const WINDOWED_STYLE: windows_sys::Win32::UI::WindowsAndMessaging::WINDOW_STYLE = windows_sys::Win32::UI::WindowsAndMessaging::WS_OVERLAPPEDWINDOW;
#[cfg(windows)]
const FULL_STYLE: windows_sys::Win32::UI::WindowsAndMessaging::WINDOW_STYLE = windows_sys::Win32::UI::WindowsAndMessaging::WS_POPUP;

/// Windows HDR ("advanced color") on the monitor showing the window, and
/// that monitor's SDR content brightness (the white level Windows shows SDR
/// content at, in nits).
pub struct DisplayHdr {
    pub supported: bool,
    pub enabled: bool,
    pub sdr_white: f32,
    /// The monitor's device name (\\.\DISPLAY1).
    pub device: String,
}

#[cfg(windows)]
pub fn display_hdr() -> Option<DisplayHdr> {
    use std::mem::{size_of, zeroed};
    use windows_sys::Win32::Devices::Display::*;
    let w = get()?;
    let m = unsafe { window_monitor(w.hwnd as HWND) }?;
    let device = &m.device[..m.device.len() - 1];
    unsafe {
        let (mut np, mut nm) = (0u32, 0u32);
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm) != 0 {
            return None;
        }
        let mut paths: Vec<DISPLAYCONFIG_PATH_INFO> = vec![zeroed(); np as usize];
        let mut modes: Vec<DISPLAYCONFIG_MODE_INFO> = vec![zeroed(); nm as usize];
        if QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &mut np, paths.as_mut_ptr(), &mut nm, modes.as_mut_ptr(), std::ptr::null_mut()) != 0 {
            return None;
        }
        for p in &paths[..np as usize] {
            let mut src: DISPLAYCONFIG_SOURCE_DEVICE_NAME = zeroed();
            src.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
            src.header.size = size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
            src.header.adapterId = p.sourceInfo.adapterId;
            src.header.id = p.sourceInfo.id;
            if DisplayConfigGetDeviceInfo(&mut src.header) != 0 {
                continue;
            }
            let n = src.viewGdiDeviceName.iter().position(|&c| c == 0).unwrap_or(src.viewGdiDeviceName.len());
            if String::from_utf16_lossy(&src.viewGdiDeviceName[..n]).to_ascii_lowercase() != String::from_utf16_lossy(device).to_ascii_lowercase() {
                continue;
            }
            let mut ac: DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO = zeroed();
            ac.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO;
            ac.header.size = size_of::<DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO>() as u32;
            ac.header.adapterId = p.targetInfo.adapterId;
            ac.header.id = p.targetInfo.id;
            if DisplayConfigGetDeviceInfo(&mut ac.header) != 0 {
                return None;
            }
            let v = ac.Anonymous.value;
            // (SDRWhiteLevel: 1000 = 80 nits.)
            let mut wl: DISPLAYCONFIG_SDR_WHITE_LEVEL = zeroed();
            wl.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL;
            wl.header.size = size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32;
            wl.header.adapterId = p.targetInfo.adapterId;
            wl.header.id = p.targetInfo.id;
            let sdr_white = if DisplayConfigGetDeviceInfo(&mut wl.header) == 0 && wl.SDRWhiteLevel > 0 { wl.SDRWhiteLevel as f32 * 80.0 / 1000.0 } else { 80.0 };
            return Some(DisplayHdr { supported: v & 1 != 0, enabled: v & 2 != 0, sdr_white, device: String::from_utf16_lossy(device) });
        }
    }
    None
}

/// (Linux: no desktop HDR query; HDR10 output only when the title renders PQ
/// or TLG_HDR=force, as with "state unknown" on Windows.)
#[cfg(target_os = "linux")]
pub fn display_hdr() -> Option<DisplayHdr> {
    None
}


/// The default windowed client size on a monitor: settings, else the
/// largest 16:9 area within 3/4 of its work area.
#[cfg(windows)]
fn windowed_client(m: &Monitor) -> (i32, i32) {
    let work = ((m.work.right - m.work.left).max(0) as u32, (m.work.bottom - m.work.top).max(0) as u32);
    let (w, h) = tlg_config::settings::window_size(crate::config::settings(), work);
    (w as i32, h as i32)
}

/// The X root size (the Xinerama span for a multihead server), from the
/// display in `get()` (opened by the ui thread).
#[cfg(target_os = "linux")]
fn root_size() -> Option<(i32, i32)> {
    let w = WINDOW.get()?;
    let d = w.dpy as *mut x11_dl::xlib::Display;
    let x = match Xlib_cached() {
        Some(x) => x,
        None => return None,
    };
    let root = unsafe { (x.XDefaultRootWindow) (d) };
    let mut wa = unsafe { std::mem::zeroed::<x11_dl::xlib::XWindowAttributes>() };
    unsafe { (x.XGetWindowAttributes) (d, root, &mut wa) };
    let mut w = wa.width as i32;
    let mut h = wa.height as i32;
    if let Ok(xin) = x11_dl::xinerama::Xlib::open() {
        let mut n = 0;
        let infos = unsafe { (xin.XineramaQueryScreens) (d, &mut n) };
        if !infos.is_null() && n > 0 {
            let mut x0 = i64::MAX;
            let mut y0 = i64::MAX;
            let mut x1 = i64::MIN;
            let mut y1 = i64::MIN;
            for i in 0..n {
                let info = unsafe { std::ptr::read(infos.add(i as usize) as *const x11_dl::xinerama::XineramaScreenInfo) };
                x0 = x0.min(info.x_org as i64);
                y0 = y0.min(info.y_org as i64);
                x1 = x1.max(info.x_org as i64 + info.width as i64);
                y1 = y1.max(info.y_org as i64 + info.height as i64);
            }
            unsafe { (x.XFree) (infos as *mut _) };
            w = (x1 - x0) as i32;
            h = (y1 - y0) as i32;
        }
    }
    Some((w, h))
}

/// The size the game renders at (fixed when its executable loads; asked
/// once): the setting `render_resolution` (development override
/// TLG_RENDER_SIZE) in the picture's shape (`aspect_ratio`; automatic: the
/// display's), or that shape's largest size within the display - the
/// exclusive mode, the monitor (borderless) or the window's client area
/// (windowed).
pub fn render_size() -> (u32, u32) {
    use tlg_config::settings::{aspect_of, render_size_fixed, render_size_for, render_size_ok};
    let dev = std::env::var("TLG_RENDER_SIZE").ok().and_then(|v| {
        let (w, h) = v.split_once('x')?;
        Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
    });
    if let Some(r) = dev.filter(|&r| render_size_ok(r)) {
        return r;
    }
    let s = crate::config::settings();
    let shape = aspect_of(s);
    #[cfg(windows)]
    let area = match unsafe { find_monitor(&s.monitor) } {
        Some(m) => {
            let full = ((m.rect.right - m.rect.left).max(0) as u32, (m.rect.bottom - m.rect.top).max(0) as u32);
            match s.display_mode {
                DisplayMode::Fullscreen => s.resolution.unwrap_or(full),
                DisplayMode::Borderless => full,
                DisplayMode::Windowed => {
                    let (w, h) = windowed_client(&m);
                    (w as u32, h as u32)
                }
            }
        }
        None => (1920, 1080),
    };
    #[cfg(target_os = "linux")]
    let area = match root_size().map(|(rw, rh)| (rw as u32, rh as u32)) {
        Some(full) => match s.display_mode {
            DisplayMode::Fullscreen => s.resolution.unwrap_or(full),
            DisplayMode::Borderless => full,
            DisplayMode::Windowed => tlg_config::settings::window_size(s, full),
        },
        None => (1920, 1080),
    };
    match s.render_resolution {
        Some(r) => render_size_fixed(r, shape, area),
        None => render_size_for(area.0, area.1, shape),
    }
}
/// The window rect for a client size at the window's DPI.
#[cfg(windows)]
unsafe fn frame_for_client(hwnd: HWND, w: i32, h: i32) -> (i32, i32) {
    let mut r = RECT { left: 0, top: 0, right: w, bottom: h };
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    unsafe { AdjustWindowRectExForDpi(&mut r, WINDOWED_STYLE, 0, 0, dpi) };
    (r.right - r.left, r.bottom - r.top)
}

/// Switches the monitor to the exclusive mode (only what differs from its
/// current mode); false if Windows refused.
#[cfg(windows)]
unsafe fn switch_display(m: &Monitor, mode: (u32, u32, u32)) -> bool {
    let (want_w, want_h, want_hz) = mode;
    if want_w == 0 || want_h == 0 {
        return false;
    }
    let mut dm: DEVMODEW = unsafe { std::mem::zeroed() };
    dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
    if unsafe { EnumDisplaySettingsW(m.device.as_ptr(), ENUM_CURRENT_SETTINGS, &mut dm) } == 0 {
        return false;
    }
    dm.dmPelsWidth = want_w;
    dm.dmPelsHeight = want_h;
    if want_hz != 0 {
        dm.dmDisplayFrequency = want_hz;
    }
    let r = unsafe { ChangeDisplaySettingsW(&mut dm, CDS_TEST) };
    if r != DISP_CHANGE_SUCCESSFUL {
        crate::warn!("display: switching to {want_w}x{want_h} @ {want_hz} Hz failed (CDS_TEST {r}); staying at the desktop mode");
        return false;
    }
    let r = unsafe { ChangeDisplaySettingsW(&mut dm, 0) };
    if r == DISP_CHANGE_SUCCESSFUL {
        crate::info!("display: monitor {} switched to {want_w}x{want_h} @ {want_hz} Hz", String::from_utf16_lossy(&m.device[..m.device.len() - 1]));
        *SWITCHED.lock() = Some(m.device.clone());
        true
    } else {
        crate::warn!("display: switching to {want_w}x{want_h} @ {want_hz} Hz failed ({r}); staying at the desktop mode");
        false
    }
}

/// Puts the window into `mode` (ui thread). (No lock is held across calls
/// that send messages: the window procedure takes the same locks.)
#[cfg(windows)]
unsafe fn apply_mode(hwnd: HWND, mode: DisplayMode) {
    let (was, exclusive) = {
        let d = DISPLAY.lock();
        (d.mode, d.exclusive)
    };
    unsafe {
        if was == DisplayMode::Windowed && mode != DisplayMode::Windowed {
            let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
            GetWindowRect(hwnd, &mut r);
            DISPLAY.lock().windowed = Some(r);
        }
        if was == DisplayMode::Fullscreen && mode != DisplayMode::Fullscreen {
            restore_display();
        }
        let windowed = {
            let mut d = DISPLAY.lock();
            d.mode = mode;
            d.windowed
        };
        match mode {
            DisplayMode::Windowed => {
                SetWindowLongPtrW(hwnd, GWL_STYLE, (WINDOWED_STYLE | WS_VISIBLE) as isize);
                let r = match windowed {
                    Some(r) => r,
                    None => {
                        let m = window_monitor(hwnd).unwrap_or_else(|| find_monitor("primary").expect("a monitor"));
                        let (cw, ch) = windowed_client(&m);
                        let (fw, fh) = frame_for_client(hwnd, cw, ch);
                        let x = m.work.left + ((m.work.right - m.work.left) - fw).max(0) / 2;
                        let y = m.work.top + ((m.work.bottom - m.work.top) - fh).max(0) / 2;
                        RECT { left: x, top: y, right: x + fw, bottom: y + fh }
                    }
                };
                SetWindowPos(hwnd, HWND_NOTOPMOST, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_FRAMECHANGED | SWP_SHOWWINDOW);
            }
            DisplayMode::Borderless | DisplayMode::Fullscreen => {
                let Some(mut m) = window_monitor(hwnd) else { return };
                if mode == DisplayMode::Fullscreen && switch_display(&m, exclusive) {
                    // (The monitor's area changes with its mode.)
                    m = monitor_info(m.handle).unwrap_or(m);
                }
                SetWindowLongPtrW(hwnd, GWL_STYLE, (FULL_STYLE | WS_VISIBLE) as isize);
                let r = m.rect;
                SetWindowPos(hwnd, HWND_TOP, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_FRAMECHANGED | SWP_SHOWWINDOW);
            }
        }
    }
    crate::info!("display: {mode:?}");
    RESIZED.store(true, Ordering::SeqCst);
}

fn mode_name(m: DisplayMode) -> &'static str {
    match m {
        DisplayMode::Windowed => "windowed",
        DisplayMode::Borderless => "borderless",
        DisplayMode::Fullscreen => "fullscreen",
    }
}

/// Alt+Enter / F11: windowed <-> the full-screen mode.
#[cfg(windows)]
unsafe fn toggle_full(hwnd: HWND) {
    let (cur, full) = {
        let d = DISPLAY.lock();
        (d.mode, d.full)
    };
    let next = if cur == DisplayMode::Windowed { full } else { DisplayMode::Windowed };
    unsafe { apply_mode(hwnd, next) };
    crate::config::persist("display_mode", mode_name(next));
}

/// Keeps a full-screen window covering its monitor (after display changes).
#[cfg(windows)]
unsafe fn refit(hwnd: HWND) {
    let mode = DISPLAY.lock().mode;
    if mode == DisplayMode::Windowed {
        return;
    }
    unsafe {
        if let Some(m) = window_monitor(hwnd) {
            let r = m.rect;
            SetWindowPos(hwnd, HWND_TOP, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
        }
    }
    RESIZED.store(true, Ordering::SeqCst);
}

/// Records the windowed client size in settings.txt (after a resize by the user).
#[cfg(windows)]
unsafe fn remember_size(hwnd: HWND) {
    if DISPLAY.lock().mode != DisplayMode::Windowed {
        return;
    }
    let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    unsafe { GetClientRect(hwnd, &mut r) };
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    if w >= 320 && h >= 180 {
        crate::config::persist("window_width", &w.to_string());
        crate::config::persist("window_height", &h.to_string());
    }
}

/// Confines the (hidden) cursor to the client area.
#[cfg(windows)]
unsafe fn clip(hwnd: HWND) {
    let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    unsafe {
        GetClientRect(hwnd, &mut r);
        let mut tl = POINT { x: r.left, y: r.top };
        let mut br = POINT { x: r.right, y: r.bottom };
        ClientToScreen(hwnd, &mut tl);
        ClientToScreen(hwnd, &mut br);
        let screen = RECT { left: tl.x, top: tl.y, right: br.x, bottom: br.y };
        ClipCursor(&screen);
    }
}

/// Captures the mouse: cursor confined to the window, hidden.
#[cfg(windows)]
unsafe fn capture(hwnd: HWND) {
    if CAPTURED.swap(true, Ordering::SeqCst) {
        return;
    }
    unsafe {
        clip(hwnd);
        ShowCursor(0);
    }
    MOUSE_DX.store(0, Ordering::Relaxed);
    MOUSE_DY.store(0, Ordering::Relaxed);
}

/// Frees the mouse again (show the cursor).
#[cfg(windows)]
unsafe fn release() {
    if !CAPTURED.swap(false, Ordering::SeqCst) {
        return;
    }
    unsafe {
        ClipCursor(std::ptr::null());
        ShowCursor(1);
    }
    MOUSE_BUTTONS.store(0, Ordering::Relaxed);
}

/// Raw mouse data (Windows): relative counts straight into the game camera,
/// or kept for the pad read; buttons and the wheel are recorded.
#[cfg(windows)]
unsafe fn raw_input(lp: LPARAM) {
    let mut ri: RAWINPUT = unsafe { std::mem::zeroed() };
    let mut size = std::mem::size_of::<RAWINPUT>() as u32;
    let n = unsafe { GetRawInputData(lp as HRAWINPUT, RID_INPUT, &mut ri as *mut RAWINPUT as *mut _, &mut size, std::mem::size_of::<RAWINPUTHEADER>() as u32) };
    if n == u32::MAX || ri.header.dwType != RIM_TYPEMOUSE || !CAPTURED.load(Ordering::Relaxed) {
        return;
    }
    let m = unsafe { ri.data.mouse };
    let flags = unsafe { m.Anonymous.Anonymous.usButtonFlags } as u32;
    let data = unsafe { m.Anonymous.Anonymous.usButtonData } as i16;
    // (A PC settings page takes the mouse whole: its pointer, buttons, wheel.)
    if crate::pc_menu::is_open() {
        let (dx, dy) = if m.usFlags & 1 == 0 { (m.lLastX as i64, m.lLastY as i64) } else { (0, 0) };
        let mut held = PC_BUTTONS.load(Ordering::Relaxed);
        for b in 0..2 {
            if flags & (1 << (2 * b)) != 0 {
                held |= 1 << b;
            }
            if flags & (2 << (2 * b)) != 0 {
                held &= !(1 << b);
            }
        }
        PC_BUTTONS.store(held, Ordering::Relaxed);
        let wheel = if flags & RI_MOUSE_WHEEL as u32 != 0 { data as i32 / 120 } else { 0 };
        crate::pc_menu::mouse(dx, dy, held, wheel);
        return;
    }
    PC_BUTTONS.store(0, Ordering::Relaxed);
    // (Absolute-position devices such as tablets and remote desktops are not
    // raw counts: MOUSE_MOVE_ABSOLUTE.)
    // (Into the game camera at once - `input::mouse_motion` - or kept for
    // the pad read.)
    if m.usFlags & 1 == 0 && !crate::input::mouse_motion(m.lLastX as i64, m.lLastY as i64) {
        MOUSE_DX.fetch_add(m.lLastX as i64, Ordering::Relaxed);
        MOUSE_DY.fetch_add(m.lLastY as i64, Ordering::Relaxed);
    }
    for b in 0..5 {
        let (down, up) = (1u32 << (2 * b), 2u32 << (2 * b));
        if flags & down != 0 {
            MOUSE_BUTTONS.fetch_or(1 << b, Ordering::Relaxed);
        }
        if flags & up != 0 {
            MOUSE_BUTTONS.fetch_and(!(1 << b), Ordering::Relaxed);
        }
    }
    if flags & RI_MOUSE_WHEEL as u32 != 0 {
        WHEEL.fetch_add(data as i32 / 120, Ordering::Relaxed);
    }
}

#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_CLOSE => {
            CLOSED.store(true, Ordering::SeqCst);
            0
        }
        WM_SIZE => {
            let w = (lp & 0xFFFF) as u32;
            let h = ((lp >> 16) & 0xFFFF) as u32;
            if w > 0 && h > 0 {
                CLIENT_W.store(w, Ordering::Relaxed);
                CLIENT_H.store(h, Ordering::Relaxed);
                RESIZED.store(true, Ordering::SeqCst);
            }
            if CAPTURED.load(Ordering::Relaxed) {
                unsafe { clip(hwnd) };
            }
            0
        }
        WM_MOVE => {
            if CAPTURED.load(Ordering::Relaxed) {
                unsafe { clip(hwnd) };
            }
            0
        }
        WM_EXITSIZEMOVE => {
            unsafe { remember_size(hwnd) };
            0
        }
        WM_GETMINMAXINFO => {
            let mi = unsafe { &mut *(lp as *mut MINMAXINFO) };
            mi.ptMinTrackSize = POINT { x: 320, y: 200 };
            0
        }
        WM_DPICHANGED => {
            // Windows' suggestion keeps the window's size on the new scale.
            if DISPLAY.lock().mode == DisplayMode::Windowed {
                let r = unsafe { &*(lp as *const RECT) };
                unsafe { SetWindowPos(hwnd, std::ptr::null_mut(), r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE) };
            } else {
                unsafe { refit(hwnd) };
            }
            0
        }
        // (Logged: any display mode change while the game runs, ours or a
        // driver's - GitHub issue #4 reported one in borderless.)
        WM_DISPLAYCHANGE => {
            let mode = DISPLAY.lock().mode;
            crate::info!("display: the monitor's mode changed to {}x{} ({} bits per pixel) in {}", lp & 0xFFFF, (lp >> 16) & 0xFFFF, wp, mode_name(mode));
            unsafe { refit(hwnd) };
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        WM_ACTIVATEAPP => {
            // Exclusive fullscreen: the desktop mode while switched away.
            let active = wp != 0;
            if DISPLAY.lock().mode == DisplayMode::Fullscreen {
                if active {
                    unsafe {
                        ShowWindow(hwnd, SW_RESTORE);
                        apply_mode(hwnd, DisplayMode::Fullscreen);
                    }
                } else if restore_display() {
                    unsafe { ShowWindow(hwnd, SW_MINIMIZE) };
                }
            }
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        WM_INPUT => unsafe {
            raw_input(lp);
            DefWindowProcW(hwnd, msg, wp, lp)
        },
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
            // The first click captures the mouse; it is not a game input.
            if !CAPTURED.load(Ordering::Relaxed) && crate::input::mouse_capture_enabled() {
                unsafe { capture(hwnd) };
            }
            0
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let vk = (wp & 0xFF) as u32;
            let alt = (lp >> 29) & 1 != 0;
            let repeat = (lp >> 30) & 1 != 0;
            if vk == RELEASE_KEY.load(Ordering::Relaxed) && CAPTURED.load(Ordering::Relaxed) {
                unsafe { release() };
                return 0;
            }
            // Alt+Enter and F11 switch the display mode (not game input).
            if (vk == VK_RETURN && alt) || vk == VK_F11 {
                if !repeat {
                    unsafe { toggle_full(hwnd) };
                }
                return 0;
            }
            // F10 opens the PC settings (not game input).
            if vk == VK_F10 {
                if !repeat {
                    crate::pc_menu::request_open();
                }
                return 0;
            }
            set_key(wp, lp, true);
            // Alt+F4 still closes the window.
            if msg == WM_SYSKEYDOWN && vk == VK_F4 {
                return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
            }
            0
        }
        WM_KEYUP | WM_SYSKEYUP => {
            set_key(wp, lp, false);
            0
        }
        // (No menu beep for Alt+key combinations.)
        WM_SYSCHAR => 0,
        WM_APP_DISPLAY => {
            match wp {
                0 => unsafe { toggle_full(hwnd) },
                1 => unsafe { apply_mode(hwnd, DisplayMode::Windowed) },
                2 => unsafe { apply_mode(hwnd, DisplayMode::Borderless) },
                _ => unsafe { apply_mode(hwnd, DisplayMode::Fullscreen) },
            }
            0
        }
        WM_ACTIVATE => {
            if wp & 0xFFFF == 0 {
                unsafe { release() };
                clear_input();
            }
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        WM_KILLFOCUS => {
            unsafe { release() };
            clear_input();
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

/// Creates the window on a dedicated thread (in the display mode of the
/// settings) and waits until it exists.
pub fn create(title: &str) -> Result<&'static Window, String> {
    if let Some(w) = WINDOW.get() {
        return Ok(w);
    }
    #[cfg(windows)]
    {
        let (tx, rx) = std::sync::mpsc::channel::<Result<(isize, isize), String>>();
        let title = title.to_string();
        std::thread::Builder::new()
            .name("ui".into())
            .spawn(move || unsafe {
                crate::log::set_thread_name("ui");
                // (Raw mouse input goes from here into the game camera: handled
                // at once even while the GPU threads, above normal, keep cores
                // busy. The thread waits for messages otherwise.)
                {
                    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST};
                    SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
                }
                let s = crate::config::settings();
                {
                    let mut d = DISPLAY.lock();
                    d.full = if s.display_mode == DisplayMode::Fullscreen { DisplayMode::Fullscreen } else { DisplayMode::Borderless };
                    d.exclusive = (s.resolution.map_or(0, |r| r.0), s.resolution.map_or(0, |r| r.1), s.refresh_rate);
                }
                let hinst = GetModuleHandleW(std::ptr::null());
                let class = wide("tlg_window");
                let wc = WNDCLASSEXW {
                    cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                    style: CS_HREDRAW | CS_VREDRAW,
                    lpfnWndProc: Some(wndproc),
                    cbClsExtra: 0,
                    cbWndExtra: 0,
                    hInstance: hinst,
                    // (Resource 1, when the executable has an icon.)
                    hIcon: LoadIconW(hinst, 1 as _),
                    hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
                    hbrBackground: GetStockObject(BLACK_BRUSH) as HBRUSH,
                    lpszMenuName: std::ptr::null(),
                    lpszClassName: class.as_ptr(),
                    hIconSm: std::ptr::null_mut(),
                };
                RegisterClassExW(&wc);
                let Some(m) = find_monitor(&s.monitor) else {
                    let _ = tx.send(Err("no monitor found".into()));
                    return;
                };
                let (cw, ch) = windowed_client(&m);
                let t = wide(&title);
                // Created hidden at the monitor's work area, sized for its DPI below.
                let hwnd = CreateWindowExW(
                    0,
                    class.as_ptr(),
                    t.as_ptr(),
                    WINDOWED_STYLE,
                    m.work.left,
                    m.work.top,
                    cw,
                    ch,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    hinst,
                    std::ptr::null(),
                );
                if hwnd.is_null() {
                    let _ = tx.send(Err("CreateWindowExW failed".into()));
                    return;
                }
                // Raw mouse input (generic desktop page, mouse usage) for this window.
                let dev = RAWINPUTDEVICE { usUsagePage: 1, usUsage: 2, dwFlags: 0, hwndTarget: hwnd };
                if RegisterRawInputDevices(&dev, 1, std::mem::size_of::<RAWINPUTDEVICE>() as u32) == 0 {
                    crate::warn!("raw mouse input unavailable: mouse look disabled");
                }
                let (fw, fh) = frame_for_client(hwnd, cw, ch);
                let x = m.work.left + ((m.work.right - m.work.left) - fw).max(0) / 2;
                let y = m.work.top + ((m.work.bottom - m.work.top) - fh).max(0) / 2;
                SetWindowPos(hwnd, std::ptr::null_mut(), x, y, fw, fh, SWP_NOZORDER | SWP_NOACTIVATE);
                DISPLAY.lock().windowed = Some(RECT { left: x, top: y, right: x + fw, bottom: y + fh });
                crate::info!(
                    "display: monitor {} ({}x{}, DPI {}), windowed client {cw}x{ch}",
                    String::from_utf16_lossy(&m.device[..m.device.len() - 1]),
                    m.rect.right - m.rect.left,
                    m.rect.bottom - m.rect.top,
                    GetDpiForWindow(hwnd)
                );
                apply_mode(hwnd, s.display_mode);
                let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
                GetClientRect(hwnd, &mut r);
                CLIENT_W.store((r.right - r.left).max(1) as u32, Ordering::Relaxed);
                CLIENT_H.store((r.bottom - r.top).max(1) as u32, Ordering::Relaxed);
                ShowWindow(hwnd, SW_SHOW);
                SetForegroundWindow(hwnd);
                let _ = tx.send(Ok((hwnd as isize, hinst as isize)));
                let mut msg: MSG = std::mem::zeroed();
                while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            })
            .map_err(|e| format!("ui thread: {e}"))?;
        let (hwnd, hinstance) = rx.recv().map_err(|e| format!("ui thread died: {e}"))??;
        WINDOW.set(Window { hwnd, hinstance }).ok();
        Ok(WINDOW.get().unwrap())
    }
    #[cfg(target_os = "linux")]
    {
        let (tx, rx) = std::sync::mpsc::channel::<Result<(usize, u64), String>>();
        let title = title.to_string();
        std::thread::Builder::new()
            .name("ui".into())
            .spawn(move || ui_lx(title, tx))
            .map_err(|e| format!("ui thread: {e}"))?;
        let (dpy, xwin) = rx.recv().map_err(|e| format!("ui thread died: {e}"))??;
        WINDOW.set(Window { dpy, xwin }).ok();
        Ok(WINDOW.get().unwrap())
    }
}

/// The ui thread's X display (Linux): a cached dlopen'd Xlib handle.
#[cfg(target_os = "linux")]
fn Xlib_cached() -> Option<&'static x11_dl::xlib::Xlib> {
    // (libX11 loaded once: `Xlib::open` resolves every symbol again.)
    static X: std::sync::OnceLock<Option<x11_dl::xlib::Xlib>> = std::sync::OnceLock::new();
    X.get_or_init(|| x11_dl::xlib::Xlib::open().ok()).as_ref()
}

/// The Linux ui thread: owns the X display connection, creates and maps the
/// window, and pumps events into the shared statics.
#[cfg(target_os = "linux")]
fn ui_lx(title: String, tx: std::sync::mpsc::Sender<Result<(usize, u64), String>>) {
    use x11_dl::xinput2::XInput2;
    use x11_dl::xinput2::XI_RawMotion;
    use x11_dl::xinput2::XI_RawMotionMask;
    use x11_dl::xinput2::XIEventMask;
    use x11_dl::xrandr::Xrandr;
    use x11_dl::xrandr::RRResourceChangeNotifyMask;
    use x11_dl::xlib::*;

    crate::log::set_thread_name("ui");
    // (The Windows ui thread is THREAD_PRIORITY_HIGHEST: the same here, best
    // effort - raw input is handled at once even while the GPU threads, above
    // normal, keep cores busy; the thread sleeps when idle.)
    if unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, -5) } != 0 {
        crate::debug!("setpriority(nice -5) failed ({}): the ui thread runs at the default priority", crate::os::last_error());
    }

    let x = match Xlib_cached() {
        Some(x) => x,
        None => {
            let _ = tx.send(Err("cannot load libX11".into()));
            return;
        }
    };
    unsafe { (x.XInitThreads) () };
    // Raw mouse via XInput2 (relative counts, no pointer acceleration).
    let xi2 = match XInput2::open() {
        Ok(xi2) => Some(xi2),
        Err(_) => {
            crate::warn!("XInput2 unavailable: relative mouse motion is disabled");
            None
        }
    };
    let d = unsafe { (x.XOpenDisplay) (std::ptr::null()) };
    if d.is_null() {
        let _ = tx.send(Err(
            "cannot open the X display (is DISPLAY set and an X or Wayland session running?)".into(),
        ));
        return;
    }
    unsafe {
        (x.XSetErrorHandler) (Some(x_err_handler));
        // Auto-repeat as repeated presses without the release in between
        // (WM_KEYDOWN repeats); handle_key_lx ignores a press of a held key.
        let mut supported = 0;
        (x.XkbSetDetectableAutoRepeat) (d, 1, &mut supported);
        if supported == 0 {
            crate::warn!("X server lacks detectable auto-repeat: held keys flicker");
        }
    }
    let root = unsafe { (x.XDefaultRootWindow) (d) };
    let scr = unsafe { (x.XDefaultScreen) (d) };
    let bg = unsafe { (x.XBlackPixel) (d, scr) };

    let s = crate::config::settings();
    {
        let mut d = DISPLAY.lock();
        d.full = if s.display_mode == DisplayMode::Fullscreen { DisplayMode::Fullscreen } else { DisplayMode::Borderless };
        d.exclusive = (s.resolution.map_or(0, |r| r.0), s.resolution.map_or(0, |r| r.1), s.refresh_rate);
    }

    // A blank cursor, so the game's crosshair is what the player sees.
    let bmp = [0u8]; // all-zero bitmap: a blank (invisible) cursor
    let blank = unsafe { (x.XCreateBitmapFromData) (d, root, bmp.as_ptr() as *const i8, 1, 1) };
    let cursor = if blank != 0 {
        // (XCreatePixmapCursor reads both colours: they must not be null.)
        let mut black: XColor = unsafe { std::mem::zeroed() };
        unsafe { (x.XCreatePixmapCursor) (d, blank, blank, &mut black, &mut black, 0, 0) }
    } else {
        0
    };
    let depth = unsafe { (x.XDefaultDepth) (d, scr) };
    let visual = unsafe { (x.XDefaultVisual) (d, scr) };
    let mut wa = XSetWindowAttributes {
        background_pixmap: 0,
        background_pixel: bg,
        border_pixmap: 0,
        border_pixel: bg,
        bit_gravity: 0,
        win_gravity: 0,
        backing_store: 0,
        backing_planes: 0,
        backing_pixel: 0,
        save_under: 0,
        event_mask: (KeyPressMask | KeyReleaseMask | ButtonPressMask | ButtonReleaseMask | StructureNotifyMask | FocusChangeMask) as libc::c_long,
        do_not_propagate_mask: 0,
        override_redirect: 0,
        colormap: unsafe { (x.XDefaultColormap) (d, scr) },
        cursor: if cursor != 0 { cursor } else { CursorShape as _ },
    };
    let w = unsafe { (x.XCreateWindow) (d, root, 0, 0, 1, 1, 0, depth, InputOutput as _, visual, CWBackPixel | CWColormap | CWEventMask, &mut wa) };
    if w == 0 {
        let _ = tx.send(Err("XCreateWindow failed".into()));
        return;
    }
    if let Ok(c) = std::ffi::CString::new(title.clone()) {
        unsafe { (x.XStoreName) (d, w, c.as_ptr()) };
    }
    {
        let mut hints = unsafe { std::mem::zeroed::<XWMHints>() };
        hints.flags = StateHint;
        hints.input = 1;
        hints.initial_state = 1; // XNormalState (not in x11-dl)
        unsafe { (x.XSetWMHints) (d, w, &mut hints) };
        // Close from the WM: the button sends WM_DELETE_WINDOW (not XKillClient).
        let wm_delete = unsafe { (x.XInternAtom) (d, c"WM_DELETE_WINDOW".as_ptr(), 0) };
        let mut proto = [wm_delete];
        unsafe { (x.XSetWMProtocols) (d, w, proto.as_mut_ptr(), 1) };
        if cursor != 0 {
            unsafe { (x.XDefineCursor) (d, w, cursor) };
        }
    }
    unsafe { (x.XSelectInput) (d, w, KeyPressMask | KeyReleaseMask | ButtonPressMask | ButtonReleaseMask | StructureNotifyMask | FocusChangeMask) };
    // XInput2 raw events on the window (deviceid 0 = all devices, the
    // generic desktop mouse/keyboard). The event base is the extension's
    // first-event code (XInitExtension), carried in the cookie's `extension`
    // field for the GenericEvent it produces.
    let xi_first = xi2.as_ref().map(|_| {
        let base = unsafe { (x.XInitExtension) (d, c"XI".as_ptr()) };
        if base.is_null() {
            None
        } else {
            Some(unsafe { &*base }.major_opcode)
        }
    });
    let mut xi2 = xi2;
    let mut xi_base: i32 = 0;
    match xi_first {
        Some(Some(b)) => {
            xi_base = b;
            // Raw motion only (buttons and the wheel come as core events of
            // the grabbed window). `mask_len` counts bytes: XI_RawMotion is
            // bit 17, in the third. Raw events are delivered to the root
            // window only, and from the master pointer (slaves would repeat
            // every event).
            let mut mask = (XI_RawMotionMask as u32).to_le_bytes();
            let mut em = XIEventMask { deviceid: x11_dl::xinput2::XIAllMasterDevices, mask_len: mask.len() as i32, mask: mask.as_mut_ptr() };
            if let Some(xi2h) = &xi2 {
                let root = unsafe { (x.XDefaultRootWindow) (d) };
                let r = unsafe { (xi2h.XISelectEvents) (d, root, &mut em, 1) };
                if r != 0 {
                    crate::warn!("XInput2: XISelectEvents failed ({r}): relative mouse motion is disabled");
                }
            }
        }
        _ => {
            // (No XI extension, or the libXi open above failed.)
            if xi_first == None && xi2.is_some() {
                crate::warn!("XInput2 unavailable (no XI extension): relative mouse motion is disabled");
            }
            xi2 = None;
        }
    }
    // Xrandr: display changes refit the full-screen window (base = the
    // extension's first-event code).
    let rr = Xrandr::open().ok();
    let rr_first = rr.as_ref().map(|_| {
        let base = unsafe { (x.XInitExtension) (d, c"RANDR".as_ptr()) };
        if base.is_null() {
            None
        } else {
            Some(unsafe { &*base }.major_opcode)
        }
    });
    let mut rr_base: i32 = 0;
    match rr_first {
        Some(Some(b)) => {
            rr_base = b;
            if let Some(rrh) = &rr {
                unsafe { (rrh.XRRSelectInput) (d, w, RRResourceChangeNotifyMask as _) };
            }
        }
        _ => {}
    }

    // Window placement per the settings. (The Linux fullscreen is borderless
    // at the desktop resolution - no Xrandr mode switch here.)
    let (rw, rh) = {
        let root = unsafe { (x.XDefaultRootWindow) (d) };
        let mut wa = unsafe { std::mem::zeroed::<XWindowAttributes>() };
        unsafe { (x.XGetWindowAttributes) (d, root, &mut wa) };
        (wa.width, wa.height)
    };
    match s.display_mode {
        DisplayMode::Windowed => {
            let (cw, ch) = {
                let (rw, rh) = (rw as u32, rh as u32);
                let (w, h) = tlg_config::settings::window_size(crate::config::settings(), (rw, rh));
                (w as i32, h as i32)
            };
            let px = ((rw - cw).max(0)) / 2;
            let py = ((rh - ch).max(0)) / 2;
            unsafe { (x.XMoveResizeWindow) (d, w, px, py, cw as _, ch as _) };
            DISPLAY.lock().windowed = Some((px, py, cw, ch));
            crate::info!("display: windowed client {cw}x{ch} at ({px},{py}) on a {rw}x{rh} root");
            unsafe {
                (x.XMapWindow) (d, w);
                (x.XRaiseWindow) (d, w);
            }
        }
        _ => {
            unsafe {
                (x.XMoveResizeWindow) (d, w, 0, 0, rw as _, rh as _);
                (x.XMapWindow) (d, w);
                (x.XRaiseWindow) (d, w);
            }
            if s.display_mode == DisplayMode::Fullscreen {
                crate::info!("display: fullscreen on Linux is borderless at the desktop resolution ({rw}x{rh}; no Xrandr mode switch)");
            }
            net_wm_state(d, w, true);
            DISPLAY.lock().mode = s.display_mode;
            crate::info!("display: {s:?}");
            RESIZED.store(true, Ordering::SeqCst);
        }
    }
    unsafe { (x.XFlush) (d) };
    {
        let mut wa = unsafe { std::mem::zeroed::<XWindowAttributes>() };
        unsafe { (x.XGetWindowAttributes) (d, w, &mut wa) };
        CLIENT_W.store(wa.width.max(1) as u32, Ordering::Relaxed);
        CLIENT_H.store(wa.height.max(1) as u32, Ordering::Relaxed);
    }
    let _ = tx.send(Ok((d as *const _ as usize, w)));

    // Event loop. (The thread owns the display connection; XInitThreads was
    // called above, so other threads may use Xlib too.)
    let mut ev = std::mem::MaybeUninit::<XEvent>::uninit();
    let ev_ptr = ev.as_mut_ptr();
    'outer: while !CLOSED.load(Ordering::SeqCst) {
        // Display-mode requests from other threads.
        match MODE_REQ.swap(4, Ordering::SeqCst) {
            0 => {
                let (was, full) = {
                    let d = DISPLAY.lock();
                    (d.mode, d.full)
                };
                let next = if was == DisplayMode::Windowed { full } else { DisplayMode::Windowed };
                apply_mode_lx(d, w, next);
                crate::config::persist("display_mode", mode_name(next));
            }
            1 => {
                apply_mode_lx(d, w, DisplayMode::Windowed);
                crate::config::persist("display_mode", "windowed");
            }
            2 => {
                apply_mode_lx(d, w, DisplayMode::Borderless);
                crate::config::persist("display_mode", "borderless");
            }
            3 => {
                apply_mode_lx(d, w, DisplayMode::Fullscreen);
                crate::config::persist("display_mode", "fullscreen");
            }
            _ => {}
        }
        // The server closed (X killed, logout): stop pumping.
        let n = unsafe { (x.XPending) (d) };
        if n < 0 {
            break 'outer;
        }
        if n == 0 {
            std::thread::sleep(std::time::Duration::from_millis(2));
            continue;
        }
        unsafe { (x.XNextEvent) (d, ev_ptr) };
        let ev = unsafe { ev.assume_init() };
        match unsafe { ev.type_ } {
            KeyPress | KeyRelease => {
                let k = unsafe { ev.key };
                let down = unsafe { ev.type_ } == KeyPress;
                handle_key_lx(d, w, k, down);
            }
            ButtonPress | ButtonRelease => {
                let b = unsafe { ev.button };
                let down = unsafe { ev.type_ } == ButtonPress;
                let button = b.button as u32;
                // X buttons: 1 left, 2 middle, 3 right, 4/5 wheel up/down,
                // 6/7 horizontal wheel, 8/9 back/forward. MOUSE_BUTTONS uses
                // the Windows order (left, right, middle, X1, X2) and the
                // wheel counts +1 per notch away from the user, like
                // WHEEL_DELTA.
                let win_bit = match button {
                    1 => Some(0),
                    3 => Some(1),
                    2 => Some(2),
                    8 => Some(3),
                    9 => Some(4),
                    _ => None,
                };
                // (A PC settings page takes the mouse whole: its pointer,
                // left/right buttons, wheel - as `raw_input` on Windows.)
                if CAPTURED.load(Ordering::Relaxed) && crate::pc_menu::is_open() {
                    let mut held = PC_BUTTONS.load(Ordering::Relaxed);
                    let mut wheel = 0;
                    match button {
                        1 | 3 => {
                            let bit = if button == 1 { 1 } else { 2 };
                            if down {
                                held |= bit;
                            } else {
                                held &= !bit;
                            }
                        }
                        4 | 5 if down => wheel = if button == 4 { 1 } else { -1 },
                        _ => {}
                    }
                    PC_BUTTONS.store(held, Ordering::Relaxed);
                    crate::pc_menu::mouse(0, 0, held, wheel);
                    continue;
                }
                PC_BUTTONS.store(0, Ordering::Relaxed);
                if button == 4 || button == 5 {
                    if down {
                        WHEEL.fetch_add(if button == 4 { 1 } else { -1 }, Ordering::Relaxed);
                    }
                } else if let Some(b) = win_bit {
                    let bit = 1u32 << b;
                    if down {
                        MOUSE_BUTTONS.fetch_or(bit, Ordering::Relaxed);
                    } else {
                        MOUSE_BUTTONS.fetch_and(!bit, Ordering::Relaxed);
                    }
                    // The first click captures the mouse; it is not a game
                    // input (the Windows code swallows it too).
                    if down && !CAPTURED.load(Ordering::Relaxed) && crate::input::mouse_capture_enabled() {
                        capture_lx(d, w);
                        MOUSE_BUTTONS.store(0, Ordering::Relaxed);
                    }
                }
            }
            ConfigureNotify => {
                let c = unsafe { ev.configure };
                if c.width > 0 && c.height > 0 {
                    CLIENT_W.store(c.width as u32, Ordering::Relaxed);
                    CLIENT_H.store(c.height as u32, Ordering::Relaxed);
                    RESIZED.store(true, Ordering::SeqCst);
                }
            }
            ClientMessage => {
                let m = unsafe { ev.client_message };
                let wm_delete = unsafe { (x.XInternAtom) (d, c"WM_DELETE_WINDOW".as_ptr(), 0) };
                if m.message_type == wm_delete {
                    CLOSED.store(true, Ordering::SeqCst);
                }
            }
            FocusOut => {
                // Losing focus frees the mouse and the pressed keys.
                release_lx(d);
                clear_input();
            }
            FocusIn => {
                // (Focus regained; the release key still frees the mouse.)
            }
            MapNotify => {
                let mut wa = unsafe { std::mem::zeroed::<XWindowAttributes>() };
                unsafe { (x.XGetWindowAttributes) (d, w, &mut wa) };
                CLIENT_W.store(wa.width.max(1) as u32, Ordering::Relaxed);
                CLIENT_H.store(wa.height.max(1) as u32, Ordering::Relaxed);
                RESIZED.store(true, Ordering::SeqCst);
            }
            GenericEvent => {
                let mut cookie = unsafe { ev.generic_event_cookie };
                if unsafe { (x.XGetEventData) (d, &mut cookie) } == 0 {
                    continue;
                }
                let base = cookie.extension;
                if base == xi_base && base != 0 {
                    // XInput2 raw event (relative motion, buttons).
                    let raw = cookie.data as *const x11_dl::xinput2::XIRawEvent;
                    if !raw.is_null() {
                        let raw = unsafe { &*raw };
                        match raw.evtype {
                            XI_RawMotion => {
                                if CAPTURED.load(Ordering::Relaxed) {
                                    // `raw_values` holds one unaccelerated
                                    // value per bit set in the mask, in bit
                                    // order: axis 0 = x, axis 1 = y.
                                    let vm = raw.valuators.mask;
                                    let has = |i: usize| (i as i32) < raw.valuators.mask_len * 8 && unsafe { *vm.add(i / 8) } & (1 << (i % 8)) != 0;
                                    let mut v = raw.raw_values;
                                    let (mut dx, mut dy) = (0i64, 0i64);
                                    if has(0) {
                                        dx = unsafe { v.read() } as i64;
                                        v = unsafe { v.add(1) };
                                    }
                                    if has(1) {
                                        dy = unsafe { v.read() } as i64;
                                    }
                                    // (Into the game camera at once -
                                    // `input::mouse_motion` - or kept for
                                    // the pad read.)
                                    if crate::pc_menu::is_open() {
                                        if (dx, dy) != (0, 0) {
                                            crate::pc_menu::mouse(dx, dy, PC_BUTTONS.load(Ordering::Relaxed), 0);
                                        }
                                    } else if (dx, dy) != (0, 0) && !crate::input::mouse_motion(dx, dy) {
                                        MOUSE_DX.fetch_add(dx, Ordering::Relaxed);
                                        MOUSE_DY.fetch_add(dy, Ordering::Relaxed);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                } else if base == rr_base && base != 0 {
                    // Xrandr resource change (display configuration
                    // changed): refit the full-screen window, like
                    // Windows' WM_DISPLAYCHANGE.
                    if DISPLAY.lock().mode != DisplayMode::Windowed {
                        let root = unsafe { (x.XDefaultRootWindow) (d) };
                        let mut wa = unsafe { std::mem::zeroed::<XWindowAttributes>() };
                        unsafe { (x.XGetWindowAttributes) (d, root, &mut wa) };
                        unsafe { (x.XMoveResizeWindow) (d, w, 0, 0, wa.width as _, wa.height as _) };
                        CLIENT_W.store(wa.width as u32, Ordering::Relaxed);
                        CLIENT_H.store(wa.height as u32, Ordering::Relaxed);
                        RESIZED.store(true, Ordering::SeqCst);
                    }
                }
                // (Other extensions' events are not ours; the cookie was
                // consumed.)
                unsafe { (x.XFreeEventData) (d, &mut cookie) };
            }
            // (Expose, motion, window management messages: not needed for
            // the game input; the WM handles them.)
            _ => {}
        }
    }
    CLOSED.store(true, Ordering::SeqCst);
    unsafe {
        (x.XUngrabPointer) (d, CurrentTime);
        (x.XCloseDisplay) (d);
    }
}

/// X error handler (Linux): the errors are normal (a destroyed window, a bad
/// grab); keep going - a dead server is seen through XPending.
#[cfg(target_os = "linux")]
unsafe extern "C" fn x_err_handler(_d: *mut x11_dl::xlib::Display, _e: *mut x11_dl::xlib::XErrorEvent) -> i32 {
    0
}

/// Records a key event (Linux): the keysym -> VK state, the release key
/// freeing the mouse, Alt+Enter/F11 switching the display mode.
#[cfg(target_os = "linux")]
fn handle_key_lx(d: *mut x11_dl::xlib::Display, w: x11_dl::xlib::Window, k: x11_dl::xlib::XKeyEvent, down: bool) {
    use x11_dl::xlib::*;
    let Some(x) = Xlib_cached() else { return };
    let mut ks = unsafe { (x.XkbKeycodeToKeysym) (d, k.keycode as u8, 0, 0) };
    // Keypad keys with Num Lock on are digits (VK_NUMPAD0-9, VK_DECIMAL), as
    // on Windows; their first level is the navigation keysym (KP_Home...).
    if k.state & Mod2Mask != 0 && (x11_dl::keysym::XK_KP_Home..=x11_dl::keysym::XK_KP_Delete).contains(&(ks as u32)) {
        let alt = unsafe { (x.XkbKeycodeToKeysym) (d, k.keycode as u8, 0, 1) };
        if alt != 0 {
            ks = alt;
        }
    }
    let Some(vk) = crate::os::linux::keymap::vk_from_keysym(ks as u64) else {
        // (A keysym with no Windows key (dead keys, multi_key...): not game
        // input on this layout.)
        return;
    };
    if down {
        // Auto-repeat: a press of a key already down is a repeat (the
        // Windows code ignores the repeat flag the same way).
        if KEYS[vk as usize].load(Ordering::Relaxed) {
            return;
        }
        // (Alt = Mod1; Super/Meta are not Alt on Windows, so the game sees a
        // plain key unless it is the Alt side.)
        let alt = k.state & (Mod1Mask as u32) != 0;
        if vk as u32 == RELEASE_KEY.load(Ordering::Relaxed) && CAPTURED.load(Ordering::Relaxed) {
            release_lx(d);
            return;
        }
        // F10 opens the PC settings (not game input).
        if vk == 0x79 {
            crate::pc_menu::request_open();
            return;
        }
        // Alt+Enter and F11 switch the display mode (not game input).
        if (vk == 0x0D && alt) || vk == 0x7A {
            let (was, full) = {
                let d = DISPLAY.lock();
                (d.mode, d.full)
            };
            let next = if was == DisplayMode::Windowed { full } else { DisplayMode::Windowed };
            apply_mode_lx(d, w, next);
            crate::config::persist("display_mode", mode_name(next));
            return;
        }
        // Alt+F4 still closes the window.
        if vk == 0x73 && alt {
            let wm_delete = unsafe { (x.XInternAtom) (d, c"WM_DELETE_WINDOW".as_ptr(), 0) };
            let mut m = unsafe { std::mem::zeroed::<XClientMessageEvent>() };
            m.type_ = ClientMessage;
            m.display = d;
            m.window = w;
            m.message_type = wm_delete;
            m.format = 32;
            unsafe { (x.XSendEvent) (d, w, 0, SubstructureNotifyMask, std::ptr::addr_of_mut!(m) as *mut _) };
            return;
        }
    }
    store_key(vk, down);
}

/// Asks the WM to set/unset _NET_WM_STATE_FULLSCREEN (client message to the
/// root window).
#[cfg(target_os = "linux")]
fn net_wm_state(d: *mut x11_dl::xlib::Display, w: x11_dl::xlib::Window, full: bool) {
    use x11_dl::xlib::*;
    let Some(x) = Xlib_cached() else { return };
    let root = unsafe { (x.XDefaultRootWindow) (d) };
    let net_wm_state = unsafe { (x.XInternAtom) (d, c"_NET_WM_STATE".as_ptr(), 0) };
    let state = unsafe { (x.XInternAtom) (d, c"_NET_WM_STATE_FULLSCREEN".as_ptr(), 0) };
    let mut m = unsafe { std::mem::zeroed::<XClientMessageEvent>() };
    m.type_ = ClientMessage;
    m.display = d;
    m.window = w;
    m.message_type = net_wm_state;
    m.format = 32;
    m.data.set_long(0, state as i64);
    m.data.set_long(1, if full { 1 } else { 0 }); // _NET_WM_STATE_ADD / REMOVE
    unsafe { (x.XSendEvent) (d, root, 0, SubstructureNotifyMask | SubstructureRedirectMask, std::ptr::addr_of_mut!(m) as *mut _) };
}

/// Captures the mouse (Linux): pointer grab to the window (relative motion)
/// and the input focus to it.
#[cfg(target_os = "linux")]
fn capture_lx(d: *mut x11_dl::xlib::Display, w: x11_dl::xlib::Window) {
    use x11_dl::xlib::*;
    if CAPTURED.swap(true, Ordering::SeqCst) {
        return;
    }
    let Some(x) = Xlib_cached() else {
        CAPTURED.store(false, Ordering::SeqCst);
        return;
    };
    unsafe {
        // An invisible cursor while captured (Windows hides it with
        // ShowCursor and clips it to the window; here the grab confines it).
        let blank = [0u8; 8];
        let pix = (x.XCreateBitmapFromData)(d, w, blank.as_ptr() as *const _, 8, 8);
        let mut black: XColor = std::mem::zeroed();
        let cursor = (x.XCreatePixmapCursor)(d, pix, pix, &mut black, &mut black, 0, 0);
        (x.XFreePixmap)(d, pix);
        // (Pointer events only: XGrabPointer rejects other masks. The
        // keyboard is not grabbed - Windows does not either - so keys reach
        // the window through the normal focus.)
        let r = (x.XGrabPointer)(d, w, 1, (ButtonPressMask | ButtonReleaseMask | PointerMotionMask) as u32, GrabModeAsync, GrabModeAsync, w, cursor, CurrentTime);
        (x.XFreeCursor)(d, cursor);
        if r != GrabSuccess {
            crate::warn!("mouse capture: XGrabPointer failed ({r})");
            CAPTURED.store(false, Ordering::SeqCst);
            return;
        }
    }
    MOUSE_DX.store(0, Ordering::Relaxed);
    MOUSE_DY.store(0, Ordering::Relaxed);
}

/// Frees the mouse again (Linux).
#[cfg(target_os = "linux")]
fn release_lx(d: *mut x11_dl::xlib::Display) {
    use x11_dl::xlib::*;
    if !CAPTURED.swap(false, Ordering::SeqCst) {
        return;
    }
    let Some(x) = Xlib_cached() else { return };
    unsafe {
        (x.XUngrabPointer) (d, CurrentTime);
        (x.XUngrabKeyboard) (d, CurrentTime);
    }
    MOUSE_BUTTONS.store(0, Ordering::Relaxed);
}

/// Puts the window into `mode` (Linux ui thread): windowed centered on the
/// root, borderless/fullscreen the root area (fullscreen via the WM's
/// _NET_WM_STATE_FULLSCREEN; no Xrandr mode switch).
#[cfg(target_os = "linux")]
fn apply_mode_lx(d: *mut x11_dl::xlib::Display, w: x11_dl::xlib::Window, mode: DisplayMode) {
    use x11_dl::xlib::*;
    let was = DISPLAY.lock().mode;
    let Some(x) = Xlib_cached() else { return };
    unsafe {
        if was == DisplayMode::Windowed && mode != DisplayMode::Windowed {
            let mut wa = std::mem::zeroed::<XWindowAttributes>();
            (x.XGetWindowAttributes) (d, w, &mut wa);
            DISPLAY.lock().windowed = Some((wa.x, wa.y, wa.width, wa.height));
        }
        match mode {
            DisplayMode::Windowed => {
                net_wm_state(d, w, false);
                let (cw, ch) = match DISPLAY.lock().windowed {
                    Some((_, _, w, h)) if w >= 320 && h >= 180 => (w, h),
                    _ => {
                        let root = (x.XDefaultRootWindow) (d);
                        let mut wa = std::mem::zeroed::<XWindowAttributes>();
                        (x.XGetWindowAttributes) (d, root, &mut wa);
                        let (w, h) = tlg_config::settings::window_size(crate::config::settings(), (wa.width as u32, wa.height as u32));
                        (w as i32, h as i32)
                    }
                };
                let root = (x.XDefaultRootWindow) (d);
                let mut wa = std::mem::zeroed::<XWindowAttributes>();
                (x.XGetWindowAttributes) (d, root, &mut wa);
                let px = ((wa.width - cw).max(0)) / 2;
                let py = ((wa.height - ch).max(0)) / 2;
                (x.XMoveResizeWindow) (d, w, px, py, cw as _, ch as _);
                (x.XMapWindow) (d, w);
                (x.XRaiseWindow) (d, w);
                crate::config::persist("window_width", &cw.to_string());
                crate::config::persist("window_height", &ch.to_string());
            }
            DisplayMode::Borderless | DisplayMode::Fullscreen => {
                let root = (x.XDefaultRootWindow) (d);
                let mut wa = std::mem::zeroed::<XWindowAttributes>();
                (x.XGetWindowAttributes) (d, root, &mut wa);
                (x.XMoveResizeWindow) (d, w, 0, 0, wa.width as _, wa.height as _);
                (x.XMapWindow) (d, w);
                (x.XRaiseWindow) (d, w);
                net_wm_state(d, w, mode == DisplayMode::Fullscreen);
                if mode == DisplayMode::Fullscreen {
                    crate::info!("display: fullscreen on Linux is borderless at the desktop resolution ({:?}x{:?}; no Xrandr mode switch)", wa.width, wa.height);
                }
            }
        }
    }
    crate::info!("display: {mode:?}");
    RESIZED.store(true, Ordering::SeqCst);
}
