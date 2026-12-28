//! SMART disk health plugin.
//!
//! Mirrors glances' `smart` plugin (smartctl backend). Runs
//! `smartctl --json -a <device>` for each block device and parses the JSON
//! output for model, serial, temperature, health status, power-on hours, and
//! reallocated sectors.
//!
//! `smartctl` is the CLI front-end for [smartmontools](https://www.smartmontools.org/);
//! its `--json` mode emits a machine-readable document with stable field names
//! documented in the smartmontools JSON guide. Key fields used here:
//!
//! - `model_name`        — vendor model string (e.g. `"Samsung SSD 870 EVO"`).
//! - `serial_number`     — drive serial.
//! - `temperature.current` — current temperature in °C.
//! - `smart_status.passed` — `true` when the overall SMART health self-assessment
//!   passed; `false` when the drive has failed.
//! - `power_on_time.hours` — accumulated powered-on hours.
//! - `ata_smart_attributes.table[]` — per-attribute raw values; attribute ID 5
//!   (`Reallocated_Sector_Ct`) gives the reallocated-sector count.
//!
//! The `smartctl` subprocess is comparatively expensive (it issues ATA/NVMe
//! pass-through ioctl to the drive), so it is throttled to once every
//! [`SCAN_INTERVAL`] (60s) rather than every refresh tick. The most recent
//! result is cached and replayed between scans — matching the pattern used by
//! the GPU plugin's `nvidia-smi` process scan.
//!
//! Device discovery globs `/dev/sd*`, `/dev/nvme*`, and `/dev/hd*` on Linux.
//! On non-Linux platforms (or when `smartctl` is not on `PATH`) the plugin
//! reports an empty list — a missing tool should never crash the monitor.
//!
//! Stats JSON:
//! ```json
//! {"smart": [{"device": "/dev/sda", "model": "Samsung SSD", "temperature": 35,
//!             "health": "PASSED", "power_on_hours": 12345, "realloc_sectors": 0}],
//!  "time": 0.0}
//! ```

use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::plugins::Plugin;

/// Minimum interval between `smartctl` scans. The subprocess issues
/// ATA/NVMe pass-through ioctls to each drive, so it's throttled well below
/// the per-tick refresh rate. The most recent result is replayed between scans.
const SCAN_INTERVAL: Duration = Duration::from_secs(60);

/// SMART disk health statistics.
///
/// The `smartctl` scan issues pass-through ioctls to every drive (100–300ms
/// per device, more if one is spun down), so when a scan is due it runs on a
/// **background thread** that fills a shared slot — `update` never blocks the
/// collection tick. Between scans the most recent result is replayed.
pub struct SmartPlugin {
    /// The cached per-device readings, refreshed from `smartctl` at most once
    /// per [`SCAN_INTERVAL`], shared with the background scan thread.
    cached_disks: std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
    /// Guard so at most one scan runs at a time.
    scan_in_flight: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// When the last scan was *dispatched*. `None` until the first `update`.
    last_scan: Option<Instant>,
}

impl SmartPlugin {
    pub fn new() -> Self {
        Self {
            cached_disks: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            scan_in_flight: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            last_scan: None,
        }
    }
}

