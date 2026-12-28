//! GPU: the dedicated view, the sidebar block, and the compact strip.

use super::prelude::*;

/// Draw the full-screen graph view (`B`): a braille area chart of the
/// selected history series with y-axis labels, a time axis, and
/// cur/avg/max in the title. Percent metrics render on a fixed 0–100
/// domain with severity coloring (GPU on the cool ladder); network rates
/// auto-scale to a nice ceiling.
/// Per-core utilization as a time × core heat matrix.
///
/// Each terminal cell packs **two** cores using a half-block glyph
/// (`▀`): the upper half takes the foreground color, the lower half the
/// background, doubling vertical resolution so a 32-core box fits in 16
/// rows. Columns are time, oldest at the left.
///
/// This is the view that makes an unbalanced workload obvious at a
/// glance — a single pinned core, a migrating hot thread, or one NUMA
/// node carrying everything all read instantly as bands.
/// Full-screen GPU view: one panel per device, in the shape nvtop made
/// familiar.
///
/// Each panel gets the device's identity and instantaneous numbers, a VRAM
/// bar, a band of braille history charts (the same engine the graph view
/// uses), and the processes holding memory. Everything comes from the gpu
/// plugin's existing snapshot plus the per-device history rings the TUI
/// already keeps — there is no new collection here, which is why it costs
/// nothing to open.
///
/// The band charts every series the card reports rather than utilisation
/// alone, because utilisation alone is ambiguous: a card at 100% with flat
/// VRAM is computing, one whose VRAM is climbing is filling up, and one
/// whose temperature is climbing while utilisation falls is throttling.
/// Those are three different situations and one line cannot tell them apart.
///
/// Colour follows the GPU rule used everywhere else in this tool:
/// utilisation and VRAM are *work*, so they never go red. Only temperature
/// has a danger ladder.
pub(crate) fn gpu_view(frame: &mut Frame, snapshot: &Value, state: &TuiState) {
    let area = frame.area();
    frame.render_widget(Clear, area);

    let gpus = snapshot
        .get("gpu")
        .and_then(|g| g.get("gpus"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    // How far back the charts reach: samples × the refresh interval. The
    // first question anyone asks of a time chart is what window it covers,
    // and every series in this view is the same length.
    let samples = state
        .gpu_histories
        .first()
        .map(|(_, s)| s.util.len())
        .unwrap_or(0);
    let span = if samples < 2 {
        "collecting".to_string()
    } else {
        format!(
            "last {}",
            fmt::format_uptime(samples as u64 * state.interval_secs)
        )
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .title(Span::styled(
            " GPUs ",
            Style::default()
                .fg(t::current_theme().careful)
                .add_modifier(Modifier::BOLD),
        ))
        // The charts' ceiling and how far back they reach belong here rather
        // than on every panel: every chart in the view shares one 0–100
        // domain and one window, so saying it once is saying it fully, and
        // saying it four times per device is just noise.
        .title(Span::styled(
            format!("  charts 0–100 · {span} · N/Esc close "),
            Style::default().fg(t::current_theme().separator),
        ));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if gpus.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "no NVIDIA GPU detected — NVML unavailable, or no supported device here",
                Style::default().fg(t::current_theme().separator),
            ))),
            inner,
        );
        return;
    }
    if inner.height < 4 {
        return;
    }

    // Split the frame evenly between devices, then give each panel its own
    // rows. One GPU gets the whole screen; four get a quarter each.
    let per = (inner.height / gpus.len() as u16).max(3);
    let procs = snapshot
        .get("gpu")
        .and_then(|g| g.get("gpu_processes"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    for (i, gpu) in gpus.iter().enumerate() {
        let top = inner.y + per * i as u16;
        if top >= inner.y + inner.height {
            break;
        }
        let height = per.min(inner.y + inner.height - top);
        let panel = Rect {
            x: inner.x,
            y: top,
            width: inner.width,
            height,
        };
        gpu_panel(frame, panel, gpu, &procs, state);
    }
}

/// One device: header line, VRAM bar, history charts, processes.
pub(crate) fn gpu_panel(
    frame: &mut Frame,
    area: Rect,
    gpu: &Value,
    procs: &[Value],
    state: &TuiState,
) {
    let num = |k: &str| gpu.get(k).and_then(Value::as_f64);
    let id = gpu.get("gpu_id").and_then(Value::as_u64).unwrap_or(0);
    let name = gpu.get("name").and_then(Value::as_str).unwrap_or("GPU");
    let util = num("gpu_percent").unwrap_or(0.0);
    let temp = num("temperature").unwrap_or(0.0);

    // ── header ─────────────────────────────────────────────────────
    //
    // The `--gpu` line's reading order and furniture rule, in ratatui spans:
    // temperature, fan, utilisation, power, then the clocks. Hue stays the
    // dashboard's severity ladder rather than `--gpu`'s per-metric identity —
    // these fields are labelled and hold fixed positions, so identity is
    // already free, and spending hue on it would cost the dashboard its "scan
    // for red" property.
    //
    // What does carry over is what recedes. The device name was `ok` + BOLD,
    // making the one thing on the line that never changes the loudest thing on
    // it; a limit and a total never change either, so they go dim and only the
    // live reading keeps a colour.
    let dim = Style::default().fg(t::current_theme().separator);
    // Built as groups rather than one flat span list so a narrow panel can
    // give up whole fields from the right — the rule `--gpu` already follows.
    // Clipping instead left `gfx 2520 mem 1750 M` hanging off the edge, which
    // reads as a rendering fault rather than as a narrow terminal.
    let mut groups: Vec<Vec<Span>> = Vec::new();
    if let Some(t) = num("temperature") {
        groups.push(vec![
            Span::raw("  "),
            Span::styled(
                format!("{t:.0}"),
                Style::default().fg(color_for_temperature(temp)),
            ),
            Span::styled("°C", dim),
        ]);
    }
    if let Some(f) = num("fan_speed") {
        groups.push(vec![
            Span::styled("  fan ", dim),
            Span::styled(
                format!("{f:.0}"),
                Style::default().fg(color_for_gpu_activity(f)),
            ),
            Span::styled("%", dim),
        ]);
    }
    groups.push(vec![
        Span::raw("  "),
        Span::styled(
            format!("{util:.0}"),
            Style::default().fg(color_for_gpu_activity(util)),
        ),
        Span::styled("%", dim),
    ]);
    if let (Some(w), Some(limit)) = (num("power_usage_mw"), num("power_limit_mw")) {
        let share = if limit > 0.0 { w / limit * 100.0 } else { 0.0 };
        groups.push(vec![
            Span::raw("  "),
            Span::styled(
                format!("{:.0}", w / 1000.0),
                Style::default().fg(color_for_gpu_activity(share)),
            ),
            Span::styled(format!("/{:.0}W", limit / 1000.0), dim),
        ]);
    }
    // Two independent readings, so they are named rather than joined by a `/`
    // — which everywhere else on this line means "out of", and left the memory
    // clock reading as a denominator that inexplicably moved.
    if let (Some(g), Some(m)) = (num("clock_graphics_mhz"), num("clock_memory_mhz")) {
        groups.push(vec![Span::styled(
            format!("  gfx {g:.0} mem {m:.0} MHz"),
            dim,
        )]);
    }
    frame.render_widget(
        Paragraph::new(fit_header(id, name, groups, area.width as usize)),
        Rect { height: 1, ..area },
    );
    if area.height < 3 {
        return;
    }

    // ── VRAM ───────────────────────────────────────────────────────
    let vram_pct = num("memory_percent").unwrap_or(0.0);
    let used = num("memory_used").unwrap_or(0.0);
    let total = num("memory_total").unwrap_or(0.0);
    let vram_row = Rect {
        y: area.y + 1,
        height: 1,
        ..area
    };
    // Used is the reading and keeps the metric's colour; the card's total is a
    // constant, so it recedes with the label rather than matching it in weight.
    let used_txt = bars::format_bytes(used as u64);
    let total_txt = format!(" / {}  ", bars::format_bytes(total as u64));
    let label_w = 5 + used_txt.len() + total_txt.len();
    let bar_width = area.width.saturating_sub(label_w as u16 + 2);
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("vram ", Style::default().fg(t::current_theme().separator)),
            Span::styled(
                used_txt,
                Style::default().fg(color_for_gpu_activity(vram_pct)),
            ),
            Span::styled(total_txt, Style::default().fg(t::current_theme().separator)),
            Span::styled(
                bars::bar(vram_pct, bar_width as usize),
                Style::default().fg(color_for_gpu_activity(vram_pct)),
            ),
        ])),
        vram_row,
    );
    if area.height < 5 {
        return;
    }

    // ── history + processes, side by side ───────────────────────────
    //
    // nvtop's panel charts more than one series per card, and that is the
    // point of it: utilisation alone cannot tell a model that is thinking
    // from one that is swapping, and neither can tell you the card is about
    // to clock itself down. So the band is small multiples — one chart per
    // series, side by side, sharing a time axis — rather than one chart with
    // several traces overlaid, which braille areas turn into mud.
    let body = Rect {
        y: area.y + 2,
        height: area.height - 2,
        ..area
    };
    let proc_width = if body.width > 70 { 42 } else { 0 };
    let chart_area = Rect {
        width: body.width.saturating_sub(proc_width),
        ..body
    };
    let series = state
        .gpu_histories
        .iter()
        .find(|(gid, _)| *gid == id)
        .map(|(_, s)| s.clone())
        .unwrap_or_default();
    gpu_trace_band(frame, chart_area, &gpu_traces(&series));
    if proc_width == 0 {
        return;
    }
    // Processes holding this device.
    let list = Rect {
        x: body.x + body.width - proc_width,
        width: proc_width,
        ..body
    };
    let mut lines = vec![Line::from(Span::styled(
        "  processes on this device",
        Style::default().fg(t::current_theme().separator),
    ))];
    let mine: Vec<&Value> = procs
        .iter()
        .filter(|p| match p.get("gpu_id").and_then(Value::as_u64) {
            Some(has) => has == id,
            None => true,
        })
        .collect();
    if mine.is_empty() {
        lines.push(Line::from(Span::styled(
            "  none",
            Style::default().fg(t::current_theme().separator),
        )));
    }
    for p in mine.iter().take(list.height.saturating_sub(1) as usize) {
        // The basename, not the path NVML reports. In 14 columns
        // `/usr/local/bi…` identifies nothing, while `python3` or `ollama`
        // identifies the process — the directory is the part you can spare.
        let name = p.get("name").and_then(Value::as_str).unwrap_or("?");
        let name = std::path::Path::new(name)
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_else(|| name.to_string());
        let pid = p
            .get("pid")
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .unwrap_or_default();
        // `gpu_memory` is the key the gpu plugin emits; reading only `memory`
        // rendered every row's VRAM as "?" against a real snapshot.
        let mem = p
            .get("gpu_memory")
            .or_else(|| p.get("memory"))
            .and_then(Value::as_f64)
            .map(|m| bars::format_bytes(m as u64))
            .unwrap_or_else(|| "?".into());
        let sm = p
            .get("gpu_util")
            .and_then(Value::as_f64)
            .map(|u| format!(" sm {u:.0}%"))
            .unwrap_or_default();
        lines.push(Line::from(vec![
            Span::styled(
                format!("  {pid:>8} "),
                Style::default().fg(t::current_theme().separator),
            ),
            Span::styled(
                truncate_str(&name, 14),
                Style::default().fg(t::current_theme().ok),
            ),
            Span::styled(
                format!(" {mem:>8}"),
                Style::default().fg(t::current_theme().ok),
            ),
            Span::styled(sm, Style::default().fg(t::current_theme().careful)),
        ]));
    }
    frame.render_widget(Paragraph::new(lines), list);
}

