//! WiFi plugin.
//!
//! Mirrors glances' `wifi` plugin: per-wireless-interface signal strength,
//! link quality, and bitrate. On Linux this shells out to `iw dev <iface>
//! link` for each discovered wireless interface.
//!
//! Wireless interfaces are discovered by walking `/sys/class/net/` and keeping
//! those that expose a `wireless` or `phy80211` sysfs subdirectory (the kernel
//! marker for an 802.11 device). For each, `iw dev <iface> link` yields:
//!
//! ```text
//! Connected to 02:00:5e:10:00:01 (on wlp14s0)
//! \tSSID: CoffeeNet
//! \tfreq: 5785.0
//! \tsignal: -37 dBm
//! \trx bitrate: 8.6 MBit/s HE-MCS 0 HE-NSS 1 HE-GI 0 HE-DCM 0
//! \ttx bitrate: 72.0 MBit/s 80MHz HE-MCS 0 HE-NSS 2 HE-GI 0 HE-DCM 0
//! ```
//!
//! We extract the SSID, signal (dBm), and the TX bitrate (the more relevant
//! direction for upload). When the interface is not connected, `iw` prints
//! `Not connected.` — the plugin reports the interface with empty SSID and a
//! null signal.
//!
//! On non-Linux platforms (or when `iw` is absent / no wireless interfaces
//! exist) the plugin reports an empty list — glances does the same when it
//! can't enumerate a source.
//!
//! Stats JSON:
//! ```json
//! {"wifi": [{"interface": "wlp14s0", "ssid": "MyNetwork",
//!            "signal_dbm": -45, "bitrate": "866.7 MBit/s"}], "time": 0.0}
//! ```

#[cfg(target_os = "linux")]
use std::fs;
#[cfg(target_os = "linux")]
use std::process::Command;

use serde_json::{Value, json};

use crate::plugins::Plugin;

/// Linux network-class sysfs root.
#[cfg(target_os = "linux")]
const SYS_CLASS_NET: &str = "/sys/class/net";

/// Minimum seconds between `iw` queries. Signal strength drifts slowly and
/// each query is a fork+exec per wireless interface — no reason to pay that
/// on every refresh tick.
const MIN_SCAN_INTERVAL_SECS: u64 = 10;

/// WiFi (wireless interface) statistics.
///
/// Scans run on a **background thread**: the Linux backend forks `iw` per
/// interface, and the macOS backend's `system_profiler` takes ~1s — neither
/// may stall the collection tick. The most recent result is replayed between
/// scans.
pub struct WifiPlugin {
    /// Latest completed scan, shared with the background thread.
    snapshot: std::sync::Arc<std::sync::Mutex<Value>>,
    /// Guard so at most one scan runs at a time.
    scan_in_flight: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// When the last scan was dispatched; throttled to
    /// [`MIN_SCAN_INTERVAL_SECS`].
    last_scan: Option<std::time::Instant>,
}

impl WifiPlugin {
    pub fn new() -> Self {
        Self {
            snapshot: std::sync::Arc::new(std::sync::Mutex::new(empty_snapshot())),
            scan_in_flight: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            last_scan: None,
        }
    }
}