impl Default for SmartPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for SmartPlugin {
    fn name(&self) -> &'static str {
        "smart"
    }

    fn update(&mut self, _system: &sysinfo::System) {
        use std::sync::atomic::Ordering;

        // Throttle the smartctl scan to once per SCAN_INTERVAL, and run it
        // off-thread — the drives' ioctls must never stall the tick. The
        // in-flight guard skips a due scan while the previous one is running.
        // The FIRST scan runs inline so one-shot consumers see real data.
        let now = Instant::now();
        let first = self.last_scan.is_none();
        let due = self
            .last_scan
            .is_none_or(|t| now.duration_since(t) >= SCAN_INTERVAL);
        if due && !self.scan_in_flight.swap(true, Ordering::AcqRel) {
            self.last_scan = Some(now);
            let slot = std::sync::Arc::clone(&self.cached_disks);
            let in_flight = std::sync::Arc::clone(&self.scan_in_flight);
            let scan = move || {
                // Clears the in-flight flag even if this scan panics; without it a
                // panic here would stop this plugin scanning for the process's life.
                let _guard = crate::plugins::ScanGuard::new(in_flight, "smart");
                let disks = collect();
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = disks;
            };
            if first {
                scan();
            } else {
                std::thread::spawn(scan);
            }
        }
    }

    fn update_idle(&mut self, _ctx: &crate::plugins::CollectionCtx<'_>) {
        // Idle tick: nobody is watching, and this refresh costs a
        // subprocess/socket round-trip (smartctl ioctls per drive). Keep serving the cached
        // snapshot; the first tick after a client returns refreshes fully.
    }

    fn stats(&self) -> Value {
        let disks = self
            .cached_disks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        json!({ "smart": disks, "time": 0.0 })
    }
}

/// The snapshot returned before the first read and on platforms without
/// `smartctl`.
#[cfg(test)]
fn empty_snapshot() -> Value {
    json!({ "smart": [], "time": 0.0 })
}

/// Collect SMART health for every block device.
///
/// On Linux this globs `/dev/sd*`, `/dev/nvme*`, and `/dev/hd*`, running
/// `smartctl --json -a` on each; elsewhere it returns an empty list. Failures
/// (missing `smartctl`, non-zero exit, unparseable JSON) degrade to an empty
/// list rather than propagating — a SMART outage should never crash the
/// monitor.
fn collect() -> Vec<Value> {
    let devices = enumerate_block_devices();
    let mut out = Vec::with_capacity(devices.len());
    for dev in devices {
        if let Some(json_str) = run_smartctl(&dev)
            && let Some(entry) = parse_smartctl_json(&json_str, &dev)
        {
            out.push(entry);
        }
    }
    out
}

/// Enumerate block devices to probe with `smartctl`.
///
/// On Linux, globs `/dev/sd*` (SATA/SCSI), `/dev/nvme*` (NVMe), and `/dev/hd*`
/// (legacy PATA). Partitions (`/dev/sda1`) are skipped — `smartctl` operates
/// on whole disks. Returns an empty list on non-Linux platforms.
fn enumerate_block_devices() -> Vec<String> {
    #[cfg(target_os = "linux")]
    {
        use std::fs;

        let mut devices = Vec::new();
        // Check each glob pattern. We read /dev directly rather than relying
        // on sysinfo (which only surfaces mounted filesystems, not raw block
        // devices that smartctl can probe).
        for pattern in &["sd", "nvme", "hd"] {
            let prefix = format!("/dev/{pattern}");
            // Glob /dev/sd[a-z], /dev/nvme[0-9]n[0-9], /dev/hd[a-z].
            if let Ok(entries) = fs::read_dir("/dev") {
                for entry in entries.flatten() {
                    let file_name = entry.file_name();
                    let Some(name) = file_name.to_str() else {
                        continue;
                    };
                    // Match sd[a-z], nvme0n1, hd[a-z] — not partitions
                    // (which have a digit immediately after the letter, e.g.
                    // sda1). nvme devices look like nvme0n1, nvme0n1p1.
                    if is_block_device(name, pattern) {
                        devices.push(format!("/dev/{name}"));
                    }
                }
            }
            let _ = prefix; // suppress unused warning
        }
        devices.sort();
        devices
    }
    #[cfg(not(target_os = "linux"))]
    {
        Vec::new()
    }
}

