//! Alert tracking — threshold-crossing episodes on watched metrics.
//!
//! [`AlertTracker`] evaluates each collected snapshot against per-metric
//! severity ladders and maintains an episode log: a metric crossing into
//! WARNING/CRITICAL opens an entry (or escalates/updates the peak of an
//! ongoing one); dropping back below warning closes it with an end time.
//!
//! The tracker lives in the collection layer (not the TUI) so **every**
//! consumer sees the same log: the TUI's ALERTS panel, `/api/4/all`,
//! `--stdout-json --watch` streams, and exporters all read the `alerts` key
//! the collector injects into the snapshot. Mirrors glances' warning/critical
//! log, with PSI pressure-stall metrics added on top.
//!
//! Snapshot shape:
//! ```json
//! "alerts": {
//!   "active": 1,
//!   "log": [{"metric": "cpu", "level": "critical", "peak": 96.2,
//!            "unit": "%", "started_iso": "2026-07-28T12:02:37-07:00",
//!            "started_epoch_ms": 1785243757000, "started_wall": "12:02:37",
//!            "duration_s": 9, "ongoing": false}]
//! }
//! ```
//! Newest entries last; resolved entries age out beyond [`ALERT_LOG_CAP`].

use std::time::Instant;

use chrono::TimeZone;
use serde_json::{Value, json};

/// Maximum retained alert-log entries (oldest **resolved** entries are
/// dropped first; ongoing episodes are never dropped).
pub const ALERT_LOG_CAP: usize = 20;

/// One threshold-crossing episode.
#[derive(Debug, Clone)]
pub struct Alert {
    /// Which metric fired ("cpu", "iowait", "io stall", "temp", …).
    pub metric: &'static str,
    /// Worst severity reached during the episode: 2 = warning, 3 = critical.
    pub level: u8,
    /// Peak value seen during the episode.
    pub peak: f64,
    /// Unit suffix for display ("%" or "°C").
    pub unit: &'static str,
    /// Wall-clock start ("12:02:37") for compact display.
    pub started_wall: String,
    /// Full ISO start timestamp for machine consumers.
    pub started_iso: String,
    /// Epoch milliseconds at start.
    pub started_epoch_ms: i64,
    /// Monotonic start, for duration computation.
    pub started: Instant,
    /// When the metric dropped back below warning; `None` while ongoing.
    pub ended: Option<Instant>,
    /// The likely offender, captured when the episode opens and refreshed
    /// whenever the peak rises: the top process by the metric's own axis
    /// (CPU/mem/IO rate), or the hottest sensor for temperature. `None` when
    /// the snapshot carries no attribution source. This is the "who did it"
    /// no other monitor's alert log answers.
    pub culprit: Option<String>,
}

/// Evaluates snapshots and maintains the alert log.
#[derive(Debug, Default)]
pub struct AlertTracker {
    log: Vec<Alert>,
    /// OOM kills already logged, as `(epoch, pid)` — the oom plugin replays
    /// the last 24h of kernel-log kills on every scan, and each must become
    /// exactly one alert entry.
    seen_oom: std::collections::HashSet<(i64, u32)>,
}

