//! Host environment monitor: every report, the machine's CPU load, the CPU's
//! effective performance relative to its nominal clock (laptop power plans and
//! thermal limits throttle it heavily on the development machine), this
//! process's share of the CPU, and the 3D engine utilization of the GPU this
//! process uses, ours and other processes' (another process rendering slows
//! our GPU work), and the ACPI thermal zones' highest temperature and lowest
//! passive limit (whether the clock limits coincide with heat). Timing
//! results are only comparable between runs with similar figures.

#[cfg(windows)]
use windows_sys::Win32::System::Performance::{
    PDH_FMT_COUNTERVALUE, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY, PdhAddEnglishCounterW, PdhCollectQueryData, PdhGetFormattedCounterArrayW, PdhGetFormattedCounterValue,
    PdhOpenQueryW,
};

#[cfg(windows)]
struct Pdh {
    query: PDH_HQUERY,
    load: PDH_HCOUNTER,
    perf: PDH_HCOUNTER,
    /// `GPU Engine(*engtype_3D)`: one instance per process and engine.
    gpu: PDH_HCOUNTER,
    /// `Thermal Zone Information(*)`: temperature (K), passive limit (%).
    temp: PDH_HCOUNTER,
    passive: PDH_HCOUNTER,
}

#[cfg(windows)]
/// The values of all instances of counter `c`.
fn instances(c: PDH_HCOUNTER) -> Vec<f64> {
    let (mut size, mut count) = (0u32, 0u32);
    unsafe { PdhGetFormattedCounterArrayW(c, PDH_FMT_DOUBLE, &mut size, &mut count, std::ptr::null_mut()) };
    if size == 0 {
        return Vec::new();
    }
    let mut buf = vec![0u64; (size as usize).div_ceil(8)];
    let items = buf.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W;
    if unsafe { PdhGetFormattedCounterArrayW(c, PDH_FMT_DOUBLE, &mut size, &mut count, items) } != 0 {
        return Vec::new();
    }
    (0..count as usize).map(|i| unsafe { (*items.add(i)).FmtValue.Anonymous.doubleValue }).collect()
}

// PDH handles are used from the host thread only (under the lock).
#[cfg(windows)]
unsafe impl Send for Pdh {}

#[cfg(windows)]
static STATE: parking_lot::Mutex<Option<(Pdh, u64, std::time::Instant)>> = parking_lot::Mutex::new(None);

