//! JSON output — pretty-print the aggregate snapshot as one document.
//!
//! This is the backend for `--stdout-json`, kept beside the other output
//! formats so that the formatting is unit-testable.

use serde_json::Value;

/// Pretty-print `value` as indented JSON, with a trailing newline.
pub fn format_json(value: &Value) -> String {
    let mut out = serde_json::to_string_pretty(value).expect("snapshot is always serializable");
    out.push('\n');
    out
}

/// Single-line (compact) JSON with a trailing newline — the `--compact` form
/// of `--stdout-json`, for programmatic consumers that don't want to pay for
/// pretty-printing whitespace (or that read NDJSON-style one-doc-per-line).
pub fn format_json_compact(value: &Value) -> String {
    let mut out = serde_json::to_string(value).expect("snapshot is always serializable");
    out.push('\n');
    out
}

/// Project a snapshot down to a comma-separated list of top-level plugin
/// names (e.g. `"cpu,mem,load"`), plus the root `now` timestamp. Unknown
/// names are ignored. `None` (or an empty list) returns the snapshot as-is.
///
/// This is the `--stdout-json` counterpart of `--stdout <FIELDS>`: agents
/// polling one or two plugins shouldn't have to receive (and pay tokens for)
/// all 27.
pub fn project_plugins(snapshot: &Value, fields: Option<&str>) -> Value {
    let Some(fields) = fields.map(str::trim).filter(|f| !f.is_empty()) else {
        return snapshot.clone();
    };
    let Some(obj) = snapshot.as_object() else {
        return snapshot.clone();
    };
    let wanted: Vec<&str> = fields.split(',').map(str::trim).collect();
    let mut out = serde_json::Map::new();
    for (k, v) in obj {
        if k == "now" || wanted.iter().any(|w| w == k) {
            out.insert(k.clone(), v.clone());
        }
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn pretty_prints_with_indentation_and_newline() {
        let v = json!({ "cpu": { "total": 5.2 }, "load": { "min1": 0.5 } });
        let out = format_json(&v);
        // Indented (multi-line) and newline-terminated.
        assert!(out.contains('\n'));
        assert!(out.contains("  \"cpu\""));
        assert!(out.ends_with('\n'));
        // Round-trips to the same value.
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed, v);
    }

    #[test]
    fn handles_scalars_and_arrays() {
        assert_eq!(format_json(&json!(42)), "42\n");
        let arr = format_json(&json!([1, 2, 3]));
        assert!(arr.contains("1") && arr.contains("2") && arr.contains("3"));
    }
}
