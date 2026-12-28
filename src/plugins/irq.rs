//! IRQ (interrupt) plugin.
//!
//! Mirrors glances' `irq` plugin: per-IRQ-line interrupt counts and a
//! per-second rate computed against the previous sample.
//!
//! On Linux the kernel exposes the interrupt table as the pseudo-file
//! `/proc/interrupts`. The first line is a header naming each CPU column
//! (`CPU0 CPU1 …`); each subsequent line is one interrupt source:
//!
//! ```text
//!            CPU0       CPU1       CPU2
//!   0:         42          0          0  IR-IO-APIC    2-edge      timer
//!   1:          0          0          0  IR-IO-APIC    1-edge      i8042
//! NMI:          0          0          0  Non-maskable interrupts
//! ```
//!
//! The first whitespace-delimited token is the IRQ number (optionally with a
//! trailing `:`). The next `ncpu` tokens are per-CPU counts; everything after
//! that is a human-readable name. Non-numeric IRQ lines (`NMI:`, `LOC:`, …) are
//! kept too — glances shows them — but their "irq" field is the raw token
//! (e.g. `"NMI"`).
//!
//! On non-Linux platforms (or when `/proc` is unavailable) the plugin reports
//! an empty list — glances does the same when it can't enumerate a source.
//!
//! Stats JSON:
//! ```json
//! {"irqs": [{"irq": "0", "name": "timer", "total": 123456, "per_sec": 100.0}],
//!  "time": 0.0}
//! ```

use std::collections::HashMap;
#[cfg(target_os = "linux")]
use std::fs;
use std::time::Instant;

use serde_json::{Value, json};

use crate::plugins::Plugin;

/// Linux interrupt table.
#[cfg(target_os = "linux")]
const PROC_INTERRUPTS: &str = "/proc/interrupts";

/// A parsed row from `/proc/interrupts`.
///
/// Exposed (and tested) so the parsing logic can be verified without a live
/// `/proc`. `irq` is the raw first token with any trailing `:` stripped
/// (e.g. `"0"`, `"NMI"`); `counts` is one entry per CPU column; `name` is the
/// trailing human-readable text (may be empty).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IrqEntry {
    /// IRQ number / label, e.g. `"0"`, `"27"`, `"NMI"`.
    pub irq: String,
    /// Per-CPU interrupt counts, in column order.
    pub counts: Vec<u64>,
    /// Human-readable interrupt name (everything after the counts).
    pub name: String,
}

/// IRQ (interrupt) statistics.
pub struct IrqPlugin {
    /// Cached snapshot built during the last `update`.
    snapshot: Value,
    /// Timestamp of the previous update, for rate computation.
    last: Option<Instant>,
    /// Previous total count per IRQ, for delta computation.
    prev: HashMap<String, u64>,
}

impl IrqPlugin {
    pub fn new() -> Self {
        Self {
            snapshot: empty_snapshot(),
            last: None,
            prev: HashMap::new(),
        }
    }
}

impl Default for IrqPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for IrqPlugin {
    fn name(&self) -> &'static str {
        "irq"
    }

    fn update(&mut self, _system: &sysinfo::System) {
        self.snapshot = collect(&mut self.last, &mut self.prev);
    }

    fn stats(&self) -> Value {
        self.snapshot.clone()
    }
}

/// Build the empty/placeholder snapshot used before the first read and on
/// platforms without `/proc` support.
fn empty_snapshot() -> Value {
    json!({ "irqs": [], "time": 0.0 })
}

