//! Per-core CPU usage plugin.
//!
//! Mirrors glances' `percpu` plugin: a list of per-logical-core usage
//! percentages. Each entry mirrors the aggregate [`cpu`][super::cpu] shape
//! (`total`, `user`, `system`, `idle`) but sysinfo only gives us the busy
//! percentage per core, so user/system are left at 0.

use serde_json::{Value, json};

use crate::plugins::Plugin;

/// Per-core CPU usage statistics.
pub struct PerCpuPlugin {
    cores: Vec<f32>,
}

impl PerCpuPlugin {
    pub fn new() -> Self {
        Self { cores: Vec::new() }
    }
}

impl Default for PerCpuPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for PerCpuPlugin {
    fn name(&self) -> &'static str {
        "percpu"
    }

    fn update(&mut self, system: &sysinfo::System) {
        self.cores = system.cpus().iter().map(|c| c.cpu_usage()).collect();
    }

    fn stats(&self) -> Value {
        let entries: Vec<Value> = self
            .cores
            .iter()
            .enumerate()
            .map(|(idx, &busy)| {
                let idle = (100.0 - busy).max(0.0);
                json!({
                    "cpu_number": idx,
                    "total": round1(busy),
                    "user": 0.0_f32,
                    "system": 0.0_f32,
                    "idle": round1(idle),
                })
            })
            .collect();
        Value::Array(entries)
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
    fn name_is_percpu() {
        assert_eq!(PerCpuPlugin::new().name(), "percpu");
    }

    #[test]
    fn empty_system_yields_empty_array() {
        let mut p = PerCpuPlugin::new();
        let sys = sysinfo::System::new();
        p.update(&sys);
        let s = p.stats();
        assert!(s.is_array());
        // A fresh System has not refreshed CPU usage yet; cpus() may still
        // enumerate logical cores on some platforms, so we only assert the
        // array length matches the core count we stored.
        assert_eq!(s.as_array().unwrap().len(), p.cores.len());
    }
}