#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn process_cpu_100ns() -> u64 {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let z = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut c, mut e, mut k, mut u) = (z, z, z, z);
    unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) };
    let f = |t: FILETIME| ((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64;
    f(k) + f(u)
}

/// 3D engine utilization (percent) of the adapter where this process uses
/// the most, (ours, other processes'); None without the counters. Instance
/// names read `pid_<pid>_luid_<hi>_<lo>_phys_<n>_eng_<n>_engtype_3D`.
#[cfg(windows)]
fn gpu_3d(c: PDH_HCOUNTER) -> Option<(f64, f64)> {
    let (mut size, mut count) = (0u32, 0u32);
    unsafe { PdhGetFormattedCounterArrayW(c, PDH_FMT_DOUBLE, &mut size, &mut count, std::ptr::null_mut()) };
    if size == 0 {
        return None;
    }
    let mut buf = vec![0u64; (size as usize).div_ceil(8)];
    let items = buf.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W;
    if unsafe { PdhGetFormattedCounterArrayW(c, PDH_FMT_DOUBLE, &mut size, &mut count, items) } != 0 {
        return None;
    }
    let me = std::process::id();
    // Per adapter (luid): (ours, others).
    let mut by: std::collections::HashMap<String, (f64, f64)> = std::collections::HashMap::new();
    for i in 0..count as usize {
        let it = unsafe { &*items.add(i) };
        let name = unsafe {
            let mut n = 0;
            while *it.szName.add(n) != 0 {
                n += 1;
            }
            String::from_utf16_lossy(std::slice::from_raw_parts(it.szName, n))
        };
        let v = unsafe { it.FmtValue.Anonymous.doubleValue };
        let mut parts = name.split('_');
        let (Some("pid"), Some(pid)) = (parts.next(), parts.next().and_then(|p| p.parse::<u32>().ok())) else { continue };
        let luid = name.split("_luid_").nth(1).and_then(|r| r.split("_phys").next()).unwrap_or("?").to_string();
        let e = by.entry(luid).or_default();
        if pid == me {
            e.0 += v;
        } else {
            e.1 += v;
        }
    }
    by.into_values().max_by(|a, b| a.0.total_cmp(&b.0))
}

/// Logs one environment line (the first call only primes the counters).
#[cfg(windows)]
pub fn report() {
    let mut g = STATE.lock();
    if g.is_none() {
        let mut q: PDH_HQUERY = unsafe { std::mem::zeroed() };
        if unsafe { PdhOpenQueryW(std::ptr::null(), 0, &mut q) } != 0 {
            return;
        }
        let (mut load, mut perf, mut gpu): (PDH_HCOUNTER, PDH_HCOUNTER, PDH_HCOUNTER) = unsafe { (std::mem::zeroed(), std::mem::zeroed(), std::mem::zeroed()) };
        let (mut temp, mut passive): (PDH_HCOUNTER, PDH_HCOUNTER) = unsafe { (std::mem::zeroed(), std::mem::zeroed()) };
        unsafe {
            PdhAddEnglishCounterW(q, wide(r"\Processor(_Total)\% Processor Time").as_ptr(), 0, &mut load);
            PdhAddEnglishCounterW(q, wide(r"\Processor Information(_Total)\% Processor Performance").as_ptr(), 0, &mut perf);
            PdhAddEnglishCounterW(q, wide(r"\GPU Engine(*engtype_3D)\Utilization Percentage").as_ptr(), 0, &mut gpu);
            PdhAddEnglishCounterW(q, wide(r"\Thermal Zone Information(*)\Temperature").as_ptr(), 0, &mut temp);
            PdhAddEnglishCounterW(q, wide(r"\Thermal Zone Information(*)\% Passive Limit").as_ptr(), 0, &mut passive);
            PdhCollectQueryData(q);
        }
        *g = Some((Pdh { query: q, load, perf, gpu, temp, passive }, process_cpu_100ns(), std::time::Instant::now()));
        return;
    }
    let (pdh, last_cpu, last_t) = g.as_mut().unwrap();
    unsafe { PdhCollectQueryData(pdh.query) };
    let read = |c: PDH_HCOUNTER| -> f64 {
        let mut v: PDH_FMT_COUNTERVALUE = unsafe { std::mem::zeroed() };
        if unsafe { PdhGetFormattedCounterValue(c, PDH_FMT_DOUBLE, std::ptr::null_mut(), &mut v) } == 0 { unsafe { v.Anonymous.doubleValue } } else { f64::NAN }
    };
    let (load, perf) = (read(pdh.load), read(pdh.perf));
    let gpu = gpu_3d(pdh.gpu).map(|(o, x)| format!(", GPU 3D engine: this process {o:.0}%, others {x:.0}%")).unwrap_or_default();
    let (temps, limits) = (instances(pdh.temp), instances(pdh.passive));
    let thermal = match (temps.iter().copied().reduce(f64::max), limits.iter().copied().reduce(f64::min)) {
        (Some(t), Some(l)) => format!(", thermal zone {:.0} C (passive limit {l:.0}%)", t - 273.15),
        (Some(t), None) => format!(", thermal zone {:.0} C", t - 273.15),
        _ => String::new(),
    };
    let cpu = process_cpu_100ns();
    let dt = last_t.elapsed().as_secs_f64().max(1e-3);
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1) as f64;
    let ours = (cpu - *last_cpu) as f64 / 1e7 / dt / cores * 100.0;
    *last_cpu = cpu;
    *last_t = std::time::Instant::now();
    crate::info!("env: machine CPU load {load:.0}%, CPU performance {perf:.0}% of nominal, this process {ours:.0}% of {cores} logical CPUs{gpu}{thermal}");
}