/// Collect the current interrupt snapshot.
///
/// On Linux this parses `/proc/interrupts` and computes per-second deltas
/// against the previous call; elsewhere it returns the empty placeholder.
/// Failures (missing file, unreadable rows) degrade to an empty list rather
/// than propagating — a `/proc` outage should never crash the monitor.
fn collect(last: &mut Option<Instant>, prev: &mut HashMap<String, u64>) -> Value {
    #[cfg(target_os = "linux")]
    {
        let Ok(contents) = fs::read_to_string(PROC_INTERRUPTS) else {
            return empty_snapshot();
        };
        let now = Instant::now();
        let elapsed = last
            .map(|t| now.duration_since(t).as_secs_f64())
            .unwrap_or(0.0);

        let ncpu = count_cpu_columns(&contents);
        let mut new_totals: HashMap<String, u64> = HashMap::new();
        let mut irqs: Vec<Value> = Vec::new();

        for entry in parse_interrupts(&contents, ncpu) {
            let total: u64 = entry.counts.iter().sum();
            new_totals.insert(entry.irq.clone(), total);

            let per_sec = if elapsed > 0.0 {
                let prev_total = prev.get(&entry.irq).copied().unwrap_or(total);
                (total.saturating_sub(prev_total)) as f64 / elapsed
            } else {
                0.0
            };

            irqs.push(json!({
                "irq": entry.irq,
                "name": entry.name,
                "total": total,
                "per_sec": round1(per_sec),
            }));
        }

        // Sort by per-second rate descending so the noisiest IRQs surface first
        // (matching glances' default ordering).
        irqs.sort_by(|a, b| {
            let av = a["per_sec"].as_f64().unwrap_or(0.0);
            let bv = b["per_sec"].as_f64().unwrap_or(0.0);
            bv.partial_cmp(&av).unwrap_or(std::cmp::Ordering::Equal)
        });

        *prev = new_totals;
        *last = Some(now);
        json!({ "irqs": irqs, "time": 0.0 })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (last, prev);
        empty_snapshot()
    }
}

/// Count the number of CPU columns from the `/proc/interrupts` header line.
///
/// The header is `           CPU0       CPU1       CPU2 …`; the number of
/// `CPU` tokens is the CPU count. Returns 0 when the header is absent. This
/// value is used to split each data line's counts from its trailing name.
pub fn count_cpu_columns(contents: &str) -> usize {
    contents
        .lines()
        .next()
        .map(|header| {
            header
                .split_whitespace()
                .filter(|t| t.starts_with("CPU"))
                .count()
        })
        .unwrap_or(0)
}

/// Parse `/proc/interrupts` into a list of [`IrqEntry`].
///
/// `ncpu` is the number of CPU columns (from [`count_cpu_columns`]); it tells
/// the parser where the per-CPU counts end and the name begins. If `ncpu` is 0
/// the name is left empty (only the IRQ token is captured). Malformed lines
/// and the header are silently dropped.
pub fn parse_interrupts(contents: &str, ncpu: usize) -> Vec<IrqEntry> {
    contents
        .lines()
        .skip(1) // header
        .filter_map(|line| parse_interrupt_line(line, ncpu))
        .collect()
}

/// Parse a single `/proc/interrupts` data row into an [`IrqEntry`].
///
/// The first token is the IRQ number/label (with an optional trailing `:`);
/// the next `ncpu` tokens are per-CPU counts; everything remaining (joined by
/// single spaces) is the interrupt name. Returns `None` for blank lines or
/// rows whose IRQ token is absent. Non-numeric count columns are skipped
/// rather than failing the whole line (some lines like `ERR:` have no counts).
pub fn parse_interrupt_line(line: &str, ncpu: usize) -> Option<IrqEntry> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    let mut parts = line.split_whitespace();
    let irq_tok = parts.next()?;
    let irq = irq_tok.trim_end_matches(':').to_string();

    // Collect the remaining tokens so we can slice off the per-CPU counts and
    // join the rest as the name.
    let rest: Vec<&str> = parts.collect();
    let (count_tokens, name_tokens) = if ncpu == 0 {
        (&[][..], &rest[..])
    } else {
        rest.split_at(ncpu.min(rest.len()))
    };

    // Counts: parse each as u64; skip (don't fail) on non-numeric tokens.
    let counts: Vec<u64> = count_tokens
        .iter()
        .filter_map(|t| t.parse::<u64>().ok())
        .collect();

    let name = name_tokens.join(" ");

    Some(IrqEntry { irq, counts, name })
}