/// Whether a `/dev` entry name is a whole block device of the given family
/// (not a partition).
///
/// - `sd` family: `sda`, `sdb`, … but NOT `sda1` (partition).
/// - `nvme` family: `nvme0n1`, `nvme1n2`, … but NOT `nvme0n1p1` (partition).
/// - `hd` family: `hda`, `hdb`, … but NOT `hda1`.
#[cfg(target_os = "linux")]
fn is_block_device(name: &str, family: &str) -> bool {
    let Some(rest) = name.strip_prefix(family) else {
        return false;
    };
    match family {
        "sd" | "hd" => {
            // sd[a-z] — exactly one letter, no digits (partitions are sda1).
            rest.len() == 1 && rest.chars().all(|c| c.is_ascii_lowercase())
        }
        "nvme" => {
            // nvme0n1 — digits + 'n' + digits, no 'p' (partitions are nvme0n1p1).
            // Must match the pattern ^[0-9]+n[0-9]+$.
            let mut chars = rest.chars().peekable();
            let mut saw_digit = false;
            while let Some(&c) = chars.peek() {
                if c.is_ascii_digit() {
                    saw_digit = true;
                    chars.next();
                } else {
                    break;
                }
            }
            if !saw_digit {
                return false;
            }
            matches!(chars.next(), Some('n'))
                && chars.all(|c| c.is_ascii_digit())
                && rest.chars().filter(|c| c.is_ascii_digit()).count() > 0
        }
        _ => false,
    }
}

/// Run `smartctl --json -a <device>` and return stdout on success.
///
/// Returns `None` when `smartctl` is not on `PATH`, fails to execute, or
/// produces no stdout. A non-zero exit is tolerated as long as there is
/// stdout — `smartctl` returns non-zero for failing drives (health check
/// FAILED) and the JSON still carries the health data we need.
fn run_smartctl(device: &str) -> Option<String> {
    let output = Command::new("smartctl")
        .args(["--json", "-a", device])
        .output()
        .ok()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if stdout.trim().is_empty() {
        return None;
    }
    Some(stdout.into_owned())
}

