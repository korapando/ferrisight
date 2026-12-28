//! Pressure Stall Information (PSI) plugin — `/proc/pressure/{cpu,memory,io}`.
//!
//! PSI is the kernel's own leading indicator of resource pressure (Linux ≥
//! 4.20): for each resource it reports the share of recent wall-clock time in
//! which tasks were **stalled** waiting for that resource.
//!
//! - `some avg10` — % of the last 10s in which *at least one* task stalled.
//! - `full avg10` — % in which *all* non-idle tasks stalled simultaneously
//!   (memory/io only; a strong "the box is thrashing" signal).
//!
//! Unlike utilization (a 100%-busy CPU can be perfectly healthy), stall time
//! directly measures felt latency — it rises *before* iowait looks scary and
//! before swap fills. Glances has no PSI surface; this goes beyond it.
//!
//! Stats JSON (flat keys so consumers don't need nested lookups):
//! ```json
//! {"supported": true,
//!  "cpu_some_avg10": 0.5, "cpu_some_avg60": 0.2,
//!  "memory_some_avg10": 0.0, "memory_full_avg10": 0.0,
//!  "io_some_avg10": 12.4, "io_full_avg10": 3.1, ...}
//! ```
//! On kernels without PSI (or non-Linux) only `{"supported": false}` is
//! emitted, so consumers can distinguish "no pressure" from "no data".

use serde_json::{Value, json};

use crate::plugins::Plugin;

/// Pressure Stall Information (Linux `/proc/pressure`).
pub struct PsiPlugin {
    snapshot: Value,
}

impl PsiPlugin {
    pub fn new() -> Self {
        Self {
            snapshot: json!({ "supported": false }),
        }
    }
}

impl Default for PsiPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for PsiPlugin {
    fn name(&self) -> &'static str {
        "psi"
    }

    fn update(&mut self, _system: &sysinfo::System) {
        self.snapshot = collect();
    }

    fn stats(&self) -> Value {
        self.snapshot.clone()
    }
}

/// Read and parse all three pressure files. Any missing/unreadable file
/// (old kernel, non-Linux, restricted /proc) yields `supported: false`.
fn collect() -> Value {
    #[cfg(target_os = "linux")]
    {
        let mut map = serde_json::Map::new();
        let mut any = false;
        for resource in ["cpu", "memory", "io"] {
            let path = format!("/proc/pressure/{resource}");
            if let Ok(text) = std::fs::read_to_string(&path) {
                for (key, value) in parse_pressure(resource, &text) {
                    map.insert(key, json!(value));
                }
                any = true;
            }
        }
        map.insert("supported".to_string(), json!(any));
        Value::Object(map)
    }
    #[cfg(not(target_os = "linux"))]
    {
        json!({ "supported": false })
    }
}

/// Parse one `/proc/pressure/<resource>` document into flat `(key, value)`
/// pairs: `<resource>_<line>_<field>` for `avg10`/`avg60`/`avg300` (the
/// monotonic `total` counter is skipped — averages are what consumers plot).
///
/// Format per line: `some avg10=0.00 avg60=0.00 avg300=0.00 total=12345`.
#[cfg(any(target_os = "linux", test))]
fn parse_pressure(resource: &str, text: &str) -> Vec<(String, f64)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let Some(kind @ ("some" | "full")) = fields.next() else {
            continue;
        };
        for field in fields {
            let Some((name, value)) = field.split_once('=') else {
                continue;
            };
            if name == "total" {
                continue;
            }
            if let Ok(v) = value.parse::<f64>() {
                out.push((format!("{resource}_{kind}_{name}"), v));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_is_psi() {
        assert_eq!(PsiPlugin::new().name(), "psi");
    }

    #[test]
    fn parse_pressure_extracts_some_and_full_averages() {
        let text = "some avg10=1.50 avg60=0.75 avg300=0.10 total=123456\n\
                    full avg10=0.25 avg60=0.05 avg300=0.00 total=7890\n";
        let pairs = parse_pressure("io", text);
        let get = |k: &str| pairs.iter().find(|(n, _)| n == k).map(|(_, v)| *v);
        assert_eq!(get("io_some_avg10"), Some(1.5));
        assert_eq!(get("io_some_avg60"), Some(0.75));
        assert_eq!(get("io_some_avg300"), Some(0.1));
        assert_eq!(get("io_full_avg10"), Some(0.25));
        // The monotonic totals are skipped.
        assert!(get("io_some_total").is_none());
    }

    #[test]
    fn parse_pressure_ignores_malformed_lines() {
        let pairs = parse_pressure("cpu", "garbage line\nsome avg10=abc total=1\n");
        assert!(pairs.is_empty());
    }

    #[test]
    fn update_produces_supported_flag() {
        let mut p = PsiPlugin::new();
        p.update(&sysinfo::System::new());
        let s = p.stats();
        assert!(s.get("supported").is_some(), "supported flag present");
        // On a modern Linux kernel the averages should parse; on anything
        // else `supported: false` alone is the contract.
        if s["supported"].as_bool() == Some(true) {
            assert!(
                s.get("cpu_some_avg10").is_some() || s.get("io_some_avg10").is_some(),
                "at least one pressure average when supported"
            );
        }
    }
}
