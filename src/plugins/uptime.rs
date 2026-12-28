//! Uptime plugin.
//!
//! Mirrors glances' `uptime` plugin: seconds since boot. sysinfo exposes this
//! as `System::uptime()` (an associated function).

use serde_json::{Value, json};

use crate::plugins::Plugin;

/// System uptime statistics.
pub struct UptimePlugin {
    uptime: u64,
}

impl UptimePlugin {
    pub fn new() -> Self {
        Self { uptime: 0 }
    }
}

impl Default for UptimePlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for UptimePlugin {
    fn name(&self) -> &'static str {
        "uptime"
    }

    fn update(&mut self, _system: &sysinfo::System) {
        self.uptime = sysinfo::System::uptime();
    }

    fn stats(&self) -> Value {
        json!({
            "seconds": self.uptime,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_is_uptime() {
        assert_eq!(UptimePlugin::new().name(), "uptime");
    }

    #[test]
    fn stats_has_seconds() {
        let mut p = UptimePlugin::new();
        let sys = sysinfo::System::new();
        p.update(&sys);
        let s = p.stats();
        assert!(s.get("seconds").is_some());
        // Uptime should be non-negative; on a live system it's large, but we
        // only assert it fits in a sane range to avoid flakes in CI sandboxes.
        let secs = s["seconds"].as_u64().unwrap();
        assert!(secs < 365 * 24 * 3600 * 10);
    }
}
