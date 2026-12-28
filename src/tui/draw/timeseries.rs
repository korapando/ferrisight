//! The graph view — stacked time series with shared axes.
//!
//! Named `timeseries` rather than `graph` because `tui::graph` already exists
//! and holds the braille rasteriser this file calls; two modules named `graph`
//! in scope resolve ambiguously.

use super::prelude::*;

/// The graph view's metric tabs: every metric visible, the active one lit,
/// the keyboard hint right-aligned when it fits.
///
/// Shared by all three renderers behind `B` — the line charts, the core
/// heatmap and the GPU page — because the tab bar is the only way to get from
/// one of them to another, and three copies of it are three chances for the
/// drawn tabs and the clickable zones to disagree. The heatmap's copy already
/// drew tabs without recording zones, and got away with it only because the
/// stale zones from the previous frame happened to line up.
///
/// The hint is dropped whole rather than clipped when the row is too narrow
/// for both: half a sentence trailing off the edge reads as breakage, and the
/// tabs are the part you cannot navigate without.
pub(crate) fn graph_tab_bar(frame: &mut Frame, area: Rect, state: &TuiState, hint: &str) {
    let mut tab_zones: Vec<(u16, u16, u16, usize)> = Vec::new();
    let mut tab_x = area.x + 1; // leading " " span
    let mut tabs: Vec<Span> = vec![Span::raw(" ")];
    for (i, m) in GRAPH_METRICS.iter().enumerate() {
        let w = m.chars().count() as u16 + 2; // " {m} "
        tab_zones.push((tab_x, tab_x + w, area.y, i));
        tab_x += w + 1; // trailing " " separator span
        if i == state.graph_metric {
            tabs.push(Span::styled(
                format!(" {m} "),
                Style::default()
                    .fg(t::current_theme().careful)
                    .add_modifier(Modifier::BOLD | Modifier::REVERSED),
            ));
        } else {
            tabs.push(Span::styled(format!(" {m} "), t::label_style()));
        }
        tabs.push(Span::raw(" "));
    }
    *state.graph_tab_zones.borrow_mut() = tab_zones;
    let used: usize = tabs.iter().map(|sp| sp.content.chars().count()).sum();
    if used + hint.chars().count() <= area.width as usize {
        let pad = (area.width as usize) - used - hint.chars().count();
        tabs.push(Span::raw(" ".repeat(pad)));
        tabs.push(Span::styled(hint.to_string(), t::label_style()));
    }
    frame.render_widget(
        Paragraph::new(Line::from(tabs)),
        Rect::new(area.x, area.y, area.width, 1),
    );
}