/// Linux environment state: previous machine CPU total jiffies and process
/// CPU jiffies (from /proc), the timestamp of the last sample, and whether
/// this is the first report (CPU performance / GPU utilization note).
#[cfg(target_os = "linux")]
struct EnvState {
    last_proc: u64,
    last_self: u64,
    last_time: std::time::Instant,
    first: bool,
}
#[cfg(target_os = "linux")]
static STATE_L: parking_lot::Mutex<Option<EnvState>> = parking_lot::Mutex::new(None);

/// The machine's total CPU jiffies (user + all other fields of the first
/// `cpu ` line of /proc/stat).
#[cfg(target_os = "linux")]
fn proc_stat_cpu() -> Option<u64> {
    let s = std::fs::read_to_string("/proc/stat").ok()?;
    let line = s.lines().find(|l| l.starts_with("cpu "))?;
    let f: Vec<u64> = line.split_whitespace().skip(1).filter_map(|v| v.parse().ok()).collect();
    Some(f.iter().sum())
}
/// This process's utime + stime, in clock ticks (/proc/self/stat fields 14/15).
#[cfg(target_os = "linux")]
fn self_cpu_ticks() -> Option<u64> {
    let s = std::fs::read_to_string("/proc/self/stat").ok()?;
    // Skip past the comm field (which may contain spaces/parens); the fields
    // after it are space-separated, utime/stime at offsets 11/12.
    let close = s.rfind(')')?;
    let rest: Vec<u64> = s[close + 1..].split_whitespace().filter_map(|v| v.parse().ok()).collect();
    Some(rest.get(11).copied().unwrap_or(0) + rest.get(12).copied().unwrap_or(0))
}
/// The highest temperature (C) across /sys/class/thermal/thermal_zone*/temp.
#[cfg(target_os = "linux")]
fn thermal_max_c() -> Option<f64> {
    let rd = std::fs::read_dir("/sys/class/thermal").ok()?;
    let mut best: Option<f64> = None;
    for e in rd.flatten() {
        if !e.file_name().to_string_lossy().starts_with("thermal_zone") {
            continue;
        }
        let t = std::fs::read_to_string(e.path().join("temp")).ok()?;
        if let Ok(millideg) = t.trim().parse::<f64>() {
            best = Some(best.map_or(millideg / 1000.0, |b| b.max(millideg / 1000.0)));
        }
    }
    best
}

/// Logs one environment line (the first call only primes the counters).
/// Machine CPU load (/proc/stat since the last report) and this process's
/// share (/proc/self/stat utime+stime, /100 HZ); the highest thermal-zone
/// temperature from /sys. CPU effective performance and GPU 3D utilization
/// have no Linux analogue and are omitted (noted on the first line).
#[cfg(target_os = "linux")]
pub fn report() {
    let mut g = STATE_L.lock();
    if g.is_none() {
        *g = Some(EnvState { last_proc: 0, last_self: 0, last_time: std::time::Instant::now(), first: true });
        return;
    }
    let st = g.as_mut().unwrap();
    let dt = st.last_time.elapsed().as_secs_f64().max(1e-3);
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1) as f64;
    // Machine load: total CPU jiffies / (cores * 100) over the interval.
    let load = match proc_stat_cpu() {
        Some(t) => {
            let dj = t.saturating_sub(st.last_proc) as f64;
            st.last_proc = t;
            dj / (cores * 100.0) / dt * 100.0
        }
        None => f64::NAN,
    };
    // This process: (utime+stime) ticks / 100 HZ over the interval.
    let ours = match self_cpu_ticks() {
        Some(t) => {
            let dj = t.saturating_sub(st.last_self) as f64 / 100.0;
            st.last_self = t;
            dj / dt / cores * 100.0
        }
        None => f64::NAN,
    };
    let thermal = thermal_max_c().map(|t| format!(", thermal zone {t:.0} C")).unwrap_or_default();
    let note = if st.first { " (CPU effective performance and GPU 3D utilization: unavailable on Linux)" } else { "" };
    crate::info!("env: machine CPU load {load:.0}%, this process {ours:.0}% of {cores} logical CPUs{thermal}{note}");
    st.last_time = std::time::Instant::now();
    st.first = false;
}
