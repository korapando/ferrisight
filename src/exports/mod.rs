//! Export backends — stream each collected snapshot to an external sink.
//!
//! Glances can fan a snapshot out to CSV, StatsD, InfluxDB, and friends on
//! every collection tick. This module ports that surface: an [`Exporter`]
//! trait and three concrete backends ([`csv::CsvExporter`],
//! [`statsd::StatsdExporter`], [`influxdb::InfluxdbExporter`]).
//!
//! Each backend turns a [`serde_json::Value`] snapshot (the same object the
//! [`outputs`][crate::outputs] formatters render) into its wire format. The
//! snapshot is flattened into `(dotted_path, scalar)` leaf pairs via the shared
//! [`flatten_metrics`] helper (which reuses [`outputs::flatten`] and drops the
//! few non-scalar leaves that don't make sense as a metric).
//!
//! ## Metric classification
//!
//! StatsD distinguishes gauges (instantaneous values) from counters
//! (monotonically-increasing totals). The snapshot itself encodes this in the
//! field name: glances exposes cumulative totals under keys prefixed
//! `cumulative_` (e.g. `network.interfaces.0.cumulative_rx`). Any leaf whose
//! path contains a `cumulative_` segment is classified as a counter; every
//! other numeric leaf is a gauge. See [`MetricKind`] / [`classify`].
//!
//! ## Wiring
//!
//! [`build_exporters`] reads the CLI flags and returns the configured set;
//! `main` threads that `Vec<Box<dyn Exporter>>` into the [`Collector`], which
//! calls [`Exporter::export`] after every collection tick.

pub mod csv;
pub mod influxdb;
pub mod statsd;

pub use csv::CsvExporter;
pub use influxdb::InfluxdbExporter;
pub use statsd::StatsdExporter;

use serde_json::Value;

use crate::cli::Cli;
use crate::outputs::flatten;

/// A sink for collected snapshots.
///
/// `export` is called once per collection tick (after the snapshot is written
/// to the collector's shared slot). Implementations are responsible for their
/// own buffering, transport, and error handling — a failing export must not
/// stop the collection loop, so `export` swallows errors internally and logs
/// them via `tracing`.
pub trait Exporter: Send {
    /// Short, stable backend name (e.g. `"csv"`, `"statsd"`, `"influxdb"`).
    fn name(&self) -> &'static str;

    /// Emit `snapshot` to the backend.
    fn export(&self, snapshot: &Value);
}

/// Whether a flattened metric is an instantaneous reading or a running total.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricKind {
    /// A point-in-time value (CPU %, memory used, temperature, a per-second rate).
    Gauge,
    /// A monotonically-increasing total since process start (cumulative bytes).
    Counter,
}

/// A flattened metric: its dotted path, scalar value, and kind.
#[derive(Debug, Clone)]
pub struct Metric {
    pub path: String,
    pub value: Value,
    pub kind: MetricKind,
}

/// Classify a metric path as gauge or counter.
///
/// A path is a counter if **any** dot-separated segment starts with
/// `cumulative_` (e.g. `network.interfaces.0.cumulative_rx`). Everything else
/// is a gauge. This matches glances' own convention of prefixing running-total
/// fields with `cumulative_`.
pub fn classify(path: &str) -> MetricKind {
    if path.split('.').any(|seg| seg.starts_with("cumulative_")) {
        MetricKind::Counter
    } else {
        MetricKind::Gauge
    }
}

/// Flatten `snapshot` into a sorted list of [`Metric`]s.
///
/// This reuses [`flatten`][crate::outputs::flatten] so the export path and the
/// CSV/stdout path agree on path construction (dotted, numeric segments for
/// array indices, sorted for deterministic output). Non-scalar leaves (empty
/// containers that `flatten` emits verbatim) are skipped — they don't have a
/// numeric value to export.
pub fn flatten_metrics(snapshot: &Value) -> Vec<Metric> {
    flatten(snapshot)
        .into_iter()
        .filter(|(path, val)| {
            // Only scalar values are exportable. `flatten` emits empty
            // containers as a single leaf with an empty array/object value;
            // skip those (they carry no metric value).
            //
            // The alert LOG is excluded: its array indices shift as entries
            // age out, which would spray unstable series at time-series
            // backends. The stable alert gauges (`alerts.active`,
            // `alerts.ongoing.<metric>`) still flow.
            (val.is_number() || val.is_string() || val.is_boolean())
                && !path.starts_with("alerts.log.")
        })
        .map(|(path, value)| {
            let kind = classify(&path);
            Metric { path, value, kind }
        })
        .collect()
}

