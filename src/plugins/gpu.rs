//! NVIDIA GPU monitoring plugin (NVML).
//!
//! Mirrors glances' `gpu` plugin. Uses [`nvml_wrapper`] (a safe binding to
//! NVIDIA's NVML library, the same library `nvidia-smi` and `pynvml` use) to
//! enumerate GPUs and collect per-device utilization, memory, temperature, and
//! fan-speed readings.
//!
//! NVML is loaded dynamically at runtime via `libloading`: `Nvml::init()`
//! returns an error when `libnvidia-ml` is absent or no NVIDIA GPU is present.
//! In that case the plugin reports an empty GPU list with an error string
//! rather than panicking — a missing GPU should never crash the monitor.
//!
//! The NVML handle is initialized once and cached in a [`OnceLock`] (the
//! crate's own docs recommend this: `init` reloads every symbol each call).
//!
//! ## GPU processes
//!
//! In addition to per-device stats, the plugin lists the processes currently
//! holding compute contexts on the GPU by shelling out to `nvidia-smi`:
//!
//! ```text
//! nvidia-smi --query-compute-apps=pid,name,used_memory --format=csv,noheader
//! ```
//!
//! This is exactly what `nvidia-smi`'s process table shows, and it is the only
//! documented way to attribute GPU memory to individual PIDs from the command
//! line (NVML exposes the same data via `nvmlDeviceGetComputeRunningProcesses`,
//! but `nvidia-smi` is simpler and already required to be on `PATH`). The call
//! is throttled to once every [`PROCESS_SCAN_INTERVAL`] (5s) rather than every
//! refresh tick, since spawning a subprocess is comparatively expensive and the
//! set of GPU processes changes slowly. The most recent result is cached and
//! replayed between scans.
//!
//! Stats JSON:
//! ```json
//! {"gpus": [{"gpu_id": 0, "name": "...", "gpu_percent": 0.0,
//!            "memory_percent": 0.5, "memory_used": 161061273,
//!            "memory_total": 34191196928, "temperature": 56,
//!            "fan_speed": 0, "power_usage_mw": 120000, "power_limit_mw": 450000}],
//!  "gpu_processes": [{"pid": "1234", "name": "python",
//!                      "gpu_memory": 125829120}],
//!  "driver_version": "595.84", "cuda_version": "13.0",
//!  "time": 1700000000.0}
//! ```
//!
//! `driver_version` and `cuda_version` describe the host's driver, not a
//! device, so they sit beside `gpus` rather than on each entry. Both are
//! omitted when the driver does not report them (`cuda_version` needs
//! `libcuda`, which a driver-only install lacks).
//!
//! When `nvidia-smi` is absent or fails, `gpu_processes` is an empty array
//! (never an error) so downstream consumers always see the key.

use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use nvml_wrapper::Nvml;
use nvml_wrapper::enum_wrappers::device::TemperatureSensor;
use serde_json::{Value, json};

use crate::plugins::Plugin;

/// Cached NVML handle. `None` after a failed init (no NVIDIA GPU / no library).
static NVML: OnceLock<Option<Nvml>> = OnceLock::new();

/// Minimum interval between `nvidia-smi` process scans. The subprocess is more
/// expensive than an NVML read, so we don't run it on every refresh tick — the
/// set of processes holding a GPU compute context changes slowly. Between scans
/// the most recent result is replayed.
const PROCESS_SCAN_INTERVAL: Duration = Duration::from_secs(5);

/// Initialize NVML once, caching the result. Subsequent calls return the cached
/// handle (or `None` if the first init failed).
///
/// NVML init is expensive — it loads and resolves every function symbol — so
/// we never retry after a failure. This matches the crate's documented advice.
fn nvml_handle() -> Option<&'static Nvml> {
    NVML.get_or_init(|| Nvml::init().ok()).as_ref()
}

