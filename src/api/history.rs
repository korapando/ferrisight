//! In-memory time series for the web dashboards.
//!
//! The REST API is point-in-time: `/api/4/all` describes *now*. A browser
//! can accumulate its own history, but it dies on refresh and only covers
//! the time the tab was open — which is exactly the gap that pushes people
//! toward Prometheus for questions as simple as "what did CPU do over the
//! last hour?".
//!
//! [`HistoryStore`] closes that gap: the collection loop pushes every
//! snapshot into fixed-capacity ring buffers, and `/api/4/history` serves
//! them columnar (one array per metric plus a shared timestamp array —
//! roughly a third the bytes of an array-of-objects).
//!
//! Sizing: [`CAP`] samples × ~16 series × 4 bytes ≈ 230 KB at the default
//! 3s tick, covering ~3 hours. Per-core samples are kept in a separate,
//! much shorter ring ([`CORES_CAP`]) — they exist for the heatmap view, not
//! for long-range history, and a 64-core box would otherwise dominate the
//! footprint.
//!
//! History survives a restart: the rings are flushed to
//! `~/.local/share/ferrisight/history.json` every [`FLUSH_EVERY`] pushes
//! (and reloaded at startup), so a service restart or a machine reboot
//! doesn't blank the dashboards. Samples older than the retained window are
//! dropped on load. The point is to make the built-in dashboards answer
//! hours-scale questions without extra infrastructure, not to replace a
//! real TSDB for weeks-scale ones.

use std::collections::VecDeque;
use std::sync::Mutex;

use serde_json::{Value, json};

/// Samples retained per series (~3h at a 3s tick, ~5h at 5s).
const CAP: usize = 3600;

/// Samples retained for the per-core rings (~10min at 3s) — enough for the
/// heatmap, bounded on many-core hosts.
const CORES_CAP: usize = 240;

/// Flush the rings to disk every N pushes (~5min at a 3s tick). Frequent
/// enough that a crash loses little, rare enough that the write is noise
/// next to collection.
const FLUSH_EVERY: u64 = 100;

/// Samples older than this are dropped when reloading, so a machine that
/// was off for a week doesn't come back with a misleading gap-free chart.
const MAX_RELOAD_AGE_SECS: i64 = 6 * 3600;

/// Extract the aggregate of a per-interface/-device rate field.
fn sum_rate(snap: &Value, plugin: &str, list: &str, field: &str) -> Option<f64> {
    let arr = snap.get(plugin)?.get(list)?.as_array()?;
    Some(
        arr.iter()
            .filter_map(|e| e.get(field).and_then(Value::as_f64))
            .sum(),
    )
}

/// The metrics kept, in emission order: `(name, extractor)`.
///
/// Adding a series here is all it takes for the dashboards to be able to
/// chart it — the endpoint and the client are both name-driven.
type Extract = fn(&Value) -> Option<f64>;
const SERIES: &[(&str, Extract)] = &[
    ("cpu", |s| s.get("cpu")?.get("total")?.as_f64()),
    ("cpu_user", |s| s.get("cpu")?.get("user")?.as_f64()),
    ("cpu_system", |s| s.get("cpu")?.get("system")?.as_f64()),
    ("iowait", |s| s.get("cpu")?.get("iowait")?.as_f64()),
    ("mem", |s| s.get("mem")?.get("percent")?.as_f64()),
    ("mem_used", |s| s.get("mem")?.get("used")?.as_f64()),
    ("swap", |s| s.get("memswap")?.get("percent")?.as_f64()),
    ("load1", |s| s.get("load")?.get("min1")?.as_f64()),
    ("net_rx", |s| {
        sum_rate(s, "network", "interfaces", "rx_per_sec")
    }),
    ("net_tx", |s| {
        sum_rate(s, "network", "interfaces", "tx_per_sec")
    }),
    ("disk_r", |s| {
        sum_rate(s, "diskio", "disks", "read_bytes_per_sec")
    }),
    ("disk_w", |s| {
        sum_rate(s, "diskio", "disks", "written_bytes_per_sec")
    }),
    ("gpu", |s| {
        s.get("gpu")?
            .get("gpus")?
            .get(0)?
            .get("gpu_percent")?
            .as_f64()
    }),
    ("gpu_mem", |s| {
        s.get("gpu")?
            .get("gpus")?
            .get(0)?
            .get("memory_percent")?
            .as_f64()
    }),
    ("temp", |s| {
        let arr = s.get("sensors")?.get("sensors")?.as_array()?;
        let max = arr
            .iter()
            .filter_map(|x| x.get("value").and_then(Value::as_f64))
            .fold(f64::MIN, f64::max);
        (max > f64::MIN).then_some(max)
    }),
    ("procs", |s| s.get("processcount")?.get("total")?.as_f64()),
    ("alerts", |s| s.get("alerts")?.get("active")?.as_f64()),
];