impl AlertTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Evaluate one snapshot: open/escalate/close episodes, then return the
    /// JSON block to inject as the snapshot's `alerts` key.
    /// Compare the log against its state before the update and deliver one
    /// event per episode that opened or closed.
    ///
    /// Episodes are identified by `(metric, started_epoch_ms)`: a metric can
    /// have many episodes over a run, and re-firing on an old one would turn
    /// a flapping threshold into a notification storm.
    fn notify_transitions(&self, before: &[(&'static str, i64, bool)], snap: &Value) {
        use crate::stats::notify::{AlertEvent, deliver};

        let hostname = snap
            .get("system")
            .and_then(|s| s.get("hostname"))
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string();

        for alert in &self.log {
            let key = (alert.metric, alert.started_epoch_ms);
            let previous = before
                .iter()
                .find(|(m, started, _)| *m == key.0 && *started == key.1);
            let (event, duration_s) = match (previous, alert.ended) {
                // Not in the log before this update: a new episode.
                (None, None) => ("opened", None),
                // Opened and closed within a single update — report the close,
                // which carries strictly more information.
                (None, Some(end)) => ("closed", Some(end.duration_since(alert.started).as_secs())),
                // Was open, now ended.
                (Some((_, _, was_ended)), Some(end)) if !was_ended => {
                    ("closed", Some(end.duration_since(alert.started).as_secs()))
                }
                // Unchanged, or already reported.
                _ => continue,
            };
            deliver(AlertEvent {
                event,
                metric: alert.metric.to_string(),
                level: alert.level,
                peak: alert.peak,
                unit: alert.unit.to_string(),
                culprit: alert.culprit.clone(),
                started_iso: alert.started_iso.clone(),
                duration_s,
                hostname: hostname.clone(),
            });
        }
    }

    /// Fold one snapshot into the alert log and return the log as JSON.
    ///
    /// Episodes open when a metric crosses its threshold and close when it
    /// comes back, so a metric that flaps produces one entry per episode
    /// rather than one per tick.
    pub fn update(&mut self, snap: &Value) -> Value {
        // Episode transitions are detected by diffing the log around the
        // update rather than by instrumenting each place an episode can open.
        // There are several of those — metric ladders, container memory,
        // OOM kills — and one that forgot to notify would be a silent gap.
        let before: Vec<(&'static str, i64, bool)> = if crate::stats::notify::enabled() {
            self.log
                .iter()
                .map(|a| (a.metric, a.started_epoch_ms, a.ended.is_some()))
                .collect()
        } else {
            Vec::new()
        };

        for (metric, value, level, unit) in watched_metrics(snap) {
            let open = self
                .log
                .iter_mut()
                .rev()
                .find(|a| a.metric == metric && a.ended.is_none());
            if level >= 2 {
                match open {
                    Some(a) => {
                        a.level = a.level.max(level);
                        if value > a.peak {
                            a.peak = value;
                            // The moment of the new peak is the best evidence
                            // of who is responsible — re-attribute.
                            if let Some(c) = find_culprit(snap, metric) {
                                a.culprit = Some(c);
                            }
                        }
                    }
                    None => {
                        let now = chrono::Local::now();
                        self.log.push(Alert {
                            metric,
                            level,
                            peak: value,
                            unit,
                            started_wall: now.format("%H:%M:%S").to_string(),
                            started_iso: now.to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
                            started_epoch_ms: now.timestamp_millis(),
                            started: Instant::now(),
                            ended: None,
                            culprit: find_culprit(snap, metric),
                        });
                    }
                }
            } else if let Some(a) = open {
                a.ended = Some(Instant::now());
            }
        }

        // Containers near their cgroup memory limit: the predictive
        // counterpart of the OOM-kill forensics below — a container at 95%
        // of a REAL limit is about to be killed, say so first. One episode
        // tracks the worst container; the culprit names it.
        let worst_ctr = snap
            .get("containers")
            .and_then(|c| c.get("containers"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter(|c| c.get("memory_limited").and_then(Value::as_bool) == Some(true))
                    .filter_map(|c| {
                        Some((
                            c.get("name")?.as_str()?.to_string(),
                            c.get("memory_percent")?.as_f64()?,
                        ))
                    })
                    .max_by(|a, b| a.1.total_cmp(&b.1))
            })
            .unwrap_or(None);
        if let Some((name, pct)) = worst_ctr {
            let level: u8 = match pct {
                p if p >= 95.0 => 3,
                p if p >= 85.0 => 2,
                _ => 0,
            };
            let open = self
                .log
                .iter_mut()
                .rev()
                .find(|a| a.metric == "ctr mem" && a.ended.is_none());
            if level >= 2 {
                let culprit = Some(format!("{name} at {pct:.0}% of its memory limit"));
                match open {
                    Some(a) => {
                        a.level = a.level.max(level);
                        if pct > a.peak {
                            a.peak = pct;
                            a.culprit = culprit;
                        }
                    }
                    None => {
                        let now = chrono::Local::now();
                        self.log.push(Alert {
                            metric: "ctr mem",
                            level,
                            peak: pct,
                            unit: "%",
                            started_wall: now.format("%H:%M:%S").to_string(),
                            started_iso: now.to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
                            started_epoch_ms: now.timestamp_millis(),
                            started: Instant::now(),
                            ended: None,
                            culprit,
                        });
                    }
                }
            } else if let Some(a) = open {
                a.ended = Some(Instant::now());
            }
        }

        // OOM kills from the kernel log: each unseen kill becomes one
        // CLOSED critical entry (a kill is an instant event, not an episode)
        // with the victim as culprit — "chrome vanished" answered directly.
        if let Some(kills) = snap
            .get("oom")
            .and_then(|o| o.get("oomkills"))
            .and_then(|v| v.as_array())
        {
            for k in kills {
                let (Some(epoch), Some(pid)) = (
                    k.get("epoch").and_then(Value::as_i64),
                    k.get("pid").and_then(Value::as_u64),
                ) else {
                    continue;
                };
                if !self.seen_oom.insert((epoch, pid as u32)) {
                    continue;
                }
                let name = k.get("name").and_then(Value::as_str).unwrap_or("?");
                let rss_mb = k.get("anon_rss_kb").and_then(Value::as_f64).unwrap_or(0.0) / 1024.0;
                let when = chrono::Local
                    .timestamp_opt(epoch, 0)
                    .single()
                    .unwrap_or_else(chrono::Local::now);
                let now = Instant::now();
                self.log.push(Alert {
                    metric: "oom kill",
                    level: 3,
                    peak: rss_mb,
                    unit: "M",
                    started_wall: when.format("%H:%M:%S").to_string(),
                    started_iso: when.to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
                    started_epoch_ms: epoch * 1000,
                    started: now,
                    ended: Some(now),
                    culprit: Some(format!("killed {name} (pid {pid}, {rss_mb:.0}M rss)")),
                });
            }
            // The seen-set only needs the journal's lookback window.
            if self.seen_oom.len() > 4096 {
                self.seen_oom.clear();
            }
        }

        // Age out the oldest RESOLVED entries beyond the cap.
        while self.log.len() > ALERT_LOG_CAP {
            match self.log.iter().position(|a| a.ended.is_some()) {
                Some(i) => {
                    self.log.remove(i);
                }
                None => break,
            }
        }

        // Anything that opened or closed during this update gets delivered.
        if crate::stats::notify::enabled() {
            self.notify_transitions(&before, snap);
        }

        self.to_json()
    }

    /// The current log as the snapshot's `alerts` JSON block.
    ///
    /// Besides the `log` array (display consumers), the block carries an
    /// `ongoing` object mapping each currently-firing metric to its peak —
    /// stable dotted paths (`alerts.ongoing.cpu`) that time-series exporters
    /// (StatsD/InfluxDB) can chart, unlike the array-indexed log entries.
    pub fn to_json(&self) -> Value {
        let active = self.log.iter().filter(|a| a.ended.is_none()).count();
        let mut ongoing = serde_json::Map::new();
        for a in self.log.iter().filter(|a| a.ended.is_none()) {
            ongoing.insert(a.metric.to_string(), json!((a.peak * 10.0).round() / 10.0));
        }
        let entries: Vec<Value> = self
            .log
            .iter()
            .map(|a| {
                let duration = a
                    .ended
                    .map(|e| e.duration_since(a.started))
                    .unwrap_or_else(|| a.started.elapsed());
                json!({
                    "metric": a.metric,
                    "level": if a.level >= 3 { "critical" } else { "warning" },
                    "peak": (a.peak * 10.0).round() / 10.0,
                    "unit": a.unit,
                    "started_wall": a.started_wall,
                    "started_iso": a.started_iso,
                    "started_epoch_ms": a.started_epoch_ms,
                    "duration_s": duration.as_secs(),
                    "ongoing": a.ended.is_none(),
                    "culprit": a.culprit,
                })
            })
            .collect();
        json!({ "active": active, "ongoing": ongoing, "log": entries })
    }
}

/// Name the likely offender for `metric` from the snapshot's process/sensor
/// data: `"chrome (pid 1234) 38%"`. The attribution axis follows the metric —
/// CPU-shaped alerts blame the top CPU process, memory-shaped ones the top
/// memory process, IO-shaped ones the busiest IO process, temperature the
/// hottest sensor. `None` when the snapshot has no matching source (e.g. a
/// trimmed or remote snapshot without a process list).
fn find_culprit(snap: &Value, metric: &str) -> Option<String> {
    let pc = snap.get("processcount");
    let fmt_proc = |p: &Value, detail: String| -> Option<String> {
        let name = p
            .get("cmd_basename")
            .or_else(|| p.get("name"))?
            .as_str()?
            .to_string();
        let pid = p.get("pid")?.as_str().unwrap_or("?").to_string();
        Some(format!("{name} (pid {pid}) {detail}"))
    };
    match metric {
        "cpu" | "load" => {
            let p = pc?.get("top_cpu")?.get(0)?;
            let v = p.get("cpu_percent")?.as_f64()?;
            fmt_proc(p, format!("{v:.0}%"))
        }
        "mem" | "swap" | "mem stall" => {
            let p = pc?.get("top_mem")?.get(0)?;
            let v = p.get("memory_percent")?.as_f64()?;
            fmt_proc(p, format!("{v:.0}%"))
        }
        "iowait" | "io stall" => {
            let procs = pc?.get("processes")?.as_array()?;
            let p = procs.iter().max_by(|a, b| {
                let rate = |x: &&Value| {
                    x.get("io_read_per_sec")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0)
                        + x.get("io_write_per_sec")
                            .and_then(Value::as_f64)
                            .unwrap_or(0.0)
                };
                rate(a).total_cmp(&rate(b))
            })?;
            let rate = p
                .get("io_read_per_sec")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                + p.get("io_write_per_sec")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
            if rate <= 0.0 {
                return None; // nobody visibly doing IO — don't blame at random
            }
            fmt_proc(p, format!("{:.0}MB/s io", rate / 1e6))
        }
        "temp" => {
            let sensors = snap.get("sensors")?.get("sensors")?.as_array()?;
            let hottest = sensors.iter().max_by(|a, b| {
                let v = |x: &&Value| x.get("value").and_then(Value::as_f64).unwrap_or(f64::MIN);
                v(a).total_cmp(&v(b))
            })?;
            let label = hottest.get("label")?.as_str()?;
            let v = hottest.get("value")?.as_f64()?;
            Some(format!("{label} {v:.0}°C"))
        }
        _ => None,
    }
}

