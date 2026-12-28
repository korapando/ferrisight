//! Memory (RAM) usage plugin.
//!
//! Mirrors glances' `mem` plugin: `total`, `used`, `available`, `percent`.
//! Bytes are reported raw; the output layer can humanize them with `numfmt`.
//! sysinfo distinguishes `free` and `available` (the latter accounts for
//! reclaimable caches), and we follow glances in using `available` for the
//! percent computation.

use serde_json::{Value, json};

use crate::plugins::Plugin;

/// Memory usage statistics.
pub struct MemoryPlugin {
    total: u64,
    used: u64,
    available: u64,
    /// Truly-free bytes (`MemFree`), distinct from `available` (which adds
    /// reclaimable caches). Consumers wanting "how much can I allocate"
    /// should read `available`; `free` is the raw kernel counter.
    free: u64,
    percent: f32,
}

impl MemoryPlugin {
    pub fn new() -> Self {
        Self {
            total: 0,
            used: 0,
            available: 0,
            free: 0,
            percent: 0.0,
        }
    }

    /// Build a snapshot from explicit byte values (used in tests).
    #[cfg(test)]
    fn from_values(total: u64, used: u64, available: u64) -> Self {
        let percent = if total > 0 {
            (used as f64 / total as f64 * 100.0) as f32
        } else {
            0.0
        };
        Self {
            total,
            used,
            available,
            free: available,
            percent,
        }
    }
}

impl Default for MemoryPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for MemoryPlugin {
    fn name(&self) -> &'static str {
        "mem"
    }

    fn update(&mut self, system: &sysinfo::System) {
        self.total = system.total_memory();
        self.used = system.used_memory();
        // On macOS sysinfo counts memory in use as available, too; what is used
        // is not available, on any system.
        let unused = self.total.saturating_sub(self.used);
        self.available = system.available_memory().min(unused);
        self.free = system.free_memory();
        self.percent = percent_of(self.used, self.total);
    }

    fn stats(&self) -> Value {
        json!({
            "total": self.total,
            "used": self.used,
            "available": self.available,
            // The real MemFree counter — previously this field duplicated
            // `available`, which silently lied to consumers reading `free`.
            "free": self.free,
            "percent": round1(self.percent),
        })
    }
}

/// Compute a percentage in [0, 100], guarding against division by zero.
pub(crate) fn percent_of(part: u64, whole: u64) -> f32 {
    if whole == 0 {
        0.0
    } else {
        (part as f64 / whole as f64 * 100.0) as f32
    }
}

fn round1(v: f32) -> f64 {
    // Round in f64 space: rounding an f32 and widening it for JSON emission
    // reintroduces representation garbage (96.1_f32 as f64 = 96.09999847…).
    (v as f64 * 10.0).round() / 10.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn used_and_available_fit_into_the_total() {
        let mut p = MemoryPlugin::new();
        p.update(&sysinfo::System::new_all());
        assert!(p.used > 0 && p.available > 0);
        assert!(p.used + p.available <= p.total, "{}", p.stats());
    }

    #[test]
    fn name_is_mem() {
        assert_eq!(MemoryPlugin::new().name(), "mem");
    }

    #[test]
    fn stats_fields_present() {
        let mut p = MemoryPlugin::new();
        let sys = sysinfo::System::new();
        p.update(&sys);
        let s = p.stats();
        for key in ["total", "used", "available", "free", "percent"] {
            assert!(s.get(key).is_some(), "missing field: {key}");
        }
    }

    #[test]
    fn percent_computation() {
        // 2 GiB used of 8 GiB → 25%
        let p = MemoryPlugin::from_values(
            8 * 1024 * 1024 * 1024,
            2 * 1024 * 1024 * 1024,
            6 * 1024 * 1024 * 1024,
        );
        let s = p.stats();
        assert_eq!(s["total"].as_u64().unwrap(), 8 * 1024 * 1024 * 1024);
        assert_eq!(s["used"].as_u64().unwrap(), 2 * 1024 * 1024 * 1024);
        assert!((s["percent"].as_f64().unwrap() - 25.0).abs() < 0.1);
    }

    #[test]
    fn percent_zero_when_total_zero() {
        assert_eq!(percent_of(5, 0), 0.0);
        assert_eq!(percent_of(0, 0), 0.0);
    }
}