impl Default for WifiPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for WifiPlugin {
    fn name(&self) -> &'static str {
        "wifi"
    }

    fn update(&mut self, _system: &sysinfo::System) {
        use std::sync::atomic::Ordering;

        // Throttle, and run the scan off-thread (fork+exec of `iw` per
        // interface on Linux; a ~1s `system_profiler` on macOS). The FIRST
        // scan runs inline so one-shot consumers (`--stdout-json`) get real
        // data — only recurring scans go to the background.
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
                let _guard = crate::plugins::ScanGuard::new(in_flight, "wifi");
                let scanned = collect();
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = scanned;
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
/// platforms without wireless support.
fn empty_snapshot() -> Value {
    json!({ "wifi": [], "time": 0.0 })
}

/// Collect the current WiFi snapshot.
///
/// On Linux this enumerates wireless interfaces and shells out to `iw`;
/// elsewhere it returns the empty placeholder. Failures (missing sysfs, `iw`
/// not installed, command errors) degrade to an empty list rather than
/// propagating — a WiFi outage should never crash the monitor.
fn collect() -> Value {
    #[cfg(target_os = "linux")]
    {
        let interfaces = list_wireless_interfaces();
        let wifi: Vec<Value> = interfaces
            .iter()
            .filter_map(|iface| query_interface(iface))
            .collect();
        json!({ "wifi": wifi, "time": 0.0 })
    }
    #[cfg(target_os = "macos")]
    {
        // `system_profiler SPAirPortDataType -json` reports every AirPort
        // interface with its current network (SSID, signal/noise, PHY rate)
        // without sudo — the `airport` utility was removed in Sonoma and
        // `wdutil` needs root.
        let out = std::process::Command::new("system_profiler")
            .args(["SPAirPortDataType", "-json"])
            .output();
        let Ok(out) = out else {
            return empty_snapshot();
        };
        let body = String::from_utf8_lossy(&out.stdout);
        json!({ "wifi": parse_airport_json(&body), "time": 0.0 })
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        empty_snapshot()
    }
}

/// Parse `system_profiler SPAirPortDataType -json` into the plugin's entry
/// shape (same fields as the Linux `iw` path, so the TUI block and JSON
/// consumers are platform-agnostic). Pure and unit-tested everywhere.
///
/// Interfaces without a current network (awdl0, disconnected en1) are
/// skipped — macOS lists several virtual AirPort interfaces that would only
/// add noise.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn parse_airport_json(body: &str) -> Vec<Value> {
    let Ok(doc) = serde_json::from_str::<Value>(body) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let ifaces = doc
        .get("SPAirPortDataType")
        .and_then(|a| a.get(0))
        .and_then(|d| d.get("spairport_airport_interfaces"))
        .and_then(|v| v.as_array());
    let Some(ifaces) = ifaces else {
        return out;
    };
    for iface in ifaces {
        let name = iface.get("_name").and_then(|v| v.as_str()).unwrap_or("");
        let Some(cur) = iface.get("spairport_current_network_information") else {
            continue;
        };
        let ssid = cur.get("_name").and_then(|v| v.as_str()).unwrap_or("");
        // "spairport_signal_noise": "-40 dBm / -91 dBm" → first integer.
        let signal_dbm = cur
            .get("spairport_signal_noise")
            .and_then(|v| v.as_str())
            .and_then(|sn| sn.split_whitespace().next())
            .and_then(|n| n.parse::<i64>().ok());
        // "spairport_network_rate": 1200 (Mbit/s) — number or string.
        let rate = cur.get("spairport_network_rate");
        let bitrate = match rate {
            Some(Value::Number(n)) => format!("{n} MBit/s"),
            Some(Value::String(s)) => format!("{s} MBit/s"),
            _ => String::new(),
        };
        // awdl0 (AirDrop peer-to-peer) carries a network-information block
        // with no SSID and no signal — as contentless as "not associated".
        if ssid.is_empty() && signal_dbm.is_none() {
            continue;
        }
        out.push(json!({
            "interface": name,
            "ssid": ssid,
            "signal_dbm": signal_dbm,
            "bitrate": bitrate,
            "connected": true,
        }));
    }
    out
}

/// Enumerate wireless interfaces from `/sys/class/net/`.
///
/// An interface is wireless when its sysfs directory contains a `wireless`
/// entry (a symlink to the wiphy) or a `phy80211` subdirectory. Returns the
/// interface names sorted alphabetically for deterministic output.
#[cfg(target_os = "linux")]
fn list_wireless_interfaces() -> Vec<String> {
    let Ok(entries) = fs::read_dir(SYS_CLASS_NET) else {
        return Vec::new();
    };
    let mut ifaces: Vec<String> = entries
        .flatten()
        .filter(|e| {
            let dir = e.path();
            dir.join("wireless").exists() || dir.join("phy80211").exists()
        })
        .filter_map(|e| e.file_name().to_str().map(|s| s.to_string()))
        .collect();
    ifaces.sort();
    ifaces
}

