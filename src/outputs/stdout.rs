//! Formatted stdout table output — the backend for `--stdout <fields>`.
//!
//! Renders a single human-readable line per snapshot, mirroring glances'
//! `--stdout` surface:
//!
//! ```text
//! now: 2026-07-26 02:30 | cpu.user: 5.2 | mem.used: 8.2G | load: 0.5
//! ```
//!
//! Fields are dotted paths (`cpu.user`, `mem.used`) resolved against the
//! snapshot by [`crate::outputs::lookup_path`]. A bare plugin name (`cpu`,
//! `mem`, `load`, ...) is expanded to a sensible headline leaf via
//! [`default_leaf`], so `--stdout load` prints the 1-minute average rather than
//! a JSON blob. Byte-count metrics are humanized with [`humanize_bytes`] (SI
//! KB/MB/GB); everything else prints the raw scalar. When no fields are given a
//! curated default summary is emitted.

use serde_json::Value;

use crate::outputs::{lookup_path, parse_fields};

/// The synthetic wall-clock token always prepended to a stdout line.
const NOW_FIELD: &str = "now";

/// Fields used when `--stdout` is given with no explicit field list.
const DEFAULT_FIELDS: &[&str] = &["cpu.total", "mem.used", "memswap.used", "load.min1"];

/// Render `value` as one stdout line, using the system clock for the `now`
/// timestamp. `fields` is the raw comma-separated spec (`None` → defaults).
pub fn format_stdout(value: &Value, fields: Option<&str>) -> String {
    let now = chrono::Local::now().format("%Y-%m-%d %H:%M").to_string();
    format_stdout_at(value, fields, &now)
}

/// Render `value` as one stdout line with an explicit `now` string. The
/// timestamp is injected rather than read from the clock so the formatter is
/// deterministic and unit-testable.
pub fn format_stdout_at(value: &Value, fields: Option<&str>, now: &str) -> String {
    let requested: Vec<String> = match fields {
        Some(spec) => parse_fields(spec),
        None => DEFAULT_FIELDS.iter().map(|s| s.to_string()).collect(),
    };

    let mut tokens: Vec<String> = Vec::with_capacity(requested.len() + 1);
    tokens.push(format!("{NOW_FIELD}: {now}"));

    for field in &requested {
        if field == NOW_FIELD {
            continue; // already emitted as the leading token
        }
        let resolved = default_leaf(field);
        let rendered = match lookup_path(value, resolved) {
            Some(v) => render_value(v, resolved),
            None => String::new(),
        };
        tokens.push(format!("{field}: {rendered}"));
    }

    tokens.join(" | ")
}

/// Expand a bare plugin name to a headline leaf path. `cpu` → `cpu.total`,
/// `mem` → `mem.used`, `load` → `load.min1`, etc. Already-dotted paths pass
/// through unchanged.
fn default_leaf(field: &str) -> &str {
    if field.contains('.') {
        return field;
    }
    match field {
        "cpu" => "cpu.total",
        "mem" => "mem.used",
        "memswap" => "memswap.used",
        "load" => "load.min1",
        "uptime" => "uptime.seconds",
        "quicklook" => "quicklook.cpu",
        _ => field,
    }
}

/// Render a resolved scalar/object value for the stdout table.
///
/// Byte-count metrics are humanized; other scalars print their JSON text;
/// objects/arrays (when a field resolves to a container) print as compact JSON
/// so no data is silently hidden.
fn render_value(value: &Value, path: &str) -> String {
    match value {
        Value::Number(n) => {
            if is_byte_field(path) {
                if let Some(u) = n.as_u64() {
                    return humanize_bytes(u);
                }
                if let Some(i) = n.as_i64() {
                    return humanize_bytes(i.max(0) as u64);
                }
            }
            n.to_string()
        }
        Value::Bool(b) => b.to_string(),
        Value::Null => "null".to_string(),
        Value::String(s) => s.clone(),
        // Containers fall back to compact JSON so the column still shows data.
        other => other.to_string(),
    }
}

