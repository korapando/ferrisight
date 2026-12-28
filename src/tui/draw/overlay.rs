//! Things drawn on top: popups, the diff view, and help.

use super::prelude::*;

/// Draw the filter input popup at the bottom of the screen, with LIVE
/// feedback: the title shows how many processes the current input would
/// match, and the border turns critical-red while the input isn't a valid
/// regex (it would fall back to substring matching on apply).
pub(crate) fn filter_popup(frame: &mut Frame, snapshot: &Value, state: &TuiState) {
    let area = frame.area();
    let popup = layout::bottom_rect(60, 3, 1, area);
    frame.render_widget(Clear, popup);

    // Live evaluation of the in-progress pattern.
    let input = state.filter_input.trim();
    let re = if input.is_empty() {
        None
    } else {
        Some(regex::Regex::new(input))
    };
    let names: Vec<&str> = snapshot
        .get("processcount")
        .and_then(|p| p.get("processes"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|p| p.get("name").and_then(|v| v.as_str()))
                .collect()
        })
        .unwrap_or_default();
    let total = names.len();
    let (matches, valid) = match &re {
        None => (total, true),
        Some(Ok(rx)) => (names.iter().filter(|n| rx.is_match(n)).count(), true),
        Some(Err(_)) => {
            // The apply-time fallback: case-insensitive substring.
            let needle = input.to_lowercase();
            (
                names
                    .iter()
                    .filter(|n| n.to_lowercase().contains(&needle))
                    .count(),
                false,
            )
        }
    };
    let title = if valid {
        format!(" Filter (regex) — {matches}/{total} match · Enter apply · Esc cancel ")
    } else {
        format!(" Filter — invalid regex (substring: {matches}/{total}) · Ctrl-U clear ")
    };
    let border = if valid {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(t::current_theme().critical)
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .title(title)
        .title_style(if valid {
            t::filter_style()
        } else {
            t::critical_style()
        })
        .border_style(border);

    let line = Line::from(vec![
        Span::styled("> ", t::filter_style()),
        Span::styled(state.filter_input.clone(), t::default_style()),
    ]);
    frame.render_widget(Paragraph::new(line).block(block), popup);

    // Park the hardware cursor at the end of the input so there's a
    // visible caret while typing (the app never shows it elsewhere).
    let caret_x = popup
        .x
        .saturating_add(3)
        .saturating_add(state.filter_input.chars().count() as u16)
        .min(popup.right().saturating_sub(2));
    frame.set_cursor_position((caret_x, popup.y.saturating_add(1)));
}

// -----------------------------------------------------------------------
// Kill-confirmation popup
// -----------------------------------------------------------------------

/// Draw the centered kill-confirmation popup (glances' popup style):
/// ```text
/// ┌─ Kill process ─────────────────────────────┐
/// │ Kill process: nginx (pid: 1234)? [y/n]    │
/// └────────────────────────────────────────────┘
/// ```
/// `y` sends SIGTERM; `n`/Esc cancels (see [`handle_kill_confirm_key`]).
pub(crate) fn kill_popup(frame: &mut Frame, state: &TuiState) {
    let (pid, name) = state
        .kill_target
        .clone()
        .unwrap_or_else(|| ("?".to_string(), "?".to_string()));
    let detail = state
        .kill_target_detail
        .as_deref()
        .map(|d| format!(" · {d}"))
        .unwrap_or_default();
    let prompt =
        format!(" Kill {name} (pid {pid}{detail})?  [y/t]erm  [K]ill  [h]up  [i]nt  [n]o ");
    let area = frame.area();

    let line = Line::from(vec![
        Span::styled("Kill ", t::critical_style()),
        Span::styled(format!("{name} "), t::selected_style()),
        Span::styled(format!("(pid {pid}"), t::default_style()),
        Span::styled(detail, t::label_style()),
        Span::styled(")?  ".to_string(), t::default_style()),
        Span::styled("[y/t]erm ", t::filter_style()),
        Span::styled("[K]ill ", t::critical_style()),
        Span::styled("[h]up [i]nt ", t::filter_style()),
        Span::styled("[n]o", t::label_style()),
    ]);

    // On a terminal too short for a bordered box (< 3 rows would leave
    // zero inner rows — an invisible prompt while the app is modal),
    // render the prompt borderless on the bottom line instead.
    if area.height < 3 || area.width < 20 {
        let y = area.bottom().saturating_sub(1);
        let strip = Rect::new(area.x, y, area.width, 1);
        frame.render_widget(Clear, strip);
        frame.render_widget(Paragraph::new(line), strip);
        return;
    }

    // Center the popup, sized to the prompt width (min 40) and 3 lines.
    let pop_w = (prompt.chars().count() as u16 + 2).max(40).min(area.width);
    let pop_h = 3u16;
    let x = area.x + (area.width.saturating_sub(pop_w)) / 2;
    let y = area.y + (area.height.saturating_sub(pop_h)) / 2;
    let popup = Rect::new(x, y, pop_w, pop_h);
    frame.render_widget(Clear, popup);

    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Kill process ")
        .title_style(t::critical_style())
        .border_style(Style::default().fg(t::current_theme().critical));

    frame.render_widget(Paragraph::new(line).block(block), popup);
}