/// Ring buffers for one host's recent history.
#[derive(Default)]
struct Inner {
    /// Epoch seconds per sample (shared x-axis).
    t: VecDeque<i64>,
    /// One ring per [`SERIES`] entry, same indices.
    cols: Vec<VecDeque<f32>>,
    /// Per-core utilization samples (heatmap), newest last.
    cores: VecDeque<Vec<f32>>,
}

/// Thread-safe history for a single host.
pub struct HistoryStore {
    inner: Mutex<Inner>,
    /// Where to persist, or `None` to keep everything in memory (tests).
    path: Option<std::path::PathBuf>,
    /// Pushes since the last flush.
    since_flush: std::sync::atomic::AtomicU64,
}

impl Default for HistoryStore {
    fn default() -> Self {
        Self::new()
    }
}

impl HistoryStore {
    /// In-memory store with no persistence (tests, and the fallback when
    /// `$HOME` is unset).
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                t: VecDeque::with_capacity(64),
                cols: (0..SERIES.len()).map(|_| VecDeque::new()).collect(),
                cores: VecDeque::new(),
            }),
            path: None,
            since_flush: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Store persisted at the default path, preloaded with whatever the
    /// previous run left behind — so a restart doesn't blank the charts.
    pub fn persistent() -> Self {
        match default_history_path() {
            Some(path) => {
                let mut store = Self::new();
                store.path = Some(path.clone());
                if let Some(inner) = load_from(&path) {
                    store.inner = Mutex::new(inner);
                }
                store
            }
            None => Self::new(),
        }
    }

    /// Persist now (best-effort). Called automatically every
    /// [`FLUSH_EVERY`] pushes; also useful on shutdown.
    pub fn flush(&self) {
        let Some(path) = &self.path else { return };
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let doc = json!({
            "version": 1,
            "names": SERIES.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
            "t": g.t.iter().copied().collect::<Vec<i64>>(),
            "cols": g
                .cols
                .iter()
                .map(|c| c.iter().map(|v| if v.is_finite() { json!(v) } else { Value::Null }).collect::<Vec<_>>())
                .collect::<Vec<_>>(),
        });
        drop(g);
        // Write-then-rename so a crash mid-write can't leave a truncated
        // file that fails to parse on the next start.
        let tmp = path.with_extension("json.tmp");
        let wrote = (|| -> std::io::Result<()> {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let bytes = serde_json::to_vec(&doc).map_err(std::io::Error::other)?;
            std::fs::write(&tmp, bytes)?;
            std::fs::rename(&tmp, path)
        })();

        // A failure here means recorded history silently stops surviving
        // restarts — the user finds out when they restart and their history is
        // gone. Say it once: this runs on a timer, and a full disk or a
        // read-only home would otherwise print on every flush forever.
        if let Err(e) = wrote {
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| {
                tracing::warn!(
                    "cannot persist history to {}: {e} \
                     (history still works in memory, but will not survive a restart)",
                    path.display()
                );
            });
        }
    }

    /// Record one snapshot. Missing metrics store `NaN`, which the endpoint
    /// emits as `null` so the client can break the line rather than plot a
    /// misleading zero.
    pub fn push(&self, snap: &Value) {
        let now = snap
            .get("now")
            .and_then(|n| n.get("epoch_ms"))
            .and_then(Value::as_i64)
            .map(|ms| ms / 1000)
            .unwrap_or_else(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0)
            });

        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.t.push_back(now);
        if g.t.len() > CAP {
            g.t.pop_front();
        }
        for (i, (_, extract)) in SERIES.iter().enumerate() {
            let v = extract(snap).map(|v| v as f32).unwrap_or(f32::NAN);
            let col = &mut g.cols[i];
            col.push_back(v);
            if col.len() > CAP {
                col.pop_front();
            }
        }

        drop(g);
        // Flush outside the lock: serialization is the slow part and no
        // other thread should wait on it.
        if self
            .since_flush
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1
            >= FLUSH_EVERY
        {
            self.since_flush
                .store(0, std::sync::atomic::Ordering::Relaxed);
            self.flush();
        }
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());

        if let Some(per) = snap.get("percpu").and_then(Value::as_array) {
            let row: Vec<f32> = per
                .iter()
                .filter_map(|c| c.get("total").and_then(Value::as_f64))
                .map(|v| v as f32)
                .collect();
            if !row.is_empty() {
                g.cores.push_back(row);
                if g.cores.len() > CORES_CAP {
                    g.cores.pop_front();
                }
            }
        }
    }

    /// Serialize the history, optionally limited to the last `range_secs`
    /// and downsampled to at most `max_points` buckets.
    ///
    /// Downsampling keeps the bucket **maximum** (like the TUI's sparkline
    /// pooling): averaging hides exactly the spikes a monitor exists to
    /// show. `include_cores` adds the heatmap matrix.
    pub fn to_json(
        &self,
        range_secs: Option<i64>,
        max_points: usize,
        include_cores: bool,
    ) -> Value {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let n = g.t.len();
        if n == 0 {
            return json!({ "t": [], "series": {}, "step": 0 });
        }

        // Window: indices [start, n).
        let start = match range_secs {
            Some(secs) if secs > 0 => {
                let cutoff = g.t[n - 1] - secs;
                g.t.iter().position(|&t| t >= cutoff).unwrap_or(0)
            }
            _ => 0,
        };
        let len = n - start;
        let bucket = len.div_ceil(max_points.max(1)).max(1);

        let mut t_out: Vec<i64> = Vec::with_capacity(len / bucket + 1);
        let mut i = start;
        while i < n {
            let end = (i + bucket).min(n);
            t_out.push(g.t[end - 1]);
            i = end;
        }

        let mut series = serde_json::Map::new();
        for (idx, (name, _)) in SERIES.iter().enumerate() {
            let col = &g.cols[idx];
            let mut out: Vec<Value> = Vec::with_capacity(t_out.len());
            let mut i = start;
            while i < n {
                let end = (i + bucket).min(n);
                let mut peak = f32::NAN;
                for v in col.iter().take(end).skip(i) {
                    if v.is_finite() && (!peak.is_finite() || *v > peak) {
                        peak = *v;
                    }
                }
                out.push(if peak.is_finite() {
                    json!((f64::from(peak) * 100.0).round() / 100.0)
                } else {
                    Value::Null
                });
                i = end;
            }
            series.insert((*name).to_string(), Value::Array(out));
        }

        // Sampling step in seconds, so the client can label the axis.
        let step = if t_out.len() > 1 {
            t_out[t_out.len() - 1] - t_out[t_out.len() - 2]
        } else {
            0
        };

        let mut out = json!({
            "t": t_out,
            "series": Value::Object(series),
            "step": step,
            "samples": len,
        });

        if include_cores {
            let cores: Vec<Value> = g
                .cores
                .iter()
                .map(|row| {
                    Value::Array(
                        row.iter()
                            .map(|v| json!((f64::from(*v) * 10.0).round() / 10.0))
                            .collect(),
                    )
                })
                .collect();
            out["cores"] = Value::Array(cores);
        }
        out
    }
}

