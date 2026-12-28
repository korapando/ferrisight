//! The process list, its tree form, and the detail pane for one row.

use super::prelude::*;

/// A whole number from a process row, or a dash where the system the row comes
/// from doesn't tell.
fn number_or_dash(p: &Value, key: &str) -> String {
    let number = p.get(key).and_then(Value::as_i64);
    number.map_or_else(|| "-".to_string(), |n| n.to_string())
}

/// Draw the process detail pane (`Enter`): identity, full command line,
/// CPU stats with a braille history graph, memory, I/O, and GPU usage for
/// the selected process. j/k browse without closing; `x` kills.
pub(crate) fn detail_pane(frame: &mut Frame, snapshot: &Value, state: &TuiState) {
    let Some(pid) = &state.detail_pid else { return };
    let area = frame.area();
    let pop_w = area.width.saturating_sub(10).clamp(50, 90);
    let pop_h = 17u16.min(area.height.saturating_sub(2));
    if pop_h < 8 {
        return;
    }
    let x = area.x + (area.width - pop_w) / 2;
    let y = area.y + (area.height - pop_h) / 2;
    let popup = Rect::new(x, y, pop_w, pop_h);
    frame.render_widget(Clear, popup);

    // Find the process entry in the (possibly scrubbed) snapshot.
    let entry = snapshot
        .get("processcount")
        .and_then(|pc| pc.get("processes"))
        .and_then(|v| v.as_array())
        .and_then(|arr| {
            arr.iter()
                .find(|p| p.get("pid").and_then(|v| v.as_str()) == Some(pid.as_str()))
        });

    let name = entry
        .and_then(|p| p.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or("(exited)");
    let block = Block::default()
        .borders(Borders::ALL)
        .title(format!(" {name} · pid {pid} — j/k browse · x kill · Esc "))
        .title_style(t::title_style())
        .border_style(t::focus_border_style());
    let inner_w = pop_w.saturating_sub(4) as usize;

    let mut lines: Vec<Line> = Vec::new();
    let Some(p) = entry else {
        lines.push(Line::from(Span::styled(
            "  process not present in this snapshot",
            t::label_style(),
        )));
        frame.render_widget(Paragraph::new(lines).block(block), popup);
        return;
    };

    let sget = |k: &str| p.get(k).and_then(|v| v.as_str()).unwrap_or("?");
    let fget = |k: &str| p.get(k).and_then(|v| v.as_f64()).unwrap_or(0.0);
    let uget = |k: &str| p.get(k).and_then(|v| v.as_u64()).unwrap_or(0);

    // Identity row.
    let status = sget("status");
    let status_word = match status {
        "R" => "running",
        "S" => "sleeping",
        "D" => "disk sleep (!)",
        "Z" => "zombie (!)",
        "T" => "stopped",
        _ => status,
    };
    let started = chrono::Local::now() - chrono::Duration::seconds(uget("time") as i64);
    lines.push(Line::from(vec![
        Span::styled("  user ", t::label_style()),
        Span::styled(sget("user").to_string(), t::default_style()),
        Span::styled("   status ", t::label_style()),
        Span::styled(
            status_word.to_string(),
            status_style(status, t::default_style()),
        ),
        Span::styled("   nice ", t::label_style()),
        Span::styled(number_or_dash(p, "nice"), t::default_style()),
        Span::styled("   threads ", t::label_style()),
        Span::styled(number_or_dash(p, "num_threads"), t::default_style()),
        Span::styled("   up ", t::label_style()),
        Span::styled(fmt::format_uptime(uget("time")), t::default_style()),
        Span::styled(
            format!("  (since {})", started.format("%H:%M:%S")),
            t::label_style(),
        ),
    ]));
    lines.push(Line::from(""));

    // Full command line, wrapped over up to 3 rows.
    let cmdline = sget("cmdline");
    let cmd = if cmdline.is_empty() { name } else { cmdline };
    let chars: Vec<char> = cmd.chars().collect();
    for (i, chunk) in chars.chunks(inner_w.max(1)).take(3).enumerate() {
        let prefix = if i == 0 { "  " } else { "    " };
        let row: String = chunk.iter().collect();
        lines.push(Line::from(vec![
            Span::raw(prefix.to_string()),
            Span::styled(row, t::default_style()),
        ]));
    }
    lines.push(Line::from(""));

    // CPU line + braille history graph.
    let cpu = fget("cpu_percent");
    lines.push(Line::from(vec![
        Span::styled("  CPU ", t::label_style()),
        Span::styled(
            format!("{cpu:.1}%"),
            Style::default().fg(t::color_for_percent(cpu)),
        ),
        Span::styled("   mean ", t::label_style()),
        Span::styled(format!("{:.1}%", fget("cpu_mean")), t::default_style()),
        Span::styled("   min ", t::label_style()),
        Span::styled(format!("{:.1}%", fget("cpu_min")), t::default_style()),
        Span::styled("   max ", t::label_style()),
        Span::styled(format!("{:.1}%", fget("cpu_max")), t::default_style()),
        Span::styled("   cpu time ", t::label_style()),
        Span::styled(fmt::format_uptime(uget("cpu_time")), t::default_style()),
    ]));
    let graph_w = inner_w.saturating_sub(2);
    if !state.detail_history.is_empty() && graph_w >= 10 {
        let cells = graph::braille_area_cells(&state.detail_history, graph_w, 3, 0.0, 100.0);
        for row in &cells {
            let mut spans: Vec<Span> = vec![Span::raw("  ")];
            for (ch, v) in row {
                let color = if *v <= 0.0 {
                    t::current_theme().separator
                } else {
                    t::color_for_percent(*v)
                };
                spans.push(Span::styled(ch.to_string(), Style::default().fg(color)));
            }
            lines.push(Line::from(spans));
        }
    }
    lines.push(Line::from(""));

    // Memory + IO + GPU.
    lines.push(Line::from(vec![
        Span::styled("  MEM ", t::label_style()),
        Span::styled(
            format!("{:.1}%", fget("memory_percent")),
            Style::default().fg(t::color_for_percent(fget("memory_percent"))),
        ),
        Span::styled("   res ", t::label_style()),
        Span::styled(fmt::format_bytes(uget("memory")), t::default_style()),
        Span::styled("   virt ", t::label_style()),
        Span::styled(
            fmt::format_bytes(uget("virtual_memory")),
            t::default_style(),
        ),
    ]));
    let mut io_line = vec![
        Span::styled("  IO  ", t::label_style()),
        Span::styled("read ", t::label_style()),
        Span::styled(
            format!("{}/s", fmt::format_rate(fget("io_read_per_sec"))),
            t::default_style(),
        ),
        Span::styled("   write ", t::label_style()),
        Span::styled(
            format!("{}/s", fmt::format_rate(fget("io_write_per_sec"))),
            t::default_style(),
        ),
        Span::styled("   total r ", t::label_style()),
        Span::styled(fmt::format_bytes(uget("io_read")), t::default_style()),
        Span::styled(" w ", t::label_style()),
        Span::styled(fmt::format_bytes(uget("io_write")), t::default_style()),
    ];
    // GPU usage (compute context), when present.
    if let Some(gp) = snapshot
        .get("gpu")
        .and_then(|g| g.get("gpu_processes"))
        .and_then(|v| v.as_array())
        .and_then(|arr| {
            arr.iter()
                .find(|e| e.get("pid").and_then(|v| v.as_str()) == Some(pid.as_str()))
        })
    {
        let vram = gp.get("gpu_memory").and_then(|v| v.as_u64()).unwrap_or(0);
        io_line.push(Span::styled("   GPU ", t::label_style()));
        io_line.push(Span::styled(
            format!("{} vram", fmt::format_bytes(vram)),
            Style::default().fg(t::current_theme().careful),
        ));
        if let Some(sm) = gp.get("gpu_util").and_then(|v| v.as_u64()) {
            io_line.push(Span::styled(
                format!(" · sm {sm}%"),
                Style::default().fg(color_for_gpu_activity(sm as f64)),
            ));
        }
    }
    lines.push(Line::from(io_line));

    frame.render_widget(Paragraph::new(lines).block(block), popup);
}

/// Draw the PROCESSCOUNT block (1-2 lines).
///
/// Shows the task summary plus a sort/filter indicator when active.
/// ```text
/// TASKS  342 (running 2, sleeping 280, thread 1200)  sorted by: cpu
/// ```
pub(crate) fn processcount(frame: &mut Frame, area: Rect, snapshot: &Value, state: &TuiState) {
    let total = u64_at(snapshot, "processcount", "total").unwrap_or(0);
    let running = u64_at(snapshot, "processcount", "running").unwrap_or(0);
    let sleeping = u64_at(snapshot, "processcount", "sleeping").unwrap_or(0);
    let other = total.saturating_sub(running + sleeping);

    let mut spans: Vec<Span> = vec![
        Span::styled("TASKS", t::title_style()),
        Span::styled(format!(" {total:>4}"), t::default_style()),
        Span::styled(format!(" {running} run,"), t::default_style()),
        Span::styled(format!(" {sleeping} slp,"), t::default_style()),
        Span::styled(format!(" {other} oth"), t::default_style()),
    ];

    // Sort + refresh-cadence indicators.
    spans.push(Span::styled(
        format!("  sort:{}", state.sort_key.label()),
        t::label_style(),
    ));
    spans.push(Span::styled(
        format!("  every {}s", state.interval_secs),
        t::label_style(),
    ));

    // Filter indicator.
    if let Some(f) = &state.filter
        && !f.is_empty()
    {
        spans.push(Span::styled(format!("  filter:{f}"), t::filter_style()));
    }

    // Follow indicator (`*`).
    if let Some(fpid) = &state.followed_pid {
        spans.push(Span::styled(
            format!("  *following:{fpid}"),
            t::filter_style(),
        ));
    }

    // Paused badge, mirrored here next to the data it freezes.
    if state.paused {
        spans.push(Span::styled(
            "  PAUSED",
            Style::default()
                .fg(t::current_theme().warning)
                .add_modifier(Modifier::BOLD),
        ));
    }

    // Discoverability hint: 35+ bindings hide behind `?`, so say so —
    // dimmed, right after the live indicators.
    spans.push(Span::styled("  (? help)", t::label_style()));

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// Draw the PROCESSLIST table (header + top-N process rows).
///
/// The process list is re-sorted and filtered by the TUI based on
/// [`TuiState`]. The cursor row is highlighted with the SELECTED style
/// (yellow bold). When a process is inline-expanded (`e` key), its child
/// threads render as indented rows beneath it (with `├─`/`└─` connectors).
///
/// The number of process rows shown adapts to the terminal height instead
/// of being fixed: it is the available rect height minus the column header
/// line (the `processcount` summary lives in its own rect above and is
/// already excluded from `area`). This mirrors glances, which fills the
/// process list with as many rows as fit rather than a hardcoded count.
///
/// Column layout matches glances' `layout_header`:
/// ```text
/// CPU%    MEM%  VIRT  RES   PID USER        TIME+  NI  S  IOR/s  IOW/s  COMMAND
/// ```
/// The `IOR/s` / `IOW/s` columns (per-process disk I/O rates) are shown
/// only on wide terminals (the same threshold as VIRT/RES) **and** only
/// when the `V`-key toggle (`show_io_columns`) is on (default). On narrow
/// terminals they are omitted to keep the layout readable; `V` hides them
/// even on wide terminals, reclaiming width for COMMAND.
pub(crate) fn processlist(
    frame: &mut Frame,
    area: Rect,
    snapshot: &Value,
    term_width: u16,
    state: &TuiState,
) {
    let raw = snapshot
        .get("processcount")
        .and_then(|p| p.get("processes"))
        .and_then(|t| t.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    // Re-sort and filter the process list according to TuiState.
    let mut processes = filter_processes(raw, state);
    sort_processes(&mut processes, state.sort_key);

    // Build the flat display-row list: process rows + inline-expanded
    // thread rows (indented with ├─/└─ connectors). Each row knows its
    // source process and whether it is a thread row.
    let rows = build_process_display_rows(&processes, state);

    // pid → (GPU memory bytes, SM util %) for compute-context holders, so
    // LLM servers and friends carry a `gpu:21.3G 87%` badge in the
    // COMMAND column.
    let gpu_mem_by_pid: std::collections::HashMap<&str, (u64, Option<u64>)> = snapshot
        .get("gpu")
        .and_then(|g| g.get("gpu_processes"))
        .and_then(|g| g.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|p| {
                    let pid = p.get("pid").and_then(|v| v.as_str())?;
                    let mem = p.get("gpu_memory").and_then(|v| v.as_u64())?;
                    let util = p.get("gpu_util").and_then(|v| v.as_u64());
                    (mem > 0).then_some((pid, (mem, util)))
                })
                .collect()
        })
        .unwrap_or_default();

    // Adaptive row count: show as many rows as fit in the rect, reserving
    // one line for the column header. Glances sizes its process list the
    // same way rather than capping at a fixed number.
    let max_display = area.height.saturating_sub(1) as usize;

    // Follow mode (`*`): the cursor tracks a PID, not a row index — find
    // where that process landed after this frame's sort/filter.
    let followed_idx = state.followed_pid.as_deref().and_then(|fpid| {
        rows.iter()
            .position(|r| r.process.get("pid").and_then(|v| v.as_str()) == Some(fpid))
    });

    // Clamp the cursor to the full display-row list (not just one page) —
    // the window below scrolls to keep it visible, so every process is
    // reachable with j/k/PgDn/End.
    let total_rows = rows.len();
    let clamped_cursor = if total_rows == 0 {
        0
    } else {
        followed_idx
            .unwrap_or(state.cursor_position)
            .min(total_rows - 1)
    };

    // Scroll window: start from the persisted offset, clamped to the row
    // count, then pulled so the cursor stays inside the page. The applied
    // values are recorded for post-frame writeback (see
    // [`TuiState::viewport`]).
    let page = max_display.max(1);
    let mut offset = state.scroll_offset.min(total_rows.saturating_sub(page));
    if clamped_cursor < offset {
        offset = clamped_cursor;
    }
    if clamped_cursor >= offset + page {
        offset = clamped_cursor + 1 - page;
    }
    state.viewport.set(Some(ViewportFeedback {
        cursor: clamped_cursor,
        offset,
        page,
    }));
    state.processlist_area.set(Some(area));

    // Show VIRT/RES only if terminal is wide enough (glances: width > 102).
    let show_virt_res = term_width > 102;
    // The per-process I/O columns (IOR/s, IOW/s) share the wide-terminal
    // gate with VIRT/RES, and are additionally gated by the `V`-key toggle
    // (`show_io_columns`). On a wide terminal the user can press `V` to
    // hide them and reclaim the width for COMMAND.
    let show_io = show_virt_res && state.show_io_columns;

    // Width consumed by the fixed prefix columns (each includes its
    // trailing space). COMMAND fills whatever remains. The IOR/s and IOW/s
    // columns (20 chars together) are only counted when shown.
    //
    // Wide + I/O: CPU(7) MEM(6) VIRT(6) RES(7) PID(7) USER(11) TIME+(9) NI(4) S(2) IOR/s(10) IOW/s(10) = 79
    // Wide, no I/O: ... VIRT(6) RES(7) ... NI(4) S(2)                                              = 59
    // Narrow:       CPU(7) MEM(6) PID(7) USER(11) TIME+(9) NI(4) S(2)                            = 46
    let prefix_width: usize = if show_virt_res {
        if show_io { 79 } else { 59 }
    } else {
        46
    };
    let cmd_width = (area.width as usize).saturating_sub(prefix_width);

    // Build the header row. The active sort column gets a trailing arrow
    // showing the sort DIRECTION (`↓` = descending: biggest first; `↑` =
    // ascending), so the indicator reads correctly on every column.
    // `CpuNumber` has no dedicated column (the core index isn't shown in
    // the table); its indicator lives only in the `sort:` label on the
    // processcount line. Every header cell uses the exact same width +
    // alignment as its data cells below, so the columns can never drift.
    let sk = state.sort_key;
    let mut header_spans: Vec<Span> = Vec::new();
    // CPU%/MEM% cells are 6 wide (5 + trailing space), right-aligned like
    // their numeric data.
    let cpu_label = if matches!(sk, SortKey::Cpu | SortKey::Auto) {
        "CPU%↓"
    } else {
        "CPU%"
    };
    let mem_label = if matches!(sk, SortKey::Memory) {
        "MEM%↓"
    } else {
        "MEM%"
    };
    header_spans.push(Span::styled(format!("{cpu_label:>5} "), t::header_style()));
    header_spans.push(Span::styled(format!("{mem_label:>5} "), t::header_style()));
    if show_virt_res {
        // Right-aligned (htop-style) so values of different magnitudes
        // ("270M" vs "98.9G") line up on their least-significant digit,
        // matching the right-aligned data rows.
        header_spans.push(Span::styled(format!("{:>5} ", "VIRT"), t::header_style()));
        header_spans.push(Span::styled(format!("{:>6} ", "RES"), t::header_style()));
    }
    // PID is right-aligned to 7 with a 1-space gap (8 total) so a 7-digit
    // PID's most-significant digit never touches the RES column. The
    // header and the data rows share the `format_pid_cell` helper so they
    // can never drift out of alignment.
    header_spans.push(Span::styled(format_pid_cell("PID"), t::header_style()));
    let user_label = if matches!(sk, SortKey::User) {
        "USER↑"
    } else {
        "USER"
    };
    header_spans.push(Span::styled(
        format!("{user_label:<10} "),
        t::header_style(),
    ));
    let time_label = if matches!(sk, SortKey::CpuTimes) {
        "TIME+↓"
    } else {
        "TIME+"
    };
    header_spans.push(Span::styled(format!("{time_label:>8} "), t::header_style()));
    header_spans.push(Span::styled(format!("{:>3} ", "NI"), t::header_style()));
    header_spans.push(Span::styled(format!("{:>1} ", "S"), t::header_style()));
    if show_io {
        let io_r_label = if matches!(sk, SortKey::Io) {
            "R/s↓"
        } else {
            "R/s"
        };
        header_spans.push(Span::styled(format!("{io_r_label:>9} "), t::header_style()));
        header_spans.push(Span::styled(format!("{:>9} ", "W/s"), t::header_style()));
    }
    header_spans.push(if matches!(sk, SortKey::Name) {
        Span::styled("COMMAND↑", t::header_style())
    } else {
        Span::styled("COMMAND", t::header_style())
    });
    // Scroll position indicator when the list extends beyond the page.
    if total_rows > page {
        header_spans.push(Span::styled(
            format!(
                "  [{}-{}/{}]",
                offset + 1,
                (offset + page).min(total_rows),
                total_rows
            ),
            t::label_style(),
        ));
    }

    // Record the clickable column zones for mouse click-to-sort. Widths
    // mirror the header cells built above (including their trailing
    // spaces); COMMAND takes the remainder.
    {
        let mut zones: Vec<(u16, u16, SortKey)> = Vec::new();
        let mut x = area.x;
        let mut push = |w: u16, key: Option<SortKey>, x: &mut u16| {
            if let Some(k) = key {
                zones.push((*x, *x + w, k));
            }
            *x += w;
        };
        push(6, Some(SortKey::Cpu), &mut x);
        push(6, Some(SortKey::Memory), &mut x);
        if show_virt_res {
            push(6, None, &mut x);
            push(7, None, &mut x);
        }
        push(8, None, &mut x); // PID
        push(11, Some(SortKey::User), &mut x);
        push(9, Some(SortKey::CpuTimes), &mut x);
        push(4, None, &mut x); // NI
        push(2, None, &mut x); // S
        if show_io {
            push(10, Some(SortKey::Io), &mut x);
            push(10, Some(SortKey::Io), &mut x);
        }
        zones.push((x, area.right(), SortKey::Name)); // COMMAND
        state.sort_zones.replace(zones);
    }

    let header_line = Line::from(header_spans);

    // Build data rows for the visible window only.
    let mut lines: Vec<Line> = vec![header_line];
    for (i, row) in rows.iter().enumerate().skip(offset).take(page) {
        let is_selected = i == clamped_cursor;
        push_process_row(
            &mut lines,
            row,
            is_selected,
            show_virt_res,
            show_io,
            cmd_width,
            state,
            &gpu_mem_by_pid,
        );
    }

    // If the list is empty (e.g. filter matched nothing), show a hint.
    if rows.is_empty() {
        lines.push(Line::from(Span::styled(
            "  (no processes match)",
            t::label_style(),
        )));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

/// Render a single process or thread row into `lines`.
///
/// Thread rows (when `row.thread` is `Some`) are indented with a `├─` or
/// `└─` connector and render the thread's TID/CPU/name instead of the
/// parent process's stats. Process rows render normally.
#[allow(clippy::too_many_arguments)]
pub(crate) fn push_process_row(
    lines: &mut Vec<Line<'static>>,
    row: &ProcessDisplayRow,
    is_selected: bool,
    show_virt_res: bool,
    show_io: bool,
    cmd_width: usize,
    state: &TuiState,
    gpu_mem_by_pid: &std::collections::HashMap<&str, (u64, Option<u64>)>,
) {
    // `--process-focus` highlighting: matches render cyan bold,
    // non-matches dim. The selected row (yellow bold) always wins.
    // When no focus regex is active, `matches_focus` is true for all.
    let name = row
        .process
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("?");
    let focus_active = state.process_focus.is_some();
    let matches_focus = state.matches_focus(name);
    let row_style = if is_selected {
        t::selected_style()
    } else if focus_active && !matches_focus {
        // Dimmed (non-matching under an active focus).
        Style::default().fg(Color::DarkGray)
    } else if focus_active && matches_focus {
        // Highlighted (matching under an active focus) — cyan bold.
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    } else {
        t::default_style()
    };

    if let Some(thread) = &row.thread {
        // Thread row: exactly the same column grid as a process row (so
        // TID/USER/TIME+/S line up under their headers), with the tree
        // connector drawn inside the COMMAND column — htop-style — and
        // columns that have no per-thread value showing an em-dash.
        let tid = thread.get("tid").and_then(|v| v.as_u64()).unwrap_or(0);
        let t_cpu = thread
            .get("cpu_usage")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let t_mem = thread.get("memory").and_then(|v| v.as_u64()).unwrap_or(0);
        let t_status = thread.get("status").and_then(|v| v.as_str()).unwrap_or("?");
        let t_name = thread.get("name").and_then(|v| v.as_str()).unwrap_or("?");
        let cpu_color = if is_selected {
            Color::Yellow
        } else if focus_active && !matches_focus {
            Color::DarkGray
        } else {
            t::color_for_percent(t_cpu)
        };
        let mut spans: Vec<Span> = Vec::new();
        spans.push(Span::styled(
            format!("{t_cpu:>5.1} "),
            Style::default().fg(cpu_color),
        ));
        spans.push(Span::styled(format!("{:>5} ", "-"), row_style));
        if show_virt_res {
            spans.push(Span::styled(format!("{:>5} ", "-"), row_style));
            spans.push(Span::styled(
                format!("{:>6} ", fmt::format_bytes(t_mem)),
                row_style,
            ));
        }
        spans.push(Span::styled(format_pid_cell(&tid.to_string()), row_style));
        spans.push(Span::styled(format!("{:<10} ", "-"), row_style));
        spans.push(Span::styled(format!("{:>8} ", "-"), row_style));
        spans.push(Span::styled(format!("{:>3} ", "-"), row_style));
        spans.push(Span::styled(
            format!("{t_status:>1} "),
            status_style(t_status, row_style),
        ));
        if show_io {
            spans.push(Span::styled(format!("{:>9} ", "-"), row_style));
            spans.push(Span::styled(format!("{:>9} ", "-"), row_style));
        }
        let connector = if row.is_last { "└─ " } else { "├─ " };
        spans.push(Span::styled(connector.to_string(), t::label_style()));
        spans.push(Span::styled(
            truncate_str(t_name, cmd_width.saturating_sub(3)),
            row_style,
        ));
        lines.push(Line::from(spans));
        return;
    }

    // Normal process row.
    let p = row.process;
    let cpu = p.get("cpu_percent").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let mem_pct = p
        .get("memory_percent")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let mem_bytes = p.get("memory").and_then(|v| v.as_u64()).unwrap_or(0);
    let virt = p
        .get("virtual_memory")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let pid = p.get("pid").and_then(|v| v.as_str()).unwrap_or("?");
    let user = p.get("user").and_then(|v| v.as_str()).unwrap_or("?");
    let cmdline = p.get("cmdline").and_then(|v| v.as_str()).unwrap_or("");
    let status = p.get("status").and_then(|v| v.as_str()).unwrap_or("?");
    // CPU time used, as in top and htop. `time` is how long the process has been alive.
    let cpu_time = p.get("cpu_time").and_then(|v| v.as_u64()).unwrap_or(0);
    let run_time = p.get("time").and_then(|v| v.as_u64()).unwrap_or(0);
    let nice = number_or_dash(p, "nice");
    let io_read_per_sec = p
        .get("io_read_per_sec")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let io_write_per_sec = p
        .get("io_write_per_sec")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    // Threshold colors apply unless the row is selected (yellow) or
    // dimmed under focus (dark gray). Matching-focus rows keep their
    // threshold colors on the CPU%/MEM%/IO columns so severity is still
    // readable; only the text columns take cyan.
    let cpu_color = if is_selected {
        Color::Yellow
    } else if focus_active && !matches_focus {
        Color::DarkGray
    } else {
        t::color_for_percent(cpu)
    };
    let mem_color = if is_selected {
        Color::Yellow
    } else if focus_active && !matches_focus {
        Color::DarkGray
    } else {
        t::color_for_percent(mem_pct)
    };

    // Width-bounded: `format_uptime` is unbounded and overflowed this
    // {:>8} cell once a process passed ten days of uptime.
    // Width-bounded: `format_uptime` is unbounded and overflowed this
    // {:>8} cell once a process passed ten days of uptime.
    let time_str = fmt::format_uptime_col(cpu_time);

    let mut row_spans: Vec<Span> = Vec::new();
    // Right-aligned percent cells (htop-style) matching the right-aligned
    // headers: single digits line up under the decimal of double digits.
    row_spans.push(Span::styled(
        format!("{cpu:>5.1} "),
        Style::default().fg(cpu_color),
    ));
    row_spans.push(Span::styled(
        format!("{mem_pct:>5.1} "),
        Style::default().fg(mem_color),
    ));
    if show_virt_res {
        // Right-aligned (htop-style) so values of different magnitudes
        // line up on their least-significant digit under the header.
        row_spans.push(Span::styled(
            format!("{:>5} ", fmt::format_bytes(virt)),
            row_style,
        ));
        row_spans.push(Span::styled(
            format!("{:>6} ", fmt::format_bytes(mem_bytes)),
            row_style,
        ));
    }
    // PID is right-aligned into a fixed 7-character cell (see
    // `format_pid_cell`): 4–7 digit PIDs line up on their right edge and
    // the cell width never changes, so the USER column stays put and long
    // PIDs can't push it right. Freshly spawned processes (< 60s old)
    // render their PID in the OK color + bold for a minute, so new
    // arrivals catch the eye (htop highlights new processes similarly).
    let pid_style = if run_time < 60 && !is_selected {
        Style::default()
            .fg(t::current_theme().ok)
            .add_modifier(Modifier::BOLD)
    } else {
        row_style
    };
    row_spans.push(Span::styled(format_pid_cell(pid), pid_style));
    row_spans.push(Span::styled(
        format!("{} ", pad_display(user, 10)),
        row_style,
    ));
    row_spans.push(Span::styled(format!("{time_str:>8} "), row_style));
    row_spans.push(Span::styled(format!("{nice:>3} "), row_style));
    // Status gets state-aware color: D (uninterruptible disk sleep) is the
    // classic smoking gun of I/O trouble — critical + bold; zombies warn;
    // running glows OK. htop highlights these the same way.
    row_spans.push(Span::styled(
        format!("{status:>1} "),
        status_style(status, row_style),
    ));
    if show_io {
        // Per-second I/O rates (`io_read_per_sec`/`io_write_per_sec`),
        // colored on the shared rate ladder. The `V` key hides these
        // columns entirely (gated by `show_io`).
        let override_color = if is_selected {
            Some(Color::Yellow)
        } else if focus_active && !matches_focus {
            Some(Color::DarkGray)
        } else {
            None
        };
        let mut r_cell = rate_cell(io_read_per_sec, 9, override_color);
        r_cell.content = format!("{} ", r_cell.content).into();
        let mut w_cell = rate_cell(io_write_per_sec, 9, override_color);
        w_cell.content = format!("{} ", w_cell.content).into();
        row_spans.push(r_cell);
        row_spans.push(w_cell);
    }
    // Expanded processes show a `▼` indicator; collapsed/normal show nothing.
    let is_expanded = p
        .get("pid")
        .and_then(|v| v.as_str())
        .is_some_and(|pid| state.expanded_processes.contains(pid));
    let cmd_basename = p.get("cmd_basename").and_then(|v| v.as_str()).unwrap_or("");
    // GPU compute-context badge: processes holding VRAM (an LLM server,
    // a training run) announce it right on their row, in the cool
    // "working is healthy" blue. Its width comes out of the COMMAND
    // budget so the badge is never clipped off the right edge.
    let gpu_badge = gpu_mem_by_pid.get(pid).map(|(mem, util)| match util {
        Some(sm) => format!(" gpu:{} {sm}%", fmt::format_bytes(*mem)),
        None => format!(" gpu:{}", fmt::format_bytes(*mem)),
    });
    let badge_w = gpu_badge.as_deref().map(|b| b.chars().count()).unwrap_or(0);
    row_spans.extend(command_spans(
        cmdline,
        name,
        cmd_basename,
        state.process_short_name,
        cmd_width.saturating_sub(badge_w),
    ));
    if let Some(badge) = gpu_badge {
        row_spans.push(Span::styled(
            badge,
            Style::default().fg(t::current_theme().careful),
        ));
    }
    if is_expanded {
        row_spans.push(Span::styled(" ▼", t::label_style()));
    }
    lines.push(Line::from(row_spans));
}

// -----------------------------------------------------------------------
// Process tree view (htop-style F5/t toggle — goes beyond glances)
// -----------------------------------------------------------------------

/// Draw the process list as a hierarchical parent→child tree.
///
/// Each visible node renders as:
/// ```text
/// ▼ ├─ name (pid=X, cpu=Y%, mem=Z%)
/// ```
/// where the prefix is built from tree connectors (`├─`, `└─`, `│`) and a
/// collapse/expand indicator (`▶` collapsed, `▼` expanded, `─` for a
/// childless leaf). The cursor row is highlighted with the SELECTED style.
/// Collapsed subtrees are omitted from the flattened visible list.
pub(crate) fn process_tree(frame: &mut Frame, area: Rect, snapshot: &Value, state: &TuiState) {
    // The memory of the machine in the snapshot, which may not be this one.
    let total_memory = u64_at(snapshot, "mem", "total").unwrap_or(0);
    let roots = snapshot
        .get("processcount")
        .and_then(|p| p.get("process_tree"))
        .and_then(|t| t.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    // Flatten the tree into the visible-node list (respecting collapse state).
    let visible = flatten_tree(roots, state);

    // Follow mode (`*`): track the followed PID's node when present.
    let followed_idx = state
        .followed_pid
        .as_deref()
        .and_then(|fpid| visible.iter().position(|n| n.pid == fpid));

    // Clamp the cursor to the full node list and scroll a window so the
    // selected node is always on screen (same viewport-feedback contract
    // as the flat list — see [`TuiState::viewport`]).
    let total_rows = visible.len();
    let clamped_cursor = if total_rows == 0 {
        0
    } else {
        followed_idx
            .unwrap_or(state.cursor_position)
            .min(total_rows - 1)
    };
    let page = (area.height.saturating_sub(1) as usize).max(1);
    let mut offset = state.scroll_offset.min(total_rows.saturating_sub(page));
    if clamped_cursor < offset {
        offset = clamped_cursor;
    }
    if clamped_cursor >= offset + page {
        offset = clamped_cursor + 1 - page;
    }
    state.viewport.set(Some(ViewportFeedback {
        cursor: clamped_cursor,
        offset,
        page,
    }));
    state.processlist_area.set(Some(area));

    // The tree renders with the SAME column grid as the flat list — the
    // hierarchy lives in the COMMAND column, htop-style — so switching
    // F5 back and forth doesn't reflow the numbers you were reading.
    let show_virt_res = area.width > 102;
    let show_io = false; // tree nodes carry no per-process I/O rates
    let prefix_width: usize = if show_virt_res { 59 } else { 46 };
    let cmd_width = (area.width as usize).saturating_sub(prefix_width);

    let mut lines: Vec<Line> = Vec::new();
    // Column header (shared shape with the flat list; no sort arrows —
    // the tree is parent→child ordered, children sorted by CPU).
    let scroll_note = if total_rows > page {
        format!(
            "  [{}-{}/{}]",
            offset + 1,
            (offset + page).min(total_rows),
            total_rows
        )
    } else {
        String::new()
    };
    let mut header_spans: Vec<Span> = vec![
        Span::styled(format!("{:>5} ", "CPU%"), t::header_style()),
        Span::styled(format!("{:>5} ", "MEM%"), t::header_style()),
    ];
    if show_virt_res {
        header_spans.push(Span::styled(format!("{:>5} ", "VIRT"), t::header_style()));
        header_spans.push(Span::styled(format!("{:>6} ", "RES"), t::header_style()));
    }
    header_spans.push(Span::styled(format_pid_cell("PID"), t::header_style()));
    header_spans.push(Span::styled(format!("{:<10} ", "USER"), t::header_style()));
    header_spans.push(Span::styled(format!("{:>8} ", "TIME+"), t::header_style()));
    header_spans.push(Span::styled(format!("{:>3} ", "NI"), t::header_style()));
    header_spans.push(Span::styled(format!("{:>1} ", "S"), t::header_style()));
    header_spans.push(Span::styled("TREE", t::header_style()));
    header_spans.push(Span::styled(
        format!("  {total_rows} nodes · h/l fold · F5 flat{scroll_note}"),
        t::label_style(),
    ));
    lines.push(Line::from(header_spans));

    for (i, node) in visible.iter().enumerate().skip(offset).take(page) {
        let is_selected = i == clamped_cursor;
        let row_style = if is_selected {
            t::selected_style()
        } else {
            t::default_style()
        };

        // Build the connector prefix from the ancestor_last stack.
        let mut prefix = String::new();
        for &ancestor_was_last in &node.ancestor_last {
            prefix.push_str(if ancestor_was_last { "   " } else { "│  " });
        }
        if node.depth > 0 {
            prefix.push_str(if node.is_last { "└─ " } else { "├─ " });
        }
        // Collapse/expand indicator for nodes with children.
        let indicator = if node.has_children {
            if node.is_collapsed { "▶ " } else { "▼ " }
        } else {
            ""
        };

        let cpu = node.cpu as f64;
        let mem_pct = if total_memory > 0 {
            (node.mem as f64 / total_memory as f64 * 100.0).min(100.0)
        } else {
            0.0
        };
        let cpu_color = if is_selected {
            Color::Yellow
        } else {
            t::color_for_percent(cpu)
        };
        let mem_color = if is_selected {
            Color::Yellow
        } else {
            t::color_for_percent(mem_pct)
        };
        let user = node
            .node
            .get("user")
            .and_then(|v| v.as_str())
            .unwrap_or("?");
        let status = node
            .node
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("?");

        let mut spans: Vec<Span> = vec![
            Span::styled(format!("{cpu:>5.1} "), Style::default().fg(cpu_color)),
            Span::styled(format!("{mem_pct:>5.1} "), Style::default().fg(mem_color)),
        ];
        if show_virt_res {
            spans.push(Span::styled(format!("{:>5} ", "-"), row_style));
            spans.push(Span::styled(
                format!("{:>6} ", fmt::format_bytes(node.mem)),
                row_style,
            ));
        }
        spans.push(Span::styled(format_pid_cell(&node.pid), row_style));
        spans.push(Span::styled(
            format!("{} ", pad_display(user, 10)),
            row_style,
        ));
        spans.push(Span::styled(format!("{:>8} ", "-"), row_style));
        spans.push(Span::styled(format!("{:>3} ", "-"), row_style));
        spans.push(Span::styled(
            format!("{status:>1} "),
            status_style(status, row_style),
        ));
        // The tree itself, in the COMMAND column: connectors dim, the
        // fold indicator and name in the row style.
        let tree_budget =
            cmd_width.saturating_sub(prefix.chars().count() + indicator.chars().count());
        spans.push(Span::styled(prefix, t::label_style()));
        spans.push(Span::styled(indicator.to_string(), row_style));
        spans.push(Span::styled(
            truncate_str(&node.name, tree_budget),
            row_style,
        ));
        let _ = show_io;
        lines.push(Line::from(spans));
    }

    if visible.is_empty() {
        lines.push(Line::from(Span::styled(
            "  (no processes in tree)",
            t::label_style(),
        )));
    }

    frame.render_widget(Paragraph::new(lines), area);
}

// -----------------------------------------------------------------------
// Filter popup
// -----------------------------------------------------------------------