/// Query one wireless interface via `iw dev <iface> link` and build its JSON
/// entry. Returns `None` only when `iw` fails to run at all; a `Not
/// connected.` interface still produces an entry (with null signal).
#[cfg(target_os = "linux")]
fn query_interface(iface: &str) -> Option<Value> {
    let output = Command::new("iw")
        .args(["dev", iface, "link"])
        .output()
        .ok()?;
    // `iw` exits non-zero when not connected; capture stdout regardless.
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr_ok = output.status.success() || stdout.contains("Not connected");
    if !stderr_ok && stdout.is_empty() {
        return None;
    }
    let link = parse_iw_link(&stdout);
    Some(json!({
        "interface": iface,
        "ssid": link.ssid,
        "signal_dbm": link.signal_dbm,
        "bitrate": link.bitrate,
        "connected": link.connected,
    }))
}

/// Parsed fields from `iw dev <iface> link`.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct WifiLink {
    /// SSID string (empty when not connected).
    pub ssid: String,
    /// Signal strength in dBm (None when not connected).
    pub signal_dbm: Option<i64>,
    /// Bitrate string as reported by `iw` (e.g. `"866.7 MBit/s"`).
    pub bitrate: String,
    /// Whether the interface is connected to a BSS.
    pub connected: bool,
}