/// The `B` view's GPU page: one card's series stacked on a shared time axis.
///
/// This is the same data the `N` view charts side by side, turned ninety
/// degrees. The two views answer different questions and the shapes follow:
/// `N` puts every card on screen at once so you can see which one is busy,
/// and `B` gives one card the whole width so you can see *when* — which is
/// why the zoom keys work here and there is a labelled time axis at the foot.
///
/// Aligning the series vertically is the whole point. Utilisation, VRAM and
/// temperature share one x-axis to the column, so a temperature rise that
/// starts exactly where utilisation plateaus is visible as a fact about the
/// same instant rather than as two charts you have to correlate by eye.
fn gpu_graph_page(frame: &mut Frame, area: Rect, state: &TuiState, interval_secs: u64) {
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Graphs ")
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
    graph_tab_bar(frame, inner, state, "h/l metric · +/- zoom · Esc close ");

    let dim = t::label_style();
    let Some((id, series)) = state.gpu_histories.first() else {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "  no NVIDIA GPU detected — NVML unavailable, or no supported device here",
                dim,
            ))),
            Rect::new(inner.x, inner.y + 2, inner.width, 1),
        );
        return;
    };
    let traces = gpu_traces(series);
    if traces.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled("  collecting…", dim))),
            Rect::new(inner.x, inner.y + 2, inner.width, 1),
        );
        return;
    }

    // Which card this is. The page shows one, so on a multi-GPU box it has to
    // say which one and where the others are — silently charting device 0 as
    // though it were "the GPU" is how a rig with an idle card and a melting
    // one looks fine.
    let mut head = vec![
        Span::styled(format!("  GPU {id}  "), t::title_style()),
        Span::styled(series.name.clone(), t::default_style()),
    ];
    if state.gpu_histories.len() > 1 {
        head.push(Span::styled(
            format!("   1 of {} — N for every card", state.gpu_histories.len()),
            dim,
        ));
    }
    frame.render_widget(
        Paragraph::new(Line::from(head)),
        Rect::new(inner.x, inner.y + 2, inner.width, 1),
    );

    // Time zoom, applied identically to every series so the stack stays
    // aligned: keep the newest 1/2^zoom of the ring.
    let len = traces[0].data.len();
    let window = (len >> state.graph_zoom).max(8.min(len));
    let span_secs = window as u64 * interval_secs;

    // Geometry. Each series wants a label row and at least two chart rows;
    // series past what fits are dropped from the end (power first), rather
    // than every chart being squeezed into one unreadable row.
    const GUTTER: u16 = 6;
    const MIN_SERIES_H: u16 = 3;
    let top = inner.y + 4;
    let axis_h = 1;
    let avail = inner.bottom().saturating_sub(top + axis_h);
    let chart_w = inner.width.saturating_sub(GUTTER);
    if chart_w == 0 || avail < MIN_SERIES_H {
        return;
    }
    let shown = ((avail / MIN_SERIES_H) as usize).min(traces.len());
    let each = avail / shown as u16;
    // Spread the rows that do not divide evenly over the first few series
    // rather than leaving them blank above the border — this view exists to
    // spend vertical resolution on one card.
    let extra = avail % shown as u16;

    let mut y = top;
    for (i, trace) in traces.iter().take(shown).enumerate() {
        let data = &trace.data[trace.data.len().saturating_sub(window)..];
        let finite: Vec<f64> = data.iter().copied().filter(|v| v.is_finite()).collect();
        let cur = finite.last().copied().unwrap_or(0.0);
        let max = finite.iter().copied().fold(0.0f64, f64::max);
        let avg = if finite.is_empty() {
            0.0
        } else {
            finite.iter().sum::<f64>() / finite.len() as f64
        };
        let color_for = |v: f64| {
            if trace.hot {
                color_for_temperature(v)
            } else {
                color_for_gpu_activity(v)
            }
        };

        let each = each + u16::from((i as u16) < extra);
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(format!("  {:<6}", trace.label), t::title_style()),
                Span::styled("cur ", dim),
                Span::styled(
                    format!("{cur:.0}{}", trace.unit),
                    Style::default().fg(color_for(cur)),
                ),
                Span::styled(format!("   avg {avg:.0}{}", trace.unit), dim),
                Span::styled(format!("   max {max:.0}{}", trace.unit), dim),
            ])),
            Rect::new(inner.x, y, inner.width, 1),
        );

        let chart_h = each - 1;
        let chart_y = y + 1;
        // Y-axis: the ceiling and the floor. Every series here shares the
        // 0–100 domain, so this is orientation rather than a scale to read.
        for (v, row) in [(100.0, chart_y), (0.0, chart_y + chart_h - 1)] {
            frame.render_widget(
                Paragraph::new(Span::styled(format!("{v:>4.0} "), dim)),
                Rect::new(inner.x, row, GUTTER, 1),
            );
        }
        braille_chart(
            frame,
            Rect::new(inner.x + GUTTER, chart_y, chart_w, chart_h),
            data,
            0.0,
            100.0,
            color_for,
        );
        y += each;
    }

    // One time axis under the stack — shared, because the series are aligned
    // to the column and a per-chart axis would say the same thing four times.
    let axis_y = y;
    let left = format!("-{}", fmt::format_uptime(span_secs));
    let right = format!("now ({window} samples)");
    let mid = (chart_w as usize).saturating_sub(left.chars().count() + right.chars().count());
    frame.render_widget(
        Paragraph::new(Span::styled(
            format!("{left}{}{right}", " ".repeat(mid)),
            dim,
        )),
        Rect::new(inner.x + GUTTER, axis_y, chart_w, 1),
    );
}