/// `~/.local/share/ferrisight/history.json`.
fn default_history_path() -> Option<std::path::PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(std::path::Path::new(&home).join(".local/share/ferrisight/history.json"))
}

/// Reload persisted rings. Returns `None` for a missing/corrupt/foreign
/// file — a bad cache must never stop the server from starting.
///
/// Series are matched **by name**, so adding or reordering [`SERIES`]
/// doesn't corrupt a reload: unknown names are ignored and new ones start
/// empty (padded with nulls so every column stays the same length as `t`).
fn load_from(path: &std::path::Path) -> Option<Inner> {
    let text = std::fs::read_to_string(path).ok()?;
    let doc: Value = serde_json::from_str(&text).ok()?;
    if doc.get("version").and_then(Value::as_i64) != Some(1) {
        return None;
    }
    let names: Vec<&str> = doc
        .get("names")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let saved_cols = doc.get("cols")?.as_array()?;

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let all_t: Vec<i64> = doc
        .get("t")?
        .as_array()?
        .iter()
        .filter_map(Value::as_i64)
        .collect();
    // Drop stale samples (and anything from a clock in the future).
    let first_keep = all_t
        .iter()
        .position(|&t| now - t <= MAX_RELOAD_AGE_SECS && t <= now)
        .unwrap_or(all_t.len());
    let t: VecDeque<i64> = all_t[first_keep..].iter().copied().collect();
    if t.is_empty() {
        return None;
    }

    let mut cols: Vec<VecDeque<f32>> = (0..SERIES.len()).map(|_| VecDeque::new()).collect();
    for (idx, (name, _)) in SERIES.iter().enumerate() {
        let Some(saved_idx) = names.iter().position(|n| n == name) else {
            // New series: pad so every column matches `t`'s length.
            cols[idx] = std::iter::repeat_n(f32::NAN, t.len()).collect();
            continue;
        };
        let vals = saved_cols.get(saved_idx).and_then(Value::as_array);
        let col: VecDeque<f32> = match vals {
            Some(arr) => arr
                .iter()
                .skip(first_keep)
                .map(|v| v.as_f64().map(|x| x as f32).unwrap_or(f32::NAN))
                .collect(),
            None => std::iter::repeat_n(f32::NAN, t.len()).collect(),
        };
        // A column that disagrees with `t` would misalign every chart.
        cols[idx] = if col.len() == t.len() {
            col
        } else {
            std::iter::repeat_n(f32::NAN, t.len()).collect()
        };
    }

    Some(Inner {
        t,
        cols,
        // Per-core samples are for the live heatmap only; a reloaded
        // matrix from before a reboot would be misleading, so start empty.
        cores: VecDeque::new(),
    })
}