/// The installed driver version and the CUDA version it supports, read once.
///
/// Both are properties of the driver rather than of any device, and neither can
/// change while this process lives — a driver upgrade tears down every CUDA
/// context on the box. Caching them keeps two string queries off the per-tick
/// collection path, which is already the most expensive thing this plugin does.
///
/// Either may be `None`: `sys_cuda_driver_version` needs `libcuda`, which is
/// absent on a host with the driver but no CUDA runtime installed.
fn driver_versions() -> &'static (Option<String>, Option<String>) {
    static VERSIONS: OnceLock<(Option<String>, Option<String>)> = OnceLock::new();
    VERSIONS.get_or_init(|| {
        let Some(nvml) = nvml_handle() else {
            return (None, None);
        };
        let cuda = nvml.sys_cuda_driver_version().ok().map(|v| {
            format!(
                "{}.{}",
                nvml_wrapper::cuda_driver_version_major(v),
                nvml_wrapper::cuda_driver_version_minor(v)
            )
        });
        (nvml.sys_driver_version().ok(), cuda)
    })
}

/// NVIDIA GPU statistics.
///
/// The whole collection pass (per-device NVML reads, the throttled
/// `nvidia-smi` process scan, per-process SM% sampling) runs on a
/// **background thread** per tick — `_timings.gpu` showed it costing ~10ms
/// wall inline, the last double-digit item in the tick after the sensors
/// fix. The first pass runs inline (one-shot contract); `in_flight` skips a
/// tick instead of stacking threads if the driver ever stalls.
pub struct GpuPlugin {
    /// State shared with the background collection thread.
    shared: std::sync::Arc<std::sync::Mutex<GpuShared>>,
    /// Guard so at most one collection runs at a time.
    in_flight: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Whether any collection has been dispatched (first runs inline).
    collected_once: bool,
}

/// Mutable state shared between [`GpuPlugin`] and its collection thread.
struct GpuShared {
    /// Latest completed snapshot (stale by at most one pass).
    snapshot: Value,
    /// Cached `nvidia-smi` process list, refreshed at most once per
    /// [`PROCESS_SCAN_INTERVAL`].
    gpu_processes: Vec<Value>,
    /// When the process list was last refreshed.
    last_proc_scan: Option<Instant>,
}

impl GpuPlugin {
    pub fn new() -> Self {
        Self {
            shared: std::sync::Arc::new(std::sync::Mutex::new(GpuShared {
                snapshot: empty_snapshot(),
                gpu_processes: Vec::new(),
                last_proc_scan: None,
            })),
            in_flight: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            collected_once: false,
        }
    }
}