pub(crate) fn graph_view(
    frame: &mut Frame,
    hist: &HistoryData,
    state: &TuiState,
    interval_secs: u64,
) {
    let area = frame.area();
    frame.render_widget(Clear, area);
    if area.width < 30 || area.height < 9 {
        return;
    }

    let metric = GRAPH_METRICS[state.graph_metric.min(GRAPH_METRICS.len() - 1)];
    // The cores view isn't a line chart — it's a time × core heat
    // matrix, and it owns the whole frame.
    if metric == "cores" {
        core_heatmap(frame, area, hist.cores, state, interval_secs);
        return;
    }
    // Neither is the GPU page. A card has several readings that only mean
    // something together — a busy card whose VRAM is flat is computing, one
    // whose VRAM is climbing is filling up, and one whose temperature is
    // climbing while utilisation falls is about to throttle — so it gets the
    // frame as a stack of series on a shared time axis rather than one line
    // that answers only the first of those questions.
    if metric == "gpu" {
        gpu_graph_page(frame, area, state, interval_secs);
        return;
    }
    // `gpu` and `cores` are handled above; every metric that reaches here is
    // a single line series.
    let (data, is_rate, cool): (&[f64], bool, bool) = match metric {
        "cpu" => (hist.cpu, false, false),
        "mem" => (hist.mem, false, false),
        "swap" => (hist.swap, false, false),
        "iowait" => (hist.iowait, false, false),
        "load" => (hist.load_pct, false, false),
        "net rx" => (hist.net_rx, true, true),
        _ => (hist.net_tx, true, true),
    };

    // Time zoom: keep only the newest 1/2^zoom of the ring (min 8
    // samples so extreme zoom still draws something).
    let window = (data.len() >> state.graph_zoom).max(8.min(data.len()));
    let data = &data[data.len() - window..];

    let cur = data.last().copied().unwrap_or(0.0);
    let max = data.iter().copied().fold(0.0f64, f64::max);
    let avg = if data.is_empty() {
        0.0
    } else {
        data.iter().sum::<f64>() / data.len() as f64
    };
    let (lo, hi) = if is_rate {
        (0.0, graph::nice_ceiling(max, 1024.0))
    } else {
        (0.0, 100.0)
    };
    let fmt_v = |v: f64| -> String {
        if is_rate {
            fmt::format_rate(v)
        } else {
            format!("{v:.0}%")
        }
    };

    // Bordered frame around the whole view.
    let span_secs = data.len() as u64 * interval_secs;
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Graphs ")
        .title_style(t::title_style())
        .border_style(t::border_style());
    let inner = block.inner(area);
    frame.render_widget(block, area);
    // 2-col side margins inside the border.
    let inner = Rect::new(
        inner.x + 2,
        inner.y,
        inner.width.saturating_sub(4),
        inner.height,
    );

    // Row 0: metric tab bar — every metric visible, the active one lit.
    graph_tab_bar(frame, inner, state, "h/l metric · +/- zoom · Esc close ");

    // Row 2: stats line (blank row above and below for breathing room).
    let stats = format!(
        "  cur {}   avg {}   max {}   ·   last {} ({} samples)",
        fmt_v(cur),
        fmt_v(avg),
        fmt_v(max),
        fmt::format_uptime(span_secs),
        data.len(),
    );
    frame.render_widget(
        Paragraph::new(Span::styled(stats, t::default_style())),
        Rect::new(inner.x, inner.y + 2, inner.width, 1),
    );

    // Chart geometry: y-axis gutter, chart, time axis at the bottom.
    let gutter: u16 = 8;
    let chart_x = inner.x + gutter;
    let chart_y = inner.y + 4;
    let chart_w = inner.width.saturating_sub(gutter) as usize;
    let chart_h = inner.bottom().saturating_sub(chart_y + 1) as usize;
    if chart_w == 0 || chart_h == 0 {
        return;
    }

    // Y-axis labels: top / middle / zero.
    let mut label_at = |v: f64, y: u16| {
        let text = format!("{:>7} ", fmt_v(v));
        frame.render_widget(
            Paragraph::new(Span::styled(text, t::label_style())),
            Rect::new(inner.x, y, gutter, 1),
        );
    };
    label_at(hi, chart_y);
    label_at((hi + lo) / 2.0, chart_y + (chart_h as u16) / 2);
    label_at(lo, chart_y + chart_h as u16 - 1);

    // The chart itself.
    let color_for = |v: f64| -> Color {
        if is_rate {
            color_for_rate(v)
        } else if cool {
            color_for_gpu_activity(v)
        } else if metric == "iowait" {
            color_for_iowait(v)
        } else {
            t::color_for_percent(v)
        }
    };
    braille_chart(
        frame,
        Rect::new(chart_x, chart_y, chart_w as u16, chart_h as u16),
        data,
        lo,
        hi,
        color_for,
    );

    // Time axis: oldest … now, under the chart.
    let axis_y = chart_y + chart_h as u16;
    let left_label = format!("-{}", fmt::format_uptime(span_secs));
    let right_label = "now";
    let mid = chart_w.saturating_sub(left_label.chars().count() + right_label.len());
    let axis = format!("{left_label}{}{right_label}", " ".repeat(mid));
    frame.render_widget(
        Paragraph::new(Span::styled(axis, t::label_style())),
        Rect::new(chart_x, axis_y, chart_w as u16, 1),
    );
}