/// Compact per-host history for the fleet view: three series is enough for
/// roster sparklines and the comparison chart, and keeps the payload small
/// when a hub polls many machines.
/// One host's fleet samples: `(epoch, cpu, mem, load1)`.
type FleetSample = (i64, f32, f32, f32);

#[derive(Default)]
/// Per-host history for the fleet view.
///
/// Deliberately far coarser than [`HistoryStore`]: three numbers per host per
/// sample, because this exists to draw one sparkline per card, and a fleet of
/// fifty machines at full resolution is memory spent on pixels nobody reads.
pub struct FleetHistory {
    inner: Mutex<Vec<(String, VecDeque<FleetSample>)>>,
}

impl FleetHistory {
    /// Record `(cpu, mem, load1)` for `target` at `now`.
    pub fn push(&self, target: &str, now: i64, cpu: f32, mem: f32, load: f32) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let slot = match g.iter_mut().find(|(t, _)| t == target) {
            Some(s) => s,
            None => {
                g.push((target.to_string(), VecDeque::new()));
                g.last_mut().expect("just pushed")
            }
        };
        slot.1.push_back((now, cpu, mem, load));
        if slot.1.len() > CAP {
            slot.1.pop_front();
        }
    }

    /// `{ target: { t: [...], cpu: [...], mem: [...], load: [...] } }`,
    /// windowed and downsampled like [`HistoryStore::to_json`].
    pub fn to_json(&self, range_secs: Option<i64>, max_points: usize) -> Value {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = serde_json::Map::new();
        for (target, ring) in g.iter() {
            let n = ring.len();
            if n == 0 {
                continue;
            }
            let start = match range_secs {
                Some(secs) if secs > 0 => {
                    let cutoff = ring[n - 1].0 - secs;
                    ring.iter().position(|s| s.0 >= cutoff).unwrap_or(0)
                }
                _ => 0,
            };
            let len = n - start;
            let bucket = len.div_ceil(max_points.max(1)).max(1);
            let (mut t, mut cpu, mut mem, mut load) =
                (Vec::new(), Vec::new(), Vec::new(), Vec::new());
            let mut i = start;
            while i < n {
                let end = (i + bucket).min(n);
                let slice = ring.iter().take(end).skip(i);
                let mut peak = (0.0f32, 0.0f32, 0.0f32);
                for s in slice {
                    peak.0 = peak.0.max(s.1);
                    peak.1 = peak.1.max(s.2);
                    peak.2 = peak.2.max(s.3);
                }
                t.push(ring[end - 1].0);
                cpu.push((f64::from(peak.0) * 10.0).round() / 10.0);
                mem.push((f64::from(peak.1) * 10.0).round() / 10.0);
                load.push((f64::from(peak.2) * 100.0).round() / 100.0);
                i = end;
            }
            out.insert(
                target.clone(),
                json!({ "t": t, "cpu": cpu, "mem": mem, "load": load }),
            );
        }
        Value::Object(out)
    }
}

