//! The screen, and the frame around whatever is on it.
//!
//! Everything under `draw` takes the snapshot and the [`TuiState`] and returns
//! nothing but pixels — there is no `self` anywhere in this directory, and no
//! way to reach the app. That was already true when it lived in one impl block
//! six thousand lines long; splitting it by view is what makes it visible.
//!
//! Files are grouped by what is on screen rather than by kind, so the question
//! "why does the GPU panel look like that" has one file for an answer. The
//! submodules are re-exported flat: call sites say `draw::gpu_panel`, not
//! `draw::gpu::gpu_panel`.

mod blocks;
mod cpu;
mod gpu;
mod overlay;
mod process;
mod timeseries;

pub(crate) use blocks::*;
pub(crate) use cpu::*;
pub(crate) use gpu::*;
pub(crate) use overlay::*;
pub(crate) use process::*;
pub(crate) use timeseries::*;

use prelude::*;

/// Everything the drawing code needs, in one import.
///
/// Seven files that all do the same job — put ratatui primitives on a `Frame` —
/// would otherwise repeat the same `use` block seven times, and the repetition
/// would drift. A prelude is the honest way to say "this is the vocabulary of
/// drawing".
mod prelude {
    pub(crate) use ratatui::Frame;
    pub(crate) use ratatui::layout::Rect;
    pub(crate) use ratatui::style::{Color, Modifier, Style};
    pub(crate) use ratatui::text::{Line, Span};
    pub(crate) use ratatui::widgets::{Block, Borders, Clear, Paragraph};
    pub(crate) use serde_json::Value;

    pub(crate) use super::*;
    pub(crate) use crate::tui::bars as fmt;
    pub(crate) use crate::tui::theme as t;
    pub(crate) use crate::tui::*;
}

