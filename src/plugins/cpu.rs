//! CPU statistics plugin.
//!
//! Mirrors glances' `cpu` plugin: total CPU usage percentage plus the
//! `user`, `system`, `idle`, and `iowait` mode split. sysinfo exposes CPU
//! usage only as a single busy percentage, so the per-mode split comes from
//! the platform's own counters, diffed between ticks exactly like psutil's
//! `cpu_times_percent`:
//!
//! - **Linux** — the aggregate `cpu` line of `/proc/stat` (ticks per mode).
//!   `user` includes `nice`; `system` includes `irq`+`softirq`; `iowait` is
//!   the kernel's own field.
//! - **macOS** — `host_statistics(HOST_CPU_LOAD_INFO)` (mach ticks: user,
//!   system, idle, nice). `user` includes `nice`. Darwin has no iowait
//!   concept, so it stays 0.
//! - **Windows** — `GetSystemTimes` (user, kernel, idle). No iowait either.
//!
//! The first update has no baseline and reports 0.0 for the split; the
//! one-shot paths double-refresh so even they emit real values.

use std::time::Instant;

use serde_json::{Value, json};

use crate::plugins::Plugin;

/// Tick counters per CPU mode: `[user, nice, system, idle, iowait]`.
/// Monotonic; percentages are computed from deltas between updates.
type CpuTicks = [u64; 5];

/// CPU usage statistics.
pub struct CpuPlugin {
    total: f32,
    user: f32,
    system: f32,
    idle: f32,
    iowait: f32,
    cpucore: usize,
    /// Previous tick sample and when it was taken; `None` until the first
    /// update (or on platforms without a tick source, where the split stays 0.0).
    prev_ticks: Option<(Instant, CpuTicks)>,
}

impl CpuPlugin {
    pub fn new() -> Self {
        Self {
            total: 0.0,
            user: 0.0,
            system: 0.0,
            idle: 0.0,
            iowait: 0.0,
            cpucore: 0,
            prev_ticks: None,
        }
    }
}

impl Default for CpuPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for CpuPlugin {
    fn name(&self) -> &'static str {
        "cpu"
    }

    fn update(&mut self, system: &sysinfo::System) {
        // `global_cpu_usage` is the busy percentage averaged over all logical
        // cores, refreshed by `System::refresh_cpu_usage`. The first reading
        // after construction is 0 until a second refresh establishes a delta.
        // Linux keeps this one, which counts time stolen by other guests;
        // elsewhere the total is the sum of the modes, from one reading.
        if cfg!(target_os = "linux") || self.prev_ticks.is_none() {
            self.total = system.global_cpu_usage();
            self.idle = (100.0 - self.total).max(0.0);
        }
        self.cpucore = system.cpus().len();

        // Per-mode split from the platform tick counters, diffed against the
        // previous update. An update that follows too soon keeps the last
        // split, as sysinfo keeps its total: a handful of ticks says nothing.
        if let Some((at, _)) = self.prev_ticks
            && at.elapsed() < sysinfo::MINIMUM_CPU_UPDATE_INTERVAL
        {
            return;
        }
        if let Some(cur) = read_cpu_ticks() {
            if let Some((_, prev)) = self.prev_ticks {
                let d: Vec<u64> = cur
                    .iter()
                    .zip(prev.iter())
                    .map(|(c, p)| c.saturating_sub(*p))
                    .collect();
                let (user, system, iowait) = split_percent(&d);
                self.user = user;
                self.system = system;
                self.iowait = iowait;
                if !cfg!(target_os = "linux") {
                    self.total = user + system;
                    self.idle = (100.0 - self.total).max(0.0);
                }
            }
            self.prev_ticks = Some((Instant::now(), cur));
        }
    }

    fn stats(&self) -> Value {
        json!({
            "total": round1(self.total),
            "user": round1(self.user),
            "system": round1(self.system),
            "idle": round1(self.idle),
            "iowait": round1(self.iowait),
            "cpucore": self.cpucore,
        })
    }
}

/// Percentages `(user, system, iowait)` from a delta of
/// `[user, nice, system, idle, iowait]` ticks. `user` folds in `nice`
/// (psutil-style display). All 0.0 when no time passed.
fn split_percent(d: &[u64]) -> (f32, f32, f32) {
    let total: u64 = d.iter().sum();
    if total == 0 {
        return (0.0, 0.0, 0.0);
    }
    let pct = |ticks: u64| (ticks as f64 / total as f64 * 100.0) as f32;
    (pct(d[0] + d[1]), pct(d[2]), pct(d[4]))
}