#[cfg(test)]
mod tests {

    /// A store that cannot write must keep working in memory.
    ///
    /// The failure this guards against is not the warning — it is treating an
    /// unwritable disk as fatal, or worse, leaving a half-written temp file
    /// where the real one should be. Recording is the primary job; persistence
    /// is the bonus.
    #[test]
    fn an_unwritable_path_degrades_to_memory_only() {
        let mut store = HistoryStore::new();
        // A path whose parent is a *file*, so create_dir_all cannot succeed.
        let blocker = std::env::temp_dir().join("ferrisight-not-a-dir");
        std::fs::write(&blocker, b"x").expect("temp write");
        store.path = Some(blocker.join("nested").join("history.json"));

        store.flush();
        store.flush(); // the warn-once path must not panic on a second visit

        // And the ring still holds what it was given.
        let snap = serde_json::json!({ "cpu": { "total": 42.0 } });
        store.push(&snap);
        let out = store.to_json(None, 64, false);
        assert!(
            out.get("t")
                .and_then(|t| t.as_array())
                .is_some_and(|a| !a.is_empty()),
            "recording must survive an unwritable path: {out}"
        );

        let _ = std::fs::remove_file(&blocker);
    }
    use super::*;

    fn snap(epoch: i64, cpu: f64, mem: f64) -> Value {
        json!({
            "now": { "epoch_ms": epoch * 1000 },
            "cpu": { "total": cpu, "user": 1.0, "system": 0.5, "iowait": 0.0 },
            "mem": { "percent": mem, "used": 1024 },
            "percpu": [ { "total": cpu }, { "total": cpu / 2.0 } ],
        })
    }

    #[test]
    fn records_and_serializes_columnar() {
        let h = HistoryStore::new();
        for i in 0..10 {
            h.push(&snap(1000 + i, i as f64, 50.0));
        }
        let out = h.to_json(None, 100, false);
        assert_eq!(out["t"].as_array().unwrap().len(), 10);
        assert_eq!(out["series"]["cpu"].as_array().unwrap().len(), 10);
        assert_eq!(out["series"]["cpu"][9], 9.0);
        // Absent metrics are null, never a misleading zero.
        assert_eq!(out["series"]["gpu"][0], Value::Null);
    }

    #[test]
    fn downsampling_keeps_peaks() {
        let h = HistoryStore::new();
        for i in 0..100 {
            // One spike at index 42; a mean would bury it.
            h.push(&snap(1000 + i, if i == 42 { 99.0 } else { 1.0 }, 10.0));
        }
        let out = h.to_json(None, 10, false);
        let cpu = out["series"]["cpu"].as_array().unwrap();
        assert!(cpu.len() <= 10);
        assert!(
            cpu.iter().any(|v| v.as_f64() == Some(99.0)),
            "downsampling must preserve the spike: {cpu:?}"
        );
    }

