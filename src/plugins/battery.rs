//! Battery plugin.
//!
//! Mirrors glances' `battery` plugin: charge percentage, charging status, and
//! instantaneous power draw. On Linux this reads the power-supply sysfs tree
//! at `/sys/class/power_supply/BAT0/` (falling back to `BAT1`).
//!
//! The kernel exposes:
//! - `capacity`   — charge as a percentage (`0`–`100`).
//! - `status`     — `Charging`, `Discharging`, `Full`, or `Not charging`.
//! - `voltage_now` — voltage in microvolts (`µV`).
//! - `current_now`  — current in microamps (`µA`).
//!
//! Power draw (watts) is `V × I`, so
//! `(voltage_now / 1e6) × (current_now / 1e6)`. Both readings may be absent
//! on some batteries; `power_draw_w` is `null` when either is missing.
//!
//! On macOS the same readings come from `pmset -g batt` — a subprocess, and
//! at ~13ms it was the most expensive thing on that platform's tick after
//! sysinfo itself. Charge does not move on a 3s timescale, so the read is
//! throttled to [`SCAN_INTERVAL`] and runs off-thread (the first one inline,
//! so one-shot consumers see real data). On Linux the source is a handful of
//! sysfs reads, but the same cadence costs nothing there either.
//!
//! When no battery is present the plugin reports an empty/null battery —
//! glances does the same when it can't enumerate a source.
//!
//! Stats JSON:
//! ```json
//! {"battery": {"percent": 85, "status": "Charging", "power_draw_w": 12.5},
//!  "time": 0.0}
//! ```

#[cfg(target_os = "linux")]
use std::fs;

use serde_json::{Value, json};

use crate::plugins::Plugin;

/// Linux power-supply sysfs root.
#[cfg(target_os = "linux")]
const POWER_SUPPLY_ROOT: &str = "/sys/class/power_supply";

/// How often the battery is actually read. Charge is a minutes-scale
/// quantity; polling it per tick buys nothing.
const SCAN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// Battery statistics.
pub struct BatteryPlugin {
    /// The most recent reading, shared with the background scan thread.
    snapshot: std::sync::Arc<std::sync::Mutex<Value>>,
    /// Guard so at most one scan runs at a time.
    scan_in_flight: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// When the last scan was *dispatched*. `None` until the first `update`.
    last_scan: Option<std::time::Instant>,
}

impl BatteryPlugin {
    pub fn new() -> Self {
        Self {
            snapshot: std::sync::Arc::new(std::sync::Mutex::new(empty_snapshot())),
            scan_in_flight: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            last_scan: None,
        }
    }
}