/// Parse `smartctl --json -a` stdout into a stats entry for one device.
///
/// Extracts: model, serial, temperature, health (PASSED/FAILED), power_on_hours,
/// and realloc_sectors (ATA attribute ID 5 raw value). Returns `None` when the
/// output is not valid JSON or lacks the minimum identifying fields.
///
/// Exposed (and tested) so the parsing logic can be verified without a live
/// `smartctl` or drive.
pub fn parse_smartctl_json(raw: &str, device: &str) -> Option<Value> {
    let root: Value = serde_json::from_str(raw).ok()?;
    let model = root
        .get("model_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let serial = root
        .get("serial_number")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let temperature = root
        .get("temperature")
        .and_then(|t| t.get("current"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let health_passed = root
        .get("smart_status")
        .and_then(|s| s.get("passed"))
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let health = if health_passed { "PASSED" } else { "FAILED" };
    let power_on_hours = root
        .get("power_on_time")
        .and_then(|p| p.get("hours"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let realloc_sectors = extract_realloc_sectors(&root);

    Some(json!({
        "device": device,
        "model": model,
        "serial": serial,
        "temperature": temperature,
        "health": health,
        "power_on_hours": power_on_hours,
        "realloc_sectors": realloc_sectors,
    }))
}

/// Extract the reallocated-sector count (ATA SMART attribute ID 5) from the
/// `ata_smart_attributes.table` array.
///
/// Returns `0` when the attribute is absent (e.g. NVMe drives, which don't
/// expose ATA attributes) — NVMe drives report health via `nvme_smart_health`,
/// not ATA attributes, so `0` is the correct "not applicable" default.
fn extract_realloc_sectors(root: &Value) -> u64 {
    let table = root
        .get("ata_smart_attributes")
        .and_then(|a| a.get("table"))
        .and_then(|t| t.as_array());
    let Some(table) = table else {
        return 0;
    };
    for attr in table {
        let id = attr.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
        if id == 5 {
            // The reallocated-sector count is in the `raw` value.
            return attr
                .get("raw")
                .and_then(|r| r.get("value"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_is_smart() {
        assert_eq!(SmartPlugin::new().name(), "smart");
    }

    #[test]
    fn empty_snapshot_is_well_formed() {
        let s = empty_snapshot();
        assert!(s["smart"].is_array());
        assert!(s["smart"].as_array().unwrap().is_empty());
        assert_eq!(s["time"], 0.0);
    }

    #[test]
    fn stats_has_smart_and_time() {
        let mut p = SmartPlugin::new();
        p.update(&sysinfo::System::new());
        let s = p.stats();
        assert!(s.get("smart").is_some());
        assert!(s.get("time").is_some());
        assert!(s["smart"].is_array());
    }

    #[test]
    fn stats_never_panics_without_smartctl() {
        // Whether or not smartctl is installed, update must not panic and must
        // return a well-formed snapshot. On this CI machine smartctl may be
        // absent, so we only assert structural validity.
        let mut p = SmartPlugin::new();
        p.update(&sysinfo::System::new());
        let s = p.stats();
        assert!(s["smart"].is_array());
    }

    #[test]
    fn parse_smartctl_json_samsung_passed() {
        // A realistic smartctl --json -a excerpt for a healthy Samsung SATA SSD.
        let raw = r#"{
            "model_name": "Samsung SSD 870 EVO 1TB",
            "serial_number": "S6XNNS0W123456A",
            "temperature": {"current": 35},
            "smart_status": {"passed": true},
            "power_on_time": {"hours": 12345},
            "ata_smart_attributes": {
                "table": [
                    {"id": 5, "name": "Reallocated_Sector_Ct", "raw": {"value": 0}},
                    {"id": 9, "name": "Power_On_Hours", "raw": {"value": 12345}},
                    {"id": 12, "name": "Power_Cycle_Count", "raw": {"value": 500}}
                ]
            }
        }"#;
        let entry = parse_smartctl_json(raw, "/dev/sda").expect("parses");
        assert_eq!(entry["device"], "/dev/sda");
        assert_eq!(entry["model"], "Samsung SSD 870 EVO 1TB");
        assert_eq!(entry["serial"], "S6XNNS0W123456A");
        assert_eq!(entry["temperature"], 35);
        assert_eq!(entry["health"], "PASSED");
        assert_eq!(entry["power_on_hours"], 12345);
        assert_eq!(entry["realloc_sectors"], 0);
    }

    #[test]
    fn parse_smartctl_json_failed_health() {
        // A failing drive: smart_status.passed = false → health "FAILED".
        let raw = r#"{
            "model_name": "WDC WD10EZEX-00WN4A0",
            "serial_number": "WD-WCC6Y7VH1234",
            "temperature": {"current": 42},
            "smart_status": {"passed": false},
            "power_on_time": {"hours": 87654},
            "ata_smart_attributes": {
                "table": [
                    {"id": 5, "name": "Reallocated_Sector_Ct", "raw": {"value": 128}}
                ]
            }
        }"#;
        let entry = parse_smartctl_json(raw, "/dev/sdb").expect("parses");
        assert_eq!(entry["device"], "/dev/sdb");
        assert_eq!(entry["health"], "FAILED");
        assert_eq!(entry["realloc_sectors"], 128);
        assert_eq!(entry["temperature"], 42);
    }

    #[test]
    fn parse_smartctl_json_nvme_no_ata_attributes() {
        // NVMe drives don't expose ata_smart_attributes — realloc_sectors
        // defaults to 0 (not an error).
        let raw = r#"{
            "model_name": "Samsung SSD 980 PRO 2TB",
            "serial_number": "S5GXNX0T123456N",
            "temperature": {"current": 40},
            "smart_status": {"passed": true},
            "power_on_time": {"hours": 5000}
        }"#;
        let entry = parse_smartctl_json(raw, "/dev/nvme0n1").expect("parses");
        assert_eq!(entry["device"], "/dev/nvme0n1");
        assert_eq!(entry["model"], "Samsung SSD 980 PRO 2TB");
        assert_eq!(entry["health"], "PASSED");
        assert_eq!(entry["realloc_sectors"], 0);
    }

    #[test]
    fn parse_smartctl_json_missing_fields_use_defaults() {
        // Minimal JSON with no recognized fields — defaults to empty strings
        // and PASSED health (smartmontools' own default when absent).
        let raw = r#"{"json_format_version": [1, 0]}"#;
        let entry = parse_smartctl_json(raw, "/dev/sda").expect("parses");
        assert_eq!(entry["device"], "/dev/sda");
        assert_eq!(entry["model"], "");
        assert_eq!(entry["serial"], "");
        assert_eq!(entry["temperature"], 0);
        assert_eq!(entry["health"], "PASSED");
        assert_eq!(entry["power_on_hours"], 0);
        assert_eq!(entry["realloc_sectors"], 0);
    }

    #[test]
    fn parse_smartctl_json_garbage_returns_none() {
        assert!(parse_smartctl_json("not json at all", "/dev/sda").is_none());
        assert!(parse_smartctl_json("", "/dev/sda").is_none());
        assert!(parse_smartctl_json("{broken", "/dev/sda").is_none());
    }

    #[test]
    fn parse_smartctl_json_temperature_nested() {
        // Temperature is nested under temperature.current.
        let raw = r#"{
            "model_name": "Test",
            "temperature": {"current": 55, "drive_trip": 70},
            "smart_status": {"passed": true}
        }"#;
        let entry = parse_smartctl_json(raw, "/dev/sda").expect("parses");
        assert_eq!(entry["temperature"], 55);
    }

    #[test]
    fn realloc_sectors_finds_attribute_id_5() {
        // Attribute ID 5 is Reallocated_Sector_Ct; ID 9 is Power_On_Hours.
        // Only ID 5 should be reported as realloc_sectors.
        let raw = r#"{
            "model_name": "Test",
            "smart_status": {"passed": true},
            "ata_smart_attributes": {
                "table": [
                    {"id": 9, "name": "Power_On_Hours", "raw": {"value": 9999}},
                    {"id": 5, "name": "Reallocated_Sector_Ct", "raw": {"value": 42}}
                ]
            }
        }"#;
        let entry = parse_smartctl_json(raw, "/dev/sda").expect("parses");
        assert_eq!(entry["realloc_sectors"], 42);
    }

    #[test]
    fn first_update_forces_scan_then_throttles() {
        // The first update must set last_scan (run smartctl once). A second
        // immediate update within SCAN_INTERVAL reuses the cached result.
        let mut p = SmartPlugin::new();
        assert!(p.last_scan.is_none(), "no scan before first update");
        p.update(&sysinfo::System::new());
        assert!(p.last_scan.is_some(), "first update must scan");
        let first = p.last_scan.unwrap();
        p.update(&sysinfo::System::new());
        assert_eq!(
            p.last_scan,
            Some(first),
            "second update within the interval must not re-scan"
        );
    }

    #[test]
    fn scan_interval_is_sixty_seconds() {
        assert_eq!(SCAN_INTERVAL, Duration::from_secs(60));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn is_block_device_matches_whole_disks() {
        assert!(is_block_device("sda", "sd"));
        assert!(is_block_device("sdb", "sd"));
        assert!(!is_block_device("sda1", "sd"), "partition excluded");
        assert!(!is_block_device("nvme0n1", "sd"), "wrong family");
        assert!(is_block_device("nvme0n1", "nvme"));
        assert!(is_block_device("nvme1n2", "nvme"));
        assert!(!is_block_device("nvme0n1p1", "nvme"), "partition excluded");
        assert!(is_block_device("hda", "hd"));
        assert!(!is_block_device("hda1", "hd"), "partition excluded");
    }
}
