//! Deciding what colour a number is.
//!
//! Thresholds live here rather than at the call sites so that "what counts as
//! hot" is one decision per metric instead of one per view — and so that
//! changing it does not mean grepping for a `Color::Red`.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;

use super::bars as fmt;
use super::theme as t;

/// "Working hard is healthy" color ladder for GPU **activity** (utilization,
/// VRAM allocation, power draw): green when idle, the theme's cool CAREFUL
/// blue when loaded — never magenta/red. A GPU pinned at 100% with its VRAM
/// full is a GPU doing its job (serving an LLM, rendering, training); painting
/// that red would cry wolf. Actual distress on a GPU is *thermal* — the temp
/// and fan fields keep the hot ladder ([`color_for_temperature`]).
pub(crate) fn color_for_gpu_activity(pct: f64) -> Color {
    let theme = t::current_theme();
    if pct >= 50.0 { theme.careful } else { theme.ok }
}

/// State-aware style for the process-status column: `D` (uninterruptible
/// disk sleep — a process stuck in the kernel on I/O) renders critical+bold,
/// `Z` (zombie) warns, `R` (running) glows OK; everything else keeps the row
/// style. Selected rows keep the selection style so the cursor stays whole.
pub(crate) fn status_style(status: &str, row_style: Style) -> Style {
    if row_style.fg == Some(Color::Yellow) {
        return row_style; // selected row wins
    }
    let theme = t::current_theme();
    match status {
        "D" => Style::default()
            .fg(theme.critical)
            .add_modifier(Modifier::BOLD),
        "Z" => Style::default()
            .fg(theme.warning)
            .add_modifier(Modifier::BOLD),
        "R" => Style::default().fg(theme.ok),
        _ => row_style,
    }
}

/// Severity color for **iowait** — its own ladder, not the generic percent
/// scale. On the 50/70/90 ladder a 15% iowait renders green, but 15% of CPU
/// time stalled on disk is already an emergency: 5% careful, 10% warning,
/// 25% critical.
pub(crate) fn color_for_iowait(pct: f64) -> Color {
    t::color_for_level(level_for_iowait(pct))
}

/// Severity level for iowait (see [`color_for_iowait`]).
pub(crate) fn level_for_iowait(pct: f64) -> t::Level {
    match pct {
        p if p >= 25.0 => t::Level::Critical,
        p if p >= 10.0 => t::Level::Warning,
        p if p >= 5.0 => t::Level::Careful,
        _ => t::Level::Ok,
    }
}

/// Severity level for a PSI stall percentage (`some avg10` from
/// /proc/pressure): the share of the last 10s in which at least one task was
/// stalled on that resource. Even single-digit sustained stall is felt as
/// lag: 5% careful, 20% warning, 40% critical.
pub(crate) fn level_for_stall(pct: f64) -> t::Level {
    match pct {
        p if p >= 40.0 => t::Level::Critical,
        p if p >= 20.0 => t::Level::Warning,
        p if p >= 5.0 => t::Level::Careful,
        _ => t::Level::Ok,
    }
}

/// Render a quicklook bar with a **peak-hold marker** (VU-meter style): the
/// bar shows the current value; a bright tick lingers at the highest value
/// seen in the recent history window, so a spike that already passed is still
/// visible for a few refreshes. The marker fades naturally as the window
/// slides past the spike.
pub(crate) fn bar_with_peak_spans(
    pct: f64,
    hist: &[f64],
    width: usize,
    color: Color,
) -> Vec<Span<'static>> {
    const PEAK_WINDOW: usize = 20;
    let bar = fmt::bar(pct, width);
    let peak = hist
        .iter()
        .rev()
        .take(PEAK_WINDOW)
        .copied()
        .fold(0.0_f64, f64::max);
    // Only draw a marker when the peak sits meaningfully beyond the live
    // fill (at least one whole cell), so steady loads don't grow a tick.
    let fill_cells = (pct.clamp(0.0, 100.0) / 100.0 * width as f64).ceil() as usize;
    let peak_cell =
        ((peak.clamp(0.0, 100.0) / 100.0 * width as f64).ceil() as usize).clamp(1, width) - 1;
    if peak <= pct || peak_cell < fill_cells || peak < 1.0 {
        return vec![Span::styled(bar, Style::default().fg(color))];
    }
    let chars: Vec<char> = bar.chars().collect();
    let before: String = chars[..peak_cell].iter().collect();
    let after: String = chars[peak_cell + 1..].iter().collect();
    vec![
        Span::styled(before, Style::default().fg(color)),
        Span::styled(
            "▖".to_string(),
            Style::default()
                .fg(t::color_for_percent(peak))
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(after, Style::default().fg(color)),
    ]
}

/// Build a severity-gradient sparkline [`Line`]: each cell is colored by the
/// value it encodes (idle cells stay dim; activity glows green → blue →
/// magenta → red as it climbs). Adjacent same-color cells are merged into one
/// span so a 48-cell sparkline is a handful of spans, not 48.
pub(crate) fn gradient_sparkline_line(data: &[f64], width: usize) -> Line<'static> {
    gradient_sparkline_line_with(data, width, t::color_for_percent)
}

/// [`gradient_sparkline_line`] with the GPU's cool activity ladder — history
/// glows blue under load instead of red (see [`color_for_gpu_activity`]).
pub(crate) fn gradient_sparkline_line_cool(data: &[f64], width: usize) -> Line<'static> {
    gradient_sparkline_line_with(data, width, color_for_gpu_activity)
}