/// Fit a device's header line into `width` columns.
///
/// The readings are dropped from the right — clocks first, then power — and
/// only once every group is gone does the device name give way, because a
/// panel that says `[0] …` and nothing else has stopped being a panel. The
/// identity `[0] ` prefix is never dropped: it is what tells two cards apart.
fn fit_header<'a>(
    id: u64,
    name: &'a str,
    mut groups: Vec<Vec<Span<'a>>>,
    width: usize,
) -> Line<'a> {
    use unicode_width::UnicodeWidthStr;
    /// Below this the name is worth less than the readings beside it.
    const MIN_NAME: usize = 8;

    let dim = Style::default().fg(t::current_theme().separator);
    let prefix = format!("[{id}] ");
    let span_w = |spans: &[Span]| -> usize { spans.iter().map(|sp| sp.content.width()).sum() };
    let groups_w = |groups: &[Vec<Span>]| -> usize { groups.iter().map(|g| span_w(g)).sum() };

    let budget = width.saturating_sub(prefix.width());
    while !groups.is_empty() && name.width().min(MIN_NAME) + groups_w(&groups) > budget {
        groups.pop();
    }
    let name = truncate_str(name, budget.saturating_sub(groups_w(&groups)));

    let mut spans = vec![
        Span::styled(prefix, dim),
        Span::styled(name, Style::default().fg(t::current_theme().ok)),
    ];
    spans.extend(groups.into_iter().flatten());
    Line::from(spans)
}