/// Read the current CPU mode tick counters, `None` where unsupported.
#[cfg(target_os = "linux")]
fn read_cpu_ticks() -> Option<CpuTicks> {
    let text = std::fs::read_to_string("/proc/stat").ok()?;
    parse_proc_stat_cpu(&text)
}

/// Parse the aggregate `cpu ` line of `/proc/stat` into
/// `[user, nice, system(+irq+softirq), idle, iowait]` ticks.
///
/// Line layout (Documentation/filesystems/proc.rst):
/// `cpu  user nice system idle iowait irq softirq steal guest guest_nice`.
/// `steal` counts toward none of our buckets (glances shows it separately
/// only on VMs); `guest*` is already included in `user`/`nice` by the kernel.
#[cfg(any(target_os = "linux", test))]
fn parse_proc_stat_cpu(text: &str) -> Option<CpuTicks> {
    let line = text.lines().find(|l| l.starts_with("cpu "))?;
    let mut f = line.split_whitespace().skip(1).map(|v| v.parse::<u64>());
    let mut next = || f.next().and_then(Result::ok);
    let user = next()?;
    let nice = next()?;
    let system = next()?;
    let idle = next()?;
    // Fields beyond idle appeared over kernel history; default 0 when absent.
    let iowait = next().unwrap_or(0);
    let irq = next().unwrap_or(0);
    let softirq = next().unwrap_or(0);
    Some([user, nice, system + irq + softirq, idle, iowait])
}

/// macOS: `host_statistics(HOST_CPU_LOAD_INFO)` — aggregate mach tick
/// counters `[USER, SYSTEM, IDLE, NICE]` (see `mach/machine.h`). Darwin has
/// no iowait bucket.
#[cfg(target_os = "macos")]
fn read_cpu_ticks() -> Option<CpuTicks> {
    use std::os::raw::{c_int, c_uint};

    const HOST_CPU_LOAD_INFO: c_int = 3;
    const CPU_STATE_MAX: usize = 4;
    const KERN_SUCCESS: c_int = 0;

    // SAFETY: the mach host_statistics interface. `mach_host_self` returns a
    // send right that needs no deallocation for this use, and `host_statistics`
    // writes at most `count` u32s into `info` — sized as CPU_STATE_MAX, which
    // is what HOST_CPU_LOAD_INFO returns. Failure is reported by return code,
    // checked at the call.
    #[allow(unsafe_code)]
    unsafe extern "C" {
        fn mach_host_self() -> c_uint;
        fn host_statistics(
            host: c_uint,
            flavor: c_int,
            info: *mut c_int,
            count: *mut c_uint,
        ) -> c_int;
    }

    let mut info = [0u32; CPU_STATE_MAX];
    let mut count = CPU_STATE_MAX as c_uint;
    #[allow(unsafe_code)]
    let kr = unsafe {
        host_statistics(
            mach_host_self(),
            HOST_CPU_LOAD_INFO,
            info.as_mut_ptr().cast::<c_int>(),
            &mut count,
        )
    };
    if kr != KERN_SUCCESS || count < CPU_STATE_MAX as c_uint {
        return None;
    }
    // machine.h ordering: USER=0, SYSTEM=1, IDLE=2, NICE=3.
    Some([
        u64::from(info[0]),
        u64::from(info[3]),
        u64::from(info[1]),
        u64::from(info[2]),
        0,
    ])
}

/// Windows: `GetSystemTimes`, in units of 100 ns. Its kernel time includes the
/// idle time.
#[cfg(windows)]
fn read_cpu_ticks() -> Option<CpuTicks> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetSystemTimes;

    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut idle, mut kernel, mut user) = (zero, zero, zero);
    // SAFETY: three out-pointers to FILETIMEs that live on this stack frame;
    // failure is reported by the return value, checked below.
    #[allow(unsafe_code)]
    let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) };
    if ok == 0 {
        return None;
    }
    let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    let (idle, kernel, user) = (ticks(idle), ticks(kernel), ticks(user));
    Some([user, 0, kernel.saturating_sub(idle), idle, 0])
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn read_cpu_ticks() -> Option<CpuTicks> {
    None
}