/// Draw the full glances layout: header, separator, top bar, gap,
/// separator, left sidebar, right sidebar.
pub(crate) fn all(frame: &mut Frame, snapshot: &Value, hist: &HistoryData, state: &TuiState) {
    let (cpu_hist, mem_hist, gpu_hist, swap_hist) = (hist.cpu, hist.mem, hist.gpu, hist.swap);
    let area = frame.area();

    // Tiny-terminal guard: below the size where even the header + top bar
    // + a couple of process rows fit, render an explicit notice instead of
    // an unreadable jumble of clipped fragments.
    if area.width < 40 || area.height < 8 {
        let msg = format!(
            "Terminal too small\nneed ≥ 40×8, have {}×{}",
            area.width, area.height
        );
        let para = Paragraph::new(msg)
            .alignment(ratatui::layout::Alignment::Center)
            .style(t::default_style());
        let y = area.height.saturating_sub(2) / 2;
        let strip = Rect::new(area.x, area.y + y, area.width, 2.min(area.height));
        frame.render_widget(para, strip);
        return;
    }

    // The top bar is always compact (driven by the tallest column + the
    // symmetric sparkline row). When per-CPU expansion is on (`1` key), a
    // separate full-width strip grows below the top bar's sparkline row to
    // show all cores in a horizontal grid (htop-style), capped at half the
    // terminal height.
    let top_bar_height = layout::TOP_BAR_COMPACT_HEIGHT;
    let percpu_height = compute_percpu_height(area.height, area.width, snapshot, state.show_percpu);
    // The GPU expansion strip stacks under the per-CPU strip; both share
    // the layout's single "strip" slot and are split apart below. When
    // either strip is visible, one blank spacer row separates them from
    // the top bar's sparkline row (breathing room).
    let gpuex_height = compute_gpuex_height(area.height, snapshot, state.show_gpu_expanded);
    // Spacers: one blank row above the strips (below the sparkline row),
    // and one BETWEEN the per-CPU and per-GPU strips when both are open.
    let top_spacer = u16::from(percpu_height + gpuex_height > 0);
    let mid_spacer = u16::from(percpu_height > 0 && gpuex_height > 0);
    let strips_h = percpu_height + gpuex_height + top_spacer + mid_spacer;
    let layout = layout::build_layout(area, top_bar_height, strips_h);
    let (percpu_area, gpuex_area) = {
        let strip = layout.percpu;
        let inner = Rect::new(
            strip.x,
            strip.y + top_spacer.min(strip.height),
            strip.width,
            strip.height.saturating_sub(top_spacer),
        );
        let percpu_used = percpu_height.min(inner.height);
        let gpu_y = inner.y + percpu_used + mid_spacer;
        (
            Rect::new(inner.x, inner.y, inner.width, percpu_used),
            Rect::new(
                inner.x,
                gpu_y.min(inner.bottom()),
                inner.width,
                inner.height.saturating_sub(percpu_used + mid_spacer),
            ),
        )
    };

    // Region 1: Header (1 line: system info — CPU brand moved to quicklook)
    header(frame, layout.header, snapshot, state);

    // Separator 1 (directly below the header — no blank gap)
    separator(frame, layout.sep1);

    // Region 2: Top bar (quicklook | cpu | gpu | mem | swp | load)
    // SWP moved out of the quicklook bars (now CPU/MEM/LOAD) into its own
    // top-bar block right after MEM. The GPU column only claims width when
    // there is a GPU to show (`g` toggle on AND at least one GPU present) —
    // otherwise its 44 columns go to the quicklook instead of blank space.
    let gpu_present = snapshot
        .get("gpu")
        .and_then(|g| g.get("gpus"))
        .and_then(|g| g.as_array())
        .is_some_and(|a| !a.is_empty());
    let tb = layout::split_top_bar(
        layout.top_bar,
        layout::TopBarPanels {
            quicklook: state.show_quicklook,
            gpu: state.show_gpu && gpu_present,
        },
    );
    if state.show_quicklook {
        quicklook(
            frame,
            tb.quicklook,
            snapshot,
            cpu_hist,
            mem_hist,
            state.show_sparklines,
        );
    }
    cpu_block(frame, tb.cpu, snapshot, cpu_hist, state.show_sparklines);
    if state.show_gpu && tb.gpu.width > 0 {
        gpu_block(frame, tb.gpu, snapshot, gpu_hist, state.show_sparklines);
    }
    mem_block(frame, tb.mem, snapshot, mem_hist, state.show_sparklines);
    swap_block(frame, tb.swp, snapshot, swap_hist, state.show_sparklines);
    load_block(frame, tb.load, snapshot);

    // Full-width per-CPU core grid (only rendered when the `1`-key
    // expansion is on — the strip has non-zero height then). Sits below the
    // top bar's sparkline row and above the separator, spanning the entire
    // terminal width (not just the CPU column).
    if state.show_percpu && percpu_area.height > 0 {
        let clamped = percpu_full_width(frame, percpu_area, snapshot, state.percpu_scroll);
        state.percpu_viewport.set(Some(clamped));
    }

    // Full-width per-GPU detail strip (`G` key): one row per GPU plus the
    // top GPU-memory processes.
    if state.show_gpu_expanded && gpuex_area.height > 0 {
        gpuex_strip(frame, gpuex_area, snapshot, state);
    }

    // Separator 2 (directly below the per-CPU strip / top bar — no blank gap)
    separator(frame, layout.sep2);

    // Region 3: Body (left sidebar | right sidebar). Below ~110 columns
    // the sidebar is auto-hidden: its blocks need ≥30 columns of content,
    // and squeezing them (plus the gap) would leave the process table too
    // narrow to show COMMAND at all.
    let sidebar_fits = area.width >= 110;
    let show_left = state.show_left_sidebar && sidebar_fits;
    let (left_area, right_area) = layout::split_body(layout.body, area.width, show_left);
    if show_left {
        left_sidebar(frame, left_area, snapshot, mem_hist, state);
    }
    right_sidebar(frame, right_area, snapshot, area.width, state);
}

// -----------------------------------------------------------------------
// Separator line
// -----------------------------------------------------------------------

/// Draw a horizontal separator line of `─` characters spanning the area.
pub(crate) fn separator(frame: &mut Frame, area: Rect) {
    let line: String = "─".repeat(area.width as usize);
    let para = Paragraph::new(line).style(t::separator_style());
    frame.render_widget(para, area);
}

// -----------------------------------------------------------------------
// Braille charts
// -----------------------------------------------------------------------