/// One chartable series on a GPU panel.
///
/// `hot` picks the ladder: temperature is the only GPU reading that means
/// distress, so it is the only one allowed to go red. Utilisation, VRAM and
/// power are *work* — a card pinned at 100% serving a model is healthy, and
/// colouring it like a fault trains the eye to ignore real faults.
pub(crate) struct GpuTrace<'a> {
    pub(crate) label: &'static str,
    pub(crate) unit: &'static str,
    pub(crate) data: &'a [f64],
    pub(crate) hot: bool,
}

/// Minimum columns a single trace needs to be worth drawing. Twelve cells is
/// twenty-four braille dot-columns — enough history for a shape, and enough
/// room for `power 100%` on the label row.
const MIN_TRACE_W: u16 = 12;

/// The series a device panel charts, in the order they are given up as the
/// panel narrows.
///
/// Utilisation and VRAM come first because they answer the two questions the
/// view exists for — is the card working, and does the job still fit.
/// Temperature and power are what you go looking for once one of those two
/// looks wrong, so they are the ones a narrow terminal can afford to drop.
///
/// A series the driver never reported is left out entirely rather than
/// charted flat: an empty axis labelled `temp` says the card is at 0 °C,
/// which is worse than saying nothing.
pub(crate) fn gpu_traces(series: &GpuSeries) -> Vec<GpuTrace<'_>> {
    [
        ("util", "%", &series.util, false),
        ("vram", "%", &series.vram, false),
        ("temp", "°C", &series.temp, true),
        ("power", "%", &series.power, false),
    ]
    .into_iter()
    .filter(|(_, _, data, _)| data.iter().any(|v| v.is_finite()))
    .map(|(label, unit, data, hot)| GpuTrace {
        label,
        unit,
        data,
        hot,
    })
    .collect()
}

