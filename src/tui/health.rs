//! One machine-readable verdict on the whole snapshot.
//!
//! Backs the `--check` exit code (0 healthy / 1 strained / 2 critical) and the
//! header's one-line summary. Both read the same thresholds, so a monitoring
//! script and the person watching the screen cannot disagree.

use ratatui::style::Color;
use serde_json::Value;

use super::format::{f64_at, u64_at};
use super::palette::{level_for_iowait, level_for_stall};
use super::theme as t;

/// One-glance system verdict for the header: the worst severity across CPU,
/// memory, swap, iowait, PSI stalls, load-per-core, and the hottest sensor —
/// rendered as a colored dot + word, **naming the culprit** when unhealthy
/// ("● strained · iowait"), so the header answers both "is this box okay?"
/// and "what should I look at first?".
/// Monitoring exit code for the snapshot's health: 0 = healthy/busy,
/// 1 = strained (warning), 2 = critical — the Nagios convention, driven by
/// the same ladders as [`health_verdict`].
pub fn health_exit_code(snapshot: &Value) -> i32 {
    let (verdict, _) = health_verdict(snapshot);
    if verdict.starts_with("● critical") {
        2
    } else if verdict.starts_with("● strained") {
        1
    } else {
        0
    }
}

/// A one-line verdict on the machine, and the colour to print it in.
///
/// Shares its thresholds with [`health_exit_code`], so the header and a
/// monitoring script cannot disagree about whether things are fine.
pub fn health_verdict(snapshot: &Value) -> (String, Color) {
    let mut worst = 0u8; // 0 ok, 1 careful, 2 warning, 3 critical
    let mut culprit = "";
    let bump = |name: &'static str, level: u8, worst: &mut u8, culprit: &mut &'static str| {
        if level > *worst {
            *worst = level;
            *culprit = name;
        }
    };
    let level_rank = |l: t::Level| -> u8 {
        match l {
            t::Level::Critical => 3,
            t::Level::Warning => 2,
            t::Level::Careful => 1,
            _ => 0,
        }
    };
    let pct_rank = |p: f64| level_rank(t::level_for_percent(p));

    if let Some(cpu) = f64_at(snapshot, "cpu", "total") {
        bump("cpu", pct_rank(cpu), &mut worst, &mut culprit);
    }
    if let Some(mem) = f64_at(snapshot, "mem", "percent") {
        bump("mem", pct_rank(mem), &mut worst, &mut culprit);
    }
    if let Some(swp) = f64_at(snapshot, "memswap", "percent") {
        bump("swap", pct_rank(swp), &mut worst, &mut culprit);
    }
    // iowait on its own (much stricter) ladder — 15% iowait IS the story.
    if let Some(iowait) = f64_at(snapshot, "cpu", "iowait") {
        bump(
            "iowait",
            level_rank(level_for_iowait(iowait)),
            &mut worst,
            &mut culprit,
        );
    }
    // Kernel pressure-stall signals: tasks actually blocked on a resource.
    if let Some(v) = f64_at(snapshot, "psi", "io_some_avg10") {
        bump(
            "io stall",
            level_rank(level_for_stall(v)),
            &mut worst,
            &mut culprit,
        );
    }
    if let Some(v) = f64_at(snapshot, "psi", "memory_some_avg10") {
        bump(
            "mem stall",
            level_rank(level_for_stall(v)),
            &mut worst,
            &mut culprit,
        );
    }
    if let (Some(min1), Some(cores)) = (
        f64_at(snapshot, "load", "min1"),
        u64_at(snapshot, "load", "cpucore"),
    ) && cores > 0
    {
        bump(
            "load",
            pct_rank(min1 / cores as f64 * 100.0),
            &mut worst,
            &mut culprit,
        );
    }
    // Hottest sensor. Deliberately more lenient than the display ladder:
    // modern CPU/GPU dies boost into the high 80s by design, so the verdict
    // only calls that "strained", reserving "critical" for ≥95° (throttle
    // territory).
    if let Some(sensors) = snapshot
        .get("sensors")
        .and_then(|x| x.get("sensors"))
        .and_then(|x| x.as_array())
    {
        let max_temp = sensors
            .iter()
            .filter_map(|se| se.get("value").and_then(|v| v.as_f64()))
            .fold(0.0_f64, f64::max);
        let level = match max_temp {
            v if v >= 95.0 => 3,
            v if v >= 85.0 => 2,
            v if v >= 75.0 => 1,
            _ => 0,
        };
        bump("temp", level, &mut worst, &mut culprit);
    }
    let theme = t::current_theme();
    // Learned-baseline anomalies: when the fixed ladders see nothing wrong
    // but a metric sits far outside THIS box's own history, say so — the
    // "healthy but unusual" verdict is what fixed thresholds can't give.
    let anomaly = snapshot
        .get("anomaly")
        .and_then(|a| a.as_object())
        .filter(|m| !m.is_empty())
        .map(|m| {
            let mut names: Vec<&str> = m.keys().map(String::as_str).collect();
            names.sort_unstable();
            names.join("+")
        });
    match worst {
        3 => (format!("● critical · {culprit}"), theme.critical),
        2 => (format!("● strained · {culprit}"), theme.warning),
        1 => (format!("● busy · {culprit}"), theme.careful),
        _ if anomaly.is_some() => (
            format!("● unusual · {}", anomaly.unwrap_or_default()),
            theme.careful,
        ),
        _ => ("● healthy".to_string(), theme.ok),
    }
}
