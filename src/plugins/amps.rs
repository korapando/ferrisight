//! AMPS (Application Monitors) plugin.
//!
//! Mirrors glances' `amps` plugin: track aggregate resource usage for groups
//! of processes that share a name pattern (e.g. `"nginx"`, `"systemd"`,
//! `"docker"`). For each configured pattern the plugin sums across every
//! matching process and reports the count, total CPU%, and total memory.
//!
//! Matching is case-insensitive substring over the process name (as reported
//! by `sysinfo::Process::name()`). This is deliberately simple and
//! predictable — glances' AMPS likewise matches on name contains.
//!
//! Process enumeration comes from the `&sysinfo::System` handed to
//! [`Plugin::update`], so the AMPS plugin adds no system calls of its own
//! and is cheap relative to the process plugin (which already walks every
//! process).
//!
//! Stats JSON (the value returned by [`Plugin::stats`]):
//! ```json
//! {"amps": [{"name": "nginx", "count": 4, "cpu_percent": 2.3, "memory": 123456789}]}
//! ```

use serde_json::{Value, json};

use crate::plugins::Plugin;

/// AMPS (Application Monitors) statistics.
///
/// Tracks aggregate resource usage for groups of processes that share a name
/// pattern. The patterns are configured at construction (from CLI `--amps` or
/// the `[amps]` config section) and cannot change at runtime.
pub struct AmpsPlugin {
    /// Configured process-name patterns (case-insensitive substring match).
    patterns: Vec<String>,
    /// Cached snapshot built during the last `update`.
    snapshot: Value,
}

impl AmpsPlugin {
    /// Create with no patterns (produces an empty snapshot until configured).
    pub fn new() -> Self {
        Self {
            patterns: Vec::new(),
            snapshot: empty_snapshot(),
        }
    }

    /// Create with an explicit list of process-name patterns. Accepts a
    /// comma-separated string (e.g. `"nginx,systemd,docker"`) or a `Vec` of
    /// individual patterns; both are split on commas, trimmed, and empties
    /// dropped.
    pub fn with_patterns(patterns: Vec<String>) -> Self {
        let patterns: Vec<String> = patterns
            .iter()
            .flat_map(|s| s.split(','))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        Self {
            patterns,
            snapshot: empty_snapshot(),
        }
    }

    /// Replace the monitored patterns (e.g. when config changes after
    /// construction).
    pub fn set_patterns(&mut self, patterns: Vec<String>) {
        self.patterns = patterns;
    }

    /// The configured process-name patterns.
    pub fn patterns(&self) -> &[String] {
        &self.patterns
    }
}

impl Default for AmpsPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for AmpsPlugin {
    fn name(&self) -> &'static str {
        "amps"
    }

    fn update(&mut self, system: &sysinfo::System) {
        self.snapshot = collect(system, &self.patterns);
    }

    /// On Linux the aggregate is computed from the registry's shared `/proc`
    /// scan, so this plugin costs no process enumeration of its own.
    fn update_with(&mut self, ctx: &crate::plugins::CollectionCtx<'_>) {
        #[cfg(target_os = "linux")]
        {
            self.snapshot = collect_from_procs(ctx.procs, &self.patterns);
        }
        #[cfg(not(target_os = "linux"))]
        self.update(ctx.system);
    }

    fn stats(&self) -> Value {
        self.snapshot.clone()
    }
}

/// Build the empty/placeholder snapshot used before the first read and when
/// no patterns are configured.
fn empty_snapshot() -> Value {
    json!({ "amps": [] })
}

/// A single aggregated AMPS entry for one pattern.
#[derive(Debug, Clone, PartialEq)]
pub struct AmpsEntry {
    /// The pattern string this entry aggregates (as configured).
    pub name: String,
    /// Number of matching processes.
    pub count: usize,
    /// Total CPU% across all matching processes (sysinfo's `cpu_usage()`,
    /// which is 0–100 per logical core).
    pub cpu_percent: f64,
    /// Total resident memory in bytes across all matching processes.
    pub memory: u64,
}