/// Rasterise `data` into `area` as a filled braille area chart on the `[lo,
/// hi]` domain, colouring each cell by the largest sample it covers.
///
/// The `B` view and the `N` view both draw the same picture, and drawing it
/// twice is how the two drift apart — the GPU panel's charts and the graph
/// view's charts must agree about what a spike looks like, or reading one
/// after the other means re-learning the shape. Cells with no data take the
/// separator colour so an empty chart reads as quiet rather than broken.
///
/// One `Paragraph` per row rather than one for the block: rows are rendered
/// into single-row rects so the caller can place the chart anywhere without
/// the paragraph's own wrapping deciding where lines break.
pub(crate) fn braille_chart(
    frame: &mut Frame,
    area: Rect,
    data: &[f64],
    lo: f64,
    hi: f64,
    color_for: impl Fn(f64) -> Color,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let rows = graph::braille_area_cells(data, area.width as usize, area.height as usize, lo, hi);
    for (row_idx, row) in rows.iter().enumerate() {
        // Coalesce equal-coloured neighbours into one span: a 200-column
        // chart is 200 spans otherwise, every frame.
        let mut spans: Vec<Span> = Vec::new();
        let mut run = String::new();
        let mut run_color: Option<Color> = None;
        for (glyph, value) in row {
            let color = if *value <= 0.0 {
                t::current_theme().separator
            } else {
                color_for(*value)
            };
            if run_color != Some(color) && !run.is_empty() {
                spans.push(Span::styled(
                    std::mem::take(&mut run),
                    Style::default().fg(run_color.unwrap_or(Color::Reset)),
                ));
            }
            run_color = Some(color);
            run.push(*glyph);
        }
        if !run.is_empty() {
            spans.push(Span::styled(
                run,
                Style::default().fg(run_color.unwrap_or(Color::Reset)),
            ));
        }
        frame.render_widget(
            Paragraph::new(Line::from(spans)),
            Rect {
                y: area.y + row_idx as u16,
                height: 1,
                ..area
            },
        );
    }
}

// -----------------------------------------------------------------------
// Region 1: Header
// -----------------------------------------------------------------------

