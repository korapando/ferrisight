//! OOM-kill forensics — what did the kernel's OOM killer eat, and when?
//!
//! When a process vanishes because the kernel killed it, nothing in a
//! normal process list explains the disappearance — the evidence lives in
//! the kernel log. This plugin scans `journalctl -k` for OOM-kill records
//! (both the global `Out of memory: Killed process …` and the cgroup
//! `Memory cgroup out of memory: Killed process …` variants) and surfaces
//! them as structured events; the [`AlertTracker`](crate::stats::alerts)
//! turns each into a critical alert-log entry, so the ALERTS panel answers
//! "chrome is gone — did the OOM killer take it?" directly.
//!
//! The scan shells out to `journalctl -k -o short-unix --since -24hours`
//! on a **background thread**, throttled to once per [`SCAN_INTERVAL_SECS`]
//! (the first scan runs inline so one-shot consumers see real data — the
//! wifi/SMART contract). Hosts without journalctl (macOS, minimal
//! containers) report an empty list.
//!
//! Stats JSON:
//! ```json
//! {"oomkills": [{"pid": 302598, "name": "chrome", "epoch": 1785540000,
//!                "ago_s": 93, "anon_rss_kb": 4194304}], "time": 0.0}
//! ```

use serde_json::{Value, json};

use crate::plugins::Plugin;

/// Minimum seconds between journal scans — OOM kills are rare events and
/// the journal read walks up to 24h of kernel messages.
const SCAN_INTERVAL_SECS: u64 = 60;

/// How far back the journal scan looks. Only the Linux scan path reads it.
#[cfg(target_os = "linux")]
const LOOKBACK: &str = "-24hours";

/// One parsed kill record: `(epoch_secs, pid, name, anon_rss_kb)`.
type KillRecord = (i64, u32, String, u64);

/// OOM-kill event scanner.
pub struct OomPlugin {
    /// Latest scan result, oldest first, shared with the background thread.
    kills: std::sync::Arc<std::sync::Mutex<Vec<KillRecord>>>,
    /// Guard so at most one scan runs at a time.
    scan_in_flight: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// When the last scan was dispatched.
    last_scan: Option<std::time::Instant>,
}

impl OomPlugin {
    pub fn new() -> Self {
        Self {
            kills: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            scan_in_flight: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            last_scan: None,
        }
    }
}

impl Default for OomPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for OomPlugin {
    fn name(&self) -> &'static str {
        "oom"
    }

    fn update(&mut self, _system: &sysinfo::System) {
        use std::sync::atomic::Ordering;

        let first = self.last_scan.is_none();
        let due = self
            .last_scan
            .is_none_or(|t| t.elapsed().as_secs() >= SCAN_INTERVAL_SECS);
        if due && !self.scan_in_flight.swap(true, Ordering::AcqRel) {
            self.last_scan = Some(std::time::Instant::now());
            let slot = std::sync::Arc::clone(&self.kills);
            let in_flight = std::sync::Arc::clone(&self.scan_in_flight);
            let scan = move || {
                // Clears the in-flight flag even if this scan panics; without it a
                // panic here would stop this plugin scanning for the process's life.
                let _guard = crate::plugins::ScanGuard::new(in_flight, "oom");
                let found = scan_journal();
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = found;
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
        // subprocess/socket round-trip (journalctl walks 24h of kernel log). Keep serving the cached
        // snapshot; the first tick after a client returns refreshes fully.
    }

    fn stats(&self) -> Value {
        let now = now_epoch_secs();
        let kills: Vec<Value> = self
            .kills
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(epoch, pid, name, rss_kb)| {
                json!({
                    "epoch": epoch,
                    "ago_s": (now - epoch).max(0),
                    "pid": pid,
                    "name": name,
                    "anon_rss_kb": rss_kb,
                })
            })
            .collect();
        json!({ "oomkills": kills, "time": 0.0 })
    }
}

