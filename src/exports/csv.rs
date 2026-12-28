//! CSV export backend — append one row per collection tick to a CSV file.
//!
//! The backend for `--export csv --export-csv-file PATH`. Each row is a
//! timestamp followed by the flattened metric values; the first row written is
//! a header line naming every column. The column set is fixed on the first
//! tick (matching glances' behavior — a CSV with a stable schema) so downstream
//! tooling can parse the file as a rectangular table. Metrics that disappear
//! on a later tick emit an empty cell; new metrics appearing after the first
//! tick are dropped (logged at `trace`).
//!
//! ```text
//! timestamp,cpu.total,mem.used,load.min1,...
//! 2026-07-26T02:30:00Z,5.2,8000000000,0.5,...
//! ```
//!
//! Values are written raw (never humanized) so columns parse as numbers. File
//! creation, header emission, and appends are all interior to `export` so the
//! [`Exporter`][crate::exports::Exporter] trait's `&self` contract is honored.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

use serde_json::Value;

use crate::exports::Exporter;
use crate::outputs::flatten;

/// CSV exporter: appends a row per snapshot to `path`.
pub struct CsvExporter {
    path: PathBuf,
    /// The column set captured on the first export, plus a flag so the header
    /// is written exactly once. Guarded by a `Mutex` because `export` takes
    /// `&self`.
    state: Mutex<CsvState>,
}

/// Mutable interior state for the CSV exporter.
struct CsvState {
    /// The fixed column order, captured from the first snapshot's flattened
    /// keys. `None` until the first `export` call.
    columns: Option<Vec<String>>,
    /// Whether the header row has been written to the file yet.
    header_written: bool,
}

impl CsvExporter {
    /// Build a CSV exporter writing to `path`.
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            state: Mutex::new(CsvState {
                columns: None,
                header_written: false,
            }),
        }
    }

    /// Build from CLI flags. Returns `None` when `--export-csv-file` is unset.
    pub fn from_cli(cli: &crate::cli::Cli) -> Option<Self> {
        cli.export_csv_file.as_ref().map(|p| Self::new(p.clone()))
    }
}

impl Exporter for CsvExporter {
    fn name(&self) -> &'static str {
        "csv"
    }

    fn export(&self, snapshot: &Value) {
        if let Err(e) = self.export_inner(snapshot) {
            tracing::warn!("csv export failed: {e}");
        }
    }
}

impl CsvExporter {
    fn export_inner(&self, snapshot: &Value) -> std::io::Result<()> {
        let leaves = flatten(snapshot);
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);

        // Capture the fixed column set on the first tick, and decide whether the
        // header still needs writing. We clone the column names out of the
        // guarded state so the borrow ends before we mutate `header_written`.
        let (columns, need_header) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.columns.is_none() {
                state.columns = Some(leaves.iter().map(|(p, _)| p.clone()).collect());
            }
            let cols = state.columns.clone().expect("columns set above");
            let header = !state.header_written;
            (cols, header)
        };

        // Build the file handle. We open in append mode every tick (cheap on
        // modern OSes) so we don't hold a long-lived file handle open in the
        // exporter — keeps the struct `&self`-friendly and avoids leaking fds
        // if the process is long-lived and the file is rotated out from under
        // us.
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;

        if need_header {
            writeln!(
                file,
                "{}",
                format_csv_row(
                    std::iter::once("timestamp").chain(columns.iter().map(|s| s.as_str()))
                )
            )?;
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.header_written = true;
        }

        // Index the current snapshot's leaves by path so we can lay them out in
        // the fixed column order (missing → empty cell).
        let mut lookup: std::collections::HashMap<&str, &Value> =
            std::collections::HashMap::with_capacity(leaves.len());
        for (path, val) in &leaves {
            lookup.insert(path.as_str(), val);
        }

        let row: Vec<String> = std::iter::once(now)
            .chain(columns.iter().map(|col| {
                lookup
                    .get(col.as_str())
                    .map(|v| format_csv_value(v))
                    .unwrap_or_default()
            }))
            .collect();
        writeln!(file, "{}", format_csv_row(row.iter().map(|s| s.as_str())))?;
        Ok(())
    }
}

