//! TCP connection-state plugin.
//!
//! Mirrors glances' `connections` plugin: counts every TCP socket on the host
//! grouped by its kernel state (`ESTABLISHED`, `LISTEN`, `TIME_WAIT`, …).
//!
//! On Linux the socket table lives in `/proc/net/tcp` (IPv4) and
//! `/proc/net/tcp6` (IPv6). Each row carries a two-hex-digit state code; this
//! plugin translates every code via [`ports::state_name`] and tallies the
//! result. On non-Linux platforms (or when `/proc` is unavailable) the plugin
//! reports an empty map — glances does the same when it can't read a source.
//!
//! Stats JSON:
//! ```json
//! {"connections": {"ESTABLISHED": 5, "LISTEN": 12, "TIME_WAIT": 3},
//!  "total": 20, "time": 0.0}
//! ```
//!
//! The TCP-row parser is shared with the [`ports`][crate::plugins::ports]
//! plugin to avoid a duplicate `/proc/net/tcp` reader.

#[cfg(target_os = "linux")]
use std::collections::BTreeMap;
#[cfg(target_os = "linux")]
use std::fs;

use serde_json::{Value, json};

use crate::plugins::Plugin;
#[cfg(target_os = "linux")]
use crate::plugins::ports::{parse_tcp_table, state_name};

/// The IPv4 TCP socket table (Linux).
#[cfg(target_os = "linux")]
const PROC_NET_TCP: &str = "/proc/net/tcp";
/// The IPv6 TCP socket table (Linux).
#[cfg(target_os = "linux")]
const PROC_NET_TCP6: &str = "/proc/net/tcp6";

/// TCP connection-state statistics.
/// Minimum seconds between socket-table scans. Counting connection states
/// means parsing `/proc/net/{tcp,tcp6,udp,udp6}`, which on a busy host costs
/// ~10ms — for an aggregate that moves slowly and is displayed as a handful
/// of counters.
const SCAN_INTERVAL_SECS: u64 = 5;

/// Connection-state statistics.
///
/// Scans run on a **background thread** (the same contract as ports/sensors:
/// first scan inline for one-shot consumers, cached snapshot replayed in
/// between) so the socket-table parse never lands on the collection tick.
pub struct ConnectionsPlugin {
    /// Latest completed scan, shared with the background thread.
    snapshot: std::sync::Arc<std::sync::Mutex<Value>>,
    /// Guard so at most one scan runs at a time.
    scan_in_flight: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// When the last scan was dispatched.
    last_scan: Option<std::time::Instant>,
}

impl ConnectionsPlugin {
    pub fn new() -> Self {
        Self {
            snapshot: std::sync::Arc::new(std::sync::Mutex::new(empty_snapshot())),
            scan_in_flight: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            last_scan: None,
        }
    }
}

