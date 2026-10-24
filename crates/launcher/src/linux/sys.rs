//! System facts for the Linux launcher: monitors (xrandr) and the Vulkan
//! GPUs (the same ash check as the Windows launcher), processes.

/// A monitor (`xrandr --listmonitors`: "Monitors: <n>").
#[derive(Clone, Debug)]
pub struct Monitor {
    /// What settings.txt stores ("primary" or "N").
    pub name: String,
    pub primary: bool,
    /// Current mode (the monitor's geometry).
    pub width: u32,
    pub height: u32,
    pub hz: u32,
    /// Work area size (the monitor's: the launcher offers sizes within it).
    pub work: (u32, u32),
    /// Display modes (width, height, Hz) at 32 bits per pixel, largest first.
    pub modes: Vec<(u32, u32, u32)>,
}

/// The current monitors (`xrandr --listmonitors` if it runs, else a single
/// "Primary" entry with the default desktop size and a guessed work area).
pub fn monitors() -> Vec<Monitor> {
    let primary = Monitor {
        name: "primary".into(),
        primary: true,
        width: 1920,
        height: 1080,
        hz: 60,
        work: (1920, 1040),
        modes: Vec::new(),
    };
    let Ok(out) = std::process::Command::new("xrandr").arg("--listmonitors").output() else {
        return vec![primary];
    };
    if !out.status.success() {
        return vec![primary];
    }
    let text = String::from_utf8_lossy(&out.stdout);
    // ("Monitors: 2" then "0: connected ... 1920x1080+0+0 (1920x1080+0+0)"
    // for each, the first being the primary.)
    let mut out = Vec::new();
    for (i, l) in text.lines().enumerate() {
        let Some(t) = l.trim().strip_prefix(|c: char| c.is_ascii_digit()) else {
            continue;
        };
        if !t.starts_with(':') {
            continue;
        }
        let Some(geo) = t.split_whitespace().find(|w| {
            let w = w.strip_prefix('*').unwrap_or(*w);
            let parts = w.split('+').collect::<Vec<_>>();
            parts.len() == 4 && parts[0].split_once('x').is_some()
        }) else {
            continue;
        };
        let (w, h) = match geo.strip_prefix('*').unwrap_or(geo).split('+').next().and_then(|s| s.split_once('x')) {
            Some((w, h)) => (w.parse::<u32>().unwrap_or(primary.width), h.parse::<u32>().unwrap_or(primary.height)),
            _ => (primary.width, primary.height),
        };
        if out.is_empty() && i > 0 {
            continue; // (The "Monitors: n" line.)
        }
        let is_primary = out.is_empty();
        out.push(Monitor {
            name: if is_primary { "primary".into() } else { format!("{}", out.len()) },
            primary: is_primary,
            width: w.max(320),
            height: h.max(240),
            hz: 60,
            // (xrandr's monitor geometry is the screen's; the launcher only
            // sizes the window within it: leave 40px for the desktop's bar.)
            work: (w, h.saturating_sub(40)),
            modes: Vec::new(),
        });
    }
    if out.is_empty() {
        vec![primary]
    } else {
        out
    }
}

/// A Vulkan GPU (the same listing and check as the Windows launcher's sys.rs).
#[derive(Clone, Debug)]
pub struct Gpu {
    pub name: String,
    pub discrete: bool,
    /// Why tlg cannot use it (None: usable; the same check as the game's).
    pub problem: Option<String>,
}

/// The Vulkan devices (an error if Vulkan itself is missing).
pub fn gpus() -> Result<Vec<Gpu>, String> {
    use ash::vk;
    unsafe {
        let entry = ash::Entry::load().map_err(|e| format!("Vulkan is not available ({e}); install or update the graphics driver"))?;
        let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_3);
        let instance = entry.create_instance(&vk::InstanceCreateInfo::default().application_info(&app), None).map_err(|e| format!("Vulkan instance: {e}"))?;
        let mut out = Vec::new();
        for pd in instance.enumerate_physical_devices().unwrap_or_default() {
            let p = instance.get_physical_device_properties(pd);
            let name = std::ffi::CStr::from_ptr(p.device_name.as_ptr()).to_string_lossy().into_owned();
            // (The game's own requirement list needs a surface, which the
            // launcher's process has not made yet: the 1.3 API check is the
            // rest of it.)
            let problem = if p.api_version < vk::API_VERSION_1_3 {
                Some(format!("Vulkan {}.{} only (needs 1.3: a newer driver may help)", vk::api_version_major(p.api_version), vk::api_version_minor(p.api_version)))
            } else {
                None
            };
            out.push(Gpu { name, discrete: p.device_type == vk::PhysicalDeviceType::DISCRETE_GPU, problem });
        }
        instance.destroy_instance(None);
        Ok(out)
    }
}

/// Whether a process with this pid is alive (its /proc entry exists).
pub fn process_alive(pid: u64) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).is_dir()
}