/// Draw the single-line header.
///
/// Line 0 (glances-exact format, uptime right-aligned):
/// ```text
///  workstation  Ubuntu 26.04 64bit / Linux 7.0.0-28-generic  IP 100.64.0.1  GW: 5ms    Uptime: 1 day, 20:32:42
/// ```
/// - `{distro} {version} {bits}` — distro name + version from `/etc/os-release`
///   (e.g. "Ubuntu 26.04"), plus the architecture width ("64bit"/"32bit").
/// - `/ Linux {kernel}` — literal "/ Linux" + the kernel release.
/// - `IP {public_ip}` — the public IPv4 (from the `ip` plugin), no colon.
/// - `GW: {latency}ms` — internet latency to 1.1.1.1.
/// - `Uptime: {human}` — right-aligned, formatted as "N day(s), HH:MM:SS".
///
/// The CPU brand/frequency line that used to live on a second header line
/// moved to the quicklook block (above the CPU bar) — see
/// [`draw_quicklook`]/[`build_cpu_info_line`]. The header is now a single
/// line so the separator sits directly below it.
pub(crate) fn header(frame: &mut Frame, area: Rect, snapshot: &Value, state: &TuiState) {
    let paused = state.paused;
    let hostname = str_at(snapshot, "system", "hostname").unwrap_or("unknown");
    let kernel = str_at(snapshot, "system", "kernel_version").unwrap_or("");
    let uptime_secs = u64_at(snapshot, "uptime", "seconds").unwrap_or(0);
    let ip_addr = str_at(snapshot, "ip", "address").unwrap_or("");

    // Distro name (from /etc/os-release) + version + architecture bits.
    let distro = str_at(snapshot, "system", "os_distro")
        .or_else(|| str_at(snapshot, "system", "os_name"))
        .unwrap_or("");
    let os_version = str_at(snapshot, "system", "os_version").unwrap_or("");
    let arch = str_at(snapshot, "system", "arch").unwrap_or("");
    let bits = arch_bits_label(arch);

    // Build the OS segment: "Ubuntu 26.04 64bit / Linux 7.0.0-28-generic"
    // ("macOS … / Darwin …" on a Mac — the label rides in the snapshot so
    // a remote host of a different OS reads correctly).
    let kernel_name = str_at(snapshot, "system", "kernel_name").unwrap_or("Linux");
    let os_segment = build_os_segment(distro, os_version, &bits, kernel_name, kernel);

    // --- Left content: hostname, OS segment, IP, latency ---
    let mut left: Vec<Span> = vec![
        Span::styled(format!(" {hostname}  "), t::title_style()),
        Span::styled(os_segment, t::default_style()),
    ];
    // Public IP address right after the OS segment (glances `ip` plugin).
    // Label is "IP " (no colon) to match glances' header.
    if !ip_addr.is_empty() {
        left.push(Span::styled("  IP ", t::label_style()));
        left.push(Span::styled(ip_addr.to_string(), t::default_style()));
    }
    // Internet latency (1.1.1.1) next to the IP — only when measured.
    if let Some(latency) = f64_at(snapshot, "ip", "gateway_latency_ms") {
        let color = if latency < 100.0 {
            Color::Green
        } else if latency < 300.0 {
            Color::Yellow
        } else {
            Color::Red
        };
        left.push(Span::styled("  GW: ", t::label_style()));
        left.push(Span::styled(
            format!("{latency:.0}ms "),
            Style::default().fg(color),
        ));
    }

    // Battery indicator (glances `battery` plugin). Shown inline on the
    // header when a battery is present: "BAT 85% ⚡" (charging) or
    // "BAT 85%" otherwise. Power draw is appended when discharging.
    if let Some(bat) = snapshot.get("battery").and_then(|b| b.as_object()) {
        let percent = bat.get("percent").and_then(|v| v.as_u64());
        let status = bat.get("status").and_then(|v| v.as_str()).unwrap_or("");
        let power = bat.get("power_draw_w").and_then(|v| v.as_f64());
        if let Some(pct) = percent {
            let color = if pct <= 20 {
                Color::Red
            } else if pct <= 50 {
                Color::Yellow
            } else {
                Color::Green
            };
            let charging = status == "Charging" || status == "Full";
            // A plain-text marker rather than an emoji: `⚡` is
            // double-width in many terminals and shifted the
            // right-aligned uptime off by a column.
            let icon = if charging { "↑chg" } else { "" };
            left.push(Span::styled("  BAT ", t::label_style()));
            left.push(Span::styled(
                format!("{pct}%{icon}"),
                Style::default().fg(color),
            ));
            if let Some(w) = power
                && w > 0.0
            {
                left.push(Span::styled(format!(" {w:.1}W"), t::label_style()));
            }
        }
    }

    // Cloud instance indicator (glances `cloud` plugin). A small tag
    // showing the provider and instance type when running on a cloud
    // instance; omitted entirely when not on a cloud.
    if let Some(cloud) = snapshot.get("cloud").and_then(|c| c.as_object()) {
        let provider = cloud
            .get("provider")
            .and_then(|v| v.as_str())
            .unwrap_or("none");
        if provider != "none" {
            let inst = cloud
                .get("instance_type")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let tag = if inst.is_empty() {
                provider.to_uppercase()
            } else {
                format!("{} {}", provider.to_uppercase(), inst)
            };
            left.push(Span::styled("  ", t::label_style()));
            left.push(Span::styled(tag, Style::default().fg(Color::Cyan)));
        }
    }

    // Client-mode badge: which server this dashboard is showing, and
    // whether the last fetch succeeded.
    if let Some((target, ok)) = &state.remote_label {
        let theme = t::current_theme();
        if *ok {
            left.push(Span::styled(
                format!("  ⇄ {target}"),
                Style::default()
                    .fg(theme.careful)
                    .add_modifier(Modifier::BOLD),
            ));
        } else {
            left.push(Span::styled(
                format!("  ⇄ {target} (reconnecting…)"),
                Style::default()
                    .fg(theme.critical)
                    .add_modifier(Modifier::BOLD),
            ));
        }
    }

    // Time-travel / PAUSED badge: while the scrub is pinned, show WHEN
    // you're looking at (wall clock + how far back) — unmissable, so a
    // historical view is never mistaken for live data.
    if let Some(_seq) = state.pinned_seq {
        let snap_ms = snapshot
            .get("now")
            .and_then(|n| n.get("epoch_ms"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let wall = snapshot
            .get("now")
            .and_then(|n| n.get("iso"))
            .and_then(|v| v.as_str())
            .and_then(|iso| iso.get(11..19))
            .unwrap_or("?");
        let behind_s = ((chrono::Local::now().timestamp_millis() - snap_ms).max(0) / 1000) as u64;
        left.push(Span::styled(
            format!(
                "  ⏪ {} (−{})  ←/→ scrub · Space live",
                wall,
                fmt::format_uptime(behind_s)
            ),
            Style::default()
                .fg(t::current_theme().warning)
                .add_modifier(Modifier::BOLD),
        ));
    } else if paused {
        left.push(Span::styled(
            "  ▮▮ PAUSED",
            Style::default()
                .fg(t::current_theme().warning)
                .add_modifier(Modifier::BOLD),
        ));
    }

    // --- Right content: battery + health verdict + uptime ---
    // Battery gauge (laptops): "⚡87%" while charging, "▪87%" on battery,
    // colored by charge level. Hidden on hosts without one.
    if let Some(batt) = battery_header_span(snapshot) {
        left.push(batt);
    }
    let (verdict, verdict_color) = health_verdict(snapshot);
    let verdict_span = Span::styled(
        format!("{verdict}  "),
        Style::default()
            .fg(verdict_color)
            .add_modifier(Modifier::BOLD),
    );
    let uptime_str = format!("Uptime: {} ", fmt::format_uptime(uptime_secs));
    let right = Span::styled(uptime_str, t::default_style());

    // Build line 0: left spans + a flexible space + the uptime span. The
    // space span's width is the leftover columns so the uptime lands at the
    // right edge. ratatui's Line renders spans left-to-right, so a raw space
    // of the right width pushes `right` to the far right. When the left
    // segment alone overflows the width, the uptime is dropped rather than
    // rendering both truncated mid-token.
    let left_width: usize = left.iter().map(|s| s.content.chars().count()).sum();
    let verdict_width = verdict_span.content.chars().count();
    let right_width = right.content.chars().count();
    let mut line0_spans = left;
    if (left_width + verdict_width + right_width) < area.width as usize {
        let spacer_width = area.width as usize - left_width - verdict_width - right_width;
        line0_spans.push(Span::raw(" ".repeat(spacer_width)));
        line0_spans.push(verdict_span);
        line0_spans.push(right);
    } else if (left_width + right_width) < area.width as usize {
        // Narrow: drop the verdict before dropping the uptime.
        let spacer_width = area.width as usize - left_width - right_width;
        line0_spans.push(Span::raw(" ".repeat(spacer_width)));
        line0_spans.push(right);
    }

    // The header is a single line. The CPU brand/frequency line moved to
    // the quicklook block (above the CPU bar), so there is no second line.
    frame.render_widget(Paragraph::new(Line::from(line0_spans)), area);
}

// -----------------------------------------------------------------------
// Region 2: Top bar plugins
// -----------------------------------------------------------------------

/// Draw the quicklook block: CPU brand line + 3 labeled bars (CPU, MEM, LD).
///
/// Line 0 shows the CPU brand and dynamic current/max frequency (the line
/// that used to be the header's second row, e.g.
/// `AMD Ryzen 9 9950X3D 16-Core Processor 3.54/5.00GHz`), falling back to
/// the OS name + arch when the brand is unavailable. The header is now a
/// single line, so the quicklook owns the CPU brand/frequency display.
///
/// The three bars are CPU, MEM, and **LD** (1-minute load as a percentage)
/// — SWP moved to its own top-bar block right after MEM.
pub(crate) fn quicklook(
    frame: &mut Frame,
    area: Rect,
    snapshot: &Value,
    cpu_hist: &[f64],
    mem_hist: &[f64],
    show_sparklines: bool,
) {
    let cpu_pct = f64_at(snapshot, "quicklook", "cpu").unwrap_or(0.0);
    let mem_pct = f64_at(snapshot, "quicklook", "mem").unwrap_or(0.0);
    let cores = u64_at(snapshot, "cpu", "cpucore").unwrap_or(0);

    let os_name = str_at(snapshot, "system", "os_name").unwrap_or("");
    let arch = str_at(snapshot, "system", "arch").unwrap_or("");
    // Reserve room for the 4-char label ("CPU ") and the value suffix
    // (" 100.0%" = 7 chars) so the percentage never clips off the column.
    let bar_w = (area.width as usize).saturating_sub(11).clamp(3, 48);

    let mut lines: Vec<Line> = Vec::new();

    // Line 0: CPU brand + dynamic current/max frequency (moved here from
    // the header's second line). build_cpu_info_line produces
    // `{brand} {current}/{max}GHz`; fall back to OS name + arch when no
    // brand is available.
    let label = build_cpu_info_line(snapshot, area.width as usize).unwrap_or_else(|| {
        if !os_name.is_empty() {
            if !arch.is_empty() {
                format!("{os_name} ({arch})")
            } else {
                os_name.to_string()
            }
        } else {
            String::new()
        }
    });
    if !label.is_empty() {
        let name = truncate_str(&label, area.width as usize);
        lines.push(Line::from(Span::styled(name, t::default_style())));
    }

    // CPU bar, with a peak-hold marker showing the recent high-water mark.
    let cpu_color = t::color_for_percent(cpu_pct);
    let mut cpu_line = vec![Span::styled("CPU ", t::default_style())];
    cpu_line.extend(bar_with_peak_spans(cpu_pct, cpu_hist, bar_w, cpu_color));
    cpu_line.push(Span::styled(
        format!(" {cpu_pct:.1}%"),
        Style::default().fg(cpu_color),
    ));
    lines.push(Line::from(cpu_line));

    // MEM bar (same peak-hold treatment).
    let mem_color = t::color_for_percent(mem_pct);
    let mut mem_line = vec![Span::styled("MEM ", t::default_style())];
    mem_line.extend(bar_with_peak_spans(mem_pct, mem_hist, bar_w, mem_color));
    mem_line.push(Span::styled(
        format!(" {mem_pct:.1}%"),
        Style::default().fg(mem_color),
    ));
    lines.push(Line::from(mem_line));

    // LD bar: 1-minute load normalized by core count, matching the LOAD
    // block's percentage (load 8.0 on 32 cores = 25%). The label shows the
    // raw load average — the number people actually quote — while the bar
    // and its color reflect saturation of the whole machine.
    let load_min1 = f64_at(snapshot, "load", "min1").unwrap_or(0.0);
    let cores_f = u64_at(snapshot, "load", "cpucore")
        .or(u64_at(snapshot, "cpu", "cpucore"))
        .unwrap_or(1)
        .max(1) as f64;
    let ld_pct = (load_min1 / cores_f * 100.0).clamp(0.0, 100.0);
    let ld_color = t::color_for_percent(ld_pct);
    lines.push(Line::from(vec![
        Span::styled("LD  ", t::default_style()),
        Span::styled(fmt::bar(ld_pct, bar_w), Style::default().fg(ld_color)),
        Span::styled(format!(" {load_min1:.2}"), Style::default().fg(ld_color)),
    ]));

    // Sparkline of CPU history (if enabled and we have data). The CPU
    // sparkline also appears at the bottom of the CPU block (symmetric with
    // the GPU/MEM sparklines); the quicklook keeps its own for compactness.
    // Pad to SPARKLINE_ROW first so the quicklook sparkline lands on the
    // same screen line as the cpu/gpu/mem sparklines even when the brand
    // line above is present (4 content rows vs. their 3).
    if show_sparklines && !cpu_hist.is_empty() && area.width > 4 {
        pad_lines_to(&mut lines, SPARKLINE_ROW);
        lines.push(gradient_sparkline_line(cpu_hist, area.width as usize));
    }

    // Note: the "{cores} cores" status footer was removed (the core count
    // is no longer shown in the quicklook — it appears in the LOAD block).
    let _ = cores;

    frame.render_widget(Paragraph::new(lines), area);
}

/// Draw the left sidebar: network, diskio, fs, sensors, now.
/// Blocks are skipped when their toggle is off; the remaining blocks
/// expand to fill the freed space.
pub(crate) fn left_sidebar(
    frame: &mut Frame,
    area: Rect,
    snapshot: &Value,
    mem_hist: &[f64],
    state: &TuiState,
) {
    // ALERTS auto-appears while the log is non-empty (and `w` shows/hides).
    let alerts_rows = if state.show_alerts {
        snapshot
            .get("alerts")
            .and_then(|a| a.get("log"))
            .and_then(|l| l.as_array())
            .map(|l| alert_panel_rows(l))
            .unwrap_or(0)
    } else {
        0
    };
    let ports = snapshot
        .get("ports")
        .and_then(|p| p.get("ports"))
        .and_then(|p| p.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    // A clipped panel spends one row on `… +N more`, so compute the same
    // content height the block will draw rather than reserving the cap solely
    // for port rows. Hidden infrastructure still contributes to that footer.
    let ports_rows = ports_content_rows(ports, state.ports_max_rows, state.ports_hide_infra)
        .min((u16::MAX - 2) as usize) as u16;
    let flags = layout::LeftSidebarFlags {
        alerts_rows,
        ports_rows,
        show_network: state.show_network,
        show_ports: state.show_ports,
        show_connections: state.show_connections,
        show_diskio: state.show_diskio,
        show_fs: true, // fs has no toggle; always shown
        show_sensors: state.show_sensors,
        show_wifi: state.show_wifi,
        show_irq: state.show_irq,
        show_smart: state.show_smart,
        show_raid: state.show_raid,
        show_folders: state.show_folders,
        show_now: true, // now has no toggle; always shown
    };
    let left = layout::split_left_sidebar(area, flags);
    if state.show_network {
        network_block(frame, left.network, snapshot, state);
    }
    if state.show_ports {
        ports_block(
            frame,
            left.ports,
            snapshot,
            state.ports_show_system,
            state.ports_hide_infra,
        );
    }
    if state.show_connections {
        connections_block(frame, left.connections, snapshot);
    }
    if state.show_diskio {
        diskio_block(frame, left.diskio, snapshot);
    }
    fs_block(frame, left.fs, snapshot);
    if state.show_sensors {
        sensors_block(
            frame,
            left.sensors,
            snapshot,
            &state.temp_history,
            state.show_sparklines,
        );
    }
    if state.show_wifi {
        wifi_block(frame, left.wifi, snapshot);
    }
    if state.show_irq {
        irq_block(frame, left.irq, snapshot);
    }
    if state.show_smart {
        smart_block(frame, left.smart, snapshot);
    }
    if state.show_raid {
        raid_block(frame, left.raid, snapshot);
    }
    if state.show_folders {
        folders_block(frame, left.folders, snapshot);
    }
    if alerts_rows > 0 {
        alerts_block(frame, left.alerts, snapshot);
    }
    now_block(frame, left.now, snapshot);

    // Suppress unused warning when mem_hist isn't needed.
    let _ = mem_hist;
}

/// Draw the right sidebar: containers + processcount + amps + processlist.
pub(crate) fn right_sidebar(
    frame: &mut Frame,
    area: Rect,
    snapshot: &Value,
    term_width: u16,
    state: &TuiState,
) {
    // The DOCKER block auto-hides when no containers are running (all
    // exited, or the Docker daemon not responding / absent) — an empty
    // "DOCKER (no containers)" header is pure noise. The `D` toggle still
    // gates the block; a reappearing container restores it automatically.
    let container_rows = container_row_count(snapshot).min(u16::MAX as usize) as u16;
    let show_containers = state.show_containers && has_running_containers(snapshot);
    let right = layout::split_right_sidebar(
        area,
        layout::RightSidebarPanels {
            containers: show_containers,
            container_rows,
            amps: state.show_amps,
            processlist: state.show_processlist,
        },
    );
    if show_containers {
        containers_block(frame, right.containers, snapshot);
    }
    processcount(frame, right.processcount, snapshot, state);
    if state.show_amps {
        amps_block(frame, right.amps, snapshot);
    }
    if state.show_processlist {
        if state.tree_mode {
            process_tree(frame, right.processlist, snapshot, state);
        } else {
            processlist(frame, right.processlist, snapshot, term_width, state);
        }
    }
}

/// Draw a one-line status banner anchored to the bottom of the screen (like
/// glances' status line). Shown only when [`TuiState::status_message`] is
/// set and not yet expired. Renders above the bottom edge so it doesn't
/// collide with the filter popup.
pub(crate) fn status_banner(frame: &mut Frame, state: &TuiState) {
    let Some(msg) = &state.status_message else {
        return;
    };
    let area = frame.area();
    // Height 1, full width, sitting on the last line.
    let y = area.bottom().saturating_sub(1);
    let banner = Rect::new(area.x, y, area.width, 1);
    // Don't Clear the full width (that would erase process rows beneath);
    // the banner only renders over the bottom line, which is usually the
    // last process row — acceptable for a transient message.
    frame.render_widget(Clear, banner);
    let budget = (area.width as usize).saturating_sub(4);
    let line = Line::from(vec![
        Span::styled(" ! ", t::critical_style()),
        Span::styled(truncate_str(msg, budget), t::default_style()),
    ]);
    frame.render_widget(Paragraph::new(line), banner);
}

// -----------------------------------------------------------------------
// Help overlay
// -----------------------------------------------------------------------