/// Round an f32 to one decimal place for stable JSON output.
fn round1(v: f32) -> f64 {
    // Round in f64 space: rounding an f32 and widening it for JSON emission
    // reintroduces representation garbage (96.1_f32 as f64 = 96.09999847…).
    (v as f64 * 10.0).round() / 10.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_is_cpu() {
        assert_eq!(CpuPlugin::new().name(), "cpu");
    }

    #[test]
    fn stats_has_expected_fields() {
        let mut p = CpuPlugin::new();
        let sys = sysinfo::System::new();
        p.update(&sys);
        let s = p.stats();
        assert!(s.is_object());
        for key in ["total", "user", "system", "idle", "iowait", "cpucore"] {
            assert!(s.get(key).is_some(), "missing field: {key}");
        }
        // total + idle should be ~100 (both come from sysinfo global usage).
        let total: f32 = s["total"].as_f64().unwrap() as f32;
        let idle: f32 = s["idle"].as_f64().unwrap() as f32;
        assert!((total + idle - 100.0).abs() < 0.2, "total+idle != 100");
        // cpucore is a non-negative count.
        let cpucore = s["cpucore"].as_u64().unwrap();
        assert!(cpucore <= 1024);
    }

    #[test]
    fn parse_proc_stat_cpu_extracts_aggregate_ticks() {
        let text = "cpu  100 20 30 400 50 6 7 8 0 0\n\
                    cpu0 50 10 15 200 25 3 3 4 0 0\n";
        let ticks = parse_proc_stat_cpu(text).expect("parse");
        // system folds in irq+softirq: 30+6+7.
        assert_eq!(ticks, [100, 20, 43, 400, 50]);
    }

    #[test]
    fn parse_proc_stat_cpu_tolerates_short_lines() {
        // Ancient kernels stop at idle; missing fields default to 0.
        let ticks = parse_proc_stat_cpu("cpu  100 20 30 400\n").expect("parse");
        assert_eq!(ticks, [100, 20, 30, 400, 0]);
        assert!(parse_proc_stat_cpu("intr 12345\n").is_none());
    }

    #[test]
    fn split_percent_computes_mode_shares() {
        // deltas: user=30, nice=10, system=20, idle=30, iowait=10 → total 100.
        let (user, system, iowait) = split_percent(&[30, 10, 20, 30, 10]);
        assert!((user - 40.0).abs() < 0.01, "user+nice = 40%");
        assert!((system - 20.0).abs() < 0.01);
        assert!((iowait - 10.0).abs() < 0.01);
        // No elapsed ticks → all zero, no divide-by-zero.
        assert_eq!(split_percent(&[0, 0, 0, 0, 0]), (0.0, 0.0, 0.0));
    }

    #[test]
    fn an_update_that_follows_at_once_keeps_the_split() {
        let mut p = CpuPlugin::new();
        let sys = sysinfo::System::new();
        p.update(&sys);
        (p.user, p.system) = (12.0, 3.0);
        p.update(&sys);
        assert_eq!((p.user, p.system), (12.0, 3.0), "no window, no new split");
    }

    #[test]
    fn the_modes_add_up_to_the_total() {
        let (mut p, mut sys) = (CpuPlugin::new(), sysinfo::System::new());
        for _ in 0..2 {
            sys.refresh_cpu_usage();
            p.update(&sys);
            std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL * 2);
        }
        let s = p.stats();
        let part = |key: &str| s[key].as_f64().unwrap();
        assert!((part("total") + part("idle") - 100.0).abs() < 0.2, "{s}");
        if !cfg!(target_os = "linux") {
            assert!((part("user") + part("system") - part("total")).abs() < 0.2);
        }
    }

    /// Updates against the live counters must produce a sane split — the
    /// regression here was user/system/iowait hardcoded to 0.0 forever.
    /// The busy window retries: on Apple Silicon, timer coalescing makes
    /// the 100Hz mach tick accounting lumpy enough that a single ~120ms
    /// spin can round to zero ticks (~1-in-6 flake on an M1 Max).
    #[test]
    fn mode_split_is_populated_after_busy_windows() {
        let mut p = CpuPlugin::new();
        let sys = sysinfo::System::new();
        p.update(&sys);
        let mut split_seen = false;
        for _ in 0..10 {
            // Burn a little CPU so the delta window isn't empty.
            let spin = std::time::Instant::now();
            while spin.elapsed() < std::time::Duration::from_millis(120) {
                std::hint::black_box(1u64.wrapping_mul(3));
            }
            p.update(&sys);
            let s = p.stats();
            let user = s["user"].as_f64().unwrap();
            let system = s["system"].as_f64().unwrap();
            let iowait = s["iowait"].as_f64().unwrap();
            for (name, v) in [("user", user), ("system", system), ("iowait", iowait)] {
                assert!((0.0..=100.0).contains(&v), "{name} out of range: {v}");
            }
            if user + system > 0.0 {
                split_seen = true;
                break;
            }
        }
        assert!(
            split_seen,
            "user+system stayed zero across repeated busy windows"
        );
    }
}