impl AmpsEntry {
    /// Serialize to the JSON object shape used in the stats snapshot.
    pub fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "count": self.count,
            "cpu_percent": round1(self.cpu_percent),
            "memory": self.memory,
        })
    }
}

/// Collect AMPS aggregate entries for the configured patterns.
///
/// Walks every process in `system`; a process matches a pattern when its
/// name (lowercased) contains the pattern (lowercased). Each pattern always
/// produces an entry in the output (even with count 0) so the TUI can render
/// the configured set deterministically.
pub fn collect(system: &sysinfo::System, patterns: &[String]) -> Value {
    let entries: Vec<Value> = patterns
        .iter()
        .map(|pattern| aggregate(system, pattern))
        .map(|e| e.to_json())
        .collect();
    json!({ "amps": entries })
}

/// [`collect`] over the shared `/proc` scan instead of a `sysinfo::System`.
#[cfg(target_os = "linux")]
pub fn collect_from_procs(
    procs: &[crate::plugins::proctable::ProcInfo],
    patterns: &[String],
) -> Value {
    let entries: Vec<Value> = patterns
        .iter()
        .map(|pattern| aggregate_procs(procs, pattern))
        .map(|e| e.to_json())
        .collect();
    json!({ "amps": entries })
}

/// [`aggregate`] over the shared `/proc` scan. Same matching rule — the name
/// is `comm` in both cases, so the two paths agree.
#[cfg(target_os = "linux")]
pub fn aggregate_procs(procs: &[crate::plugins::proctable::ProcInfo], pattern: &str) -> AmpsEntry {
    let needle = pattern.to_ascii_lowercase();
    let mut count = 0usize;
    let mut cpu = 0.0f64;
    let mut memory = 0u64;
    for p in procs {
        if p.name.to_ascii_lowercase().contains(&needle) {
            count += 1;
            cpu += p.cpu_percent as f64;
            memory = memory.saturating_add(p.memory);
        }
    }
    AmpsEntry {
        name: pattern.to_string(),
        count,
        cpu_percent: cpu,
        memory,
    }
}

/// Aggregate all processes whose name matches `pattern` (case-insensitive
/// substring) into a single [`AmpsEntry`].
///
/// Public (and tested) so the aggregation logic can be verified without a
/// live `System` — callers build a `System`, populate it via
/// `sysinfo::System::new()`, and pass it in.
pub fn aggregate(system: &sysinfo::System, pattern: &str) -> AmpsEntry {
    let needle = pattern.to_ascii_lowercase();
    let mut count = 0usize;
    let mut cpu = 0.0f64;
    let mut memory = 0u64;
    for proc_ in system.processes().values() {
        let name = proc_.name().to_string_lossy().to_ascii_lowercase();
        if name.contains(&needle) {
            count += 1;
            cpu += proc_.cpu_usage() as f64;
            memory = memory.saturating_add(proc_.memory());
        }
    }
    AmpsEntry {
        name: pattern.to_string(),
        count,
        cpu_percent: cpu,
        memory,
    }
}

/// Round to one decimal place (matching the `irq` and `processes` plugins).
fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

#[cfg(test)]
mod tests {

    /// Both aggregation paths must describe the same machine.
    #[cfg(target_os = "linux")]
    #[test]
    fn aggregate_procs_agrees_with_sysinfo_aggregate() {
        let mut sys = sysinfo::System::new();
        // `without_tasks()` matters: the default counts every thread as a
        // process, so a threaded test binary matches its own pattern several
        // times over and the two paths disagree by construction.
        sys.refresh_processes_specifics(
            sysinfo::ProcessesToUpdate::All,
            true,
            sysinfo::ProcessRefreshKind::nothing().without_tasks(),
        );
        let mut table = crate::plugins::proctable::ProcTable::new();
        let procs = table.refresh();

        // A pattern guaranteed to match at least this test binary.
        let pattern = "ferrisight";
        let a = aggregate(&sys, pattern);
        let b = aggregate_procs(&procs, pattern);
        assert_eq!(a.name, b.name);
        // Cargo runs tests in parallel: binaries matching this pattern come
        // and go between the two scans.
        assert!(
            b.count.abs_diff(a.count) <= 2,
            "counts diverge: /proc {} vs sysinfo {}",
            b.count,
            a.count
        );
        assert!(b.count > 0, "test binary should match its own pattern");
    }
    use super::*;