/// Draw a row of small-multiple charts across `area`: a label row naming each
/// series and its current reading, then the charts themselves.
///
/// Every chart shares the 0–100 domain (percent for three of them, °C for
/// temperature), which is what makes them comparable side by side — and why
/// the ceiling is stated once in the view's title bar rather than four times
/// here. A fixed domain also keeps an idle card looking idle; an auto-scaled
/// utilisation chart turns 2% noise into a mountain range.
pub(crate) fn gpu_trace_band(frame: &mut Frame, area: Rect, traces: &[GpuTrace]) {
    use unicode_width::UnicodeWidthStr;
    let dim = Style::default().fg(t::current_theme().separator);
    if area.height < 2 || area.width < MIN_TRACE_W || traces.is_empty() {
        return;
    }
    // Whole traces are dropped rather than squeezed: four illegible charts
    // tell you less than two readable ones.
    let n = ((area.width / MIN_TRACE_W) as usize).clamp(1, traces.len());
    let each = area.width / n as u16;

    // Not enough history to have a shape yet. Say so once for the band —
    // every series is the same length, so a per-chart notice would be the
    // same sentence four times.
    let collecting = traces[0].data.iter().filter(|v| v.is_finite()).count() < 2;

    for (i, trace) in traces.iter().take(n).enumerate() {
        let x = area.x + each * i as u16;
        // The last chart absorbs the division remainder; the others give up a
        // column as a gutter so neighbouring braille fields do not run
        // together into one wide chart.
        let width = if i + 1 == n {
            area.right().saturating_sub(x)
        } else {
            each.saturating_sub(1)
        };
        if width == 0 {
            continue;
        }
        let color_for = |v: f64| {
            if trace.hot {
                color_for_temperature(v)
            } else {
                color_for_gpu_activity(v)
            }
        };
        // Label row: the name dim, the reading in the metric's colour. The
        // last finite sample rather than the last one, so a driver that drops
        // a field for one tick does not blank the number.
        let cur = trace.data.iter().rev().find(|v| v.is_finite()).copied();
        let mut label = vec![Span::styled(trace.label, dim)];
        match cur {
            Some(v) => label.push(Span::styled(
                format!("  {v:.0}{}", trace.unit),
                Style::default().fg(color_for(v)),
            )),
            None => label.push(Span::styled("  —", dim)),
        }
        // The window's peak, where the chart is wide enough to carry it. This
        // is the one number the chart holds that nothing else on the screen
        // does — the header says what the card is doing now, and the whole
        // point of keeping history is being able to ask what it *did*.
        //
        // Measured against this trace's own width rather than a fixed
        // threshold: `temp  71°C  max 74°C` needs a column more than
        // `util  94%  max 98%`, and a fixed cut-off would either clip the one
        // or needlessly withhold the other.
        let max = trace
            .data
            .iter()
            .copied()
            .filter(|v| v.is_finite())
            .fold(f64::NEG_INFINITY, f64::max);
        if max.is_finite() {
            let peak = format!("  max {max:.0}{}", trace.unit);
            let used: usize = label.iter().map(|sp| sp.content.width()).sum();
            if used + peak.width() <= width as usize {
                label.push(Span::styled(peak, dim));
            }
        }
        frame.render_widget(
            Paragraph::new(Line::from(label)),
            Rect {
                x,
                y: area.y,
                width,
                height: 1,
            },
        );

        let chart = Rect {
            x,
            y: area.y + 1,
            width,
            height: area.height - 1,
        };
        if collecting {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled("collecting…", dim))),
                Rect { height: 1, ..chart },
            );
            continue;
        }
        braille_chart(frame, chart, trace.data, 0.0, 100.0, color_for);
    }
}