/// Severity rank of a percentage on the generic glances ladder.
fn pct_rank(p: f64) -> u8 {
    match p {
        v if v >= 90.0 => 3,
        v if v >= 70.0 => 2,
        v if v >= 50.0 => 1,
        _ => 0,
    }
}

/// Severity rank for iowait — its own, much stricter ladder (15% of CPU time
/// stalled on disk is an emergency, not "green").
fn iowait_rank(p: f64) -> u8 {
    match p {
        v if v >= 25.0 => 3,
        v if v >= 10.0 => 2,
        v if v >= 5.0 => 1,
        _ => 0,
    }
}

/// Severity rank for a PSI stall percentage (`some avg10`).
fn stall_rank(p: f64) -> u8 {
    match p {
        v if v >= 40.0 => 3,
        v if v >= 20.0 => 2,
        v if v >= 5.0 => 1,
        _ => 0,
    }
}

/// Extract `(metric, value, rank, unit)` for every watched signal present in
/// the snapshot. Same ladders as the TUI header verdict.
fn watched_metrics(snap: &Value) -> Vec<(&'static str, f64, u8, &'static str)> {
    let at = |plugin: &str, field: &str| -> Option<f64> { snap.get(plugin)?.get(field)?.as_f64() };
    let mut checks: Vec<(&'static str, f64, u8, &'static str)> = Vec::new();
    if let Some(v) = at("cpu", "total") {
        checks.push(("cpu", v, pct_rank(v), "%"));
    }
    if let Some(v) = at("mem", "percent") {
        checks.push(("mem", v, pct_rank(v), "%"));
    }
    if let Some(v) = at("memswap", "percent") {
        checks.push(("swap", v, pct_rank(v), "%"));
    }
    if let Some(v) = at("cpu", "iowait") {
        checks.push(("iowait", v, iowait_rank(v), "%"));
    }
    if let Some(v) = at("psi", "io_some_avg10") {
        checks.push(("io stall", v, stall_rank(v), "%"));
    }
    if let Some(v) = at("psi", "memory_some_avg10") {
        checks.push(("mem stall", v, stall_rank(v), "%"));
    }
    if let (Some(min1), Some(cores)) = (
        at("load", "min1"),
        snap.get("load")
            .and_then(|l| l.get("cpucore"))
            .and_then(|v| v.as_u64()),
    ) && cores > 0
    {
        let pct = min1 / cores as f64 * 100.0;
        checks.push(("load", pct, pct_rank(pct), "%"));
    }
    if let Some(sensors) = snap
        .get("sensors")
        .and_then(|x| x.get("sensors"))
        .and_then(|x| x.as_array())
    {
        let max_temp = sensors
            .iter()
            .filter_map(|se| se.get("value").and_then(|v| v.as_f64()))
            .fold(0.0_f64, f64::max);
        // Lax thermal ladder: modern dies boost into the high 80s by design.
        let rank = match max_temp {
            v if v >= 95.0 => 3,
            v if v >= 85.0 => 2,
            _ => 0,
        };
        checks.push(("temp", max_temp, rank, "°C"));
    }
    checks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap_with_cpu(cpu: f64) -> Value {
        json!({ "cpu": { "total": cpu, "iowait": 0.0 } })
    }

    #[test]
    fn crossing_warning_opens_an_episode_and_recovery_closes_it() {
        let mut tr = AlertTracker::new();
        let out = tr.update(&snap_with_cpu(75.0));
        assert_eq!(out["active"], 1);
        assert_eq!(out["ongoing"]["cpu"], 75.0, "stable exporter gauge");
        assert_eq!(out["log"][0]["metric"], "cpu");
        assert_eq!(out["log"][0]["level"], "warning");
        assert_eq!(out["log"][0]["ongoing"], true);

        // Escalation updates level and peak on the SAME episode.
        let out = tr.update(&snap_with_cpu(96.0));
        assert_eq!(out["log"].as_array().unwrap().len(), 1);
        assert_eq!(out["log"][0]["level"], "critical");
        assert_eq!(out["log"][0]["peak"], 96.0);

        // Recovery closes it; the entry remains as history.
        let out = tr.update(&snap_with_cpu(10.0));
        assert_eq!(out["active"], 0);
        assert_eq!(out["log"][0]["ongoing"], false);

        // A new crossing opens a SECOND episode.
        let out = tr.update(&snap_with_cpu(80.0));
        assert_eq!(out["log"].as_array().unwrap().len(), 2);
        assert_eq!(out["active"], 1);
    }

    #[test]
    fn alerts_name_the_culprit_process() {
        let mut tr = AlertTracker::new();
        let snap = json!({
            "cpu": { "total": 95.0, "iowait": 0.0 },
            "processcount": {
                "top_cpu": [ { "cmd_basename": "llama-server", "pid": "4242",
                               "cpu_percent": 780.0, "memory_percent": 12.0 } ],
                "top_mem": [], "processes": []
            }
        });
        let out = tr.update(&snap);
        assert_eq!(out["log"][0]["culprit"], "llama-server (pid 4242) 780%");

        // A higher peak re-attributes to whoever tops the list THEN.
        let snap2 = json!({
            "cpu": { "total": 99.0, "iowait": 0.0 },
            "processcount": {
                "top_cpu": [ { "cmd_basename": "ffmpeg", "pid": "5001",
                               "cpu_percent": 1500.0, "memory_percent": 2.0 } ],
                "top_mem": [], "processes": []
            }
        });
        let out = tr.update(&snap2);
        assert_eq!(out["log"][0]["culprit"], "ffmpeg (pid 5001) 1500%");
    }

    #[test]
    fn io_culprit_needs_visible_io_and_temp_blames_hottest_sensor() {
        let mut tr = AlertTracker::new();
        // iowait fires but no process shows IO — no random blame.
        let snap = json!({
            "cpu": { "total": 5.0, "iowait": 30.0 },
            "processcount": { "top_cpu": [], "top_mem": [], "processes": [
                { "cmd_basename": "idle", "pid": "1", "io_read_per_sec": 0.0,
                  "io_write_per_sec": 0.0 }
            ]}
        });
        let out = tr.update(&snap);
        assert_eq!(out["log"][0]["culprit"], Value::Null);

        // Temperature blames the hottest sensor by label.
        let mut tr = AlertTracker::new();
        let snap = json!({
            "cpu": { "total": 1.0, "iowait": 0.0 },
            "sensors": { "sensors": [
                { "label": "Tctl", "value": 97.0 },
                { "label": "nvme", "value": 45.0 }
            ]}
        });
        let out = tr.update(&snap);
        let log = out["log"].as_array().unwrap();
        let temp = log.iter().find(|e| e["metric"] == "temp").unwrap();
        assert_eq!(temp["culprit"], "Tctl 97°C");
    }

    #[test]
    fn iowait_uses_its_strict_ladder() {
        let mut tr = AlertTracker::new();
        let snap = json!({ "cpu": { "total": 5.0, "iowait": 12.0 } });
        let out = tr.update(&snap);
        let log = out["log"].as_array().unwrap();
        assert_eq!(log.len(), 1, "12% iowait must open a warning");
        assert_eq!(log[0]["metric"], "iowait");
        assert_eq!(log[0]["level"], "warning");
    }

    #[test]
    fn container_near_limit_alerts_before_the_oom_kill() {
        let mut tr = AlertTracker::new();
        let snap = json!({
            "cpu": { "total": 1.0, "iowait": 0.0 },
            "containers": { "containers": [
                { "name": "redis", "memory_limited": true, "memory_percent": 96.0 },
                { "name": "web", "memory_limited": true, "memory_percent": 40.0 },
                // Unlimited container at high % of host RAM: not OOM risk.
                { "name": "hog", "memory_limited": false, "memory_percent": 99.0 }
            ]}
        });
        let out = tr.update(&snap);
        let log = out["log"].as_array().unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0]["metric"], "ctr mem");
        assert_eq!(log[0]["level"], "critical");
        assert_eq!(log[0]["culprit"], "redis at 96% of its memory limit");

        // Dropping below the warning line closes the episode.
        let calm = json!({
            "cpu": { "total": 1.0, "iowait": 0.0 },
            "containers": { "containers": [
                { "name": "redis", "memory_limited": true, "memory_percent": 30.0 }
            ]}
        });
        let out = tr.update(&calm);
        assert_eq!(out["log"][0]["ongoing"], false);
    }

    #[test]
    fn oom_kills_become_single_closed_critical_entries() {
        let mut tr = AlertTracker::new();
        let snap = json!({
            "cpu": { "total": 1.0, "iowait": 0.0 },
            "oom": { "oomkills": [
                { "epoch": 1785540000_i64, "pid": 302598, "name": "chrome",
                  "ago_s": 60, "anon_rss_kb": 4194304 }
            ]}
        });
        let out = tr.update(&snap);
        let log = out["log"].as_array().unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0]["metric"], "oom kill");
        assert_eq!(log[0]["level"], "critical");
        assert_eq!(
            log[0]["ongoing"], false,
            "a kill is an event, not an episode"
        );
        assert_eq!(log[0]["culprit"], "killed chrome (pid 302598, 4096M rss)");
        // The same kill on the next scan must NOT duplicate.
        let out = tr.update(&snap);
        assert_eq!(out["log"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn careful_levels_do_not_alert() {
        let mut tr = AlertTracker::new();
        let out = tr.update(&snap_with_cpu(60.0)); // careful, not warning
        assert_eq!(out["log"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn resolved_entries_age_out_beyond_cap() {
        let mut tr = AlertTracker::new();
        for _ in 0..(ALERT_LOG_CAP + 5) {
            tr.update(&snap_with_cpu(95.0)); // open
            tr.update(&snap_with_cpu(5.0)); // close
        }
        assert!(tr.log.len() <= ALERT_LOG_CAP);
    }

    use serde_json::json;
}