/// Whether a dotted path refers to a byte-count metric (and so should be
/// humanized). Decided by plugin prefix and leaf key: `cpu.total` is a
/// percentage, but `mem.total` and `fs.filesystems.0.size` are bytes.
fn is_byte_field(path: &str) -> bool {
    let leaf = path.rsplit('.').next().unwrap_or(path);
    let plugin = path.split('.').next().unwrap_or(path);
    match plugin {
        "mem" | "memswap" => matches!(leaf, "total" | "used" | "available" | "free"),
        "fs" => matches!(leaf, "size" | "used" | "free"),
        "diskio" => matches!(leaf, "read_bytes" | "written_bytes"),
        "network" => matches!(leaf, "rx" | "tx" | "cumulative_rx" | "cumulative_tx"),
        "processcount" => leaf == "memory",
        _ => false,
    }
}

/// Format a byte count as a human-readable SI string: `8589934592` → `8.6G`,
/// `1500000` → `1.5M`, `512` → `512.0`.
///
/// Uses base-1000 scaling (matching glances' memory display) with single-letter
/// K/M/G/T/P suffixes and one decimal place.
pub fn humanize_bytes(bytes: u64) -> String {
    use numfmt::{Formatter, Precision, Scales};

    // SI units with no spaces and single-letter suffixes, so the result reads
    // `8.6G` rather than `8.6 GB`.
    let scales = Scales::new(1000, vec!["", "K", "M", "G", "T", "P"])
        .expect("units are within the length limit");
    let mut fmt = Formatter::new()
        .scales(scales)
        .precision(Precision::Decimals(1));
    fmt.fmt2(bytes).to_string()
}

/// One-line health summary for status bars and prompts:
/// `cpu 12% mem 48% load 1.2 net ↓2.3MB ↑450KB ● healthy`.
///
/// Plain text, no ANSI — tmux/status-bar consumers style it themselves.
/// Fields degrade independently: anything missing from the snapshot is
/// simply omitted rather than printed as a zero.
pub fn format_brief(snap: &Value) -> String {
    let at = |p: &str, f: &str| snap.get(p).and_then(|v| v.get(f)).and_then(Value::as_f64);
    let mut parts: Vec<String> = Vec::new();
    if let Some(v) = at("cpu", "total") {
        parts.push(format!("cpu {v:.0}%"));
    }
    if let Some(v) = at("mem", "percent") {
        parts.push(format!("mem {v:.0}%"));
    }
    if let Some(v) = at("memswap", "percent")
        && v >= 1.0
    {
        parts.push(format!("swap {v:.0}%"));
    }
    if let Some(v) = at("load", "min1") {
        parts.push(format!("load {v:.1}"));
    }
    if let Some(ifaces) = snap
        .get("network")
        .and_then(|n| n.get("interfaces"))
        .and_then(|v| v.as_array())
    {
        let (mut rx, mut tx) = (0.0, 0.0);
        for i in ifaces {
            rx += i.get("rx_per_sec").and_then(Value::as_f64).unwrap_or(0.0);
            tx += i.get("tx_per_sec").and_then(Value::as_f64).unwrap_or(0.0);
        }
        parts.push(format!("net ↓{} ↑{}", brief_rate(rx), brief_rate(tx)));
    }
    let (verdict, _) = crate::tui::health_verdict(snap);
    parts.push(verdict);
    parts.join("  ")
}

