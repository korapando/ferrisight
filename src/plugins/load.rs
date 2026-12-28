//! Load average plugin.
//!
//! Mirrors glances' `load` plugin: the 1/5/15-minute load averages and the
//! logical core count (so the UI can show load relative to cores).

use serde_json::{Value, json};

use crate::plugins::Plugin;

/// Load-average statistics.
pub struct LoadPlugin {
    min1: f64,
    min5: f64,
    min15: f64,
    cpucore: usize,
}

impl LoadPlugin {
    pub fn new() -> Self {
        Self {
            min1: 0.0,
            min5: 0.0,
            min15: 0.0,
            cpucore: 0,
        }
    }
}

impl Default for LoadPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for LoadPlugin {
    fn name(&self) -> &'static str {
        "load"
    }

    fn update(&mut self, system: &sysinfo::System) {
        let la = sysinfo::System::load_average();
        self.min1 = la.one;
        self.min5 = la.five;
        self.min15 = la.fifteen;
        self.cpucore = system.cpus().len();
    }

    fn stats(&self) -> Value {
        // Windows keeps no load average; sysinfo's 0 would read as idle.
        let known = |v: f64| (!cfg!(windows)).then(|| round2(v));
        json!({
            "min1": known(self.min1),
            "min5": known(self.min5),
            "min15": known(self.min15),
            "cpucore": self.cpucore,
        })
    }
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_is_load() {
        assert_eq!(LoadPlugin::new().name(), "load");
    }

    #[test]
    fn stats_fields_present_and_nonneg() {
        let mut p = LoadPlugin::new();
        let sys = sysinfo::System::new();
        p.update(&sys);
        let s = p.stats();
        for key in ["min1", "min5", "min15", "cpucore"] {
            assert!(s.get(key).is_some(), "missing field: {key}");
        }
        assert_eq!(s["min1"].as_f64().is_some_and(|v| v >= 0.0), !cfg!(windows));
        assert!(s["cpucore"].as_u64().unwrap() <= 1024);
    }
}