// -----------------------------------------------------------------------
// Transient status banner (nice/kill outcomes)
// -----------------------------------------------------------------------

/// The help overlay's content lines. Kept as a single source of truth so
/// the draw, the scroll clamp, and the sizing all agree. Panel toggles
/// carry a live `[on]`/`[off]` marker so the help doubles as a status
/// board for what's currently visible.
pub(crate) fn help_lines(state: &TuiState) -> Vec<Line<'static>> {
    let tog = |key: &str, desc: &str, on: bool| -> Line<'static> {
        let mut line = help_line(key, desc);
        line.spans.push(Span::styled(
            if on { "  [on]" } else { "  [off]" },
            if on {
                Style::default().fg(t::current_theme().ok)
            } else {
                t::label_style()
            },
        ));
        line
    };
    vec![
        Line::from(""),
        Line::from(Span::styled("  Navigation", t::title_style())),
        help_line("  q / Ctrl-C", "Quit"),
        help_line("  ? / Esc / h", "Close this help (↑/↓/PgUp/PgDn scroll it)"),
        help_line("  ↑/k · ↓/j", "Move cursor (up · down)"),
        help_line(
            "  mouse",
            "Wheel scrolls · click selects · click header sorts",
        ),
        help_line("  PgUp / PgDn", "Move cursor by one page"),
        help_line("  Home / End", "Jump to first / last process"),
        help_line("  Enter", "Process detail pane (j/k browse, x kill, Esc)"),
        help_line("  e", "Expand / collapse process threads inline"),
        help_line("  /", "Toggle full cmdline / bare name"),
        Line::from(""),
        Line::from(Span::styled("  Session controls", t::title_style())),
        help_line(
            "  Space",
            "Freeze display / return live (recording continues)",
        ),
        help_line("  ← / →", "Time-scrub the last ~10 min while paused"),
        help_line("  W", "Black-box dump: write recorded snapshots to disk"),
        help_line("  [ / ]", "Faster / slower refresh interval (1–30s)"),
        help_line("  C", "Cycle color theme (glances/light/high-contrast)"),
        Line::from(""),
        Line::from(Span::styled("  Process sorting", t::title_style())),
        help_line("  a", "Sort by auto (CPU then MEM)"),
        help_line("  c", "Sort by CPU%"),
        help_line("  m", "Sort by memory%"),
        help_line("  p", "Sort by name"),
        help_line("  u", "Sort by username"),
        help_line("  i", "Sort by disk I/O (R + W)"),
        help_line("  o", "Sort by CPU number (which core)"),
        help_line("  t", "Sort by CPU times (accumulated)"),
        Line::from(""),
        Line::from(Span::styled("  View toggles", t::title_style())),
        tog(
            "  1",
            "Expand/collapse per-CPU core view",
            state.show_percpu,
        ),
        tog(
            "  G",
            "Expand/collapse per-GPU detail strip",
            state.show_gpu_expanded,
        ),
        help_line("  B", "Full-screen graph view (h/l cycle metric)"),
        help_line("  N", "Full-screen GPU view (per-card history charts)"),
        help_line("  Ctrl-N / Ctrl-P", "Scroll per-CPU list down / up"),
        tog("  2", "Toggle left sidebar", state.show_left_sidebar),
        tog("  3", "Toggle quicklook", state.show_quicklook),
        help_line("  0", "Cycle layout preset (full / compact / focus)"),
        tog("  d", "Toggle disk I/O", state.show_diskio),
        tog("  n", "Toggle network", state.show_network),
        tog("  s", "Toggle sensors", state.show_sensors),
        tog("  P", "Toggle listening ports", state.show_ports),
        tog("  K", "Toggle TCP connections", state.show_connections),
        tog("  Q", "Toggle IRQ (interrupts)", state.show_irq),
        tog("  r", "Toggle SMART disk health", state.show_smart),
        tog("  R", "Toggle RAID status", state.show_raid),
        tog("  F", "Toggle folder sizes", state.show_folders),
        tog("  A", "Toggle AMPS (app monitors)", state.show_amps),
        tog("  g", "Toggle GPU", state.show_gpu),
        tog("  D", "Toggle Docker containers", state.show_containers),
        tog("  S", "Toggle sparklines", state.show_sparklines),
        tog(
            "  w",
            "Toggle ALERTS panel (auto-appears on warnings)",
            state.show_alerts,
        ),
        tog("  z", "Toggle process list", state.show_processlist),
        help_line("  F5 / v", "Toggle process tree view"),
        help_line("  b", "Toggle network rates in bits/s vs bytes/s"),
        help_line("  V", "Toggle per-process I/O columns (R/s, W/s)"),
        help_line("  T / U", "Toggle network cumulative vs rate"),
        Line::from(""),
        Line::from(Span::styled("  Filter & interaction", t::title_style())),
        help_line("  f", "Filter processes (regex; Ctrl-U clears)"),
        help_line("  E", "Erase process filter"),
        help_line("  x", "Kill: [y/t]erm [K]ill [h]up [i]nt / [n]o"),
        help_line("  + / -", "Increase / decrease nice"),
        help_line("  *", "Follow selected process across sorts"),
        Line::from(""),
        Line::from(Span::styled("  Tree mode (F5 / v)", t::title_style())),
        help_line("  h / ←", "Collapse selected subtree"),
        help_line("  l / →", "Expand selected subtree"),
        help_line("  j / ↓", "Move cursor down"),
        help_line("  k / ↑", "Move cursor up"),
        help_line("  e", "Expand / collapse node threads inline"),
    ]
}