/// Compact byte-rate for the brief line ("2.3MB", "450KB", "0B").
fn brief_rate(bytes_per_sec: f64) -> String {
    if bytes_per_sec >= 1e9 {
        format!("{:.1}GB", bytes_per_sec / 1e9)
    } else if bytes_per_sec >= 1e6 {
        format!("{:.1}MB", bytes_per_sec / 1e6)
    } else if bytes_per_sec >= 1e3 {
        format!("{:.0}KB", bytes_per_sec / 1e3)
    } else {
        format!("{bytes_per_sec:.0}B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_snapshot() -> Value {
        json!({
            "cpu": { "total": 5.2, "user": 0.0, "system": 0.0, "idle": 94.8, "cpucore": 8 },
            "mem": {
                "total": 17_179_869_184_u64,
                "used": 8_000_000_000_u64,
                "available": 9_179_869_184_u64,
                "free": 9_179_869_184_u64,
                "percent": 46.6
            },
            "memswap": { "total": 0_u64, "used": 0_u64, "free": 0_u64, "percent": 0.0 },
            "load": { "min1": 0.5, "min5": 0.4, "min15": 0.3, "cpucore": 8 },
            "uptime": { "seconds": 12345_u64 }
        })
    }

    #[test]
    fn humanize_bytes_scales_si() {
        // numfmt collapses an exact zero to "0" even with 1-decimal precision.
        assert_eq!(humanize_bytes(0), "0");
        assert_eq!(humanize_bytes(512), "512.0");
        assert_eq!(humanize_bytes(1_500_000), "1.5M");
        assert_eq!(humanize_bytes(2_000_000_000), "2.0G");
        assert_eq!(humanize_bytes(3_000_000_000_000_u64), "3.0T");
    }

    #[test]
    fn stdout_renders_selected_fields_with_humanized_bytes() {
        let v = sample_snapshot();
        let line = format_stdout_at(&v, Some("cpu.user,mem.used,load"), "2026-07-26 02:30");
        // Leading timestamp.
        assert!(line.starts_with("now: 2026-07-26 02:30 | "));
        // cpu.user is a percentage → raw scalar.
        assert!(line.contains("cpu.user: 0"));
        // mem.used is bytes → humanized SI (8e9 → 8.0G).
        assert!(line.contains("mem.used: 8.0G"));
        // `load` alias expands to load.min1.
        assert!(line.contains("load: 0.5"));
        // Fields are pipe-separated.
        assert_eq!(line.matches(" | ").count(), 3);
    }

    #[test]
    fn stdout_default_fields_when_none_given() {
        let v = sample_snapshot();
        let line = format_stdout_at(&v, None, "2026-07-26 02:30");
        assert!(line.contains("cpu.total: 5.2"));
        assert!(line.contains("mem.used: 8.0G"));
        assert!(line.contains("load.min1: 0.5"));
        // Default set has 4 fields + now → 4 separators.
        assert_eq!(line.matches(" | ").count(), 4);
    }

    #[test]
    fn stdout_plugin_alias_expands_to_leaf() {
        let v = sample_snapshot();
        let line = format_stdout_at(&v, Some("cpu,mem,load,uptime"), "2026-07-26 02:30");
        assert!(line.contains("cpu: 5.2")); // cpu → cpu.total
        assert!(line.contains("mem: 8.0G")); // mem → mem.used (humanized)
        assert!(line.contains("load: 0.5")); // load → load.min1
        assert!(line.contains("uptime: 12345")); // uptime → uptime.seconds
    }

    #[test]
    fn stdout_explicit_now_not_duplicated() {
        let v = sample_snapshot();
        let line = format_stdout_at(&v, Some("now,cpu.total"), "2026-07-26 02:30");
        // `now` appears exactly once (the leading token), cpu.total appended.
        assert_eq!(line.matches("now:").count(), 1);
        assert!(line.contains("cpu.total: 5.2"));
    }

    #[test]
    fn stdout_missing_field_renders_empty() {
        let v = sample_snapshot();
        let line = format_stdout_at(&v, Some("cpu.total,missing.field"), "2026-07-26 02:30");
        assert!(line.contains("cpu.total: 5.2"));
        assert!(line.contains("missing.field: ")); // empty value after colon
    }

    #[test]
    fn is_byte_field_distinguishes_cpu_from_mem_totals() {
        assert!(is_byte_field("mem.total"));
        assert!(is_byte_field("memswap.used"));
        assert!(is_byte_field("fs.filesystems.0.size"));
        assert!(is_byte_field("network.interfaces.eth0.rx"));
        assert!(is_byte_field("diskio.disks.0.read_bytes"));
        assert!(is_byte_field("processcount.top_cpu.0.memory"));
        // cpu.total is a percentage, not bytes.
        assert!(!is_byte_field("cpu.total"));
        assert!(!is_byte_field("load.min1"));
        assert!(!is_byte_field("uptime.seconds"));
    }
}