impl Default for ConnectionsPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for ConnectionsPlugin {
    fn name(&self) -> &'static str {
        "connections"
    }

    fn update(&mut self, _system: &sysinfo::System) {
        use std::sync::atomic::Ordering;

        let first = self.last_scan.is_none();
        let due = self
            .last_scan
            .is_none_or(|t| t.elapsed().as_secs() >= SCAN_INTERVAL_SECS);
        if due && !self.scan_in_flight.swap(true, Ordering::AcqRel) {
            self.last_scan = Some(std::time::Instant::now());
            let slot = std::sync::Arc::clone(&self.snapshot);
            let in_flight = std::sync::Arc::clone(&self.scan_in_flight);
            let scan = move || {
                // Clears the in-flight flag even if this scan panics; without it a
                // panic here would stop this plugin scanning for the process's life.
                let _guard = crate::plugins::ScanGuard::new(in_flight, "connections");
                let snap = collect();
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = snap;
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
/// platforms without `/proc` support.
fn empty_snapshot() -> Value {
    json!({ "connections": {}, "total": 0, "time": 0.0 })
}

/// Collect the current connection-state snapshot.
///
/// On Linux this walks `/proc/net/tcp` and `/proc/net/tcp6`, counting each row
/// by its translated state name; elsewhere it returns the empty placeholder.
/// Failures (missing files, unreadable rows) degrade to an empty map rather
/// than propagating — a `/proc` outage should never crash the monitor.
fn collect() -> Value {
    #[cfg(target_os = "linux")]
    {
        let mut counts: BTreeMap<&'static str, u64> = BTreeMap::new();
        let mut total: u64 = 0;

        for path in [PROC_NET_TCP, PROC_NET_TCP6] {
            let Ok(contents) = fs::read_to_string(path) else {
                continue;
            };
            for entry in parse_tcp_table(&contents) {
                let name = state_name(&entry.state_hex);
                *counts.entry(name).or_insert(0) += 1;
                total += 1;
            }
        }

        // BTreeMap iterates in sorted key order, so the emitted JSON is
        // deterministic across refreshes (ESTABLISHED before LISTEN before …).
        let connections: serde_json::Map<String, Value> = counts
            .into_iter()
            .map(|(k, v)| (k.to_string(), Value::from(v)))
            .collect();

        json!({
            "connections": Value::Object(connections),
            "total": total,
            "time": 0.0,
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        empty_snapshot()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_is_connections() {
        assert_eq!(ConnectionsPlugin::new().name(), "connections");
    }

    #[test]
    fn stats_has_connections_and_total() {
        let mut p = ConnectionsPlugin::new();
        p.update(&sysinfo::System::new());
        let s = p.stats();
        assert!(s.get("connections").is_some());
        assert!(s.get("total").is_some());
        assert!(s.get("time").is_some());
        assert!(s["connections"].is_object());
    }

    #[test]
    fn empty_snapshot_is_well_formed() {
        let s = empty_snapshot();
        assert!(s["connections"].is_object());
        assert!(s["connections"].as_object().unwrap().is_empty());
        assert_eq!(s["total"], 0);
        assert_eq!(s["time"], 0.0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn collect_counts_states_and_total() {
        // Three ESTABLISHED + two LISTEN + one TIME_WAIT = total 6.
        let contents = "\
  sl  local_address rem_address   st
   0: 0100007F:AB95 0A0B0C0D:0050 01
   1: 0100007F:0016 0A0B0C0D:0050 01
   2: 0100007F:9CC7 0A0B0C0D:0050 01
   3: 0100007F:0016 00000000:0000 0A
   4: 00000000:0016 00000000:0000 0A
   5: 0100007F:9CC8 0A0B0C0D:0050 06
";
        let counts = count_states(contents);
        assert_eq!(counts.get("ESTABLISHED"), Some(&3));
        assert_eq!(counts.get("LISTEN"), Some(&2));
        assert_eq!(counts.get("TIME_WAIT"), Some(&1));
        // 6 total rows.
        assert_eq!(counts.values().sum::<u64>(), 6);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn collect_ignores_header_and_blank_lines() {
        // Header + a single blank line must not inflate the counts.
        let contents = "\
  sl  local_address rem_address   st

   0: 0100007F:0016 00000000:0000 0A
";
        let counts = count_states(contents);
        assert_eq!(counts.get("LISTEN"), Some(&1));
        assert_eq!(counts.values().sum::<u64>(), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn collect_unknown_state_counted_as_unknown() {
        // A bogus state code still counts toward the total, classified UNKNOWN.
        let contents =
            "  sl  local_address rem_address   st\n   0: 0100007F:0016 00000000:0000 FF\n";
        let counts = count_states(contents);
        assert_eq!(counts.get("UNKNOWN"), Some(&1));
        assert_eq!(counts.values().sum::<u64>(), 1);
    }

    /// Helper: count the states in a `/proc/net/tcp`-style blob, returning a
    /// `state-name → count` map. Mirrors what [`collect`] does against the live
    /// files, but on a fixture so it can be tested without a real `/proc`.
    #[cfg(target_os = "linux")]
    fn count_states(contents: &str) -> BTreeMap<&'static str, u64> {
        let mut counts: BTreeMap<&'static str, u64> = BTreeMap::new();
        for entry in parse_tcp_table(contents) {
            *counts.entry(state_name(&entry.state_hex)).or_insert(0) += 1;
        }
        counts
    }
}