/// Number of content lines in the help overlay (for scroll clamping).
pub(crate) fn help_content_len() -> usize {
    help_lines(&TuiState::default()).len()
}

/// Draw the help overlay: sized to its content (never larger than the
/// terminal), scrollable with ↑/↓/PgUp/PgDn, with a "more" indicator when
/// content extends beyond the visible window.
/// The time-machine diff overlay (`=` while scrubbed): what changed
/// between the pinned moment and the newest known state — metric deltas
/// plus process arrivals/departures/movers within the displayed window.
pub(crate) fn diff_overlay(frame: &mut Frame, old: &Value, new: &Value, _state: &TuiState) {
    let area = frame.area();
    let lines = diff_lines(old, new);
    let content_h = lines.len() as u16;
    let pop_h = (content_h + 2)
        .min(area.height.saturating_mul(9) / 10)
        .max(5)
        .min(area.height);
    let pop_w = 64u16.max(area.width / 2).min(area.width).min(76);
    let x = area.x + (area.width.saturating_sub(pop_w)) / 2;
    let y = area.y + (area.height.saturating_sub(pop_h)) / 2;
    let popup = Rect::new(x, y, pop_w, pop_h);
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Diff — then → now (Esc closes) ")
        .title_style(t::title_style())
        .border_style(t::border_style());
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    frame.render_widget(Paragraph::new(lines), inner);
}

pub(crate) fn help_overlay(frame: &mut Frame, scroll: u16, state: &TuiState) {
    let area = frame.area();
    let lines = help_lines(state);
    let content_h = lines.len() as u16;

    // Fit the popup to the content (+2 for borders), capped at ~90% of the
    // terminal and floored so it stays usable on small terminals.
    let pop_h = (content_h + 2)
        .min(area.height.saturating_mul(9) / 10)
        .max(5)
        .min(area.height);
    let pop_w = 62u16.max(area.width / 2).min(area.width).min(72);
    let x = area.x + (area.width.saturating_sub(pop_w)) / 2;
    let y = area.y + (area.height.saturating_sub(pop_h)) / 2;
    let popup = Rect::new(x, y, pop_w, pop_h);
    frame.render_widget(Clear, popup);

    // Clamp the scroll so the last content line stays visible at the
    // bottom of the window rather than scrolling into blank space.
    let inner_h = pop_h.saturating_sub(2);
    let max_scroll = content_h.saturating_sub(inner_h);
    let scroll = scroll.min(max_scroll);

    let more_above = scroll > 0;
    let more_below = scroll < max_scroll;
    let title = match (more_above, more_below) {
        (false, false) => " Help (press ? to close) ".to_string(),
        _ => format!(
            " Help (press ? to close) {}{} ",
            if more_above { "▲" } else { " " },
            if more_below {
                "▼ scroll for more"
            } else {
                ""
            },
        ),
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .title(title)
        .title_style(t::title_style())
        .border_style(t::focus_border_style());

    frame.render_widget(
        Paragraph::new(lines).scroll((scroll, 0)).block(block),
        popup,
    );
}