/// Draw the full-width GPU expansion strip (`G` key): one detail row per
/// GPU — index, name, temp, fan, util/vram bars, VRAM used/total, power,
/// clocks — followed by the top GPU-memory processes. GPU *activity* uses
/// the cool ladder (blue = hard at work, deliberately not red — a full
/// card serving a model is healthy); temperature keeps the hot ladder.
///
/// ```text
/// GPU0  NVIDIA GeForce RTX 5090   54°C  fan 30%  util ████████░░  98%  vram ████████▌░  92%  29.3G/31.8G  pwr 480/575W  gfx 2.92GHz
///       ollama                    pid 123456   21.3G vram
/// ```
pub(crate) fn gpuex_strip(frame: &mut Frame, area: Rect, snapshot: &Value, state: &TuiState) {
    let gpus = snapshot
        .get("gpu")
        .and_then(|g| g.get("gpus"))
        .and_then(|g| g.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if gpus.is_empty() || area.height == 0 {
        return;
    }
    const BAR_W: usize = 10;
    let mut lines: Vec<Line> = Vec::new();

    for gpu in gpus {
        let id = gpu.get("gpu_id").and_then(|v| v.as_u64()).unwrap_or(0);
        let name = gpu.get("name").and_then(|v| v.as_str()).unwrap_or("?");
        let util = gpu
            .get("gpu_percent")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let temp = gpu
            .get("temperature")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let fan = gpu.get("fan_speed").and_then(|v| v.as_u64()).unwrap_or(0);
        let mem_used = gpu.get("memory_used").and_then(|v| v.as_u64()).unwrap_or(0);
        let mem_total = gpu
            .get("memory_total")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let vram_pct = if mem_total > 0 {
            mem_used as f64 / mem_total as f64 * 100.0
        } else {
            0.0
        };
        let pwr_w = gpu
            .get("power_usage_mw")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            / 1000;
        let pwr_limit_w = gpu
            .get("power_limit_mw")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            / 1000;
        let clk_gfx = gpu
            .get("clock_graphics_mhz")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);

        let util_color = color_for_gpu_activity(util);
        let vram_color = color_for_gpu_activity(vram_pct);
        let mut spans: Vec<Span> = vec![
            Span::raw("  "),
            Span::styled(format!("GPU{id}  "), t::title_style()),
            Span::styled(pad_display(name, 26), t::label_style()),
            Span::styled(
                format!("{temp:>3.0}°C  "),
                Style::default().fg(color_for_temperature(temp)),
            ),
            Span::styled(format!("fan {fan:>3}%  "), t::default_style()),
            Span::styled("util ", t::label_style()),
            Span::styled(fmt::bar(util, BAR_W), Style::default().fg(util_color)),
            Span::styled(format!(" {util:>3.0}%  "), Style::default().fg(util_color)),
            Span::styled("vram ", t::label_style()),
            Span::styled(fmt::bar(vram_pct, BAR_W), Style::default().fg(vram_color)),
            Span::styled(
                format!(" {vram_pct:>3.0}%  "),
                Style::default().fg(vram_color),
            ),
            // Reading in the metric's colour, the total it is measured against
            // dim: a constant should not be the brightest thing on the row.
            Span::styled(fmt::format_bytes(mem_used), Style::default().fg(vram_color)),
            Span::styled(
                format!("/{}  ", fmt::format_bytes(mem_total)),
                t::label_style(),
            ),
        ];
        if pwr_limit_w > 0 {
            let pwr_share = pwr_w as f64 / pwr_limit_w as f64 * 100.0;
            spans.push(Span::styled("pwr ", t::label_style()));
            spans.push(Span::styled(
                format!("{pwr_w}"),
                Style::default().fg(color_for_gpu_activity(pwr_share)),
            ));
            spans.push(Span::styled(format!("/{pwr_limit_w}W  "), t::label_style()));
        }
        if clk_gfx > 0 {
            spans.push(Span::styled(
                format!("gfx {:.2}GHz  ", clk_gfx as f64 / 1000.0),
                t::default_style(),
            ));
        }
        // Trailing per-GPU utilization sparkline (cool ladder), filling
        // whatever width remains on the row.
        if let Some((_, series)) = state.gpu_histories.iter().find(|(hid, _)| *hid == id) {
            let used: usize = spans.iter().map(|sp| sp.content.chars().count()).sum();
            let spark_w = (area.width as usize).saturating_sub(used);
            if spark_w >= 8 && !series.util.is_empty() {
                let spark_line = gradient_sparkline_line_cool(&series.util, spark_w);
                spans.extend(spark_line.spans);
            }
        }
        lines.push(Line::from(spans));
    }

    // Top GPU-memory processes (compute contexts), largest first.
    let mut procs: Vec<&Value> = snapshot
        .get("gpu")
        .and_then(|g| g.get("gpu_processes"))
        .and_then(|g| g.as_array())
        .map(|a| a.iter().collect())
        .unwrap_or_default();
    procs.sort_by_key(|p| {
        std::cmp::Reverse(p.get("gpu_memory").and_then(|v| v.as_u64()).unwrap_or(0))
    });
    for p in procs.iter().take(3) {
        let pid = p.get("pid").and_then(|v| v.as_str()).unwrap_or("?");
        let name = p.get("name").and_then(|v| v.as_str()).unwrap_or("?");
        let mem = p.get("gpu_memory").and_then(|v| v.as_u64()).unwrap_or(0);
        let base = std::path::Path::new(name)
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_else(|| name.to_string());
        let mut row = vec![
            Span::raw("        "),
            Span::styled(pad_display(&base, 26), t::default_style()),
            Span::styled(format!("pid {pid:>8}   "), t::label_style()),
            Span::styled(
                format!("{:>6} vram", fmt::format_bytes(mem)),
                Style::default().fg(t::current_theme().careful),
            ),
        ];
        // NVML per-process SM utilization, when the driver reports it.
        if let Some(sm) = p.get("gpu_util").and_then(|v| v.as_u64()) {
            row.push(Span::styled(
                format!("   sm {sm:>3}%"),
                Style::default().fg(color_for_gpu_activity(sm as f64)),
            ));
        }
        lines.push(Line::from(row));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

/// Draw the GPU block (one consolidated stats line per GPU, glances `gpu`
/// plugin `msg_curse`).
///
/// The top bar shows the GPU summary in the gpustat format — name (truncated
/// to fit), temperature, GPU utilization %, power draw (current/limit), and
/// memory (used/total as human-readable sizes) — with uniform two-space
/// spacing between fields:
/// ```text
/// GPU  RTX 5090  55°C  0%  27/575W  29.9G/31.1G
/// ```
/// When the column is too narrow, the name is truncated first and then
/// dropped entirely so the numeric fields (temp, GPU%, power, memory) stay
/// visible — memory and power are prioritized over the name.
///
/// The per-GPU process list (compute-context holders) is kept in the
/// JSON/API snapshot but is NOT rendered in the top bar (it cluttered the
/// header; glances' full process view lives in the right sidebar).
///
/// GPU% uses the standard threshold coloring; temperature uses a separate
/// scheme: <50 green, <70 yellow, <85 red, and >=85 critical (bold red).
/// A GPU-utilization-history sparkline is appended on [`SPARKLINE_ROW`] so
/// it lines up with the CPU/MEM sparklines (symmetric, same screen line).
pub(crate) fn gpu_block(
    frame: &mut Frame,
    area: Rect,
    snapshot: &Value,
    gpu_hist: &[f64],
    show_sparklines: bool,
) {
    let gpus = snapshot
        .get("gpu")
        .and_then(|g| g.get("gpus"))
        .and_then(|g| g.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut lines: Vec<Line> = Vec::new();

    if gpus.is_empty() {
        lines.push(Line::from(Span::styled("GPU", t::title_style())));
        lines.push(Line::from(Span::styled("  (no GPU)", t::label_style())));
        frame.render_widget(Paragraph::new(lines), area);
        return;
    }

    // Single-GPU (the common case): use the column's full height for a
    // rich four-row layout — name+temp+util, a VRAM bar, a power bar, and
    // live clocks — instead of cramming everything onto one line. The
    // multi-GPU path below keeps the compact one-line-per-GPU form.
    if gpus.len() == 1 {
        gpu_block_rich(frame, area, &gpus[0], gpu_hist, show_sparklines);
        return;
    }

    for gpu in gpus {
        let name = gpu.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let gpu_pct = gpu
            .get("gpu_percent")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let temp = gpu
            .get("temperature")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        // Power values are milliwatts (NVML). Convert to watts.
        let power_usage_w = gpu
            .get("power_usage_mw")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            / 1000;
        let power_limit_w = gpu
            .get("power_limit_mw")
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            / 1000;
        // VRAM fields (bytes).
        let mem_used = gpu.get("memory_used").and_then(|v| v.as_u64()).unwrap_or(0);
        let mem_total = gpu
            .get("memory_total")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        // Fan speed (0–100 %). May be 0 on fanless devices (e.g. laptops);
        // shown only when the GPU reports a non-zero reading so the column
        // stays compact on headless/fanless hardware.
        let fan_speed = gpu.get("fan_speed").and_then(|v| v.as_u64()).unwrap_or(0);

        let gpu_color = color_for_gpu_activity(gpu_pct);
        let temp_color = color_for_temperature(temp);

        // Build the numeric suffix spans (temp, gpu%, power, memory) first
        // so we can measure their width and give the GPU name only the
        // remaining space — prioritizing the numeric fields over the name
        // when the column is narrow.
        let mut suffix: Vec<Span> = Vec::new();
        // Temperature.
        suffix.push(Span::raw("  "));
        suffix.push(Span::styled(
            format!("{temp:.0}°C"),
            Style::default().fg(temp_color),
        ));
        // GPU utilization %. Use a non-breaking space (U+00A0) between the
        // number and the unit so "0 %" never splits across the column
        // edge the way "0%" did when the column was exactly full.
        suffix.push(Span::raw("  "));
        suffix.push(Span::styled(
            format!("{gpu_pct:.0}%"),
            Style::default().fg(gpu_color),
        ));
        // Power current/limit (gpustat-style "27/575W"); only when a limit
        // is reported, otherwise just the current draw.
        if power_limit_w > 0 {
            suffix.push(Span::raw("  "));
            suffix.push(Span::styled(
                format!("{power_usage_w}/{power_limit_w}W"),
                t::default_style(),
            ));
        } else if power_usage_w > 0 {
            suffix.push(Span::raw("  "));
            suffix.push(Span::styled(
                format!("{power_usage_w}W"),
                t::default_style(),
            ));
        }
        // Fan speed (NVML 0–100 %). Shown when the GPU reports one so a
        // failing or ramping fan is visible at a glance.
        if fan_speed > 0 {
            suffix.push(Span::raw("  "));
            suffix.push(Span::styled(
                format!("fan {fan_speed}%"),
                t::default_style(),
            ));
        }
        // VRAM: used/total in MiB, matching gpustat's "29956/32607 MB"
        // form so the number is exact (not rounded to GB) and always
        // carries its unit.
        let used_mb = mem_used / 1024 / 1024;
        let total_mb = mem_total / 1024 / 1024;
        suffix.push(Span::raw("  "));
        suffix.push(Span::styled(
            format!("{used_mb}/{total_mb}MiB"),
            t::default_style(),
        ));

        // "GPU" prefix + 2-space gap before the name.
        let prefix_w: usize = 3 + 2;
        let suffix_w: usize = suffix.iter().map(|s| s.content.chars().count()).sum();
        let total_avail = area.width as usize;
        // Budget for the name (with its trailing 2-space gap before the
        // suffix). If there's no room for even a short name, drop it entirely
        // so the numeric fields stay visible.
        let name_budget = total_avail
            .saturating_sub(prefix_w)
            .saturating_sub(suffix_w)
            .saturating_sub(2);

        let mut spans: Vec<Span> = vec![Span::styled("GPU", t::title_style())];
        // A name squeezed below ~8 chars ("NVI…") carries no information;
        // drop it entirely and let the numeric fields breathe instead.
        if name_budget >= 8 && !name.is_empty() {
            let name_w = name_budget.min(name.chars().count());
            spans.push(Span::raw("  "));
            spans.push(Span::styled(truncate_str(name, name_w), t::label_style()));
        }
        spans.extend(suffix);

        lines.push(Line::from(spans));
    }

    // Symmetric GPU-utilization sparkline: pad to SPARKLINE_ROW so it lands
    // on the same screen line as the CPU/MEM sparklines. (The per-GPU
    // process list is intentionally NOT rendered in the top bar — it stays
    // in the JSON/API snapshot only.)
    if show_sparklines && !gpu_hist.is_empty() && area.width > 4 {
        pad_lines_to(&mut lines, SPARKLINE_ROW);
        lines.push(gradient_sparkline_line_cool(gpu_hist, area.width as usize));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

/// Rich single-GPU layout for the top-bar column (~44 cols × 4 rows +
/// sparkline):
/// ```text
/// GPU  NVIDIA GeForce RTX 5090     54°C   3%
/// vram ▍░░░░░░░░░░░░░░   2%  659M/31.9G
/// pwr  ▏░░░░░░░░░░░░░░   4%  26/575W  fan 0%
/// clk  gfx 2.92GHz  mem 13.8GHz
/// ▁▁▂▁▁▁▁  (utilization sparkline)
/// ```
pub(crate) fn gpu_block_rich(
    frame: &mut Frame,
    area: Rect,
    gpu: &Value,
    gpu_hist: &[f64],
    show_sparklines: bool,
) {
    let name = gpu.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let gpu_pct = gpu
        .get("gpu_percent")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let temp = gpu
        .get("temperature")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let power_usage_w = gpu
        .get("power_usage_mw")
        .and_then(|v| v.as_u64())
        .unwrap_or(0)
        / 1000;
    let power_limit_w = gpu
        .get("power_limit_mw")
        .and_then(|v| v.as_u64())
        .unwrap_or(0)
        / 1000;
    let mem_used = gpu.get("memory_used").and_then(|v| v.as_u64()).unwrap_or(0);
    let mem_total = gpu
        .get("memory_total")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let fan_speed = gpu.get("fan_speed").and_then(|v| v.as_u64()).unwrap_or(0);
    let clk_gfx = gpu
        .get("clock_graphics_mhz")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let clk_mem = gpu
        .get("clock_memory_mhz")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);

    let gpu_color = color_for_gpu_activity(gpu_pct);
    let temp_color = color_for_temperature(temp);
    let mut lines: Vec<Line> = Vec::new();

    // Row 0: GPU  <name>  <temp> <util%> — numbers right-aligned to the
    // column edge, name truncated to whatever remains.
    let right = format!("{temp:>3.0}°C {gpu_pct:>3.0}%");
    let name_budget = (area.width as usize)
        .saturating_sub(5)
        .saturating_sub(right.chars().count() + 2);
    let shown_name = truncate_str(name, name_budget);
    let gap = (area.width as usize)
        .saturating_sub(5 + shown_name.chars().count() + right.chars().count());
    lines.push(Line::from(vec![
        Span::styled("GPU  ", t::title_style()),
        Span::styled(shown_name, t::label_style()),
        Span::raw(" ".repeat(gap)),
        Span::styled(format!("{temp:>3.0}°C "), Style::default().fg(temp_color)),
        Span::styled(format!("{gpu_pct:>3.0}%"), Style::default().fg(gpu_color)),
    ]));

    // Row 1: VRAM bar + % + used/total.
    const BAR_W: usize = 14;
    let vram_pct = if mem_total > 0 {
        mem_used as f64 / mem_total as f64 * 100.0
    } else {
        0.0
    };
    let vram_color = color_for_gpu_activity(vram_pct);
    lines.push(Line::from(vec![
        Span::styled("vram ", t::label_style()),
        Span::styled(fmt::bar(vram_pct, BAR_W), Style::default().fg(vram_color)),
        Span::styled(
            format!(" {vram_pct:>3.0}%"),
            Style::default().fg(vram_color),
        ),
        // The live figure keeps the metric's colour; the total it is measured
        // against never changes, so it recedes with the labels. Both used to
        // be `default_style()` — the terminal's own foreground, and so the
        // brightest thing on the row: the constant outshouted the reading.
        Span::styled(
            format!("  {}", fmt::format_bytes(mem_used)),
            Style::default().fg(vram_color),
        ),
        Span::styled(
            format!("/{}", fmt::format_bytes(mem_total)),
            t::label_style(),
        ),
    ]));

    // Row 2: power bar (% of the enforced limit) + draw/limit + fan.
    if power_limit_w > 0 {
        let pwr_pct = power_usage_w as f64 / power_limit_w as f64 * 100.0;
        let pwr_color = color_for_gpu_activity(pwr_pct);
        let mut row = vec![
            Span::styled("pwr  ", t::label_style()),
            Span::styled(fmt::bar(pwr_pct, BAR_W), Style::default().fg(pwr_color)),
            Span::styled(format!(" {pwr_pct:>3.0}%"), Style::default().fg(pwr_color)),
            // Draw is the reading, the limit is a constant of the card.
            Span::styled(format!("  {power_usage_w}"), Style::default().fg(pwr_color)),
            Span::styled(format!("/{power_limit_w}W"), t::label_style()),
        ];
        if fan_speed > 0 {
            row.push(Span::styled(
                format!("  fan {fan_speed}%"),
                t::label_style(),
            ));
        }
        lines.push(Line::from(row));
    }

    // Row 3: live clocks (idle → boost at a glance).
    if clk_gfx > 0 || clk_mem > 0 {
        let mut row = vec![Span::styled("clk  ", t::label_style())];
        if clk_gfx > 0 {
            row.push(Span::styled(
                format!("gfx {:.2}GHz", clk_gfx as f64 / 1000.0),
                t::default_style(),
            ));
        }
        if clk_mem > 0 {
            row.push(Span::styled(
                format!("  mem {:.2}GHz", clk_mem as f64 / 1000.0),
                t::default_style(),
            ));
        }
        lines.push(Line::from(row));
    }

    // Utilization sparkline on the shared SPARKLINE_ROW (cool ladder —
    // a busy GPU trends blue, not red).
    if show_sparklines && !gpu_hist.is_empty() && area.width > 4 {
        pad_lines_to(&mut lines, SPARKLINE_ROW);
        lines.push(gradient_sparkline_line_cool(gpu_hist, area.width as usize));
    }

    frame.render_widget(Paragraph::new(lines), area);
}
