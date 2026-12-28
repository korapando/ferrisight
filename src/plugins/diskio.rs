//! Disk I/O plugin.
//!
//! Mirrors glances' `diskio` plugin: per-disk read/write byte counts and
//! per-second rates. sysinfo exposes per-disk I/O via `Disk::usage()` (a
//! [`sysinfo::DiskUsage`] with cumulative and since-last-refresh fields). The
//! plugin owns its own [`sysinfo::Disks`] because disks aren't part of
//! `System`.

use std::time::Instant;

use serde_json::{Value, json};

use crate::plugins::Plugin;

/// Per-disk I/O statistics.
pub struct DiskIoPlugin {
    disks: sysinfo::Disks,
    /// Timestamp of the previous update, for rate computation.
    last: Option<Instant>,
    /// Elapsed seconds since the previous update (0 on the first sample).
    elapsed: f64,
    /// Cached snapshot built during the last `update`.
    snapshot: Value,
}

impl DiskIoPlugin {
    pub fn new() -> Self {
        Self {
            disks: sysinfo::Disks::new_with_refreshed_list(),
            last: None,
            elapsed: 0.0,
            snapshot: json!({ "disks": [], "time_since_update": 0.0 }),
        }
    }
}

impl Default for DiskIoPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for DiskIoPlugin {
    fn name(&self) -> &'static str {
        "diskio"
    }

    fn update(&mut self, _system: &sysinfo::System) {
        // Refresh each disk's I/O counters. `refresh(true)` would drop disks
        // that disappeared; we want stable identity for rate math, so refresh
        // in place without removing unlisted disks.
        for disk in self.disks.list_mut() {
            disk.refresh();
        }

        let now = Instant::now();
        let elapsed = self
            .last
            .map(|t| now.duration_since(t).as_secs_f64())
            .unwrap_or(0.0);

        let entries: Vec<Value> = self
            .disks
            .list()
            .iter()
            .map(|disk| {
                let usage = disk.usage();
                // `written_bytes`/`read_bytes` are since the last refresh; rate
                // them against the update interval.
                let (rx_rate, tx_rate) = if elapsed > 0.0 {
                    (
                        usage.read_bytes as f64 / elapsed,
                        usage.written_bytes as f64 / elapsed,
                    )
                } else {
                    (0.0, 0.0)
                };
                json!({
                    "disk_name": disk.name().to_string_lossy(),
                    "read_bytes": usage.total_read_bytes,
                    "written_bytes": usage.total_written_bytes,
                    "read_bytes_per_sec": rx_rate,
                    "written_bytes_per_sec": tx_rate,
                })
            })
            .collect();

        self.last = Some(now);
        self.elapsed = elapsed;
        self.snapshot = json!({
            "disks": entries,
            "time_since_update": elapsed,
        });
    }

    fn stats(&self) -> Value {
        self.snapshot.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_is_diskio() {
        assert_eq!(DiskIoPlugin::new().name(), "diskio");
    }

    #[test]
    fn stats_has_disks_and_time() {
        let mut p = DiskIoPlugin::new();
        let sys = sysinfo::System::new();
        p.update(&sys);
        let s = p.stats();
        assert!(s.get("disks").is_some());
        assert!(s.get("time_since_update").is_some());
        assert!(s["disks"].is_array());
    }
}