/// Build the configured set of exporters from CLI flags.
///
/// `--export` is a comma-separated list of backend names (`csv`, `statsd`,
/// `influxdb`). Each backend reads its own flags (`--export-csv-file`,
/// `--export-statsd-host`/`--port`, `--export-influxdb-url`/`--token`). Unknown
/// names are logged and skipped; a backend whose required config is missing is
/// likewise skipped (with a warning) rather than panicking.
pub fn build_exporters(cli: &Cli) -> Vec<Box<dyn Exporter>> {
    let Some(names) = cli.export.as_deref() else {
        return Vec::new();
    };
    let mut out: Vec<Box<dyn Exporter>> = Vec::new();
    for name in names.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        match name {
            "csv" => match CsvExporter::from_cli(cli) {
                Some(exp) => out.push(Box::new(exp)),
                None => tracing::warn!("--export csv requires --export-csv-file PATH; skipping"),
            },
            "statsd" => match StatsdExporter::from_cli(cli) {
                Ok(exp) => out.push(Box::new(exp)),
                Err(e) => tracing::warn!("--export statsd: {e}; skipping"),
            },
            "influxdb" => out.push(Box::new(InfluxdbExporter::from_cli(cli))),
            other => tracing::warn!("unknown export backend {other:?}; skipping"),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn classify_cumulative_segments_are_counters() {
        assert_eq!(
            classify("network.interfaces.0.cumulative_rx"),
            MetricKind::Counter
        );
        assert_eq!(classify("cumulative_tx"), MetricKind::Counter);
        // A segment that merely contains the substring is NOT a counter.
        assert_eq!(classify("foo.notcumulative_bar"), MetricKind::Gauge);
    }

    #[test]
    fn classify_plain_metrics_are_gauges() {
        assert_eq!(classify("cpu.total"), MetricKind::Gauge);
        assert_eq!(classify("mem.used"), MetricKind::Gauge);
        assert_eq!(
            classify("network.interfaces.0.rx_per_sec"),
            MetricKind::Gauge
        );
        assert_eq!(classify("load.min1"), MetricKind::Gauge);
    }

    #[test]
    fn flatten_metrics_skips_non_scalar_leaves() {
        let snap = json!({
            "cpu": { "total": 5.2 },
            "fs": { "filesystems": [] },
            "note": "ok",
        });
        let metrics = flatten_metrics(&snap);
        let paths: Vec<&str> = metrics.iter().map(|m| m.path.as_str()).collect();
        assert!(paths.contains(&"cpu.total"));
        assert!(paths.contains(&"note"));
        // The empty `fs.filesystems` array is dropped (no scalar value).
        assert!(!paths.iter().any(|p| p.starts_with("fs.")));
    }

    #[test]
    fn flatten_metrics_assigns_kinds() {
        let snap = json!({
            "network": {
                "interfaces": [{
                    "cumulative_rx": 1000_u64,
                    "rx_per_sec": 12.5,
                }]
            }
        });
        let metrics = flatten_metrics(&snap);
        let rx = metrics
            .iter()
            .find(|m| m.path == "network.interfaces.0.cumulative_rx")
            .expect("cumulative_rx present");
        assert_eq!(rx.kind, MetricKind::Counter);
        let rate = metrics
            .iter()
            .find(|m| m.path == "network.interfaces.0.rx_per_sec")
            .expect("rx_per_sec present");
        assert_eq!(rate.kind, MetricKind::Gauge);
    }
}
