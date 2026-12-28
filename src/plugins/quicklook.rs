//! Quicklook plugin.
//!
//! Mirrors glances' `quicklook` plugin: a compact summary bar of the three
//! headline metrics — CPU busy percent, memory used percent, swap used percent.
//! It reads these directly from the passed-in `System` on each update so it
//! stays self-contained (no cross-plugin wiring).

use serde_json::{Value, json};

use crate::plugins::Plugin;
use crate::plugins::memory::percent_of;

/// Compact headline summary: cpu/mem/swap percent.
pub struct QuicklookPlugin {
    cpu: f32,
    mem_percent: f32,
    swap_percent: f32,
}

impl QuicklookPlugin {
    pub fn new() -> Self {
        Self {
            cpu: 0.0,
            mem_percent: 0.0,
            swap_percent: 0.0,
        }
    }
}

impl Default for QuicklookPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for QuicklookPlugin {
    fn name(&self) -> &'static str {
        "quicklook"
    }

    fn update(&mut self, system: &sysinfo::System) {
        self.cpu = system.global_cpu_usage();
        self.mem_percent = percent_of(system.used_memory(), system.total_memory());
        self.swap_percent = percent_of(system.used_swap(), system.total_swap());
    }

    fn stats(&self) -> Value {
        json!({
            "cpu": round1(self.cpu),
            "mem": round1(self.mem_percent),
            "swap": round1(self.swap_percent),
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
    fn name_is_quicklook() {
        assert_eq!(QuicklookPlugin::new().name(), "quicklook");
    }

    #[test]
    fn stats_has_cpu_mem_swap() {
        let mut p = QuicklookPlugin::new();
        let sys = sysinfo::System::new();
        p.update(&sys);
        let s = p.stats();
        for key in ["cpu", "mem", "swap"] {
            assert!(s.get(key).is_some(), "missing field: {key}");
        }
        // All percentages are in [0, 100].
        for key in ["cpu", "mem", "swap"] {
            let v = s[key].as_f64().unwrap();
            assert!((0.0..=100.0).contains(&v), "{key} out of range: {v}");
        }
    }
}
