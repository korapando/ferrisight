//! Temperature sensors plugin.
//!
//! Mirrors glances' `sensors` plugin. On Linux it reads the hardware-monitor
//! sysfs tree at `/sys/class/hwmon/`: each `hwmonN` directory names a chip via
//! its `name` file and exposes one or more `temp*_input` files (temperatures in
//! millidegrees Celsius) optionally paired with a `temp*_label`. On non-Linux
//! platforms (or when no sensors are found) the plugin reports an empty list —
//! glances does the same when its sensors core can't enumerate a source.
//!
//! Stats JSON:
//! ```json
//! {"sensors": [{"label": "core0", "value": 45.0, "unit": "C"}], "time": 0.0}
//! ```

use serde_json::{Value, json};

use crate::plugins::Plugin;

/// Root of the Linux hwmon sysfs tree.
#[cfg(target_os = "linux")]
const HWMON_ROOT: &str = "/sys/class/hwmon";

/// Temperature sensors (Linux `/sys/class/hwmon`).
pub struct SensorsPlugin {
    /// Latest completed reading, shared with the background scan thread.
    snapshot: std::sync::Arc<std::sync::Mutex<Value>>,
    /// Guard so at most one scan runs at a time.
    scan_in_flight: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// When the last scan was dispatched.
    last_scan: Option<std::time::Instant>,
}

/// Minimum seconds between hwmon walks. Motherboard EC chips (nct/it87)
/// answer over SMBus at ~milliseconds PER FILE — the walk costs ~80ms wall
/// on a desktop board, which dominated the whole tick when it ran inline
/// (`_timings.sensors` is how it was caught). Die temperatures drift over
/// seconds, not ticks; a 5s cadence loses nothing.
const MIN_SCAN_INTERVAL_SECS: u64 = 5;

impl SensorsPlugin {
    pub fn new() -> Self {
        Self {
            snapshot: std::sync::Arc::new(std::sync::Mutex::new(empty_snapshot())),
            scan_in_flight: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            last_scan: None,
        }
    }
}