impl Default for BatteryPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for BatteryPlugin {
    fn name(&self) -> &'static str {
        "battery"
    }

    fn update(&mut self, _system: &sysinfo::System) {
        use std::sync::atomic::Ordering;

        let now = std::time::Instant::now();
        let first = self.last_scan.is_none();
        let due = self
            .last_scan
            .is_none_or(|t| now.duration_since(t) >= SCAN_INTERVAL);
        if due && !self.scan_in_flight.swap(true, Ordering::AcqRel) {
            self.last_scan = Some(now);
            let slot = std::sync::Arc::clone(&self.snapshot);
            let in_flight = std::sync::Arc::clone(&self.scan_in_flight);
            let scan = move || {
                // Clears the in-flight flag even if this scan panics; without it a
                // panic here would stop this plugin scanning for the process's life.
                let _guard = crate::plugins::ScanGuard::new(in_flight, "battery");
                let reading = collect();
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = reading;
            };
            // The first scan runs inline so one-shot consumers never print the
            // placeholder; later ones must not stall the tick.
            if first {
                scan();
            } else {
                std::thread::spawn(scan);
            }
        }
    }

    fn update_idle(&mut self, _ctx: &crate::plugins::CollectionCtx<'_>) {
        // Idle tick: nobody is watching, and on macOS this forks `pmset`.
        // Keep serving the cached reading.
    }

    fn stats(&self) -> Value {
        self.snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// Build the empty/placeholder snapshot used before the first read and on
/// platforms without a battery.
fn empty_snapshot() -> Value {
    json!({ "battery": Value::Null, "time": 0.0 })
}

/// Collect the current battery snapshot.
///
/// On Linux this reads `/sys/class/power_supply/BAT{0,1}`; elsewhere it returns
/// the empty placeholder. Failures (missing tree, unreadable files) degrade to
/// a null battery rather than propagating — a missing battery should never
/// crash the monitor.
fn collect() -> Value {
    #[cfg(target_os = "linux")]
    {
        let bat = find_battery_dir()
            .as_deref()
            .and_then(read_battery)
            .map(|b| {
                json!({
                    "percent": b.percent,
                    "status": b.status,
                    "power_draw_w": b.power_draw_w,
                })
            })
            .unwrap_or(Value::Null);
        json!({ "battery": bat, "time": 0.0 })
    }
    #[cfg(target_os = "macos")]
    {
        let bat = parse_pmset(&pmset_output())
            .into_iter()
            .next()
            .map(|b| {
                json!({
                    "percent": b.percent,
                    "status": b.status,
                    "power_draw_w": b.power_draw_w,
                })
            })
            .unwrap_or(Value::Null);
        json!({ "battery": bat, "time": 0.0 })
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        empty_snapshot()
    }
}

/// Run `pmset -g batt` (macOS). Empty string on failure — the parser then
/// yields no readings and the plugin reports a null battery (desktop Macs).
#[cfg(target_os = "macos")]
fn pmset_output() -> String {
    std::process::Command::new("pmset")
        .args(["-g", "batt"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default()
}

/// Parse `pmset -g batt` output into [`Battery`] readings. Pure and
/// unit-tested on every platform. Status words map onto the Linux sysfs
/// vocabulary (`Full`/`Charging`/`Not charging`/`Discharging`) so downstream consumers (the
/// header badge, JSON) see one set of strings.
///
/// ```text
/// Now drawing from 'AC Power'
///  -InternalBattery-0 (id=1234567)   100%; charged; 0:00 remaining present: true
/// ```
#[cfg(any(target_os = "macos", test))]
pub(crate) fn parse_pmset(text: &str) -> Vec<Battery> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if !line.contains("InternalBattery") {
            continue;
        }
        let Some(rest) = line.split_once(')').map(|(_, r)| r.trim()) else {
            continue;
        };
        let mut fields = rest.split(';').map(str::trim);
        let Some(percent) = fields
            .next()
            .and_then(|f| f.strip_suffix('%'))
            .and_then(|n| n.trim().parse::<u64>().ok())
        else {
            continue;
        };
        let status = match fields.next().unwrap_or("") {
            "charged" => "Full",
            "charging" => "Charging",
            "discharging" => "Discharging",
            "finishing charge" => "Charging",
            // `AC attached; not charging`: held at a limit, or a weak charger.
            "AC attached" => "Not charging",
            "" => "Unknown",
            other => other, // preserve unexpected words rather than hiding them
        };
        out.push(Battery {
            percent,
            status: status.to_string(),
            power_draw_w: None, // pmset doesn't report wattage
        });
    }
    out
}

/// Parsed battery readings.
#[derive(Debug, Clone, PartialEq)]
pub struct Battery {
    /// Charge percentage (`0`–`100`).
    pub percent: u64,
    /// Charging status (`"Charging"`, `"Discharging"`, `"Full"`, …).
    pub status: String,
    /// Instantaneous power draw in watts (None when voltage/current missing).
    pub power_draw_w: Option<f64>,
}

/// Locate the first battery directory (`BAT0`, then `BAT1`) under the
/// power-supply sysfs root.
#[cfg(target_os = "linux")]
fn find_battery_dir() -> Option<std::path::PathBuf> {
    for name in ["BAT0", "BAT1"] {
        let dir = std::path::Path::new(POWER_SUPPLY_ROOT).join(name);
        if dir.is_dir() {
            return Some(dir);
        }
    }
    None
}

/// Read the battery attributes from its sysfs directory.
#[cfg(target_os = "linux")]
fn read_battery(dir: &std::path::Path) -> Option<Battery> {
    let percent = read_u64(dir.join("capacity"))?;
    let status = read_string(dir.join("status")).unwrap_or_else(|| "Unknown".to_string());
    let voltage_uv = read_u64(dir.join("voltage_now"));
    let current_ua = read_u64(dir.join("current_now"));

    // Power = V × I, with both readings in micro-units → divide by 1e6 twice.
    let power_draw_w = match (voltage_uv, current_ua) {
        (Some(v), Some(c)) => Some(power_watts(v, c)),
        _ => None,
    };

    Some(Battery {
        percent,
        status,
        power_draw_w,
    })
}

/// Compute power in watts from voltage (µV) and current (µA).
///
/// `W = (µV / 1e6) × (µA / 1e6)`. Exposed (and tested) so the unit conversion
/// can be verified without a live sysfs tree.
pub fn power_watts(voltage_microvolts: u64, current_microamps: u64) -> f64 {
    let volts = voltage_microvolts as f64 / 1_000_000.0;
    let amps = current_microamps as f64 / 1_000_000.0;
    let w = volts * amps;
    (w * 100.0).round() / 100.0
}

/// Parse a sysfs `capacity` percentage string into a `u64`.
///
/// Exposed (and tested) so the parsing logic can be verified without a live
/// sysfs tree. Returns `None` for blank/garbage input.
pub fn parse_capacity(raw: &str) -> Option<u64> {
    raw.trim().parse::<u64>().ok()
}

#[cfg(target_os = "linux")]
fn read_u64(path: std::path::PathBuf) -> Option<u64> {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
}

#[cfg(target_os = "linux")]
fn read_string(path: std::path::PathBuf) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_is_battery() {
        assert_eq!(BatteryPlugin::new().name(), "battery");
    }

    #[test]
    fn stats_has_battery_and_time() {
        let mut p = BatteryPlugin::new();
        p.update(&sysinfo::System::new());
        let s = p.stats();
        assert!(s.get("battery").is_some());
        assert!(s.get("time").is_some());
    }

    /// The read is throttled: a second update inside [`SCAN_INTERVAL`] must
    /// not dispatch another scan (on macOS that is a `pmset` fork per tick,
    /// which is what this exists to avoid).
    #[test]
    fn second_update_within_the_interval_does_not_rescan() {
        let mut p = BatteryPlugin::new();
        p.update(&sysinfo::System::new());
        let first = p.last_scan.expect("first update dispatches a scan");
        p.update(&sysinfo::System::new());
        assert_eq!(
            p.last_scan,
            Some(first),
            "an immediate second update must reuse the cached reading"
        );
        // And the cached reading is still what stats() serves.
        assert!(p.stats().get("battery").is_some());
    }

    #[test]
    fn empty_snapshot_has_null_battery() {
        let s = empty_snapshot();
        assert!(s["battery"].is_null());
        assert_eq!(s["time"], 0.0);
    }

    #[test]
    fn parse_capacity_numeric() {
        assert_eq!(parse_capacity("85"), Some(85));
        assert_eq!(parse_capacity("100"), Some(100));
        assert_eq!(parse_capacity("0"), Some(0));
    }

    #[test]
    fn parse_capacity_rejects_garbage() {
        assert_eq!(parse_capacity("not a number"), None);
        assert_eq!(parse_capacity(""), None);
        assert_eq!(parse_capacity("  "), None);
        assert_eq!(parse_capacity("85.5"), None); // not a u64
    }

    #[test]
    fn power_watts_typical_discharge() {
        // 12.5 V × 1.0 A = 12.5 W
        // voltage_now = 12500000 µV, current_now = 1000000 µA
        let w = power_watts(12_500_000, 1_000_000);
        assert!((w - 12.5).abs() < 0.01, "expected ~12.5 W, got {w}");
    }

    #[test]
    fn power_watts_charging() {
        // 16.8 V × 2.5 A = 42.0 W
        // voltage_now = 16800000 µV, current_now = 2500000 µA
        let w = power_watts(16_800_000, 2_500_000);
        assert!((w - 42.0).abs() < 0.01, "expected ~42.0 W, got {w}");
    }

    #[test]
    fn power_watts_zero_current() {
        // No draw: 12 V × 0 A = 0 W
        let w = power_watts(12_000_000, 0);
        assert!((w - 0.0).abs() < 0.01, "expected 0 W, got {w}");
    }

    #[test]
    fn power_watts_small_values() {
        // 3.7 V × 0.5 A = 1.85 W (phone battery)
        // 3700000 µV × 500000 µA
        let w = power_watts(3_700_000, 500_000);
        assert!((w - 1.85).abs() < 0.01, "expected ~1.85 W, got {w}");
    }

    #[test]
    fn parse_pmset_full_charging_discharging() {
        let charged = "Now drawing from 'AC Power'\n -InternalBattery-0 (id=1234567)\t100%; charged; 0:00 remaining present: true\n";
        let b = parse_pmset(charged);
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].percent, 100);
        assert_eq!(b[0].status, "Full");

        let discharging =
            " -InternalBattery-0 (id=1)\t87%; discharging; 4:32 remaining present: true\n";
        let b = parse_pmset(discharging);
        assert_eq!(b[0].percent, 87);
        assert_eq!(b[0].status, "Discharging");

        let charging = " -InternalBattery-0 (id=1)\t45%; charging; 1:10 remaining present: true\n";
        assert_eq!(parse_pmset(charging)[0].status, "Charging");

        // Plugged in and held at 77%: that is not charging.
        let held = " -InternalBattery-0 (id=1)\t77%; AC attached; not charging present: true\n";
        assert_eq!(parse_pmset(held)[0].status, "Not charging");

        // Desktop Mac: no battery line at all.
        assert!(parse_pmset("Now drawing from 'AC Power'\n").is_empty());
    }
}
