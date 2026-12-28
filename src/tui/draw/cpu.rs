//! CPU: the summary block, the full-width per-core strip, and the heatmap.

use super::prelude::*;

/// Draw the CPU block (3 aggregate lines, glances `cpu` plugin `msg_curse`).
///
/// The per-core grid no longer lives here — when the `1`-key expansion is
/// on, the cores render in a separate full-width strip below the top bar's
/// sparkline row (see [`draw_percpu_full_width`]). This block always shows
/// just the aggregate CPU/user/system/iowait lines plus the symmetric
/// CPU-history sparkline on [`SPARKLINE_ROW`].
///
/// ```text
/// CPU     12.3%  idle  87.7%
/// user     5.2%  system  4.0%
/// iowait   1.0%
/// ```
///
/// A CPU-history sparkline is appended on [`SPARKLINE_ROW`] so it lines up
/// with the GPU/MEM sparklines (symmetric, same screen line).
pub(crate) fn cpu_block(
    frame: &mut Frame,
    area: Rect,
    snapshot: &Value,
    cpu_hist: &[f64],
    show_sparklines: bool,
) {
    let total = f64_at(snapshot, "cpu", "total").unwrap_or(0.0);
    let idle = f64_at(snapshot, "cpu", "idle").unwrap_or(0.0);
    let user = f64_at(snapshot, "cpu", "user").unwrap_or(0.0);
    let system = f64_at(snapshot, "cpu", "system").unwrap_or(0.0);
    let iowait = f64_at(snapshot, "cpu", "iowait").unwrap_or(0.0);

    let total_color = t::color_for_percent(total);
    let user_color = t::color_for_percent(user);
    let sys_color = t::color_for_percent(system);
    // iowait gets its own ladder — 15% iowait is an emergency, not "green".
    let io_color = color_for_iowait(iowait);

    let mut lines: Vec<Line> = Vec::new();

    // Line 1: CPU title + total% + idle%
    lines.push(Line::from(vec![
        Span::styled(format!("{:8}", "CPU"), t::title_style()),
        Span::styled(format!("{total:5.1}%"), Style::default().fg(total_color)),
        Span::styled("  idle  ", t::label_style()),
        Span::styled(format!("{idle:5.1}%"), t::default_style()),
    ]));

    // Line 2: user% + irq% (we don't have irq; show system instead)
    lines.push(Line::from(vec![
        Span::styled(format!("{:8}", "user"), t::label_style()),
        Span::styled(format!("{user:5.1}%"), Style::default().fg(user_color)),
        Span::styled("  system ", t::label_style()),
        Span::styled(format!("{system:5.1}%"), Style::default().fg(sys_color)),
    ]));

    // Line 3: iowait + steal-adjacent kernel pressure (PSI io stall).
    let mut line3 = vec![
        Span::styled(format!("{:8}", "iowait"), t::label_style()),
        Span::styled(format!("{iowait:5.1}%"), Style::default().fg(io_color)),
    ];
    // PSI "some avg10" for io: % of the last 10s in which ≥1 task was
    // stalled waiting on disk — the kernel's own pressure signal, and a
    // far earlier warning than iowait alone. Only rendered when the
    // kernel exposes /proc/pressure.
    if let Some(io_stall) = f64_at(snapshot, "psi", "io_some_avg10") {
        line3.push(Span::styled("  stall ", t::label_style()));
        line3.push(Span::styled(
            format!("{io_stall:5.1}%"),
            Style::default().fg(t::color_for_level(level_for_stall(io_stall))),
        ));
    }
    lines.push(Line::from(line3));
    // Line 4: memory pressure stall, when meaningful (>0.05%), so
    // thrashing announces itself before swap fills.
    if let Some(mem_stall) = f64_at(snapshot, "psi", "memory_some_avg10")
        && mem_stall >= 0.05
    {
        lines.push(Line::from(vec![
            Span::styled(format!("{:8}", "memstall"), t::label_style()),
            Span::styled(
                format!("{mem_stall:5.1}%"),
                Style::default().fg(t::color_for_level(level_for_stall(mem_stall))),
            ),
        ]));
    }

    // Symmetric CPU-history sparkline: pad to SPARKLINE_ROW so it lands on
    // the same screen line as the GPU/MEM sparklines.
    if show_sparklines && !cpu_hist.is_empty() && area.width > 4 {
        pad_lines_to(&mut lines, SPARKLINE_ROW);
        lines.push(gradient_sparkline_line(cpu_hist, area.width as usize));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

/// Draw the full-width per-CPU core grid (htop-style), shown when the `1`
/// key expands the per-CPU view.
///
/// Cores are laid out horizontally in rows of as many as fit the strip's
/// (full terminal) width, e.g. 8+ per row on a wide terminal:
/// ```text
///  0: █░░  3%   1: █░░  2%   2: ░░░  0%   3: ░░░  0%   4: ░░░  0%   5: ░░░  0%   6: ░░░  0%   7: ░░░  0%
///  8: ░░░  0%   9: ░░░  0%  10: ░░░  0%  11: ░░░  0%  12: ░░░  0%  13: ░░░  0%  14: ░░░  0%
/// ```
/// If there are more rows than fit, only the window starting at
/// `percpu_scroll` is rendered (the user scrolls with `Ctrl-N` / `Ctrl-P`).
/// The scroll is clamped to the last page so no blank region is shown.
pub(crate) fn percpu_full_width(
    frame: &mut Frame,
    area: Rect,
    snapshot: &Value,
    percpu_scroll: usize,
) -> usize {
    let Some(cores) = snapshot.get("percpu").and_then(|c| c.as_array()) else {
        return 0;
    };
    if cores.is_empty() || area.height == 0 {
        return 0;
    }
    // Use the shared cols-per-row computation so the rendered row count
    // matches the height estimate from `compute_percpu_height` (no clipping
    // from a mismatched cell/gap accounting).
    // 2-col left margin so the grid doesn't sit flush against the edge.
    let cols_per_row = percpu_cols_per_row((area.width as usize).saturating_sub(2));
    const BAR_W: usize = 3;
    let total_rows = cores.len().div_ceil(cols_per_row);
    // Clamp the scroll (in rows) so we never start past the last page.
    let max_scroll = total_rows.saturating_sub(area.height as usize);
    let scroll = percpu_scroll.min(max_scroll);
    let start_row = scroll;
    let end_row = (scroll + area.height as usize).min(total_rows);

    let mut lines: Vec<Line> = Vec::new();
    for row_idx in start_row..end_row {
        let mut spans: Vec<Span> = vec![Span::raw("  ")];
        let col_start = row_idx * cols_per_row;
        let col_end = (col_start + cols_per_row).min(cores.len());
        for (cell, core) in (col_start..col_end).zip(cores.iter().skip(col_start)) {
            if cell > col_start {
                spans.push(Span::raw("   "));
            }
            let busy = core.get("total").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let color = t::color_for_percent(busy);
            let idx = core.get("cpu_number").and_then(|v| v.as_u64()).unwrap_or(0);
            spans.push(Span::styled(format!("{idx:>3}:"), t::label_style()));
            spans.push(Span::styled(
                format!(" {}", fmt::bar(busy, BAR_W)),
                Style::default().fg(color),
            ));
            spans.push(Span::styled(
                format!(" {busy:>3.0}%"),
                Style::default().fg(color),
            ));
        }
        lines.push(Line::from(spans));
    }
    frame.render_widget(Paragraph::new(lines), area);
    scroll
}

pub(crate) fn core_heatmap(
    frame: &mut Frame,
    area: Rect,
    cores: &[Vec<f64>],
    state: &TuiState,
    interval_secs: u64,
) {
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Core heatmap ")
        .title_style(t::title_style())
        .border_style(t::border_style());
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let inner = Rect::new(
        inner.x + 2,
        inner.y,
        inner.width.saturating_sub(4),
        inner.height,
    );
    if inner.width < 8 || inner.height < 4 || cores.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                " collecting per-core samples…",
                t::label_style(),
            ))),
            inner,
        );
        return;
    }

    // Tab bar (same affordance as the line-chart views). This drew its own
    // copy for a while and never recorded the click zones, which worked only
    // because the zones left over from the previous frame happened to line up.
    graph_tab_bar(frame, inner, state, "h/l metric · Esc close ");

    let ncores = cores.last().map(Vec::len).unwrap_or(0);
    if ncores == 0 {
        return;
    }
    // One row per core when the terminal is tall enough (full block,
    // easiest to read); otherwise pack two cores per row with a
    // half-block so a 64-core box still fits.
    let one_per_row = (ncores as u16).saturating_add(4) <= inner.height;
    let rows = if one_per_row {
        ncores
    } else {
        ncores.div_ceil(2)
    } as u16;
    let label_w = 5u16;
    let grid_h = rows.min(inner.height.saturating_sub(4));
    let grid_w = inner.width.saturating_sub(label_w);
    if grid_h == 0 || grid_w == 0 {
        return;
    }
    // Newest samples fill the width, oldest at the left; zoom narrows
    // the window exactly like the line charts.
    let cells = grid_w as usize;
    let want = cells << state.graph_zoom;
    let take = want.min(cores.len());
    let window = &cores[cores.len() - take..];

    // Samples are STRETCHED across the full width: with more samples
    // than columns each cell max-pools a bucket (a spike must not
    // average away); with fewer, samples repeat so the map fills the
    // panel instead of hugging the left edge.
    let bucket = |cell: usize| -> (usize, usize) {
        let start = cell * take / cells.max(1);
        let end = ((cell + 1) * take / cells.max(1)).max(start + 1).min(take);
        (start, end)
    };

    let mut lines: Vec<Line> = Vec::with_capacity(grid_h as usize);
    for row in 0..grid_h {
        let (top_core, bot_core) = if one_per_row {
            (row as usize, None)
        } else {
            (row as usize * 2, Some(row as usize * 2 + 1))
        };
        let mut spans: Vec<Span> = vec![Span::styled(format!("{top_core:>3} "), t::label_style())];
        for cell in 0..cells {
            let (start, end) = bucket(cell);
            // Guard: with fewer samples than columns the naive slice ran
            // past the window and panicked the whole TUI.
            if start >= take {
                spans.push(Span::raw(" "));
                continue;
            }
            let peak = |core: usize| -> f64 {
                window[start..end]
                    .iter()
                    .filter_map(|r| r.get(core).copied())
                    .fold(0.0f64, f64::max)
            };
            let top = peak(top_core);
            match bot_core {
                Some(bot) if bot < ncores => spans.push(Span::styled(
                    "▀",
                    Style::default()
                        .fg(heat_color(top))
                        .bg(heat_color(peak(bot))),
                )),
                _ => spans.push(Span::styled(
                    if one_per_row { "█" } else { "▀" },
                    Style::default().fg(heat_color(top)),
                )),
            }
        }
        lines.push(Line::from(spans));
    }

    let span_secs = take as u64 * interval_secs;
    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled(
            format!(
                "  {ncores} cores · {} span · {}",
                fmt::format_uptime(span_secs),
                if one_per_row {
                    "one row per core"
                } else {
                    "rows are core pairs"
                }
            ),
            t::label_style(),
        ),
        Span::raw("   "),
        Span::styled("idle ", t::label_style()),
        Span::styled(
            "▀▀",
            Style::default().fg(heat_color(5.0)).bg(heat_color(20.0)),
        ),
        Span::styled(
            "▀▀",
            Style::default().fg(heat_color(45.0)).bg(heat_color(65.0)),
        ),
        Span::styled(
            "▀▀",
            Style::default().fg(heat_color(85.0)).bg(heat_color(100.0)),
        ),
        Span::styled(" saturated", t::label_style()),
    ]));
    frame.render_widget(
        Paragraph::new(lines),
        Rect::new(
            inner.x,
            inner.y + 2,
            inner.width,
            inner.height.saturating_sub(2),
        ),
    );
}
