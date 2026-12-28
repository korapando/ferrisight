//! Output backends — render an aggregated stats snapshot to stdout, JSON, or CSV.
//!
//! Every plugin emits its snapshot as a [`serde_json::Value`]; the
//! collector stitches them into one object keyed by plugin name (see
//! [`crate::stats::collect_all`]). This module turns that object into the three
//! machine- and human-readable formats glances exposes via `--stdout`,
//! `--stdout-json`, and `--stdout-csv`.
//!
//! The submodules each own one format. Shared traversal helpers live here
//! because both the stdout table and the CSV writer need to walk the JSON by
//! dotted path:
//!
//! - [`lookup_path`] resolves a dotted field spec (`cpu.user`) against a
//!   snapshot, treating numeric segments as array indices.
//! - [`flatten`] walks a `Value` into `(path, value)` leaf pairs — the basis of
//!   the CSV rows and the stdout summary.
//! - [`parse_fields`] splits a comma-separated field list.
//!
//! The formatters are pure functions of `(value, fields)` returning `String`,
//! which keeps them trivial to unit-test and lets `main` pick one per CLI mode.

pub mod csv;
pub mod gpu;
pub mod json;
pub mod stdout;

pub use csv::format_csv;
pub use json::{format_json, format_json_compact, project_plugins};
pub use stdout::{format_brief, format_stdout};

use serde_json::Value;

/// Resolve a dotted `path` (e.g. `"cpu.user"`, `"percpu.0.total"`,
/// `"network.interfaces.eth0.rx"`) against `value`.
///
/// Numeric segments index into arrays (`percpu.0` → element 0); all other
/// segments index into objects by string key. Returns `None` if any segment is
/// missing or the value isn't traversable at that point.
pub fn lookup_path<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    let mut current = value;
    for segment in path.split('.') {
        current = if let Ok(idx) = segment.parse::<usize>() {
            current.get(idx)
        } else {
            current.get(segment)
        }?;
    }
    Some(current)
}

/// Walk `value` into a sorted list of `(dotted_path, scalar_value)` leaves.
///
/// Objects descend one level per key; arrays descend one level per element
/// (using the numeric index as the path segment). Scalars (numbers, strings,
/// bools, null) become leaves. Empty objects and arrays emit a single leaf
/// whose value is the empty container, so no data is silently dropped.
///
/// The result is sorted by path for deterministic output.
pub fn flatten(value: &Value) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    flatten_into(value, String::new(), &mut out);
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Recursive helper for [`flatten`]. `prefix` is the dotted path accumulated so
/// far (without a trailing dot).
fn flatten_into(value: &Value, prefix: String, out: &mut Vec<(String, Value)>) {
    match value {
        Value::Object(map) => {
            if map.is_empty() {
                out.push((prefix, Value::Object(map.clone())));
                return;
            }
            for (key, child) in map {
                let path = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                flatten_into(child, path, out);
            }
        }
        Value::Array(arr) => {
            if arr.is_empty() {
                out.push((prefix, Value::Array(arr.clone())));
                return;
            }
            for (idx, child) in arr.iter().enumerate() {
                let path = if prefix.is_empty() {
                    idx.to_string()
                } else {
                    format!("{prefix}.{idx}")
                };
                flatten_into(child, path, out);
            }
        }
        scalar => out.push((prefix, scalar.clone())),
    }
}

/// Split a comma-separated field spec into trimmed, non-empty tokens.
///
/// `"cpu.user, mem.used ,, load"` → `["cpu.user", "mem.used", "load"]`.
/// An empty/blank spec yields an empty `Vec` (callers substitute defaults).
pub fn parse_fields(spec: &str) -> Vec<String> {
    spec.split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn lookup_path_descends_objects_and_arrays() {
        let v = json!({
            "cpu": { "user": 5.2, "cpucore": 8 },
            "percpu": [{ "total": 10.0 }, { "total": 20.0 }],
            "network": { "interfaces": { "eth0": { "rx": 1024 } } },
        });
        assert_eq!(
            lookup_path(&v, "cpu.user").and_then(|x| x.as_f64()),
            Some(5.2)
        );
        assert_eq!(
            lookup_path(&v, "percpu.0.total").and_then(|x| x.as_f64()),
            Some(10.0)
        );
        assert_eq!(
            lookup_path(&v, "percpu.1.total").and_then(|x| x.as_f64()),
            Some(20.0)
        );
        assert_eq!(
            lookup_path(&v, "network.interfaces.eth0.rx").and_then(|x| x.as_u64()),
            Some(1024)
        );
    }

    #[test]
    fn lookup_path_missing_returns_none() {
        let v = json!({ "cpu": { "user": 5.2 } });
        assert!(lookup_path(&v, "cpu.system").is_none());
        assert!(lookup_path(&v, "gpu.total").is_none());
        assert!(lookup_path(&v, "cpu.user.deep").is_none());
    }

    #[test]
    fn flatten_produces_sorted_dotted_leaves() {
        let v = json!({
            "cpu": { "total": 5.2, "user": 0.0 },
            "percpu": [{ "total": 10.0 }],
            "load": { "min1": 0.5 },
        });
        let rows = flatten(&v);
        let paths: Vec<&str> = rows.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(
            paths,
            vec!["cpu.total", "cpu.user", "load.min1", "percpu.0.total"]
        );
        assert_eq!(rows[0].1.as_f64(), Some(5.2));
        assert_eq!(rows[3].1.as_f64(), Some(10.0));
    }

    #[test]
    fn flatten_empty_containers_emit_a_leaf() {
        let v = json!({ "fs": { "filesystems": [] } });
        let rows = flatten(&v);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, "fs.filesystems");
        assert!(rows[0].1.is_array());
    }

    #[test]
    fn parse_fields_trims_and_drops_empties() {
        assert_eq!(
            parse_fields("cpu.user, mem.used ,, load"),
            vec!["cpu.user", "mem.used", "load"]
        );
        assert!(parse_fields("").is_empty());
        assert!(parse_fields(" , , ").is_empty());
    }
}
