//! Learned per-box baselines — "is this normal for THIS machine?"
//!
//! Fixed thresholds ("90% is critical") can't tell a build box pegging its
//! CPU every afternoon from a file server that has idled for a year. The
//! [`BaselineTracker`] learns each watched metric's long-run mean and
//! variance with an exponentially-weighted moving average, persists the
//! learning across sessions, and flags values that sit far outside the
//! box's own history — anomaly detection with zero configuration.
//!
//! - **Model**: EWMA mean + variance (West 1979 incremental form) with a
//!   small α ([`ALPHA`]), so "normal" reflects hours of history, not the
//!   last minute. Values are clamped to a σ floor before scoring so a
//!   perfectly flat metric (σ→0) can't produce infinite z-scores.
//! - **Warmup**: nothing is flagged until [`WARMUP_SAMPLES`] samples have
//!   been absorbed (a freshly-installed box has no "normal" yet).
//! - **Anomaly**: `z = (x − mean) / σ_eff ≥` [`Z_THRESHOLD`] — high side
//!   only; a quiet metric is never "anomalously idle".
//! - **Persistence**: JSON at `~/.local/share/ferrisight/baseline.json`,
//!   saved every [`SAVE_EVERY_TICKS`] ticks (best-effort), loaded at
//!   construction — the box keeps its learned normal across restarts.
//!
//! Snapshot shape (injected by the collection loops as `anomaly`):
//! ```json
//! "anomaly": { "net_tx": { "z": 5.2, "value": 48200000.0, "mean": 310000.0 } }
//! ```
//! Empty object when everything looks like this box's usual self.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// EWMA weight per tick. At a 3s refresh this gives a mean half-life of
/// ~17 minutes — long enough that a nightly build doesn't become "normal"
/// within one run, short enough to learn a box's rhythm within a day.
const ALPHA: f64 = 0.002;

/// Samples absorbed before anomaly scoring switches on (~10 min at 3s).
const WARMUP_SAMPLES: u64 = 200;

/// High-side z-score at which a value is flagged.
const Z_THRESHOLD: f64 = 4.0;

/// Persist the learned state every N updates (best-effort).
const SAVE_EVERY_TICKS: u64 = 100;

/// One metric's learned distribution.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct MetricBaseline {
    mean: f64,
    var: f64,
    samples: u64,
}

impl MetricBaseline {
    /// Absorb one sample (EWMA mean + variance).
    fn absorb(&mut self, x: f64) {
        if self.samples == 0 {
            self.mean = x;
            self.var = 0.0;
        } else {
            let d = x - self.mean;
            self.mean += ALPHA * d;
            self.var = (1.0 - ALPHA) * (self.var + ALPHA * d * d);
        }
        self.samples += 1;
    }

    /// z-score of `x` against the learned distribution, with a σ floor so a
    /// flat history can't inflate the score: percent-style floors at 2
    /// points, rate-style at 10% of the mean (min 100 KB/s).
    fn z(&self, x: f64, is_rate: bool) -> f64 {
        let sigma = self.var.max(0.0).sqrt();
        let floor = if is_rate {
            (self.mean * 0.10).max(100_000.0)
        } else {
            2.0
        };
        (x - self.mean) / sigma.max(floor)
    }
}

/// Learns each watched metric's normal range and scores new samples.
#[derive(Debug, Default)]
pub struct BaselineTracker {
    metrics: HashMap<String, MetricBaseline>,
    ticks: u64,
    /// Persistence path; `None` disables saving (tests).
    path: Option<PathBuf>,
}

impl BaselineTracker {
    /// Tracker persisted at the default path, pre-loaded with any previous
    /// learning.
    pub fn new() -> Self {
        let path = default_path();
        let metrics = path
            .as_deref()
            .and_then(Self::load_from)
            .unwrap_or_default();
        Self {
            metrics,
            ticks: 0,
            path,
        }
    }

    /// In-memory tracker (no persistence) — tests.
    pub fn ephemeral() -> Self {
        Self::default()
    }

    /// Absorb one snapshot and return the `anomaly` JSON block: every
    /// watched metric currently sitting ≥ [`Z_THRESHOLD`] σ above this
    /// box's learned mean (empty object when none).
    pub fn update(&mut self, snap: &Value) -> Value {
        self.ticks += 1;
        let mut anomalies = serde_json::Map::new();
        for (name, value, is_rate) in watched_signals(snap) {
            let base = self.metrics.entry(name.to_string()).or_default();
            let warmed = base.samples >= WARMUP_SAMPLES;
            let z = base.z(value, is_rate);
            if warmed && z >= Z_THRESHOLD {
                anomalies.insert(
                    name.to_string(),
                    json!({
                        "z": (z * 10.0).round() / 10.0,
                        "value": value,
                        "mean": (base.mean * 10.0).round() / 10.0,
                    }),
                );
                // An anomalous sample still teaches the model (a sustained
                // new level eventually becomes the new normal), it just
                // does so at the same slow α as everything else.
            }
            base.absorb(value);
        }
        if self.ticks.is_multiple_of(SAVE_EVERY_TICKS) {
            self.save();
        }
        Value::Object(anomalies)
    }