/// Round to one decimal place.
#[cfg(target_os = "linux")]
fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_is_irq() {
        assert_eq!(IrqPlugin::new().name(), "irq");
    }

    #[test]
    fn stats_has_irqs_and_time() {
        let mut p = IrqPlugin::new();
        p.update(&sysinfo::System::new());
        let s = p.stats();
        assert!(s.get("irqs").is_some());
        assert!(s.get("time").is_some());
        assert!(s["irqs"].is_array());
    }

    #[test]
    fn empty_snapshot_is_well_formed() {
        let s = empty_snapshot();
        assert!(s["irqs"].is_array());
        assert!(s["irqs"].as_array().unwrap().is_empty());
        assert_eq!(s["time"], 0.0);
    }

    #[test]
    fn count_cpu_columns_from_header() {
        let contents = "           CPU0       CPU1       CPU2\n\
   0:         42          0          0  IR-IO-APIC    2-edge      timer\n";
        assert_eq!(count_cpu_columns(contents), 3);
    }

    #[test]
    fn count_cpu_columns_single_cpu() {
        let contents = "           CPU0\n   0:         42  timer\n";
        assert_eq!(count_cpu_columns(contents), 1);
    }

    #[test]
    fn count_cpu_columns_empty_returns_zero() {
        assert_eq!(count_cpu_columns(""), 0);
    }

    #[test]
    fn parse_interrupt_line_numeric_irq_with_name() {
        // 2-CPU system: IRQ 0, counts [128, 0], name "timer".
        // split_whitespace collapses runs of spaces, so the name is
        // single-space-joined.
        let line = "   0:        128          0  IR-IO-APIC    2-edge      timer";
        let entry = parse_interrupt_line(line, 2).expect("parses");
        assert_eq!(entry.irq, "0");
        assert_eq!(entry.counts, vec![128, 0]);
        assert_eq!(entry.name, "IR-IO-APIC 2-edge timer");
    }

    #[test]
    fn parse_interrupt_line_single_cpu() {
        let line = "   1:          0  IR-IO-APIC    1-edge      i8042";
        let entry = parse_interrupt_line(line, 1).expect("parses");
        assert_eq!(entry.irq, "1");
        assert_eq!(entry.counts, vec![0]);
        assert!(entry.name.contains("i8042"));
    }

    #[test]
    fn parse_interrupt_line_non_numeric_label_nmi() {
        // NMI: has a label; its per-CPU counts ARE numeric (0, 0).
        let line = "NMI:          0          0  Non-maskable interrupts";
        let entry = parse_interrupt_line(line, 2).expect("parses");
        assert_eq!(entry.irq, "NMI");
        assert_eq!(entry.counts, vec![0, 0]);
        assert!(entry.name.contains("Non-maskable"));
    }

    #[test]
    fn parse_interrupt_line_err_no_counts() {
        // ERR: 0 — a single column with no name.
        let line = "ERR:          0";
        let entry = parse_interrupt_line(line, 1).expect("parses");
        assert_eq!(entry.irq, "ERR");
        assert_eq!(entry.counts, vec![0]);
        assert_eq!(entry.name, "");
    }

    #[test]
    fn parse_interrupt_line_skips_blank() {
        assert!(parse_interrupt_line("", 2).is_none());
        assert!(parse_interrupt_line("    ", 2).is_none());
    }

    #[test]
    fn parse_interrupts_skips_header_and_collects() {
        let contents = "\
           CPU0       CPU1
   0:        128          0  IR-IO-APIC    2-edge      timer
   1:          0          0  IR-IO-APIC    1-edge      i8042
NMI:          0          0  Non-maskable interrupts
";
        let entries = parse_interrupts(contents, 2);
        assert_eq!(entries.len(), 3, "header skipped, 3 data lines");
        assert_eq!(entries[0].irq, "0");
        assert_eq!(entries[0].counts, vec![128, 0]);
        assert_eq!(entries[1].irq, "1");
        assert_eq!(entries[2].irq, "NMI");
        assert_eq!(entries[2].counts, vec![0, 0]);
    }

    #[test]
    fn parse_interrupts_many_cpus_real_world() {
        // A realistic 4-CPU excerpt.
        let contents = "\
            CPU0       CPU1       CPU2       CPU3
   0:         42          0          0          0  IR-IO-APIC    2-edge      timer
  27:          0          0          0          0  PCI-MSI      amd-pci      eth0
";
        let entries = parse_interrupts(contents, 4);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].counts, vec![42, 0, 0, 0]);
        assert_eq!(entries[0].name, "IR-IO-APIC 2-edge timer");
        assert_eq!(entries[1].counts, vec![0, 0, 0, 0]);
    }
}