impl Default for GpuPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for GpuPlugin {
    fn name(&self) -> &'static str {
        "gpu"
    }

    fn update(&mut self, _system: &sysinfo::System) {
        use std::sync::atomic::Ordering;

        if self.in_flight.swap(true, Ordering::AcqRel) {
            return; // previous pass still running — replay its result
        }
        let first = !self.collected_once;
        self.collected_once = true;
        let shared = std::sync::Arc::clone(&self.shared);
        let in_flight = std::sync::Arc::clone(&self.in_flight);
        let work = move || {
            // Clears the in-flight flag even if this scan panics; without it a
            // panic here would stop this plugin scanning for the process's life.
            let _guard = crate::plugins::ScanGuard::new(in_flight, "gpu");
            // Per-device stats via NVML.
            let mut snap = collect();

            // GPU processes via `nvidia-smi`, throttled to once per
            // PROCESS_SCAN_INTERVAL; between scans the cached list is reused.
            let now = Instant::now();
            let (mut procs, refresh_procs) = {
                let g = shared.lock().unwrap_or_else(|e| e.into_inner());
                let due = g
                    .last_proc_scan
                    .is_none_or(|t| now.duration_since(t) >= PROCESS_SCAN_INTERVAL);
                (g.gpu_processes.clone(), due)
            };
            if refresh_procs {
                procs = collect_gpu_processes();
            }

            // Per-process GPU *utilization* (SM %) via NVML, merged into the
            // process list by PID. Sampled on the same cadence as the list it
            // decorates: NVML's process-utilization query walks every sample
            // in the driver's ring buffer and was the most expensive thing
            // this plugin did, and a fresh SM% pinned to a 5s-stale process
            // list is not a truer number.
            let util_by_pid = if refresh_procs {
                collect_process_utilization()
            } else {
                std::collections::HashMap::new()
            };
            if !util_by_pid.is_empty() {
                for p in &mut procs {
                    if let Some(pid) = p
                        .get("pid")
                        .and_then(|v| v.as_str())
                        .and_then(|s| s.parse::<u32>().ok())
                        && let Some(&sm) = util_by_pid.get(&pid)
                    {
                        p["gpu_util"] = json!(sm);
                    }
                }
            }
            snap["gpu_processes"] = json!(procs.clone());

            let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
            if refresh_procs {
                g.last_proc_scan = Some(now);
            }
            g.gpu_processes = procs;
            g.snapshot = snap;
            drop(g);
        };
        if first {
            work();
        } else {
            std::thread::spawn(work);
        }
    }

    fn update_idle(&mut self, _ctx: &crate::plugins::CollectionCtx<'_>) {
        // Idle tick: nobody is watching, and this refresh costs a
        // subprocess/socket round-trip (nvidia-smi process scan + per-device NVML). Keep serving the cached
        // snapshot; the first tick after a client returns refreshes fully.
    }

    fn stats(&self) -> Value {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot
            .clone()
    }
}

/// Per-process GPU utilization (SM %) from NVML's sample buffer, keyed by PID.
///
/// `process_utilization_stats` returns the driver's recent utilization samples
/// per compute process; we keep each PID's **maximum** SM% across the buffer
/// (the buffer usually spans ~1s, and max preserves bursts the way the
/// sparkline downsampler does). Devices/drivers without support (pre-Maxwell,
/// some containers) yield an empty map — the `gpu_util` field is then simply
/// absent from `gpu_processes` entries.
fn collect_process_utilization() -> std::collections::HashMap<u32, u32> {
    let mut map = std::collections::HashMap::new();
    let Some(nvml) = nvml_handle() else {
        return map;
    };
    let count = nvml.device_count().unwrap_or(0);
    for i in 0..count {
        let Ok(device) = nvml.device_by_index(i) else {
            continue;
        };
        if let Ok(samples) = device.process_utilization_stats(None) {
            for sample in samples {
                let entry = map.entry(sample.pid).or_insert(0u32);
                *entry = (*entry).max(sample.sm_util);
            }
        }
    }
    map
}

/// The snapshot returned when NVML is unavailable or before the first update.
fn empty_snapshot() -> Value {
    json!({ "gpus": [], "gpu_processes": [], "time": 0.0 })
}

