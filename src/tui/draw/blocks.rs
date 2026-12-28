//! The sidebar blocks.
//!
//! One small function per plugin panel. They share a shape — take an area,
//! read a few fields, emit lines — and differ only in which fields.

use super::prelude::*;

/// Draw the MEM block (3 lines + sparkline, glances `mem` plugin `msg_curse`).
///
/// The label column is consistently aligned: "MEM", "total", and "used" all
/// start at the same x position (a fixed-width 5-char label column), so the
/// title and the row labels line up vertically:
/// ```text
/// MEM   10.2%  active   6.0G
/// total  59.4G  inactive  53.4G
/// used   6.0G  free      53.4G
/// ```
/// A memory-history sparkline is appended on [`SPARKLINE_ROW`] so it lines
/// up with the CPU/GPU sparklines (symmetric, same screen line).
pub(crate) fn mem_block(
    frame: &mut Frame,
    area: Rect,
    snapshot: &Value,
    mem_hist: &[f64],
    show_sparklines: bool,
) {
    let total = u64_at(snapshot, "mem", "total").unwrap_or(0);
    let used = u64_at(snapshot, "mem", "used").unwrap_or(0);
    let available = u64_at(snapshot, "mem", "available").unwrap_or(0);
    let free = u64_at(snapshot, "mem", "free").unwrap_or(0);
    let pct = f64_at(snapshot, "mem", "percent").unwrap_or(0.0);

    let color = t::color_for_percent(pct);
    // Reclaimable page cache & buffers: what the kernel would give back
    // under pressure (total − used − free). Together with used/free this
    // makes the three rows account for the whole machine instead of the
    // old display, which showed `used` twice under two different labels.
    let cached = total.saturating_sub(used).saturating_sub(free);

    // Fixed column widths so labels align across rows and the two value
    // pairs line up cleanly. The label column (LABEL_W) holds "MEM",
    // "total", and "free" left-aligned, all starting at x=0.
    const LABEL_W: usize = 5; // "MEM  ", "total", "free "
    const VALUE_W: usize = 6; // "6.0G", "59.4G"
    const LABEL_W2: usize = 9; // "used", "cached", "avail"

    let mut lines: Vec<Line> = Vec::new();

    // Line 1: MEM title + percent | used
    lines.push(Line::from(vec![
        Span::styled(
            format!("{:<width$}", "MEM", width = LABEL_W),
            t::title_style(),
        ),
        Span::styled(format!(" {pct:>5.1}%"), Style::default().fg(color)),
        Span::styled(
            format!("  {:<width$}", "used", width = LABEL_W2 - 1),
            t::label_style(),
        ),
        Span::styled(
            format!(" {:>width$}", fmt::format_bytes(used), width = VALUE_W),
            t::default_style(),
        ),
    ]));

    // Line 2: total | cached (reclaimable page cache + buffers)
    lines.push(Line::from(vec![
        Span::styled(
            format!("{:<width$}", "total", width = LABEL_W),
            t::label_style(),
        ),
        Span::styled(
            format!(" {:>width$}", fmt::format_bytes(total), width = VALUE_W),
            t::default_style(),
        ),
        Span::styled(
            format!("  {:<width$}", "cached", width = LABEL_W2),
            t::label_style(),
        ),
        Span::styled(
            format!("{:>width$}", fmt::format_bytes(cached), width = VALUE_W),
            t::default_style(),
        ),
    ]));

    // Line 3: free (raw MemFree) | avail (free + reclaimable — what a new
    // allocation can actually get without swapping)
    lines.push(Line::from(vec![
        Span::styled(
            format!("{:<width$}", "free", width = LABEL_W),
            t::label_style(),
        ),
        Span::styled(
            format!(" {:>width$}", fmt::format_bytes(free), width = VALUE_W),
            t::default_style(),
        ),
        Span::styled(
            format!("  {:<width$}", "avail", width = LABEL_W2),
            t::label_style(),
        ),
        Span::styled(
            format!("{:>width$}", fmt::format_bytes(available), width = VALUE_W),
            t::default_style(),
        ),
    ]));

    // Symmetric memory-history sparkline: pad to SPARKLINE_ROW so it lands
    // on the same screen line as the CPU/GPU sparklines.
    if show_sparklines && !mem_hist.is_empty() && area.width > 4 {
        pad_lines_to(&mut lines, SPARKLINE_ROW);
        lines.push(gradient_sparkline_line(mem_hist, area.width as usize));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

/// Draw the SWP block (2 lines, glances `memswap` plugin `msg_curse`).
///
/// Sits right after MEM in the top bar, with the same label-column
/// alignment style so "SWP", "used", and "total" line up:
/// ```text
/// SWP   0.0%  used  0B
///       total  8.0G
/// ```
pub(crate) fn swap_block(
    frame: &mut Frame,
    area: Rect,
    snapshot: &Value,
    swap_hist: &[f64],
    show_sparklines: bool,
) {
    let total = u64_at(snapshot, "memswap", "total").unwrap_or(0);
    let used = u64_at(snapshot, "memswap", "used").unwrap_or(0);
    let pct = f64_at(snapshot, "memswap", "percent").unwrap_or(0.0);

    let color = t::color_for_percent(pct);
    let free = total.saturating_sub(used);

    // Exactly the MEM block's two-column grid (same label/value widths),
    // so SWP's "used"/"total" values right-align on the same columns as
    // MEM's directly to the left — the two blocks read as one table.
    const LABEL_W: usize = 5; // "SWP  ", "total"
    const VALUE_W: usize = 6; // "472M", "8.00G"
    const LABEL_W2: usize = 9; // "used", "free"

    let mut lines: Vec<Line> = vec![
        // Line 1: SWP title + percent | used
        Line::from(vec![
            Span::styled(
                format!("{:<width$}", "SWP", width = LABEL_W),
                t::title_style(),
            ),
            Span::styled(format!(" {pct:>5.1}%"), Style::default().fg(color)),
            Span::styled(
                format!("  {:<width$}", "used", width = LABEL_W2 - 1),
                t::label_style(),
            ),
            Span::styled(
                format!(" {:>width$}", fmt::format_bytes(used), width = VALUE_W),
                t::default_style(),
            ),
        ]),
        // Line 2: total | free
        Line::from(vec![
            Span::styled(
                format!("{:<width$}", "total", width = LABEL_W),
                t::label_style(),
            ),
            Span::styled(
                format!(" {:>width$}", fmt::format_bytes(total), width = VALUE_W),
                t::default_style(),
            ),
            Span::styled(
                format!("  {:<width$}", "free", width = LABEL_W2),
                t::label_style(),
            ),
            Span::styled(
                format!("{:>width$}", fmt::format_bytes(free), width = VALUE_W),
                t::default_style(),
            ),
        ]),
    ];

    // Symmetric swap-history sparkline on SPARKLINE_ROW — the SWP column
    // was the only visually empty one in the top bar even though the
    // history was already being collected every tick.
    if show_sparklines && !swap_hist.is_empty() && area.width > 4 {
        pad_lines_to(&mut lines, SPARKLINE_ROW);
        lines.push(gradient_sparkline_line(swap_hist, area.width as usize));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

/// Draw the LOAD block (vertical, glances `load` plugin `msg_curse`).
///
/// Rendered as a vertical stack so it takes width rather than a long
/// horizontal line, freeing horizontal space in the top bar. The labels are
/// right-aligned in a fixed-width column so the colons line up:
/// ```text
/// LOAD
///  1min:   0.52
///  5min:   0.51
/// 15min:   0.58
/// 32 cores
/// ```
pub(crate) fn load_block(frame: &mut Frame, area: Rect, snapshot: &Value) {
    let min1 = f64_at(snapshot, "load", "min1").unwrap_or(0.0);
    let min5 = f64_at(snapshot, "load", "min5").unwrap_or(0.0);
    let min15 = f64_at(snapshot, "load", "min15").unwrap_or(0.0);
    let cores = u64_at(snapshot, "load", "cpucore").unwrap_or(0);
    // Windows has no load average.
    let known = f64_at(snapshot, "load", "min1").is_some();
    let shown = |v: f64| {
        if known {
            format!("{v:>6.2}")
        } else {
            format!("{:>6}", "-")
        }
    };

    // Load is colored relative to core count.
    let load_pct = if cores > 0 {
        min1 / cores as f64 * 100.0
    } else {
        0.0
    };
    let color = t::color_for_percent(load_pct);

    // Trend arrow: where is load heading? Rising (1min meaningfully above
    // 15min), falling, or steady — the small glance-value that usually
    // takes three mental comparisons.
    let (trend, trend_color) = if min15 <= 0.01 && min1 <= 0.01 {
        ("", color)
    } else if min1 > min15 * 1.15 {
        ("  ↗", t::color_for_percent(load_pct))
    } else if min1 < min15 * 0.85 {
        ("  ↘", t::current_theme().ok)
    } else {
        ("  →", t::current_theme().separator)
    };

    // Right-align the 1/5/15min labels in a 5-char column so the colons
    // line up (" 1min", " 5min", "15min"). Values are right-aligned to 6.
    let lines: Vec<Line> = vec![
        Line::from(vec![
            Span::styled("LOAD", t::title_style()),
            Span::styled(trend.to_string(), Style::default().fg(trend_color)),
        ]),
        Line::from(vec![
            Span::styled(format!("{:>5}: ", "1min"), t::label_style()),
            Span::styled(shown(min1), Style::default().fg(color)),
        ]),
        Line::from(vec![
            Span::styled(format!("{:>5}: ", "5min"), t::label_style()),
            Span::styled(
                shown(min5),
                Style::default().fg(if cores > 0 {
                    t::color_for_percent(min5 / cores as f64 * 100.0)
                } else {
                    t::current_theme().ok
                }),
            ),
        ]),
        Line::from(vec![
            Span::styled(format!("{:>5}: ", "15min"), t::label_style()),
            Span::styled(
                shown(min15),
                Style::default().fg(if cores > 0 {
                    t::color_for_percent(min15 / cores as f64 * 100.0)
                } else {
                    t::current_theme().ok
                }),
            ),
        ]),
        Line::from(Span::styled(format!("{cores} cores"), t::label_style())),
    ];

    frame.render_widget(Paragraph::new(lines), area);
}

// -----------------------------------------------------------------------
// Region 3a: Left sidebar
// -----------------------------------------------------------------------

/// Draw the ALERTS block: the most recent warning/critical episodes,
/// newest first — start time, duration, metric, and peak value. Ongoing
/// alerts render in their severity color; resolved ones dim to history.
/// Reads the snapshot's `alerts` key (maintained by the collection layer,
/// so the API and stream consumers see the same log).
///
/// ```text
/// ALERTS 2
/// 14:03:22  2:41 iowait  31%   ← ongoing, red
/// 13:58:01  0:12 cpu     96%   ← resolved, dimmed
/// ```
pub(crate) fn alerts_block(frame: &mut Frame, area: Rect, snapshot: &Value) {
    if area.height == 0 {
        return;
    }
    let log = snapshot
        .get("alerts")
        .and_then(|a| a.get("log"))
        .and_then(|l| l.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled("ALERTS ", t::title_style()),
        Span::styled(format!("{}", log.len()), t::label_style()),
    ]));
    // Budget LINES (an entry with a culprit takes two) — must mirror
    // `alert_panel_rows`, which sizes this panel.
    let max_rows = area.height.saturating_sub(2) as usize;
    let mut used_rows = 0usize;
    for a in log.iter().rev() {
        let needs = 1 + usize::from(a.get("culprit").and_then(|v| v.as_str()).is_some());
        if used_rows + needs > max_rows {
            break;
        }
        used_rows += needs;
        let ongoing = a.get("ongoing").and_then(|v| v.as_bool()).unwrap_or(false);
        let started = a
            .get("started_wall")
            .and_then(|v| v.as_str())
            .unwrap_or("?");
        let duration_s = a.get("duration_s").and_then(|v| v.as_u64()).unwrap_or(0);
        let metric = a.get("metric").and_then(|v| v.as_str()).unwrap_or("?");
        let peak = a.get("peak").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let unit = a.get("unit").and_then(|v| v.as_str()).unwrap_or("");
        let critical = a.get("level").and_then(|v| v.as_str()) == Some("critical");
        let level_color = if critical {
            t::current_theme().critical
        } else {
            t::current_theme().warning
        };
        let (time_style, metric_style) = if ongoing {
            (
                t::default_style(),
                Style::default()
                    .fg(level_color)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            (t::label_style(), t::label_style())
        };
        lines.push(Line::from(vec![
            Span::styled(format!("{started} "), time_style),
            Span::styled(
                format!("{:>5} ", fmt::format_duration_col(duration_s)),
                t::label_style(),
            ),
            Span::styled(format!("{metric:<9}"), metric_style),
            Span::styled(
                format!("{peak:>3.0}{unit}"),
                if ongoing {
                    Style::default().fg(level_color)
                } else {
                    t::label_style()
                },
            ),
        ]));
        // "Who did it": the tracker's culprit attribution, on its own
        // indented line so the metric row stays scannable.
        if let Some(culprit) = a.get("culprit").and_then(|v| v.as_str()) {
            lines.push(Line::from(Span::styled(
                format!("           └ {}", truncate_str(culprit, 40)),
                if ongoing {
                    t::default_style()
                } else {
                    t::label_style()
                },
            )));
        }
    }
    frame.render_widget(Paragraph::new(lines), area);
}

/// Draw the NETWORK block (header + per-interface rows).
///
/// Interfaces that are DOWN and carry zero traffic are hidden (this drops
/// idle docker bridges like `br-*` by default). At most 6 interfaces are
/// shown; the plugin already sorts by total activity descending, so the
/// busiest real interfaces (enp15s0, wlp14s0, tailscale0, …) appear first.
///
/// Display mode is controlled by [`TuiState`]:
/// - `network_cumulative` (key `T`/`U`): show cumulative rx/tx totals
///   instead of per-second rates.
/// - `network_bits` (key `b`): show rates in bits/s (byte rate × 8)
///   instead of bytes/s.
///
/// ```text
/// NETWORK     Rx/s   Tx/s
/// enp15s0      12.3Kb 45.6Kb
/// ```
pub(crate) fn network_block(frame: &mut Frame, area: Rect, snapshot: &Value, state: &TuiState) {
    let interfaces = snapshot
        .get("network")
        .and_then(|n| n.get("interfaces"))
        .and_then(|i| i.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let name_w = 12usize;

    // Header labels: no "/s" suffix (implied by the column header).
    let (rx_label, tx_label) = ("Rx/s", "Tx/s");

    let mut lines: Vec<Line> = Vec::new();
    // Leading blank line gives the block visual breathing room within its
    // allocated area (the inter-block spacing only separates the rects).
    lines.push(Line::from(""));
    // Header
    lines.push(Line::from(vec![
        Span::styled(
            format!("{:<width$}", "NETWORK", width = name_w),
            t::title_style(),
        ),
        Span::styled(format!("{rx_label:>9}"), t::label_style()),
        Span::styled(format!("{tx_label:>9}"), t::label_style()),
    ]));

    // Hide interfaces that are DOWN and have zero traffic; cap at 6.
    let max_interfaces = 6;
    let mut shown = 0usize;
    for data in interfaces {
        let rx_rate = data
            .get("rx_per_sec")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let tx_rate = data
            .get("tx_per_sec")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let is_up = data.get("is_up").and_then(|v| v.as_bool()).unwrap_or(true);
        let rx = data.get("rx").and_then(|v| v.as_u64()).unwrap_or(0);
        let tx = data.get("tx").and_then(|v| v.as_u64()).unwrap_or(0);
        // Skip DOWN interfaces with no cumulative traffic (idle docker
        // bridges). An interface that is up OR has ever moved bytes is kept.
        if !is_up && rx + tx == 0 {
            continue;
        }
        if shown >= max_interfaces {
            break;
        }
        shown += 1;

        let name = data
            .get("interface_name")
            .and_then(|v| v.as_str())
            .unwrap_or("?");

        // Pick the value + formatter for the active display mode.
        let (rx_val, tx_val, rx_str, tx_str) = if state.network_cumulative {
            (
                rx as f64,
                tx as f64,
                fmt::format_bytes(rx),
                fmt::format_bytes(tx),
            )
        } else if state.network_bits {
            // bits/s = byte rate × 8. format_rate emits the magnitude suffix
            // only (no "/s" — the column header conveys the per-second rate).
            (
                rx_rate * 8.0,
                tx_rate * 8.0,
                fmt::format_rate_bits(rx_rate * 8.0),
                fmt::format_rate_bits(tx_rate * 8.0),
            )
        } else {
            (
                rx_rate,
                tx_rate,
                fmt::format_rate(rx_rate),
                fmt::format_rate(tx_rate),
            )
        };

        let rx_color = color_for_rate(rx_val);
        let tx_color = color_for_rate(tx_val);
        // Truncate long interface names so the Rx/Tx columns always start
        // at the same x position for every row.
        let display_name = truncate_str(name, name_w);
        lines.push(Line::from(vec![
            Span::styled(pad_display(&display_name, name_w), t::default_style()),
            Span::styled(format!("{rx_str:>9}"), Style::default().fg(rx_color)),
            Span::styled(format!("{tx_str:>9}"), Style::default().fg(tx_color)),
        ]));
    }

    if shown == 0 {
        lines.push(Line::from(Span::styled(
            "  (no interfaces)",
            t::label_style(),
        )));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

/// Return a display-only ordering for listening ports.
///
/// Collection remains port-ascending for JSON/REST/export consumers. The TUI
/// leads with recognizable app/development servers and conditional named
/// services, followed by uncategorized listeners. Always-on infrastructure
/// such as SSH, DNS, and IPP sits below those useful signals but remains above
/// anonymous high-port noise. Port number is the stable tiebreak within each
/// tier. `[ports] show_system = true` restores plain ascending order.
pub(crate) fn ordered_ports(ports: &[Value], show_system: bool) -> Vec<&Value> {
    let mut ordered: Vec<&Value> = ports.iter().collect();
    ordered.sort_by_key(|port| {
        let number = port.get("port").and_then(Value::as_u64).unwrap_or(0);
        let priority = if show_system { 0 } else { port_tier(port) };
        (priority, number)
    });
    ordered
}

/// Maximum number of rows below the PORTS title that the panel needs.
///
/// A clipped list reserves its final row for the `… +N more` footer. A zero
/// configured cap is warned about and treated as one so that footer remains
/// visible. Hidden infrastructure contributes to the footer, but not to the
/// visible-port count. An empty list uses one row for its explicit placeholder.
pub(crate) fn ports_content_rows(ports: &[Value], max_rows: usize, hide_infra: bool) -> usize {
    let max_rows = if max_rows == 0 {
        static WARN_ZERO_MAX_ROWS: std::sync::Once = std::sync::Once::new();
        WARN_ZERO_MAX_ROWS.call_once(|| {
            tracing::warn!("[ports] max_rows = 0 is not meaningful; treated as 1");
        });
        1
    } else {
        max_rows
    };
    if ports.is_empty() {
        return 1;
    }

    let visible = ports
        .iter()
        .filter(|port| !hide_infra || port_tier(port) != 2)
        .count();
    let (shown, omitted) = capped_port_rows(ports.len(), visible, max_rows);
    shown + usize::from(omitted > 0)
}

/// Return `(visible ports shown, total ports omitted)` for a render-row budget.
///
/// The row budget already includes any footer reserved by
/// [`ports_content_rows`]. `total` includes deliberately hidden
/// infrastructure, so the footer never makes filtered listeners disappear
/// without acknowledgement.
fn capped_port_rows(total: usize, visible: usize, row_budget: usize) -> (usize, usize) {
    if total == 0 || row_budget == 0 {
        return (0, 0);
    }

    let needs_footer = total > visible || visible > row_budget;
    let shown = if needs_footer {
        visible.min(row_budget.saturating_sub(1))
    } else {
        visible
    };
    (shown, total.saturating_sub(shown))
}

/// TUI relevance tier for a listening port.
///
/// Known application processes win even on conventional ports: a development
/// server deliberately bound to :80 is useful signal, not static host
/// infrastructure. Infrastructure itself is identified by its well-known port
/// number and resolved service name, never by process name; an `ssh` process
/// listening on :7046 is therefore just an uncategorized tunnel.
fn port_tier(port: &Value) -> u8 {
    let number = port.get("port").and_then(Value::as_u64).unwrap_or(0);
    let service = port.get("service").and_then(Value::as_str).unwrap_or("");
    let known_app = is_known_app_process(port);

    if known_app || (!service.is_empty() && !is_infrastructure_service(port)) {
        0
    } else if is_infrastructure_service(port) {
        2
    } else if number >= 10_000 && service.is_empty() {
        3
    } else {
        1
    }
}

fn is_known_app_process(port: &Value) -> bool {
    const APP_PROCESSES: [&str; 24] = [
        "python",
        "python3",
        "node",
        "npm",
        "vite",
        "next",
        "ruby",
        "php",
        "java",
        "gunicorn",
        "uvicorn",
        "flask",
        "pnpm",
        "bun",
        "deno",
        "caddy",
        "nginx",
        "httpd",
        "apache",
        "rails",
        "hugo",
        "jupyter",
        "streamlit",
        "gatsby",
    ];

    let number = port.get("port").and_then(Value::as_u64).unwrap_or(0);
    let service = port.get("service").and_then(Value::as_str).unwrap_or("");
    let process = port
        .get("process")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();

    // A bare high-numbered Python listener is commonly an ipykernel/IPC
    // socket, not an application endpoint. Conventional Python dev ports still
    // qualify, while explicit server processes (uvicorn, gunicorn, etc.) keep
    // their priority at any port.
    if number >= 10_000
        && service.is_empty()
        && (process == "python" || process.starts_with("python3"))
    {
        return false;
    }

    APP_PROCESSES
        .iter()
        .any(|known| process == *known || process.starts_with(known))
}

fn is_infrastructure_service(port: &Value) -> bool {
    let number = port.get("port").and_then(Value::as_u64).unwrap_or(0);
    let service = port.get("service").and_then(Value::as_str).unwrap_or("");

    // Static infrastructure endpoints that commonly run for the host's whole
    // lifetime. Requiring the matching /etc/services name keeps an unrelated
    // listener on one of these numbers from being billed as infrastructure.
    const SYSTEM_PORTS: &[(u64, &[&str])] = &[
        (22, &["ssh"]),
        (25, &["smtp"]),
        (53, &["domain"]),
        (67, &["bootps"]),
        (68, &["bootpc"]),
        (69, &["tftp"]),
        (80, &["http"]),
        (111, &["sunrpc"]),
        (123, &["ntp"]),
        (135, &["epmap"]),
        (137, &["netbios-ns"]),
        (138, &["netbios-dgm"]),
        (139, &["netbios-ssn"]),
        (161, &["snmp"]),
        (162, &["snmp-trap"]),
        (389, &["ldap"]),
        (443, &["https"]),
        (445, &["microsoft-ds"]),
        (514, &["shell", "syslog"]),
        (515, &["printer"]),
        (631, &["ipp"]),
        (993, &["imaps"]),
    ];

    SYSTEM_PORTS.iter().any(|(system_port, names)| {
        number == *system_port && names.iter().any(|name| service.eq_ignore_ascii_case(name))
    })
}

/// Choose optional PORTS columns from the actual render width.
///
/// Service is retained ahead of Process. At real sidebar widths (30–34 cells)
/// both headers fit in full; Process absorbs the squeeze while Service gets
/// 7–10 cells. On narrower ad-hoc areas Process is dropped first, then Service,
/// so ratatui never clips a partial `Servic` header at the right edge.
fn ports_column_widths(area_width: u16) -> (Option<usize>, Option<usize>) {
    const FIXED_WIDTH: usize = 12; // protocol/title (7) + port (5)
    const GAP: usize = 2;
    const PROCESS_HEADER_WIDTH: usize = 7;
    const PROCESS_MAX_WIDTH: usize = 12;
    const SERVICE_HEADER_WIDTH: usize = 7;
    const SERVICE_MAX_WIDTH: usize = 10;

    let width = usize::from(area_width);
    let both_min = FIXED_WIDTH + GAP + PROCESS_HEADER_WIDTH + GAP + SERVICE_HEADER_WIDTH;
    if width >= both_min {
        let optional_width = width - FIXED_WIDTH - 2 * GAP;
        let service_width = SERVICE_MAX_WIDTH.min(optional_width - PROCESS_HEADER_WIDTH);
        let process_width = PROCESS_MAX_WIDTH.min(optional_width - service_width);
        return (Some(process_width), Some(service_width));
    }

    let service_min = FIXED_WIDTH + GAP + SERVICE_HEADER_WIDTH;
    if width >= service_min {
        let service_width = SERVICE_MAX_WIDTH.min(width - FIXED_WIDTH - GAP);
        return (None, Some(service_width));
    }

    (None, None)
}

/// Draw the PORTS block (header + per-listening-port rows).
///
/// Mirrors glances' `ports` plugin layout:
/// ```text
/// PORTS        Port  Service
/// tcp            22  ssh
/// ```
pub(crate) fn ports_block(
    frame: &mut Frame,
    area: Rect,
    snapshot: &Value,
    show_system: bool,
    hide_infra: bool,
) {
    let ports = snapshot
        .get("ports")
        .and_then(|p| p.get("ports"))
        .and_then(|p| p.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let total_ports = ports.len();
    let ports = ordered_ports(ports, show_system)
        .into_iter()
        .filter(|port| !hide_infra || port_tier(port) != 2)
        .collect::<Vec<_>>();

    let port_w = 6usize;
    let (process_w, service_w) = ports_column_widths(area.width);

    let mut lines: Vec<Line> = Vec::new();
    // Leading blank line: visual breathing room, consistent with the
    // other sidebar blocks (NETWORK/DISK I/O/FILE SYS/…).
    lines.push(Line::from(""));
    let mut header = vec![
        Span::styled(format!("{:<width$}", "PORTS", width = 7), t::title_style()),
        Span::styled(
            format!("{:>width$}", "Port", width = port_w - 1),
            t::label_style(),
        ),
    ];
    if let Some(width) = process_w {
        header.push(Span::styled(
            format!("  {}", pad_display("Process", width)),
            t::label_style(),
        ));
    }
    if let Some(width) = service_w {
        header.push(Span::styled(
            format!("  {}", pad_display("Service", width)),
            t::label_style(),
        ));
    }
    lines.push(Line::from(header));

    let row_budget = area.height.saturating_sub(2) as usize;
    let (shown, omitted) = capped_port_rows(total_ports, ports.len(), row_budget);
    for p in ports.iter().take(shown) {
        let port = p.get("port").and_then(|v| v.as_u64()).unwrap_or(0);
        let proto = p.get("protocol").and_then(|v| v.as_str()).unwrap_or("?");
        let service = p.get("service").and_then(|v| v.as_str()).unwrap_or("");
        let process = p.get("process").and_then(|v| v.as_str()).unwrap_or("");
        let mut row = vec![
            Span::styled(format!("{proto:<7}"), t::label_style()),
            Span::styled(
                format!("{:>width$}", port, width = port_w - 1),
                t::default_style(),
            ),
        ];
        if let Some(width) = process_w {
            row.push(Span::styled(
                format!(
                    "  {}",
                    pad_display(if process.is_empty() { "·" } else { process }, width)
                ),
                if process.is_empty() {
                    t::label_style()
                } else {
                    t::default_style()
                },
            ));
        }
        if let Some(width) = service_w {
            row.push(Span::styled(
                format!("  {}", pad_display(service, width)),
                t::label_style(),
            ));
        }
        lines.push(Line::from(row));
    }

    if omitted > 0 {
        lines.push(Line::from(Span::styled(
            format!("… +{omitted} more"),
            t::label_style(),
        )));
    } else if total_ports == 0 {
        lines.push(Line::from(Span::styled(
            "  (no listening ports)",
            t::label_style(),
        )));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

/// Draw the CONNECTIONS block (header + per-state counts).
///
/// Mirrors glances' `connections` plugin layout:
/// ```text
/// CONNECTIONS     20
/// ESTABLISHED      5
/// LISTEN          12
/// ```
pub(crate) fn connections_block(frame: &mut Frame, area: Rect, snapshot: &Value) {
    let conns = snapshot
        .get("connections")
        .and_then(|c| c.get("connections"))
        .and_then(|c| c.as_object())
        .cloned()
        .unwrap_or_default();
    let total = snapshot
        .get("connections")
        .and_then(|c| c.get("total"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);

    // BTreeMap for deterministic, alphabetical state ordering.
    let mut states: std::collections::BTreeMap<&String, &Value> = conns.iter().collect();

    let mut lines: Vec<Line> = Vec::new();
    // Leading blank line: consistent with the other sidebar blocks.
    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled(
            format!("{:<width$}", "CONNECTIONS", width = 16),
            t::title_style(),
        ),
        Span::styled(format!("{total:>5}"), t::default_style()),
    ]));

    let max_rows = area.height.saturating_sub(1) as usize;
    for (i, (state, count)) in states.iter().enumerate() {
        if i >= max_rows {
            break;
        }
        let n = count.as_u64().unwrap_or(0);
        // Color the headline states: ESTABLISHED green, LISTEN blue,
        // anything wait/close-related (TIME_WAIT, CLOSE_WAIT, …) yellow.
        let color = if state.as_str() == "ESTABLISHED" {
            Color::Green
        } else if state.as_str() == "LISTEN" {
            Color::Blue
        } else if state.as_str().ends_with("WAIT")
            || state.as_str().ends_with("CLOSE")
            || state.as_str() == "CLOSE_WAIT"
        {
            Color::Yellow
        } else {
            Color::White
        };
        lines.push(Line::from(vec![
            Span::styled(format!("{:<width$}", state, width = 16), t::default_style()),
            Span::styled(format!("{n:>5}"), Style::default().fg(color)),
        ]));
    }

    let _ = &mut states; // silence unused-mut on platforms without /proc
    if conns.is_empty() {
        lines.push(Line::from(Span::styled(
            "  (no connections)",
            t::label_style(),
        )));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

/// Draw the DISK I/O block (header + per-disk rows).
///
/// ```text
/// DISK I/O    Read/s  Write/s
/// nvme0n1     12.3Kb  45.6Kb
/// ```
pub(crate) fn diskio_block(frame: &mut Frame, area: Rect, snapshot: &Value) {
    let disks = snapshot
        .get("diskio")
        .and_then(|d| d.get("disks"))
        .and_then(|d| d.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let name_w = 12usize;

    let mut lines: Vec<Line> = Vec::new();
    // Leading blank line gives the block visual breathing room within its
    // allocated area (the inter-block spacing only separates the rects).
    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled(
            format!("{:<width$}", "DISK I/O", width = name_w),
            t::title_style(),
        ),
        Span::styled(format!("{:>9}", "Read/s"), t::label_style()),
        Span::styled(format!("{:>9}", "Write/s"), t::label_style()),
    ]));

    for disk in disks {
        let name = disk
            .get("disk_name")
            .and_then(|v| v.as_str())
            .unwrap_or("?");
        // Truncate long device names (e.g. /dev/nvme0n1p2) so Read/Write
        // columns always start at the same x position for every row.
        let display_name = truncate_str(name, name_w);
        let r_rate = disk
            .get("read_bytes_per_sec")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let w_rate = disk
            .get("written_bytes_per_sec")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let r_color = color_for_rate(r_rate);
        let w_color = color_for_rate(w_rate);
        lines.push(Line::from(vec![
            Span::styled(pad_display(&display_name, name_w), t::default_style()),
            Span::styled(
                format!("{:>9}", fmt::format_rate(r_rate)),
                Style::default().fg(r_color),
            ),
            Span::styled(
                format!("{:>9}", fmt::format_rate(w_rate)),
                Style::default().fg(w_color),
            ),
        ]));
    }

    if disks.is_empty() {
        lines.push(Line::from(Span::styled("  (no disks)", t::label_style())));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

/// Draw the FILE SYS block (header + per-mount rows).
///
/// ```text
/// FILE SYS      Used  Total
/// /             58.8%  3.6T
/// ```
pub(crate) fn fs_block(frame: &mut Frame, area: Rect, snapshot: &Value) {
    let filesystems = snapshot
        .get("fs")
        .and_then(|f| f.get("filesystems"))
        .and_then(|f| f.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    // Column budget: name 12 + Used 8 + Total 8 + pct 6 = 34, exactly the
    // maximum left-sidebar width, so the percent column never overflows
    // into the process table. Long mount points (docker overlayfs bind
    // mounts) are truncated with `…` inside the name column.
    let name_w = 12usize;

    let mut lines: Vec<Line> = Vec::new();
    // Leading blank line gives the block visual breathing room within its
    // allocated area (the inter-block spacing only separates the rects).
    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled(
            format!("{:<width$}", "FILE SYS", width = name_w),
            t::title_style(),
        ),
        Span::styled(format!("{:>8}", "Used"), t::label_style()),
        Span::styled(format!("{:>8}", "Total"), t::label_style()),
    ]));

    for fs in filesystems {
        let mnt = fs
            .get("mount_point")
            .and_then(|v| v.as_str())
            .unwrap_or("?");
        let used = fs.get("used").and_then(|v| v.as_u64()).unwrap_or(0);
        let size = fs.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
        let pct = fs.get("percent").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let color = t::color_for_percent(pct);
        // Truncate long mount points (docker overlayfs bind mounts) so the
        // Used/Total/pct columns always start at a fixed x and the row
        // never overflows the sidebar into the process table.
        let display_mnt = truncate_str(mnt, name_w);
        lines.push(Line::from(vec![
            Span::styled(format!("{display_mnt:<name_w$}"), t::default_style()),
            Span::styled(
                format!("{:>8}", fmt::format_bytes(used)),
                t::default_style(),
            ),
            Span::styled(
                format!("{:>8}", fmt::format_bytes(size)),
                t::default_style(),
            ),
            Span::styled(format!(" {pct:>4.0}%"), Style::default().fg(color)),
        ]));
    }

    if filesystems.is_empty() {
        lines.push(Line::from(Span::styled(
            "  (no filesystems)",
            t::label_style(),
        )));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

/// Draw the SENSORS block (header + per-sensor rows), optionally with
/// per-sensor temperature sparklines.
///
/// ```text
/// SENSORS           value
/// edge               44°C
/// ```
///
/// When `show_sparklines` is on and `temp_history` carries a series for a
/// sensor's label, a unicode sparkline is appended to that sensor's row
/// (filling the remaining width after the label + value). The sparkline is
/// colored by the sensor's current severity so a rising trend stands out.
pub(crate) fn sensors_block(
    frame: &mut Frame,
    area: Rect,
    snapshot: &Value,
    temp_history: &[(String, Vec<f64>)],
    show_sparklines: bool,
) {
    let sensors = snapshot
        .get("sensors")
        .and_then(|s| s.get("sensors"))
        .and_then(|s| s.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let name_w = 16usize;
    let value_w = 9usize;

    let mut lines: Vec<Line> = Vec::new();
    // Leading blank line gives the block visual breathing room within its
    // allocated area (the inter-block spacing only separates the rects).
    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled(
            format!("{:<width$}", "SENSORS", width = name_w),
            t::title_style(),
        ),
        Span::styled(
            format!("{:>width$}", "value", width = value_w),
            t::label_style(),
        ),
    ]));

    // Width left for a sparkline after the label + value columns. One
    // column is always reserved as a gap so the sparkline never touches
    // the temperature value ("50°C▁█▁…" → "50°C ▁█▁…").
    let used = name_w + value_w;
    let spark_w = (area.width as usize).saturating_sub(used + 1);

    for sensor in sensors {
        let label = sensor.get("label").and_then(|v| v.as_str()).unwrap_or("?");
        let value = sensor.get("value").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let unit = sensor.get("unit").and_then(|v| v.as_str()).unwrap_or("C");
        // Temperature coloring: < 50 green, < 70 blue, < 80 magenta, >= 80 red.
        let color = color_for_temperature(value);
        let temp_str = if unit == "C" {
            format!("{value:.0}°C")
        } else {
            format!("{value:.0}{unit}")
        };
        let mut spans = vec![
            Span::styled(pad_display(label, name_w), t::default_style()),
            Span::styled(format!("{temp_str:>value_w$}"), Style::default().fg(color)),
        ];
        // Append a temperature trend sparkline when enabled and history is
        // available. Requires at least 4 columns to be legible.
        if show_sparklines
            && spark_w >= 4
            && let Some((_, hist)) = temp_history.iter().find(|(l, _)| l == label)
            && !hist.is_empty()
        {
            // A minimum 10-unit domain span keeps a ±1° wobble from
            // rendering as a full-scale zigzag.
            let spark = fmt::sparkline_min_span(hist, spark_w, 10.0);
            spans.push(Span::raw(" "));
            spans.push(Span::styled(spark, Style::default().fg(color)));
        }
        lines.push(Line::from(spans));
    }

    if sensors.is_empty() {
        lines.push(Line::from(Span::styled("  (no sensors)", t::label_style())));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

/// Draw the WIFI block (header + per-interface rows).
///
/// Mirrors glances' `wifi` plugin layout:
/// ```text
/// WIFI       SSID          Signal  Bitrate
/// wlp14s0    CoffeeNet      -37dBm  72.0 MBit/s
/// ```
/// Signal strength is colored by quality: ≥ -50 dBm green (excellent),
/// -50 to -65 blue (good), -65 to -75 magenta (fair), < -75 red (weak).
pub(crate) fn wifi_block(frame: &mut Frame, area: Rect, snapshot: &Value) {
    let wifi = snapshot
        .get("wifi")
        .and_then(|w| w.get("wifi"))
        .and_then(|w| w.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let iface_w = 10usize;
    let ssid_w = 16usize;

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled(
            format!("{:<width$}", "WIFI", width = iface_w),
            t::title_style(),
        ),
        Span::styled(
            format!("{:<width$}", "SSID", width = ssid_w),
            t::label_style(),
        ),
        Span::styled(format!("{:>8}", "Signal"), t::label_style()),
        Span::styled(format!("{:>13}", "Bitrate"), t::label_style()),
    ]));

    let max_rows = area.height.saturating_sub(2) as usize;
    for (i, w) in wifi.iter().enumerate() {
        if i >= max_rows {
            break;
        }
        let iface = w.get("interface").and_then(|v| v.as_str()).unwrap_or("?");
        let ssid = w.get("ssid").and_then(|v| v.as_str()).unwrap_or("");
        let signal = w.get("signal_dbm").and_then(|v| v.as_i64());
        let bitrate = w.get("bitrate").and_then(|v| v.as_str()).unwrap_or("");

        let (signal_str, color) = match signal {
            Some(dbm) => {
                let color = if dbm >= -50 {
                    Color::Green
                } else if dbm >= -65 {
                    Color::Blue
                } else if dbm >= -75 {
                    Color::Magenta
                } else {
                    Color::Red
                };
                (format!("{dbm}dBm"), color)
            }
            None => (
                "--".to_string(),
                t::label_style().fg.unwrap_or(Color::DarkGray),
            ),
        };

        lines.push(Line::from(vec![
            Span::styled(format!("{iface:<iface_w$}"), t::default_style()),
            Span::styled(pad_display(ssid, ssid_w), t::default_style()),
            Span::styled(format!("{signal_str:>8}"), Style::default().fg(color)),
            Span::styled(format!("{bitrate:>13}"), t::default_style()),
        ]));
    }

    if wifi.is_empty() {
        lines.push(Line::from(Span::styled("  (no wifi)", t::label_style())));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

/// Draw the IRQ block (header + per-IRQ rows).
///
/// Mirrors glances' `irq` plugin layout, sorted by interrupts/sec
/// descending (the plugin already sorts):
/// ```text
/// IRQ        /s   Total  Name
/// 0        100.0  123456  timer
/// ```
pub(crate) fn irq_block(frame: &mut Frame, area: Rect, snapshot: &Value) {
    let irqs = snapshot
        .get("irq")
        .and_then(|q| q.get("irqs"))
        .and_then(|q| q.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let irq_w = 6usize;
    let per_sec_w = 8usize;
    let total_w = 10usize;

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled(
            format!("{:<width$}", "IRQ", width = irq_w),
            t::title_style(),
        ),
        Span::styled(
            format!("{:>width$}", "/s", width = per_sec_w),
            t::label_style(),
        ),
        Span::styled(
            format!("{:>width$}", "Total", width = total_w),
            t::label_style(),
        ),
        Span::styled("  Name", t::label_style()),
    ]));

    let max_rows = area.height.saturating_sub(2) as usize;
    for (i, q) in irqs.iter().enumerate() {
        if i >= max_rows {
            break;
        }
        let irq = q.get("irq").and_then(|v| v.as_str()).unwrap_or("?");
        let name = q.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let total = q.get("total").and_then(|v| v.as_u64()).unwrap_or(0);
        let per_sec = q.get("per_sec").and_then(|v| v.as_f64()).unwrap_or(0.0);

        // Color by rate: > 1000/s red, > 100/s magenta, > 10/s blue, else green.
        let color = if per_sec >= 1000.0 {
            Color::Red
        } else if per_sec >= 100.0 {
            Color::Magenta
        } else if per_sec >= 10.0 {
            Color::Blue
        } else {
            Color::Green
        };

        let name_display = truncate_str(
            name,
            (area.width as usize).saturating_sub(irq_w + per_sec_w + total_w + 2),
        );
        lines.push(Line::from(vec![
            Span::styled(format!("{irq:<irq_w$}"), t::default_style()),
            Span::styled(
                format!("{:>width$}", fmt::auto_unit(per_sec), width = per_sec_w),
                Style::default().fg(color),
            ),
            Span::styled(
                format!("{:>width$}", fmt::auto_unit(total as f64), width = total_w),
                t::default_style(),
            ),
            Span::styled(format!("  {name_display}"), t::default_style()),
        ]));
    }

    if irqs.is_empty() {
        lines.push(Line::from(Span::styled(
            "  (no interrupts)",
            t::label_style(),
        )));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

/// Draw the SMART disk-health block (header + per-device rows).
///
/// Mirrors glances' `smart` plugin layout:
/// ```text
/// SMART        Temp  Health  PowerOn
/// /dev/sda      35  PASSED   12345h
/// /dev/nvme0n1  40  PASSED    5000h
/// ```
///
/// Health is colored: PASSED = green, FAILED = red. Temperature is colored
/// by the standard glances thresholds.
pub(crate) fn smart_block(frame: &mut Frame, area: Rect, snapshot: &Value) {
    let disks = snapshot
        .get("smart")
        .and_then(|s| s.get("smart"))
        .and_then(|s| s.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let dev_w = 14usize;
    let temp_w = 5usize;
    let health_w = 8usize;

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled(
            format!("{:<width$}", "SMART", width = dev_w),
            t::title_style(),
        ),
        Span::styled(
            format!("{:>width$}", "Temp", width = temp_w),
            t::label_style(),
        ),
        Span::styled(
            format!("{:>width$}", "Health", width = health_w),
            t::label_style(),
        ),
        Span::styled(
            format!("  {:<width$}", "PowerOn", width = 8),
            t::label_style(),
        ),
    ]));

    let max_rows = area.height.saturating_sub(2) as usize;
    for (i, disk) in disks.iter().enumerate() {
        if i >= max_rows {
            break;
        }
        let device = disk.get("device").and_then(|v| v.as_str()).unwrap_or("?");
        let model = disk.get("model").and_then(|v| v.as_str()).unwrap_or("");
        let temperature = disk
            .get("temperature")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let health = disk.get("health").and_then(|v| v.as_str()).unwrap_or("?");
        let power_on_hours = disk
            .get("power_on_hours")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);

        // Color: PASSED = green, FAILED = red, anything else = default.
        let health_color = match health {
            "PASSED" => Color::Green,
            "FAILED" => Color::Red,
            _ => Color::White,
        };
        let temp_color = color_for_temperature(temperature as f64);

        // Device name (truncated to fit), with model shown on the same line
        // when space allows.
        let dev_display = truncate_str(device, dev_w - 1);
        let model_display = truncate_str(model, 10);

        lines.push(Line::from(vec![
            Span::styled(format!("{dev_display:<dev_w$}"), t::default_style()),
            Span::styled(
                format!("{:>width$}", format!("{temperature}C"), width = temp_w),
                Style::default().fg(temp_color),
            ),
            Span::styled(
                format!("{health:>health_w$}"),
                Style::default().fg(health_color),
            ),
            Span::styled(
                format!("  {model_display} {power_on_hours}h"),
                t::default_style(),
            ),
        ]));
    }

    if disks.is_empty() {
        lines.push(Line::from(Span::styled(
            "  (no smartctl / no disks)",
            t::label_style(),
        )));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

/// Draw the RAID status block (header + per-array rows).
///
/// Mirrors glances' `raid` plugin layout:
/// ```text
/// RAID     Level  Sync
/// md0        1    100%
/// md1        5     0.0%
/// ```
///
/// Sync percentage is colored: 100% = green, <100% = yellow (resyncing).
/// Array state is colored: active = green, inactive = red.
pub(crate) fn raid_block(frame: &mut Frame, area: Rect, snapshot: &Value) {
    let arrays = snapshot
        .get("raid")
        .and_then(|r| r.get("raid"))
        .and_then(|r| r.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let name_w = 8usize;
    let level_w = 6usize;
    let sync_w = 7usize;

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled(
            format!("{:<width$}", "RAID", width = name_w),
            t::title_style(),
        ),
        Span::styled(
            format!("{:>width$}", "Level", width = level_w),
            t::label_style(),
        ),
        Span::styled(
            format!("{:>width$}", "Sync", width = sync_w),
            t::label_style(),
        ),
        Span::styled("  Devices", t::label_style()),
    ]));

    let max_rows = area.height.saturating_sub(2) as usize;
    for (i, arr) in arrays.iter().enumerate() {
        if i >= max_rows {
            break;
        }
        let name = arr.get("name").and_then(|v| v.as_str()).unwrap_or("?");
        let level = arr.get("level").and_then(|v| v.as_str()).unwrap_or("?");
        let state = arr.get("state").and_then(|v| v.as_str()).unwrap_or("?");
        let sync = arr.get("sync").and_then(|v| v.as_str()).unwrap_or("?");

        let state_color = if state == "active" {
            Color::Green
        } else {
            Color::Red
        };

        // Sync color: 100% = green, anything else = yellow (resyncing).
        let sync_color = if sync == "100%" {
            Color::Green
        } else {
            Color::Yellow
        };

        // Device summary: "2/2 up" (up count / total count).
        let devices = arr.get("devices").and_then(|d| d.as_array());
        let (up_count, total_count) = if let Some(devs) = devices {
            let total = devs.len();
            let up = devs
                .iter()
                .filter(|d| {
                    d.get("state")
                        .and_then(|v| v.as_str())
                        .is_some_and(|s| s == "up")
                })
                .count();
            (up, total)
        } else {
            (0, 0)
        };

        lines.push(Line::from(vec![
            Span::styled(pad_display(name, name_w), t::default_style()),
            Span::styled(format!("{level:>level_w$}"), t::default_style()),
            Span::styled(format!("{sync:>sync_w$}"), Style::default().fg(sync_color)),
            Span::styled(
                format!("  {up_count}/{total_count} {state}"),
                Style::default().fg(state_color),
            ),
        ]));
    }

    if arrays.is_empty() {
        lines.push(Line::from(Span::styled(
            "  (no RAID arrays)",
            t::label_style(),
        )));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

/// Draw the FOLDERS block (header + per-folder size rows).
///
/// Mirrors glances' `folders` plugin layout:
/// ```text
/// FOLDERS         Size
/// /var/log      1.2GB
/// /tmp           45MB
/// ```
pub(crate) fn folders_block(frame: &mut Frame, area: Rect, snapshot: &Value) {
    let folders = snapshot
        .get("folders")
        .and_then(|f| f.get("folders"))
        .and_then(|f| f.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let path_w = (area.width as usize).saturating_sub(10).clamp(6, 20);
    let size_w = 8usize;

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled(
            format!("{:<width$}", "FOLDERS", width = path_w),
            t::title_style(),
        ),
        Span::styled(
            format!("{:>width$}", "Size", width = size_w),
            t::label_style(),
        ),
    ]));

    let max_rows = area.height.saturating_sub(2) as usize;
    for (i, f) in folders.iter().enumerate() {
        if i >= max_rows {
            break;
        }
        let path = f.get("path").and_then(|v| v.as_str()).unwrap_or("?");
        let size = f.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
        lines.push(Line::from(vec![
            Span::styled(
                pad_display(path, path_w.saturating_sub(1)),
                t::default_style(),
            ),
            Span::styled(
                format!("{:>width$}", fmt::format_bytes(size), width = size_w),
                t::default_style(),
            ),
        ]));
    }

    if folders.is_empty() {
        lines.push(Line::from(Span::styled("  (no folders)", t::label_style())));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

/// Draw the AMPS (Application Monitors) block (header + per-pattern rows).
///
/// Mirrors glances' `amps` plugin layout, showing aggregate count, CPU%,
/// and memory for each configured process-name pattern:
/// ```text
/// AMPS       Count  CPU%  MEM
/// nginx          4   2.3  118M
/// docker         2   0.5  512M
/// ```
pub(crate) fn amps_block(frame: &mut Frame, area: Rect, snapshot: &Value) {
    let amps = snapshot
        .get("amps")
        .and_then(|a| a.get("amps"))
        .and_then(|a| a.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let name_w = (area.width as usize).saturating_sub(28).clamp(6, 16);
    let count_w = 5usize;
    let cpu_w = 7usize;
    let mem_w = 9usize;

    let mut lines: Vec<Line> = Vec::new();
    // Leading blank line: consistent with the sidebar blocks' spacing.
    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled(
            format!("{:<width$}", "AMPS", width = name_w),
            t::title_style(),
        ),
        Span::styled(
            format!("{:>width$}", "Count", width = count_w),
            t::label_style(),
        ),
        Span::styled(
            format!("{:>width$}", "CPU%", width = cpu_w),
            t::label_style(),
        ),
        Span::styled(
            format!("{:>width$}", "MEM", width = mem_w),
            t::label_style(),
        ),
    ]));

    let max_rows = area.height.saturating_sub(1) as usize;
    for (i, a) in amps.iter().enumerate() {
        if i >= max_rows {
            break;
        }
        let name = a.get("name").and_then(|v| v.as_str()).unwrap_or("?");
        let count = a.get("count").and_then(|v| v.as_u64()).unwrap_or(0);
        let cpu = a.get("cpu_percent").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let memory = a.get("memory").and_then(|v| v.as_u64()).unwrap_or(0);

        let cpu_color = t::color_for_percent(cpu);
        lines.push(Line::from(vec![
            Span::styled(pad_display(name, name_w - 1), t::default_style()),
            Span::styled(format!("{count:>count_w$}"), t::default_style()),
            Span::styled(format!("{cpu:>cpu_w$.1}%"), Style::default().fg(cpu_color)),
            Span::styled(
                format!("{:>width$}", fmt::format_bytes(memory), width = mem_w),
                t::default_style(),
            ),
        ]));
    }

    if amps.is_empty() {
        lines.push(Line::from(Span::styled("  (no amps)", t::label_style())));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

/// Draw the NOW block (current time).
pub(crate) fn now_block(frame: &mut Frame, area: Rect, _snapshot: &Value) {
    let now = chrono::Local::now();
    let time_str = now.format("%Y-%m-%d %H:%M:%S").to_string();
    // Leading blank line for visual breathing room, matching the other
    // left-sidebar blocks. The NOW block is allocated 2 lines (blank +
    // time) so both render; if a future layout shrinks it to 1 line, the
    // Paragraph renders top-down and the blank line clips first.
    let lines = vec![
        Line::from(""),
        Line::from(Span::styled(time_str, t::default_style())),
    ];
    frame.render_widget(Paragraph::new(lines), area);
}

// -----------------------------------------------------------------------
// Region 3b: Right sidebar
// -----------------------------------------------------------------------

/// Draw the CONTAINERS (Docker) block (header + per-container rows).
///
/// Mirrors glances' `docker` plugin layout (running containers only;
/// exited ones are filtered upstream):
/// ```text
/// DOCKER    Name            Status        Uptime  CPU%  MEM        Rx       Tx       Ports
/// llm-api   Up 57m (health) 57m          0.0%    470M/59G  1.2Kb    0.8Kb    8011→8000
/// ```
pub(crate) fn containers_block(frame: &mut Frame, area: Rect, snapshot: &Value) {
    let containers = snapshot
        .get("containers")
        .and_then(|c| c.get("containers"))
        .and_then(|c| c.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    // Column widths. status_w is wide enough to hold Docker's full status
    // string including a "(healthy)"/"(unhealthy)" suffix (e.g.
    // "Up 57 minutes (healthy)" = 23 chars) so the health indicator is not
    // truncated off. mem_w fits "used / limit" at auto_unit's widest
    // (e.g. "470M / 59.0G" = 12). Right-aligned numeric columns get an
    // extra separating space so a full column ("100.0%") never touches
    // the next column's value.
    let name_w = 14usize;
    let status_w = 23usize;
    let uptime_w = 6usize;
    let cpu_w = 6usize;
    let mem_w = 13usize;
    let memp_w = 6usize;
    // Rx/Tx carry an explicit "/s" suffix (the only rate values that do —
    // the network/disk blocks imply the rate via their column header).
    let rx_w = 9usize;
    let tx_w = 9usize;
    let sep = Span::raw(" ");
    // Two-space separator used between right-aligned numeric columns so
    // adjacent values never visually touch.
    let sep2 = Span::raw("  ");

    let mut lines: Vec<Line> = Vec::new();
    // Header
    lines.push(Line::from(vec![
        Span::styled(
            format!("{:<width$}", "DOCKER", width = name_w),
            t::title_style(),
        ),
        sep.clone(),
        Span::styled(
            format!("{:<width$}", "Status", width = status_w),
            t::label_style(),
        ),
        sep.clone(),
        Span::styled(
            format!("{:<width$}", "Uptime", width = uptime_w),
            t::label_style(),
        ),
        sep2.clone(),
        Span::styled(
            format!("{:>width$}", "CPU%", width = cpu_w),
            t::label_style(),
        ),
        sep2.clone(),
        Span::styled(
            format!("{:>width$}", "MEM", width = mem_w),
            t::label_style(),
        ),
        sep2.clone(),
        Span::styled(
            format!("{:>width$}", "MEM%", width = memp_w),
            t::label_style(),
        ),
        sep.clone(),
        Span::styled(
            format!("{:>width$}", "Rx/s", width = rx_w),
            t::label_style(),
        ),
        sep.clone(),
        Span::styled(
            format!("{:>width$}", "Tx/s", width = tx_w),
            t::label_style(),
        ),
        // Extra space before Ports (matches the data-row separator).
        Span::raw("  "),
        Span::styled("Ports", t::label_style()),
    ]));

    // The layout reserves the last row as breathing room before TASKS.
    let max_rows = area.height.saturating_sub(2) as usize;
    for c in containers.iter().take(max_rows) {
        let name = c.get("name").and_then(|v| v.as_str()).unwrap_or("?");
        let state = c.get("state").and_then(|v| v.as_str()).unwrap_or("");
        let status = c.get("status").and_then(|v| v.as_str()).unwrap_or("");
        let uptime = c.get("uptime").and_then(|v| v.as_u64()).unwrap_or(0);
        let cpu = c.get("cpu_percent").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let mem_usage = c.get("memory_usage").and_then(|v| v.as_u64()).unwrap_or(0);
        let mem_limit = c.get("memory_limit").and_then(|v| v.as_u64()).unwrap_or(0);
        // Older snapshots (a remote --client source running an older
        // server) lack the derived fields — compute the percent locally
        // and treat the limit as informational.
        let mem_percent = c
            .get("memory_percent")
            .and_then(|v| v.as_f64())
            .or_else(|| (mem_limit > 0).then_some(mem_usage as f64 / mem_limit as f64 * 100.0));
        let mem_limited = c
            .get("memory_limited")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let rx_per_sec = c.get("rx_per_sec").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let tx_per_sec = c.get("tx_per_sec").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let ports = c.get("ports").and_then(|v| v.as_str()).unwrap_or("");

        let (status_str, color) = status_display(state);
        // Status text: prefer Docker's own status string (e.g.
        // "Up 57 minutes (healthy)") so health indicators are preserved;
        // fall back to the state label when Docker gives none.
        let status_text = if status.is_empty() {
            status_str
        } else {
            status
        };
        // A "(unhealthy)" suffix overrides the running-green color with red
        // so a failing healthcheck is visible at a glance.
        let status_color = if status.to_ascii_lowercase().contains("unhealthy") {
            Color::Red
        } else {
            color
        };
        // "used / limit" only when a real cgroup limit is set; an
        // unconstrained container shows bare usage (its reported "limit"
        // is just the host's RAM).
        let mem_str = if mem_limited {
            format!(
                "{} / {}",
                fmt::format_bytes(mem_usage),
                fmt::format_bytes(mem_limit)
            )
        } else if mem_usage > 0 {
            fmt::format_bytes(mem_usage)
        } else {
            "-".to_string()
        };
        // MEM% vs the cgroup limit is an OOM-kill risk gauge → hot
        // ladder. Percent-of-host (no limit) is informational → plain.
        let (memp_str, memp_color) = match mem_percent {
            Some(p) if mem_limited => (format!("{p:.1}%"), t::color_for_percent(p)),
            Some(p) => (
                format!("{p:.1}%"),
                t::default_style().fg.unwrap_or(Color::Gray),
            ),
            None => ("-".to_string(), Color::DarkGray),
        };
        // Bound CPU% to the column width: <100 → one decimal, else none, so
        // multi-core containers (cpu% > 100) never overflow the CPU column.
        let cpu_str = if cpu < 100.0 {
            format!("{cpu:.1}%")
        } else {
            format!("{cpu:.0}%")
        };
        let cpu_color = if is_running_state(state) {
            t::color_for_percent(cpu)
        } else {
            Color::DarkGray
        };
        // Uptime: prefer Docker's status-string uptime (time since start);
        // fall back to the created-timestamp uptime when it can't be parsed.
        let uptime_str = {
            let parsed = parse_docker_uptime(status);
            if parsed.is_empty() {
                format_uptime_short(uptime)
            } else {
                parsed
            }
        };

        lines.push(Line::from(vec![
            Span::styled(pad_display(name, name_w), Style::default().fg(status_color)),
            sep.clone(),
            Span::styled(
                format!(
                    "{:<width$}",
                    truncate_str(status_text, status_w),
                    width = status_w
                ),
                Style::default().fg(status_color),
            ),
            sep.clone(),
            Span::styled(format!("{uptime_str:<uptime_w$}"), t::default_style()),
            sep2.clone(),
            Span::styled(
                format!("{:>width$}", truncate_str(&cpu_str, cpu_w), width = cpu_w),
                Style::default().fg(cpu_color),
            ),
            sep2.clone(),
            Span::styled(
                format!("{:>width$}", truncate_str(&mem_str, mem_w), width = mem_w),
                t::default_style(),
            ),
            sep2.clone(),
            Span::styled(
                format!(
                    "{:>width$}",
                    truncate_str(&memp_str, memp_w),
                    width = memp_w
                ),
                Style::default().fg(memp_color),
            ),
            sep.clone(),
            Span::styled(
                format!(
                    "{:>width$}",
                    fmt::format_rate_per_sec(rx_per_sec),
                    width = rx_w
                ),
                t::default_style(),
            ),
            sep.clone(),
            Span::styled(
                format!(
                    "{:>width$}",
                    fmt::format_rate_per_sec(tx_per_sec),
                    width = tx_w
                ),
                t::default_style(),
            ),
            // Extra space before Ports so it visually separates from the Tx
            // rate column (two spaces instead of one).
            Span::raw("  "),
            Span::styled(ports.to_string(), t::default_style()),
        ]));
    }

    if containers.is_empty() {
        lines.push(Line::from(Span::styled(
            "  (no containers)",
            t::label_style(),
        )));
    }

    frame.render_widget(Paragraph::new(lines), area);
}