/// Quote a CSV cell per RFC 4180: wrap in double quotes and double internal
/// quotes when the value contains a comma, quote, or newline.
fn csv_quote(s: &str) -> String {
    if s.contains(',') || s.contains('"') || s.contains('\n') || s.contains('\r') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

/// Render a row of string cells as a single CSV line (cells joined by commas,
/// each cell RFC-4180-quoted as needed).
fn format_csv_row<'a, I>(cells: I) -> String
where
    I: IntoIterator<Item = &'a str>,
{
    cells
        .into_iter()
        .map(csv_quote)
        .collect::<Vec<_>>()
        .join(",")
}

/// Render a scalar `Value` for a CSV cell (raw, not humanized, not quoted:
/// [`format_csv_row`] does that once for the whole row). Non-scalars
/// (which shouldn't reach here — `flatten` leaves are scalars or empty
/// containers) fall back to compact JSON.
fn format_csv_value(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_snapshot() -> Value {
        json!({
            "cpu": { "total": 5.2, "idle": 94.8 },
            "mem": { "used": 8_000_000_000_u64, "percent": 46.6 },
            "load": { "min1": 0.5 }
        })
    }

    #[test]
    fn csv_creates_file_with_header_and_one_row_per_export() {
        let dir = std::env::temp_dir().join(format!("ferrisight-csv-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("export.csv");
        let exp = CsvExporter::new(path.clone());

        exp.export(&sample_snapshot());
        exp.export(&sample_snapshot());

        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        // Header + 2 data rows.
        assert_eq!(lines.len(), 3);
        let header_cols: Vec<&str> = lines[0].split(',').collect();
        assert_eq!(header_cols[0], "timestamp");
        assert!(header_cols.contains(&"cpu.total"));
        assert!(header_cols.contains(&"mem.used"));
        assert!(header_cols.contains(&"load.min1"));

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn csv_writes_raw_numeric_values() {
        let dir = std::env::temp_dir().join(format!("ferrisight-csv-raw-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("raw.csv");
        let exp = CsvExporter::new(path.clone());

        exp.export(&sample_snapshot());

        let text = std::fs::read_to_string(&path).unwrap();
        let data_line = text.lines().nth(1).expect("a data row exists");
        // mem.used is 8e9, emitted raw (no G/M suffix). It may be the last
        // column or followed by another metric, so match either boundary.
        assert!(
            data_line.contains(",8000000000,") || data_line.ends_with(",8000000000"),
            "raw byte value not found in row: {data_line}"
        );
        // cpu.total is 5.2.
        assert!(
            data_line.contains(",5.2,") || data_line.ends_with(",5.2"),
            "cpu.total not found in row: {data_line}"
        );
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn csv_fixed_columns_handle_missing_metrics() {
        let dir =
            std::env::temp_dir().join(format!("ferrisight-csv-missing-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("missing.csv");
        let exp = CsvExporter::new(path.clone());

        // First tick establishes the columns.
        exp.export(&json!({ "cpu": { "total": 1.0 }, "mem": { "used": 2 } }));
        // Second tick drops `mem.used` — its cell must be empty, not omitted.
        exp.export(&json!({ "cpu": { "total": 3.0 } }));

        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let header_cols: Vec<&str> = lines[0].split(',').collect();
        let mem_idx = header_cols
            .iter()
            .position(|c| *c == "mem.used")
            .expect("mem.used column");
        let row2_cols: Vec<&str> = lines[2].split(',').collect();
        // The mem.used cell on the second row is empty.
        assert_eq!(row2_cols[mem_idx], "");
        // cpu.total still lands in its own column.
        let cpu_idx = header_cols.iter().position(|c| *c == "cpu.total").unwrap();
        assert_eq!(row2_cols[cpu_idx], "3.0");

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }

    /// A text cell used to be quoted twice, so a reader got the quotes back
    /// as part of the text.
    #[test]
    fn a_text_cell_is_quoted_once() {
        let cell = format_csv_value(&json!("a,\"b\""));
        assert_eq!(format_csv_row(["1", &cell]), "1,\"a,\"\"b\"\"\"");
    }

    #[test]
    fn csv_quote_escapes_commas_and_quotes() {
        assert_eq!(csv_quote("simple"), "simple");
        assert_eq!(csv_quote("a,b"), "\"a,b\"");
        assert_eq!(csv_quote("he said \"hi\""), "\"he said \"\"hi\"\"\"");
        assert_eq!(csv_quote("line\nbreak"), "\"line\nbreak\"");
    }
}