    #[test]
    fn name_is_amps() {
        assert_eq!(AmpsPlugin::new().name(), "amps");
    }

    #[test]
    fn stats_has_amps_array() {
        let mut p = AmpsPlugin::new();
        p.update(&sysinfo::System::new());
        let s = p.stats();
        assert!(s.get("amps").is_some());
        assert!(s["amps"].is_array());
    }

    #[test]
    fn empty_snapshot_is_well_formed() {
        let s = empty_snapshot();
        assert!(s["amps"].is_array());
        assert!(s["amps"].as_array().unwrap().is_empty());
    }

    #[test]
    fn with_patterns_parses_comma_separated() {
        let p = AmpsPlugin::with_patterns(vec!["nginx, systemd".to_string(), "docker".to_string()]);
        assert_eq!(p.patterns(), &["nginx", "systemd", "docker"]);
    }

    #[test]
    fn with_patterns_ignores_empty_entries() {
        let p = AmpsPlugin::with_patterns(vec![", nginx ,".to_string(), "".to_string()]);
        assert_eq!(p.patterns(), &["nginx"]);
    }

    #[test]
    fn collect_empty_patterns_yields_empty_amps() {
        let sys = sysinfo::System::new();
        let s = collect(&sys, &[]);
        assert!(s["amps"].as_array().unwrap().is_empty());
    }

    #[test]
    fn collect_emits_entry_per_pattern_even_when_no_match() {
        // With a freshly-built System (no refresh), there are no processes,
        // so every pattern should produce a count-0 entry.
        let sys = sysinfo::System::new();
        let s = collect(&sys, &["nginx".to_string(), "docker".to_string()]);
        let amps = s["amps"].as_array().unwrap();
        assert_eq!(amps.len(), 2);
        assert_eq!(amps[0]["name"], "nginx");
        assert_eq!(amps[0]["count"], 0);
        assert_eq!(amps[1]["name"], "docker");
        assert_eq!(amps[1]["count"], 0);
    }

    #[test]
    fn amps_entry_to_json_shape() {
        let entry = AmpsEntry {
            name: "nginx".to_string(),
            count: 4,
            cpu_percent: 2.34,
            memory: 123_456_789,
        };
        let v = entry.to_json();
        assert_eq!(v["name"], "nginx");
        assert_eq!(v["count"], 4);
        assert_eq!(v["cpu_percent"], 2.3); // rounded to 1 decimal
        assert_eq!(v["memory"], 123456789_u64);
    }

    #[test]
    fn aggregate_no_processes_returns_zero() {
        let sys = sysinfo::System::new();
        let entry = aggregate(&sys, "nginx");
        assert_eq!(entry.count, 0);
        assert_eq!(entry.cpu_percent, 0.0);
        assert_eq!(entry.memory, 0);
    }

    #[test]
    fn aggregate_finds_real_processes() {
        // A refreshed System on the test host will have at least one process
        // (the test runner / shell). We can't predict names, so we search for
        // a very common substring. On Linux "init" or "systemd" is virtually
        // always present; the pattern "e" matches almost everything. We just
        // verify the count is non-negative and memory sums don't overflow.
        let mut sys = sysinfo::System::new();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        let entry = aggregate(&sys, "e");
        assert!(
            entry.count > 0,
            "expected at least one process matching 'e'"
        );
        // CPU and memory are non-negative.
        assert!(entry.cpu_percent >= 0.0);
        assert!(entry.memory < u64::MAX);
    }
}