/// Shared gradient-sparkline builder over an arbitrary value→color ladder.
pub(crate) fn gradient_sparkline_line_with(
    data: &[f64],
    width: usize,
    color_for: fn(f64) -> Color,
) -> Line<'static> {
    let cells = fmt::sparkline_pct_cells(data, width);
    let mut spans: Vec<Span> = Vec::new();
    let mut run = String::new();
    let mut run_color: Option<Color> = None;
    for (ch, v) in cells {
        // Near-idle cells stay dim (the separator color) so the baseline
        // recedes and real activity pops.
        let color = if v < 2.0 {
            t::current_theme().separator
        } else {
            color_for(v)
        };
        if run_color != Some(color) && !run.is_empty() {
            spans.push(Span::styled(
                std::mem::take(&mut run),
                Style::default().fg(run_color.unwrap_or(Color::Reset)),
            ));
        }
        run_color = Some(color);
        run.push(ch);
    }
    if !run.is_empty() {
        spans.push(Span::styled(
            run,
            Style::default().fg(run_color.unwrap_or(Color::Reset)),
        ));
    }
    Line::from(spans)
}

/// A right-aligned rate cell: nonzero rates format normally and take their
/// severity color; an exact zero renders as a dim `·` so columns full of idle
/// processes stop shouting "0b" and the rows with real I/O stand out.
pub(crate) fn rate_cell(rate: f64, width: usize, color_override: Option<Color>) -> Span<'static> {
    if rate <= 0.0 {
        return Span::styled(format!("{:>width$}", "·"), t::label_style());
    }
    let color = color_override.unwrap_or_else(|| color_for_rate(rate));
    Span::styled(
        format!("{:>width$}", fmt::format_rate(rate)),
        Style::default().fg(color),
    )
}

/// Severity color for a byte rate (network Rx/Tx, disk read/write, per-process
/// I/O). The old scale treated 1 MB/s as 100%-critical — permanently red on
/// any modern NVMe drive or ≥1GbE link. This ladder spans the range that
/// actually separates idle from saturated on current hardware:
/// - < 1 MB/s   → OK
/// - < 50 MB/s  → CAREFUL
/// - < 200 MB/s → WARNING
/// - ≥ 200 MB/s → CRITICAL
pub(crate) fn color_for_rate(bytes_per_sec: f64) -> Color {
    let level = if bytes_per_sec >= 200_000_000.0 {
        t::Level::Critical
    } else if bytes_per_sec >= 50_000_000.0 {
        t::Level::Warning
    } else if bytes_per_sec >= 1_000_000.0 {
        t::Level::Careful
    } else {
        t::Level::Ok
    };
    t::color_for_level(level)
}

/// Temperature coloring — the ONE temperature severity ladder, used by the
/// GPU block, the SENSORS block, and SMART drive temps so the whole dashboard
/// speaks a single color language (and follows the active theme):
/// - < 50°C → OK
/// - 50–70°C → CAREFUL
/// - 70–85°C → WARNING
/// - ≥ 85°C → CRITICAL
pub(crate) fn color_for_temperature(temp: f64) -> Color {
    let level = if temp >= 85.0 {
        t::Level::Critical
    } else if temp >= 70.0 {
        t::Level::Warning
    } else if temp >= 50.0 {
        t::Level::Careful
    } else {
        t::Level::Ok
    };
    t::color_for_level(level)
}

/// The share (0–100) of the GPU's total memory that a single process's
/// `gpu_memory` (in bytes) represents. Previously used to color the per-process
/// memory readout in the GPU block; the process list is no longer rendered in
/// the top bar (kept in the JSON/API only), so this helper is currently unused
/// but retained for the API path / future per-process views.
#[allow(dead_code)]
pub(crate) fn gpu_process_mem_percent(proc_mem: u64, gpu: Option<&Value>) -> f64 {
    let total = gpu
        .and_then(|g| g.get("memory_total"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    if total == 0 {
        return 0.0;
    }
    (proc_mem as f64 / total as f64 * 100.0).min(100.0)
}

/// Heat color for a utilization percentage, gamma-corrected.
///
/// A linear ramp renders a mostly-idle box as a black rectangle; `sqrt`
/// lifts low utilization into view while keeping the top of the range
/// distinct. Deliberately independent of the theme: a heatmap needs a
/// continuous ramp, not four severity steps.
pub(crate) fn heat_color(pct: f64) -> Color {
    let t = (pct.clamp(0.0, 100.0) / 100.0).sqrt();
    if t < 0.55 {
        let u = t / 0.55;
        Color::Rgb(
            (18.0 + u * 100.0) as u8,
            (26.0 + u * 150.0) as u8,
            (32.0 + u * 90.0) as u8,
        )
    } else if t < 0.8 {
        let u = (t - 0.55) / 0.25;
        Color::Rgb(
            (118.0 + u * 100.0) as u8,
            (176.0 - u * 10.0) as u8,
            (122.0 - u * 60.0) as u8,
        )
    } else {
        let u = (t - 0.8) / 0.2;
        Color::Rgb(
            (218.0 + u * 10.0) as u8,
            (166.0 - u * 80.0) as u8,
            (62.0 - u * 5.0) as u8,
        )
    }
}