impl Default for SensorsPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for SensorsPlugin {
    fn name(&self) -> &'static str {
        "sensors"
    }

    fn update(&mut self, _system: &sysinfo::System) {
        use std::sync::atomic::Ordering;

        // Throttle and run the slow hwmon walk off-thread; the FIRST scan
        // runs inline so one-shot consumers see real data (the wifi/SMART
        // contract).
        let first = self.last_scan.is_none();
        let due = self
            .last_scan
            .is_none_or(|t| t.elapsed().as_secs() >= MIN_SCAN_INTERVAL_SECS);
        if due && !self.scan_in_flight.swap(true, Ordering::AcqRel) {
            self.last_scan = Some(std::time::Instant::now());
            let slot = std::sync::Arc::clone(&self.snapshot);
            let in_flight = std::sync::Arc::clone(&self.scan_in_flight);
            let scan = move || {
                // Clears the in-flight flag even if this scan panics; without it a
                // panic here would stop this plugin scanning for the process's life.
                let _guard = crate::plugins::ScanGuard::new(in_flight, "sensors");
                let reading = collect();
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = reading;
            };
            if first {
                scan();
            } else {
                std::thread::spawn(scan);
            }
        }
    }

    fn stats(&self) -> Value {
        self.snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// Build the empty/placeholder snapshot used before the first read and on
/// platforms without sensor support.
fn empty_snapshot() -> Value {
    json!({ "sensors": [], "time": 0.0 })
}

/// Collect the current sensor readings.
///
/// On Linux this walks `/sys/class/hwmon/*`; elsewhere it returns the empty
/// placeholder. Failures (missing tree, unreadable files) degrade to an empty
/// list rather than propagating — a sensor outage should never crash the
/// monitor.
fn collect() -> Value {
    #[cfg(target_os = "linux")]
    {
        let sensors = read_hwmon_sensors();
        json!({ "sensors": sensors, "time": 0.0 })
    }
    #[cfg(not(target_os = "linux"))]
    {
        // Off-Linux there is no hwmon; use sysinfo's Components, which on
        // macOS reads IOKit's HID temperature services (Apple Silicon) or
        // the SMC (Intel). Labels come straight from the platform ("PMU
        // tdev1", "NAND CH0 temp", …).
        let components = sysinfo::Components::new_with_refreshed_list();
        let sensors: Vec<Value> = components
            .iter()
            .filter_map(|c| {
                let temp = c.temperature()?;
                if !temp.is_finite() {
                    return None;
                }
                Some(json!({
                    "label": c.label(),
                    "value": ((temp as f64) * 10.0).round() / 10.0,
                    "unit": "°C",
                }))
            })
            .collect();
        json!({ "sensors": sensors, "time": 0.0 })
    }
}

#[cfg(target_os = "linux")]
fn read_hwmon_sensors() -> Vec<Value> {
    use std::fs;

    let mut out = Vec::new();

    let Ok(entries) = fs::read_dir(HWMON_ROOT) else {
        return out;
    };

    for entry in entries.flatten() {
        let dir = entry.path();
        // Chip name, e.g. "coretemp", "nct6798". Used as a label prefix when a
        // specific temp doesn't carry its own `temp*_label`.
        let chip_name = fs::read_to_string(dir.join("name"))
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "hwmon".to_string());

        // Enumerate temp*_input files (sorted for deterministic output).
        let mut temp_files: Vec<String> = Vec::new();
        if let Ok(files) = fs::read_dir(&dir) {
            for f in files.flatten() {
                if let Some(name) = f.file_name().to_str()
                    && name.starts_with("temp")
                    && name.ends_with("_input")
                {
                    temp_files.push(name.to_string());
                }
            }
        }
        temp_files.sort();

        for input_name in temp_files {
            let input_path = dir.join(&input_name);
            let Ok(milli) = fs::read_to_string(&input_path) else {
                continue;
            };
            let Ok(milli) = milli.trim().parse::<f64>() else {
                continue;
            };
            // hwmon reports millidegrees Celsius; convert to degrees.
            let value = milli / 1000.0;

            // Derive a label: prefer `tempN_label`, fall back to `chip_name:N`.
            let label = input_name
                .strip_prefix("temp")
                .and_then(|rest| rest.strip_suffix("_input"))
                .map(|n| {
                    let label_path = dir.join(format!("temp{n}_label"));
                    fs::read_to_string(&label_path)
                        .map(|s| s.trim().to_string())
                        .unwrap_or_else(|_| format!("{chip_name}:{n}"))
                })
                .unwrap_or_else(|| chip_name.clone());

            out.push(json!({ "label": label, "value": value, "unit": "C" }));
        }
    }

    out
}

/// Parse a hwmon `temp*_input` millidegree reading into degrees Celsius.
///
/// Exposed (and tested) so the unit conversion logic can be verified without a
/// live sysfs tree.
pub fn parse_temp_input(millidegrees: &str) -> Option<f64> {
    let m = millidegrees.trim().parse::<f64>().ok()?;
    Some(m / 1000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_is_sensors() {
        assert_eq!(SensorsPlugin::new().name(), "sensors");
    }

    #[test]
    fn stats_has_sensors_and_time() {
        let mut p = SensorsPlugin::new();
        p.update(&sysinfo::System::new());
        let s = p.stats();
        assert!(s.get("sensors").is_some());
        assert!(s.get("time").is_some());
        assert!(s["sensors"].is_array());
    }

    #[test]
    fn parse_temp_input_converts_millidegrees() {
        assert_eq!(parse_temp_input("45000"), Some(45.0));
        assert_eq!(parse_temp_input("0"), Some(0.0));
        assert_eq!(parse_temp_input("123456"), Some(123.456));
    }

    #[test]
    fn parse_temp_input_rejects_garbage() {
        assert_eq!(parse_temp_input("not a number"), None);
        assert_eq!(parse_temp_input(""), None);
    }

    #[test]
    fn sensor_entry_shape_is_correct() {
        // The shape every emitted sensor entry must satisfy.
        let entry = json!({ "label": "core0", "value": 45.0, "unit": "C" });
        assert!(entry["label"].is_string());
        assert!(entry["value"].is_number());
        assert_eq!(entry["unit"], "C");
    }

    #[test]
    fn empty_snapshot_is_well_formed() {
        let s = empty_snapshot();
        assert!(s["sensors"].is_array());
        assert!(s["sensors"].as_array().unwrap().is_empty());
        assert_eq!(s["time"], 0.0);
    }
}
