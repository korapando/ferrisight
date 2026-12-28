//! CSV output — flatten the snapshot into one `path,value` row per metric.
//!
//! The backend for `--stdout-csv`. Each leaf scalar becomes a row whose first
//! column is the dotted path (`cpu.total`, `percpu.0.total`,
//! `network.interfaces.eth0.rx`) and whose second column is the raw value:
//!
//! ```text
//! metric,value
//! cpu.total,5.2
//! cpu.user,0.0
//! mem.used,8000000000
//! ```
//!
//! Values are emitted raw (never humanized) so downstream tooling can parse
//! them numerically. When a field list is supplied, only matching paths (and
//! their flattened subtree) are emitted; without one, the whole snapshot is
//! flattened. RFC 4180 quoting is applied to any value containing a comma,
//! quote, or newline.

use serde_json::Value;

use crate::outputs::{flatten, lookup_path, parse_fields};

/// Render `value` as a CSV document with a `metric,value` header.
///
/// `fields` is the optional comma-separated field list (like `--stdout`):
/// when present, only those paths — and the leaves beneath any selected
/// container — are emitted. When absent, every leaf in the snapshot is emitted.
pub fn format_csv(value: &Value, fields: Option<&str>) -> String {
    let rows = match fields {
        Some(spec) => {
            let parsed = parse_fields(spec);
            if parsed.is_empty() {
                flatten(value)
            } else {
                selected_rows(value, &parsed)
            }
        }
        None => flatten(value),
    };

    let mut out = String::from("metric,value\n");
    for (path, val) in rows {
        out.push_str(&csv_field(&path));
        out.push(',');
        out.push_str(&csv_value(&val));
        out.push('\n');
    }
    out
}

/// Collect rows for an explicit field list. A field that resolves to a scalar
/// yields a single row; one that resolves to a container is flattened into its
/// leaves (so `--stdout-csv cpu` emits every `cpu.*` leaf). Missing fields are
/// skipped.
fn selected_rows(value: &Value, fields: &[String]) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    for field in fields {
        match lookup_path(value, field) {
            Some(found @ (Value::Object(_) | Value::Array(_))) => {
                // Flatten the subtree, prefixing each leaf path with `field.`.
                let mut sub = flatten(found);
                for (path, _val) in &mut sub {
                    *path = if path.is_empty() {
                        field.clone()
                    } else {
                        format!("{field}.{path}")
                    };
                }
                out.extend(sub);
            }
            Some(scalar) => out.push((field.clone(), scalar.clone())),
            None => { /* skip unknown fields */ }
        }
    }
    out
}

/// Quote a CSV field per RFC 4180: wrap in double quotes and double any
/// internal quotes if the value contains a comma, quote, or newline.
fn csv_field(s: &str) -> String {
    if s.contains(',') || s.contains('"') || s.contains('\n') || s.contains('\r') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

/// Render a scalar `Value` for the CSV value column (raw, not humanized).
/// Containers shouldn't reach here, but if they do we emit compact JSON quoted
/// as a single CSV field.
fn csv_value(v: &Value) -> String {
    let raw = match v {
        Value::String(s) => s.clone(),
        // Numbers/bools/null print as their JSON text; containers too.
        other => other.to_string(),
    };
    csv_field(&raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_snapshot() -> Value {
        json!({
            "cpu": { "total": 5.2, "user": 0.0, "cpucore": 8 },
            "mem": { "total": 17_179_869_184_u64, "used": 8_000_000_000_u64, "percent": 46.6 },
            "percpu": [{ "total": 10.0 }, { "total": 20.0 }],
            "note": { "msg": "a,b" }
        })
    }

    #[test]
    fn csv_full_flatten_has_header_and_rows() {
        let out = format_csv(&sample_snapshot(), None);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[0], "metric,value");
        // Every subsequent line is path,value with exactly one comma at top level.
        let mut found = std::collections::HashSet::new();
        for line in &lines[1..] {
            let mut parts = line.splitn(2, ',');
            found.insert(parts.next().unwrap().to_string());
        }
        for p in [
            "cpu.total",
            "cpu.user",
            "cpu.cpucore",
            "mem.total",
            "mem.used",
            "mem.percent",
            "percpu.0.total",
            "percpu.1.total",
            "note.msg",
        ] {
            assert!(found.contains(p), "missing row {p}");
        }
    }

    #[test]
    fn csv_emits_raw_byte_values_not_humanized() {
        let out = format_csv(&sample_snapshot(), None);
        // mem.used is 8e9, emitted raw (no G/M suffix).
        assert!(out.contains("mem.used,8000000000"));
        assert!(out.contains("mem.total,17179869184"));
    }

    #[test]
    fn csv_field_selection_filters_to_requested_paths() {
        let out = format_csv(&sample_snapshot(), Some("cpu.total,mem.used"));
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[0], "metric,value");
        assert!(lines.contains(&"cpu.total,5.2"));
        assert!(lines.contains(&"mem.used,8000000000"));
        // Only header + 2 rows.
        assert_eq!(lines.len(), 3);
    }

    #[test]
    fn csv_container_field_flattens_subtree() {
        let out = format_csv(&sample_snapshot(), Some("cpu"));
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[0], "metric,value");
        assert!(lines.contains(&"cpu.total,5.2"));
        assert!(lines.contains(&"cpu.user,0.0"));
        assert!(lines.contains(&"cpu.cpucore,8"));
        // No mem rows leaked in.
        assert!(out.lines().all(|l| !l.starts_with("mem.")));
    }

    #[test]
    fn csv_quotes_values_with_commas() {
        let out = format_csv(&sample_snapshot(), Some("note.msg"));
        let lines: Vec<&str> = out.lines().collect();
        // Value "a,b" must be quoted per RFC 4180.
        assert_eq!(lines[1], "note.msg,\"a,b\"");
    }
}