/// Parse `iw dev <iface> link` output into a [`WifiLink`].
///
/// Public so the parsing logic can be unit-tested without a live `iw`.
/// Recognizes the lines:
/// - `Connected to <bssid>` / `Not connected.`
/// - `SSID: <name>`
/// - `signal: -37 dBm`
/// - `tx bitrate: 866.7 MBit/s …`
///
/// Unknown lines are ignored. Leading whitespace (tabs) on each line is
/// trimmed before matching.
pub fn parse_iw_link(output: &str) -> WifiLink {
    let mut link = WifiLink::default();
    for raw in output.lines() {
        let line = raw.trim();
        if line.starts_with("Connected to ") {
            link.connected = true;
        } else if line == "Not connected." {
            link.connected = false;
        } else if let Some(rest) = line.strip_prefix("SSID:") {
            link.ssid = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("signal:") {
            // "signal: -37 dBm" → take the first numeric token.
            if let Some(num) = rest.split_whitespace().next() {
                link.signal_dbm = num.parse::<i64>().ok();
            }
        } else if let Some(rest) = line.strip_prefix("tx bitrate:") {
            // "tx bitrate: 866.7 MBit/s …" → keep "866.7 MBit/s" (the first
            // two whitespace tokens: the rate and its unit).
            let mut tokens = rest.split_whitespace();
            let rate = tokens.next().unwrap_or("");
            let unit = tokens.next().unwrap_or("");
            if !rate.is_empty() {
                link.bitrate = if unit.is_empty() {
                    rate.to_string()
                } else {
                    format!("{rate} {unit}")
                };
            }
        }
    }
    link
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_is_wifi() {
        assert_eq!(WifiPlugin::new().name(), "wifi");
    }

    #[test]
    fn stats_has_wifi_and_time() {
        let mut p = WifiPlugin::new();
        p.update(&sysinfo::System::new());
        let s = p.stats();
        assert!(s.get("wifi").is_some());
        assert!(s.get("time").is_some());
        assert!(s["wifi"].is_array());
    }

    #[test]
    fn empty_snapshot_is_well_formed() {
        let s = empty_snapshot();
        assert!(s["wifi"].is_array());
        assert!(s["wifi"].as_array().unwrap().is_empty());
        assert_eq!(s["time"], 0.0);
    }

    #[test]
    fn parse_iw_link_connected() {
        let output = "\
Connected to 02:00:5e:10:00:01 (on wlp14s0)
\tSSID: CoffeeNet
\tfreq: 5785.0
\tRX: 5616566 bytes (27704 packets)
\tTX: 224345 bytes (1373 packets)
\tsignal: -37 dBm
\trx bitrate: 8.6 MBit/s HE-MCS 0 HE-NSS 1 HE-GI 0 HE-DCM 0
\ttx bitrate: 72.0 MBit/s 80MHz HE-MCS 0 HE-NSS 2 HE-GI 0 HE-DCM 0
\tbss flags: short-slot-time
\tdtim period: 1
\tbeacon int: 100
";
        let link = parse_iw_link(output);
        assert!(link.connected);
        assert_eq!(link.ssid, "CoffeeNet");
        assert_eq!(link.signal_dbm, Some(-37));
        assert_eq!(link.bitrate, "72.0 MBit/s");
    }

    #[test]
    fn parse_iw_link_not_connected() {
        let output = "Not connected.\n";
        let link = parse_iw_link(output);
        assert!(!link.connected);
        assert!(link.ssid.is_empty());
        assert_eq!(link.signal_dbm, None);
        assert!(link.bitrate.is_empty());
    }

    #[test]
    fn parse_iw_link_strong_signal() {
        let output = "\
Connected to aa:bb:cc:dd:ee:ff (on wlan0)
\tSSID: HomeNet
\tsignal: -45 dBm
\ttx bitrate: 866.7 MBit/s VHT-MCS 9 80MHz
";
        let link = parse_iw_link(output);
        assert!(link.connected);
        assert_eq!(link.ssid, "HomeNet");
        assert_eq!(link.signal_dbm, Some(-45));
        assert_eq!(link.bitrate, "866.7 MBit/s");
    }

    #[test]
    fn parse_iw_link_weak_signal_double_digit() {
        let output = "\
Connected to 00:11:22:33:44:55 (on wlan0)
\tSSID: FarAway
\tsignal: -89 dBm
\ttx bitrate: 6.0 MBit/s
";
        let link = parse_iw_link(output);
        assert_eq!(link.signal_dbm, Some(-89));
        assert_eq!(link.bitrate, "6.0 MBit/s");
    }

    #[test]
    fn parse_iw_link_empty_output() {
        let link = parse_iw_link("");
        assert!(!link.connected);
        assert!(link.ssid.is_empty());
        assert_eq!(link.signal_dbm, None);
    }

    #[test]
    fn parse_iw_link_signal_without_unit() {
        // Malformed signal line (no dBm unit) — still parse the number.
        let output = "\tsignal: -50\n";
        let link = parse_iw_link(output);
        assert_eq!(link.signal_dbm, Some(-50));
    }

    #[test]
    fn parse_airport_json_extracts_connected_interfaces() {
        // Shape captured from a real macOS 15 `system_profiler
        // SPAirPortDataType -json` run (fields trimmed).
        let body = r#"{"SPAirPortDataType":[{"spairport_airport_interfaces":[
            {"_name":"en0","spairport_current_network_information":
                {"_name":"CoffeeNet","spairport_signal_noise":"-40 dBm / -91 dBm",
                 "spairport_network_rate":1200}},
            {"_name":"awdl0","spairport_current_network_information":
                {"spairport_network_rate":0}}
        ]}]}"#;
        let wifi = parse_airport_json(body);
        assert_eq!(wifi.len(), 1, "contentless interfaces (awdl0) are skipped");
        assert_eq!(wifi[0]["interface"], "en0");
        assert_eq!(wifi[0]["ssid"], "CoffeeNet");
        assert_eq!(wifi[0]["signal_dbm"], -40);
        assert_eq!(wifi[0]["bitrate"], "1200 MBit/s");
    }

    #[test]
    fn parse_airport_json_tolerates_garbage() {
        assert!(parse_airport_json("not json").is_empty());
        assert!(parse_airport_json("{}").is_empty());
    }
}