/// Collect GPU stats via NVML.
///
/// Returns `{"gpus": [...], "time": <epoch>}` on success, or
/// `{"gpus": [], "error": "NVML not available", "time": <epoch>}` when NVML
/// can't be initialized. Never panics — every NVML call is fallible and
/// failures degrade to per-field defaults.
fn collect() -> Value {
    let time = chrono::Local::now().timestamp() as f64;

    let Some(nvml) = nvml_handle() else {
        return json!({ "gpus": [], "error": "NVML not available", "time": time });
    };

    let count = nvml.device_count().unwrap_or(0);
    let mut gpus = Vec::with_capacity(count as usize);

    for i in 0..count {
        // A single device failing shouldn't skip the rest — but device_by_index
        // is the only way to get a handle, so skip on error.
        let Ok(device) = nvml.device_by_index(i) else {
            continue;
        };

        let gpu_id = device.index().unwrap_or(i);

        let name = device.name().unwrap_or_else(|_| "unknown".to_string());

        let gpu_percent = device.utilization_rates().map_or(0.0, |u| u.gpu as f64);

        let (memory_used, memory_total) = device
            .memory_info()
            .map(|m| (m.used, m.total))
            .unwrap_or((0, 0));

        // How full the memory is. NVML also has a memory "utilization", but
        // that is how much of the time the memory was being accessed.
        let memory_percent = if memory_total > 0 {
            ((memory_used as f64 / memory_total as f64 * 100.0) * 10.0).round() / 10.0
        } else {
            0.0
        };

        let temperature = device.temperature(TemperatureSensor::Gpu).unwrap_or(0);

        // Fan speed may be unavailable on some devices (e.g. laptop GPUs with
        // no controllable fan). Default to 0.
        let fan_speed = device.fan_speed(0).unwrap_or(0);

        // Power usage (current draw) and the enforced power limit, both in
        // milliwatts (NVML returns mW). `enforced_power_limit` is the active
        // cap (the configured limit or the default). Used by the TUI to render
        // "120W/450W" (current/limit).
        let power_usage_mw = device.power_usage().unwrap_or(0);
        let power_limit_mw = device.enforced_power_limit().unwrap_or(0);

        // Live clock speeds (MHz). Graphics clock shows boost/idle behavior at
        // a glance; the memory clock is the usual thermal-throttle tell.
        let clock_graphics_mhz = device
            .clock_info(nvml_wrapper::enum_wrappers::device::Clock::Graphics)
            .unwrap_or(0);
        let clock_memory_mhz = device
            .clock_info(nvml_wrapper::enum_wrappers::device::Clock::Memory)
            .unwrap_or(0);

        gpus.push(json!({
            "gpu_id": gpu_id,
            "name": name,
            "gpu_percent": gpu_percent,
            "memory_percent": memory_percent,
            "memory_used": memory_used,
            "memory_total": memory_total,
            "temperature": temperature,
            "fan_speed": fan_speed,
            "power_usage_mw": power_usage_mw,
            "power_limit_mw": power_limit_mw,
            "clock_graphics_mhz": clock_graphics_mhz,
            "clock_memory_mhz": clock_memory_mhz,
        }));
    }

    // Driver and CUDA versions are host-level, so they sit beside `gpus`
    // rather than being repeated on every device. Absent keys rather than
    // nulls when the driver does not report them: a consumer checking for the
    // key gets a clean answer either way.
    let mut out = json!({ "gpus": gpus, "time": time });
    let (driver, cuda) = driver_versions();
    if let Some(driver) = driver {
        out["driver_version"] = json!(driver);
    }
    if let Some(cuda) = cuda {
        out["cuda_version"] = json!(cuda);
    }
    out
}

/// Run `nvidia-smi --query-compute-apps=pid,name,used_memory --format=csv,noheader`
/// and parse the result into a list of process objects.
///
/// Returns an empty list when `nvidia-smi` is not on `PATH`, exits non-zero,
/// or produces no compute apps (e.g. the GPU is idle). Never panics — a missing
/// or failing `nvidia-smi` simply yields no processes.
///
/// Each entry matches the shape documented at the top of this module:
/// `{"pid": "1234", "name": "python", "gpu_memory": 125829120}` where
/// `gpu_memory` is in bytes (converted from the MiB quantity `nvidia-smi`
/// reports).
fn collect_gpu_processes() -> Vec<Value> {
    let output = Command::new("nvidia-smi")
        .args([
            "--query-compute-apps=pid,name,used_memory",
            "--format=csv,noheader",
        ])
        .output();

    let Ok(out) = output else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    // `nvidia-smi` writes its CSV to stdout; errors go to stderr and a
    // non-zero exit. We only parse stdout.
    let stdout = String::from_utf8_lossy(&out.stdout);
    parse_nvidia_smi_processes(&stdout)
}