    /// Best-effort save of the learned state.
    fn save(&self) {
        let Some(path) = &self.path else { return };
        let wrote = (|| -> std::io::Result<()> {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let text = serde_json::to_string(&self.metrics).map_err(std::io::Error::other)?;
            std::fs::write(path, text)
        })();
        // Losing this costs the learned "normal" — anomaly detection restarts
        // from scratch every run and quietly gets worse rather than failing.
        // Once, for the same reason as the history flush.
        if let Err(e) = wrote {
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| {
                tracing::warn!(
                    "cannot save learned baselines to {}: {e} \
                     (anomaly detection will relearn from scratch each run)",
                    path.display()
                );
            });
        }
    }

    /// Load learned state from `path`; `None` on any failure (fresh start).
    fn load_from(path: &Path) -> Option<HashMap<String, MetricBaseline>> {
        let text = std::fs::read_to_string(path).ok()?;
        serde_json::from_str(&text).ok()
    }
}

/// `~/.local/share/ferrisight/baseline.json`.
fn default_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(Path::new(&home).join(".local/share/ferrisight/baseline.json"))
}

/// The signals worth learning: `(name, value, is_rate)`. Rates get a
/// proportional σ floor; percents an absolute one.
fn watched_signals(snap: &Value) -> Vec<(&'static str, f64, bool)> {
    let at = |p: &str, f: &str| snap.get(p).and_then(|v| v.get(f)).and_then(Value::as_f64);
    let mut out = Vec::new();
    if let Some(v) = at("cpu", "total") {
        out.push(("cpu", v, false));
    }
    if let Some(v) = at("mem", "percent") {
        out.push(("mem", v, false));
    }
    if let Some(v) = at("cpu", "iowait") {
        out.push(("iowait", v, false));
    }
    if let Some(v) = at("load", "min1") {
        out.push(("load1", v, false));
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
        out.push(("net_rx", rx, true));
        out.push(("net_tx", tx, true));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(cpu: f64) -> Value {
        json!({ "cpu": { "total": cpu, "iowait": 0.0 } })
    }

    #[test]
    fn warmup_never_flags() {
        let mut tr = BaselineTracker::ephemeral();
        for _ in 0..(WARMUP_SAMPLES - 1) {
            let out = tr.update(&snap(10.0));
            assert!(out.as_object().unwrap().is_empty(), "warmup must not flag");
        }
        // Even a wild value during warmup stays silent.
        let out = tr.update(&snap(99.0));
        assert!(out.as_object().unwrap().is_empty());
    }

    #[test]
    fn spike_after_learning_is_flagged_and_scored() {
        let mut tr = BaselineTracker::ephemeral();
        for _ in 0..300 {
            tr.update(&snap(10.0));
        }
        let out = tr.update(&snap(90.0));
        let a = out.get("cpu").expect("cpu anomaly");
        assert!(a["z"].as_f64().unwrap() >= Z_THRESHOLD);
        assert_eq!(a["value"], 90.0);
        // The learned mean is still near 10 — one spike doesn't move it.
        assert!(a["mean"].as_f64().unwrap() < 15.0);
    }

    #[test]
    fn values_inside_the_learned_band_stay_silent() {
        let mut tr = BaselineTracker::ephemeral();
        for i in 0..400 {
            // Oscillate 20↔40: the learned band must absorb both.
            tr.update(&snap(if i % 2 == 0 { 20.0 } else { 40.0 }));
        }
        let out = tr.update(&snap(42.0));
        assert!(
            out.as_object().unwrap().is_empty(),
            "42 within the 20-40 rhythm must not flag: {out}"
        );
    }

    #[test]
    fn persistence_round_trips() {
        let path = std::env::temp_dir().join(format!(
            "ferrisight-baseline-test-{}.json",
            std::process::id()
        ));
        let mut tr = BaselineTracker {
            path: Some(path.clone()),
            ..Default::default()
        };
        for _ in 0..SAVE_EVERY_TICKS {
            tr.update(&snap(10.0));
        }
        let loaded = BaselineTracker::load_from(&path).expect("saved state");
        std::fs::remove_file(&path).ok();
        let cpu = loaded.get("cpu").expect("cpu baseline persisted");
        assert!(cpu.samples >= SAVE_EVERY_TICKS - 1);
        assert!((cpu.mean - 10.0).abs() < 1.0);
    }
}