    #[test]
    fn range_window_trims_to_recent_samples() {
        let h = HistoryStore::new();
        for i in 0..600 {
            h.push(&snap(10_000 + i, 5.0, 5.0));
        }
        let out = h.to_json(Some(60), 1000, false);
        // 60s window at 1s samples ≈ 61 points, never the full 600.
        let n = out["t"].as_array().unwrap().len();
        assert!((55..=65).contains(&n), "expected ~60 points, got {n}");
    }

    #[test]
    fn cores_matrix_is_optional_and_bounded() {
        let h = HistoryStore::new();
        for i in 0..(CORES_CAP + 50) {
            h.push(&snap(1000 + i as i64, 10.0, 10.0));
        }
        assert!(h.to_json(None, 50, false).get("cores").is_none());
        let with = h.to_json(None, 50, true);
        let cores = with["cores"].as_array().unwrap();
        assert_eq!(cores.len(), CORES_CAP, "per-core ring must stay bounded");
        assert_eq!(cores[0].as_array().unwrap().len(), 2);
    }

    #[test]
    fn persistence_round_trips_and_survives_series_changes() {
        let path = std::env::temp_dir().join(format!(
            "ferrisight-history-test-{}.json",
            std::process::id()
        ));
        std::fs::remove_file(&path).ok();

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;

        let mut store = HistoryStore::new();
        store.path = Some(path.clone());
        for i in 0..20 {
            store.push(&snap(now - 20 + i, i as f64, 40.0));
        }
        store.flush();

        // Reload: the samples come back, aligned with their timestamps.
        let inner = load_from(&path).expect("reload");
        assert_eq!(inner.t.len(), 20);
        assert_eq!(inner.cols.len(), SERIES.len());
        for col in &inner.cols {
            assert_eq!(col.len(), inner.t.len(), "every column must match t");
        }
        let cpu_idx = SERIES.iter().position(|(n, _)| *n == "cpu").unwrap();
        assert_eq!(inner.cols[cpu_idx][19], 19.0);

        // A file written by a build with a different series set must not
        // corrupt the reload: unknown names ignored, missing ones padded.
        let doc = serde_json::json!({
            "version": 1,
            "names": ["cpu", "some_series_we_dropped"],
            "t": [now - 2, now - 1],
            "cols": [[7.0, 8.0], [1.0, 2.0]],
        });
        std::fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
        let inner = load_from(&path).expect("reload with changed series");
        assert_eq!(inner.t.len(), 2);
        assert_eq!(inner.cols[cpu_idx][1], 8.0);
        for col in &inner.cols {
            assert_eq!(col.len(), 2, "padded columns must match t");
        }

        // Stale samples are dropped rather than drawn as if recent.
        let stale = serde_json::json!({
            "version": 1, "names": ["cpu"],
            "t": [now - 10 * 3600, now - 9 * 3600],
            "cols": [[5.0, 6.0]],
        });
        std::fs::write(&path, serde_json::to_vec(&stale).unwrap()).unwrap();
        assert!(
            load_from(&path).is_none(),
            "stale history must be discarded"
        );

        // Corrupt file → fresh start, never a panic.
        std::fs::write(&path, b"{not json").unwrap();
        assert!(load_from(&path).is_none());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn fleet_history_tracks_each_target() {
        let f = FleetHistory::default();
        for i in 0..5 {
            f.push("a:1", 100 + i, 10.0 * i as f32, 20.0, 0.5);
            f.push("b:2", 100 + i, 1.0, 2.0, 0.1);
        }
        let out = f.to_json(None, 100);
        assert_eq!(out["a:1"]["cpu"].as_array().unwrap().len(), 5);
        assert_eq!(out["a:1"]["cpu"][4], 40.0);
        assert_eq!(out["b:2"]["mem"][0], 2.0);
    }
}