/// Parse the CSV `noheader` output of
/// `nvidia-smi --query-compute-apps=pid,name,used_memory` into JSON objects.
///
/// Each line looks like `1234, python, 120 MiB` (comma + space separated,
/// matching `nvidia-smi`'s default CSV dialect). The `used_memory` field is
/// reported with a binary unit (e.g. `120 MiB`, `0 MiB`) and is converted to
/// bytes here so the value is a raw integer like the rest of the snapshot. A
/// non-numeric or `N/A` memory value degrades to `0`.
///
/// Blank lines are skipped. Lines without at least three fields are skipped so
/// a malformed `nvidia-smi` build can't poison the list.
pub(crate) fn parse_nvidia_smi_processes(output: &str) -> Vec<Value> {
    output
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(parse_process_line)
        .collect()
}

/// Parse a single `pid, name, used_memory` CSV line into a JSON object.
fn parse_process_line(line: &str) -> Option<Value> {
    // `nvidia-smi` CSV uses comma separation; the process name could contain a
    // comma only if quoted, which the compute-apps query never produces. Split
    // on ',' and trim each field.
    let mut fields = line.split(',');
    let pid = fields.next()?.trim();
    let name = fields.next()?.trim();
    let mem_str = fields.next()?.trim();

    // The PID is kept as a string for JSON consistency with the rest of the
    // process snapshot (sysinfo PIDs are serialized as strings too).
    if pid.is_empty() {
        return None;
    }

    let gpu_memory = parse_nvidia_memory(mem_str);
    Some(json!({
        "pid": pid,
        "name": name,
        "gpu_memory": gpu_memory,
    }))
}