/// Seconds since the Unix epoch.
fn now_epoch_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Run the journal scan. Missing `journalctl`, permission errors, or a
/// non-zero exit all degrade to an empty list.
fn scan_journal() -> Vec<KillRecord> {
    #[cfg(target_os = "linux")]
    {
        let out = std::process::Command::new("journalctl")
            .args(["-k", "-o", "short-unix", "--no-pager", "--since", LOOKBACK])
            .output();
        match out {
            Ok(o) if o.status.success() => parse_journal(&String::from_utf8_lossy(&o.stdout)),
            _ => Vec::new(),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        Vec::new()
    }
}

/// Parse `journalctl -k -o short-unix` output for OOM-kill records.
///
/// Matches the kernel's `oom_kill_process` report in both flavors:
/// ```text
/// 1785540000.123456 host kernel: Out of memory: Killed process 302598 (chrome) total-vm:8000000kB, anon-rss:4194304kB, …
/// 1785540000.123456 host kernel: Memory cgroup out of memory: Killed process 17 (hog) total-vm:…
/// ```
#[cfg(any(target_os = "linux", test))]
fn parse_journal(text: &str) -> Vec<KillRecord> {
    let mut out = Vec::new();
    for line in text.lines() {
        let Some(kp) = line.find("Killed process ") else {
            continue;
        };
        // Guard against unrelated "Killed process" strings: the OOM report
        // always carries an "out of memory:" prefix (either flavor).
        if !line[..kp].to_ascii_lowercase().contains("out of memory") {
            continue;
        }
        let epoch = line
            .split_whitespace()
            .next()
            .and_then(|ts| ts.split('.').next())
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        let rest = &line[kp + "Killed process ".len()..];
        let mut it = rest.splitn(2, ' ');
        let Some(pid) = it.next().and_then(|p| p.parse::<u32>().ok()) else {
            continue;
        };
        let tail = it.next().unwrap_or("");
        // "(name) total-vm:…" — the name is parenthesized and may itself
        // contain spaces; take everything to the LAST ')' before " total-vm".
        let name = tail
            .strip_prefix('(')
            .and_then(|t| t.split(") total-vm").next())
            .unwrap_or("?")
            .to_string();
        let anon_rss_kb = tail
            .split("anon-rss:")
            .nth(1)
            .and_then(|t| t.split("kB").next())
            .and_then(|n| n.trim().parse::<u64>().ok())
            .unwrap_or(0);
        out.push((epoch, pid, name, anon_rss_kb));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_is_oom() {
        assert_eq!(OomPlugin::new().name(), "oom");
    }

    #[test]
    fn parse_extracts_global_and_cgroup_kills() {
        let text = "\
1785540000.123456 host kernel: Out of memory: Killed process 302598 (chrome renderer) total-vm:8000000kB, anon-rss:4194304kB, file-rss:0kB, shmem-rss:0kB, UID:1000 pgtables:8000kB oom_score_adj:300\n\
1785540100.500000 host kernel: Memory cgroup out of memory: Killed process 17 (hog) total-vm:200000kB, anon-rss:65536kB, file-rss:128kB, shmem-rss:0kB, UID:1000 pgtables:200kB oom_score_adj:0\n\
1785540200.000000 host kernel: usb 1-2: device descriptor read, error -71\n";
        let kills = parse_journal(text);
        assert_eq!(kills.len(), 2);
        assert_eq!(
            kills[0],
            (1785540000, 302598, "chrome renderer".to_string(), 4194304)
        );
        assert_eq!(kills[1], (1785540100, 17, "hog".to_string(), 65536));
    }

    #[test]
    fn parse_ignores_unrelated_killed_process_strings() {
        // "Killed process" without the OOM prefix must not match.
        let text = "1785540000.0 host kernel: audit: Killed process 99 (x) by signal\n";
        assert!(parse_journal(text).is_empty());
    }

    #[test]
    fn stats_shape_is_stable() {
        let mut p = OomPlugin::new();
        p.update(&sysinfo::System::new());
        let s = p.stats();
        assert!(s["oomkills"].is_array());
    }
}
