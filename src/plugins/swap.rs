//! Swap usage plugin.
//!
//! Mirrors glances' `memswap` plugin: `total`, `used`, `free`, `percent`.

use serde_json::{Value, json};

use crate::plugins::Plugin;
use crate::plugins::memory::percent_of;

/// Swap usage statistics.
pub struct SwapPlugin {
    total: u64,
    used: u64,
    free: u64,
    percent: f32,
}

impl SwapPlugin {
    pub fn new() -> Self {
        Self {
            total: 0,
            used: 0,
            free: 0,
            percent: 0.0,
        }
    }
}

impl Default for SwapPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for SwapPlugin {
    fn name(&self) -> &'static str {
        "memswap"
    }

    fn update(&mut self, system: &sysinfo::System) {
        self.total = system.total_swap();
        self.used = system.used_swap();
        self.free = system.free_swap();
        self.percent = percent_of(self.used, self.total);
    }

    fn stats(&self) -> Value {
        json!({
            "total": self.total,
            "used": self.used,
            "free": self.free,
            "percent": round1(self.percent),
        })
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
    fn name_is_memswap() {
        assert_eq!(SwapPlugin::new().name(), "memswap");
    }

    #[test]
    fn stats_fields_present() {
        let mut p = SwapPlugin::new();
        let sys = sysinfo::System::new();
        p.update(&sys);
        let s = p.stats();
        for key in ["total", "used", "free", "percent"] {
            assert!(s.get(key).is_some(), "missing field: {key}");
        }
    }
}