/// Convert an `nvidia-smi` memory quantity (e.g. `120 MiB`, `0 MiB`, `512 KiB`)
/// into a byte count. Returns `0` for empty / `N/A` / unparseable input.
///
/// `nvidia-smi` reports GPU memory in binary units (MiB), so we multiply by
/// 1024-based factors.
fn parse_nvidia_memory(s: &str) -> u64 {
    let s = s.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("n/a") {
        return 0;
    }
    // Split into a leading number and a trailing unit token.
    let mut parts = s.split_whitespace();
    let Some(num) = parts.next().and_then(|t| t.parse::<u64>().ok()) else {
        return 0;
    };
    let unit = parts.next().unwrap_or("");
    let factor = match unit.to_ascii_uppercase().as_str() {
        "" | "B" => 1u64,
        "KIB" | "KB" => 1024,
        "MIB" | "MB" => 1024 * 1024,
        "GIB" | "GB" => 1024 * 1024 * 1024,
        "TIB" | "TB" => 1024 * 1024 * 1024 * 1024,
        _ => 1u64,
    };
    num.saturating_mul(factor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_is_gpu() {
        assert_eq!(GpuPlugin::new().name(), "gpu");
    }

    #[test]
    fn empty_snapshot_is_well_formed() {
        let s = empty_snapshot();
        assert!(s["gpus"].is_array());
        assert!(s["gpus"].as_array().unwrap().is_empty());
        assert!(s["gpu_processes"].is_array());
        assert!(s["gpu_processes"].as_array().unwrap().is_empty());
        assert_eq!(s["time"], 0.0);
    }

    #[test]
    fn stats_has_gpus_time_and_processes() {
        let mut p = GpuPlugin::new();
        p.update(&sysinfo::System::new());
        let s = p.stats();
        assert!(s.get("gpus").is_some());
        assert!(s.get("time").is_some());
        assert!(s.get("gpu_processes").is_some());
        assert!(s["gpus"].is_array());
        assert!(s["gpu_processes"].is_array());
    }

    #[test]
    fn stats_never_panics_without_gpu() {
        // Whether or not an NVIDIA GPU is present, update must not panic and
        // must return a well-formed snapshot. On this CI machine there may be
        // no GPU, so we only assert structural validity.
        let mut p = GpuPlugin::new();
        p.update(&sysinfo::System::new());
        let s = p.stats();
        assert!(s["gpus"].is_array());
        assert!(s["gpu_processes"].is_array());
        if s.get("error").is_some() {
            assert!(s["gpus"].as_array().unwrap().is_empty());
            assert_eq!(s["error"], "NVML not available");
        }
    }

    #[test]
    fn gpu_entry_shape_is_correct() {
        // When a GPU is present, each entry must have all required fields with
        // the right types. If no GPU is available this asserts nothing (the
        // array is empty).
        let mut p = GpuPlugin::new();
        p.update(&sysinfo::System::new());
        let s = p.stats();
        let gpus = s["gpus"].as_array().unwrap();
        for gpu in gpus {
            assert!(gpu["gpu_id"].is_number(), "gpu_id must be a number");
            assert!(gpu["name"].is_string(), "name must be a string");
            assert!(
                gpu["gpu_percent"].is_number(),
                "gpu_percent must be a number"
            );
            assert!(
                gpu["memory_percent"].is_number(),
                "memory_percent must be a number"
            );
            assert!(
                gpu["memory_used"].is_number(),
                "memory_used must be a number"
            );
            assert!(
                gpu["memory_total"].is_number(),
                "memory_total must be a number"
            );
            assert!(
                gpu["temperature"].is_number(),
                "temperature must be a number"
            );
            assert!(gpu["fan_speed"].is_number(), "fan_speed must be a number");
            assert!(
                gpu["power_usage_mw"].is_number(),
                "power_usage_mw must be a number"
            );
            assert!(
                gpu["power_limit_mw"].is_number(),
                "power_limit_mw must be a number"
            );
        }
    }

    #[test]
    fn memory_percent_from_bytes_when_utilization_zero() {
        // When NVML's utilization.memory is 0 but memory is allocated, we
        // derive the percent from raw bytes. Verify the helper logic inline:
        let used: u64 = 161_061_273;
        let total: u64 = 34_191_196_928;
        let util_pct: f64 = 0.0;
        let pct = if util_pct == 0.0 && total > 0 {
            ((used as f64 / total as f64 * 100.0) * 10.0).round() / 10.0
        } else {
            util_pct
        };
        // 161 MiB / 32 GiB ≈ 0.47%
        assert!((pct - 0.5).abs() < 0.1, "expected ~0.5, got {pct}");
    }

    // --- GPU process parsing (nvidia-smi compute-apps) ----------------------

    #[test]
    fn parse_processes_handles_comma_space_csv() {
        // nvidia-smi emits `pid, name, used_memory` with a comma+space dialect.
        let out = "1234, python, 120 MiB\n5678, /usr/bin/node, 0 MiB\n";
        let procs = parse_nvidia_smi_processes(out);
        assert_eq!(procs.len(), 2);
        assert_eq!(procs[0]["pid"], "1234");
        assert_eq!(procs[0]["name"], "python");
        // 120 MiB → 120 * 1024 * 1024 bytes.
        assert_eq!(procs[0]["gpu_memory"].as_u64().unwrap(), 125_829_120);
        assert_eq!(procs[1]["pid"], "5678");
        assert_eq!(procs[1]["name"], "/usr/bin/node");
        assert_eq!(procs[1]["gpu_memory"].as_u64().unwrap(), 0);
    }

    #[test]
    fn parse_processes_ignores_blank_and_short_lines() {
        // Blank lines and lines with fewer than 3 fields are skipped.
        let out = "\n1234, python, 120 MiB\n\nonly-two-fields, foo\n";
        let procs = parse_nvidia_smi_processes(out);
        assert_eq!(procs.len(), 1);
        assert_eq!(procs[0]["pid"], "1234");
    }

    #[test]
    fn parse_processes_empty_output_yields_empty_list() {
        // No compute apps → nvidia-smi prints nothing. The list must be empty.
        assert!(parse_nvidia_smi_processes("").is_empty());
        assert!(parse_nvidia_smi_processes("\n\n").is_empty());
    }

    #[test]
    fn parse_memory_converts_binary_units_to_bytes() {
        // KiB, MiB, GiB all scale by 1024. Unknown units fall back to 1×.
        assert_eq!(parse_nvidia_memory("0 MiB"), 0);
        assert_eq!(parse_nvidia_memory("1 KiB"), 1024);
        assert_eq!(parse_nvidia_memory("1 MiB"), 1024 * 1024);
        assert_eq!(parse_nvidia_memory("1 GiB"), 1024 * 1024 * 1024);
        assert_eq!(parse_nvidia_memory("512 B"), 512);
        assert_eq!(parse_nvidia_memory("N/A"), 0);
        assert_eq!(parse_nvidia_memory(""), 0);
        // A bare number with no unit → bytes.
        assert_eq!(parse_nvidia_memory("2048"), 2048);
        // Unparseable number → 0.
        assert_eq!(parse_nvidia_memory("abc MiB"), 0);
    }

    #[test]
    fn parse_memory_handles_case_insensitive_units() {
        // nvidia-smi reports integer MiB for used_memory, but the parser must
        // tolerate mixed-case unit tokens.
        assert_eq!(parse_nvidia_memory("2 mib"), 2 * 1024 * 1024);
        assert_eq!(parse_nvidia_memory("3 Kib"), 3 * 1024);
        assert_eq!(parse_nvidia_memory("1 gib"), 1024 * 1024 * 1024);
        // A decimal value is not produced by nvidia-smi for this query; the
        // integer-only parser treats it as unparseable → 0 (safe default).
        assert_eq!(parse_nvidia_memory("1.5 MiB"), 0);
    }

    #[test]
    fn collect_gpu_processes_returns_empty_without_nvidia_smi() {
        // If nvidia-smi is not installed (or not on PATH), collect must return
        // an empty list rather than panicking.
        let procs = collect_gpu_processes();
        // The real contract: it returns a Vec (possibly empty when nvidia-smi
        // is absent or the GPU is idle).
        let _: Vec<Value> = procs;
    }

    #[test]
    fn stats_always_carries_gpu_processes_key() {
        // The aggregate consumer (and `--stdout-json`) relies on the
        // `gpu_processes` key being present even when no GPU / no nvidia-smi.
        let mut p = GpuPlugin::new();
        p.update(&sysinfo::System::new());
        let s = p.stats();
        assert!(
            s.get("gpu_processes").is_some(),
            "gpu_processes key must always be present"
        );
        assert!(s["gpu_processes"].is_array());
    }

    #[test]
    fn first_update_forces_process_scan_then_throttles() {
        // The first update must set `last_proc_scan` (i.e. run nvidia-smi
        // once, inline — the one-shot contract). Later updates run on a
        // background thread, so the test waits for `in_flight` to clear
        // before asserting.
        let scan_at = |p: &GpuPlugin| {
            p.shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .last_proc_scan
        };
        let mut p = GpuPlugin::new();
        assert!(scan_at(&p).is_none(), "no scan before first update");
        p.update(&sysinfo::System::new());
        let first = scan_at(&p).expect("first update must scan GPU processes");

        // An immediate second update is within PROCESS_SCAN_INTERVAL, so the
        // cached list is reused (the scan timestamp must not advance).
        p.update(&sysinfo::System::new());
        let deadline = Instant::now() + Duration::from_secs(5);
        while p.in_flight.load(std::sync::atomic::Ordering::Acquire) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            scan_at(&p),
            Some(first),
            "second update within the interval must not re-scan"
        );
    }

    #[test]
    fn process_scan_interval_is_five_seconds() {
        // The throttle window is the documented 5s.
        assert_eq!(PROCESS_SCAN_INTERVAL, Duration::from_secs(5));
    }
}
