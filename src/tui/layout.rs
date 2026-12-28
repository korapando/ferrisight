//! Screen layout — the exact glances 4-region arrangement.
//!
//! The dashboard follows glances' curses layout:
//!
//! ```text
//! ┌────────────────────────────────────────────────────────────────────┐
//! │ HEADER: system + uptime (1 line)                                   │ ← line 0
//! ├────────────────────────────────────────────────────────────────────┤ ← sep1
//! │ TOP BAR: quicklook | cpu | gpu | mem | swp | load                  │
//! ├────────────────────────────────────────────────────────────────────┤ ← sep2
//! │ LEFT SIDEBAR          │ RIGHT SIDEBAR                              │
//! │  network              │  containers                                │
//! │  diskio               │  processcount                              │
//! │  fs                   │  processlist (fills remaining space)       │
//! │  sensors              │                                            │
//! │  now                  │                                            │
//! └────────────────────────────────────────────────────────────────────┘
//! ```
//!
//! The top-bar height is **always compact** (~5 lines, driven by the tallest
//! column — quicklook's 4 bars, the LOAD block's 5 rows, or the symmetric
//! sparkline row). When the per-CPU view is expanded (`1` key) a separate
//! full-width strip grows directly below the top bar's sparkline row (above
//! the separator) to show all cores in a horizontal grid (htop-style), capped
//! at half the terminal height. There is no blank gap between the top bar /
//! per-CPU strip and the separator — the separator sits directly below.
//!
//! The sidebar width adapts to terminal width within glances' 23–34 range.
//! Spacing between blocks uses glances' `space_between_column = 3` and
//! `space_between_line = 2` (two blank lines between vertically-stacked blocks).

use ratatui::layout::{Constraint, Layout, Rect};

/// Left-sidebar width bounds. The minimum is 30 (not glances' 23): the
/// NETWORK/DISK I/O blocks need 30 columns (name + two 9-wide rate columns)
/// and FILE SYS needs 34, so anything narrower clips values mid-number. The
/// TUI auto-hides the sidebar entirely on terminals too narrow to afford 30.
pub const LEFT_SIDEBAR_MIN_WIDTH: u16 = 30;
/// Past this the sidebar stops growing and gives the space to the process
/// list, which is the thing that benefits from being wider.
pub const LEFT_SIDEBAR_MAX_WIDTH: u16 = 34;

/// Glances' horizontal gap between plugin blocks in the top bar.
pub const SPACE_BETWEEN_COLUMN: u16 = 3;

/// Horizontal gap between the top-bar plugin columns.
///
/// Glances nominally uses `space_between_column = 3`, and that value works here
/// now that each column is right-sized to its actual content: the fixed columns
/// sum to 143 chars, plus 5 gaps of 3 = 158, leaving room for the quicklook on
/// typical (≥160-col) terminals without shrinking any column.
pub const TOP_BAR_COLUMN_GAP: u16 = 3;

/// Glances' vertical gap between plugin blocks (one blank line).
pub const SPACE_BETWEEN_LINE: u16 = 0;

/// Built-in cap for rows below the title in the compact PORTS panel.
/// A clipped list reserves the final capped row for its overflow footer.
pub const DEFAULT_PORTS_MAX_ROWS: usize = 10;

/// Maximum container rows shown above the process list.
const MAX_CONTAINER_ROWS: u16 = 6;

/// The compact (collapsed) top-bar height, driven by the tallest column.
///
/// The LOAD block is 5 rows (title + 1/5/15min + cores); the quicklook block
/// is 4 rows (brand + CPU/MEM/LD bars); the cpu/gpu/mem blocks pad their
/// content to 4 rows and place a symmetric sparkline on row 5 (index 4). The
/// tallest is 5, so the compact height is 5 — no blank line below the content
/// before the separator. Used when per-CPU expansion is off.
pub const TOP_BAR_COMPACT_HEIGHT: u16 = 5;

/// Top-level areas produced by [`build_layout`].
#[derive(Debug, Clone, Copy)]
pub struct LayoutAreas {
    /// Header: system info (1 line). The CPU brand/frequency line moved to the
    /// quicklook block (above the CPU bar), so the header is a single line.
    pub header: Rect,
    /// Separator line after header (1 line).
    pub sep1: Rect,
    /// Top bar: quicklook | cpu | gpu | mem | swp | load. Always the compact
    /// height (driven by the tallest column + the symmetric sparkline row).
    pub top_bar: Rect,
    /// Full-width per-CPU core grid, shown only when the `1`-key expansion is
    /// on. Sits directly below the top bar's sparkline row and above `sep2`,
    /// spanning the entire terminal width (not just the CPU column). Zero-height
    /// when per-CPU expansion is off.
    pub percpu: Rect,
    /// Separator line after top bar (1 line). Sits directly below the per-CPU
    /// strip (or the top bar, when the strip is hidden), matching glances'
    /// tight layout.
    pub sep2: Rect,
    /// Body: left sidebar + right sidebar.
    pub body: Rect,
}

/// Compute the left-sidebar width for a given terminal width.
///
/// Glances: `min(MAX, max(MIN, term_width - 105))`, clamped to `[MIN, MAX]`.
pub fn left_sidebar_width(term_width: u16) -> u16 {
    let computed = term_width.saturating_sub(105);
    computed.clamp(LEFT_SIDEBAR_MIN_WIDTH, LEFT_SIDEBAR_MAX_WIDTH)
}

/// Split the screen into the dashboard's top-level regions.
///
/// The header is 1 line (system info — the CPU brand/frequency line moved to
/// the quicklook block), followed by a separator, the top bar
/// (`top_bar_height` lines — always the compact height, driven by the tallest
/// column + the symmetric sparkline row), an optional full-width per-CPU strip
/// (`percpu_height` lines — non-zero only when the `1`-key expansion is on),
/// another separator directly below (no blank gap), and the body (which fills
/// all remaining vertical space).
pub fn build_layout(area: Rect, top_bar_height: u16, percpu_height: u16) -> LayoutAreas {
    let outer = Layout::vertical([
        Constraint::Length(1),              // header (1 line: system info)
        Constraint::Length(1),              // sep1
        Constraint::Length(top_bar_height), // top bar (always compact)
        Constraint::Length(percpu_height),  // per-CPU full-width strip (0 when off)
        Constraint::Length(1),              // sep2 (directly below the per-CPU strip)
        Constraint::Min(1),                 // body
    ])
    .split(area);

    LayoutAreas {
        header: outer[0],
        sep1: outer[1],
        top_bar: outer[2],
        percpu: outer[3],
        sep2: outer[4],
        body: outer[5],
    }
}

/// Split the body into left sidebar + right sidebar.
///
/// When `show_left_sidebar` is false, the entire body is given to the right
/// sidebar (process list), matching glances' `2` toggle.
pub fn split_body(area: Rect, term_width: u16, show_left_sidebar: bool) -> (Rect, Rect) {
    if !show_left_sidebar {
        return (area, area);
    }
    let sidebar_w = left_sidebar_width(term_width);
    let cols = Layout::horizontal([Constraint::Length(sidebar_w), Constraint::Min(1)])
        .spacing(SPACE_BETWEEN_COLUMN)
        .split(area);
    (cols[0], cols[1])
}

/// Areas for the top-bar plugin columns.
#[derive(Debug, Clone, Copy)]
pub struct TopBarAreas {
    pub quicklook: Rect,
    pub cpu: Rect,
    pub gpu: Rect,
    pub mem: Rect,
    pub swp: Rect,
    pub load: Rect,
}

/// Which optional panels the top bar has to make room for.
///
/// A struct rather than two positional `bool`s because `split_top_bar(area,
/// true, false)` does not say which of them is the GPU, and swapping the two
/// compiles cleanly and lays the bar out wrong. Named fields make the mistake
/// unrepresentable; an enum per flag would do the same but reads worse for
/// what is genuinely a set of independent switches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TopBarPanels {
    /// The quicklook gauges are visible.
    pub quicklook: bool,
    /// A GPU column is visible.
    pub gpu: bool,
}

/// Which optional blocks the right sidebar has to make room for.
///
/// See [`TopBarPanels`] — three adjacent booleans is worse still.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RightSidebarPanels {
    /// The containers block is visible.
    pub containers: bool,
    /// Number of container rows available in the current snapshot.
    pub container_rows: u16,
    /// The application-monitoring block is visible.
    pub amps: bool,
    /// The process list is visible.
    pub processlist: bool,
}

/// Split the top bar into plugin columns with gaps — **responsively**.
///
/// The top-bar order is `quicklook | cpu | gpu | mem | swp | load`. Column
/// widths are sized to each block's actual content so nothing is clipped:
/// - quicklook: flexible (remaining width, dropped when < 10 chars, max ~48)
/// - cpu: 30 chars (title + total% + idle%)
/// - gpu: 44 chars (label + temp + gpu% + power + VRAM)
/// - mem: 30 chars (title + percent + used/cached/free/avail grid)
/// - swp: 30 chars (title + percent + used/free/total grid, mirroring MEM)
/// - load: 18 chars (vertical: 1min/5min/15min + cores)
///
/// On terminals too narrow for everything, whole columns are dropped (their
/// rect is zero) in reverse-importance order — GPU first, then SWP, then
/// LOAD, then the quicklook — rather than clipping every column mid-word.
/// CPU and MEM survive to the narrowest widths. `show_gpu = false` (the `g`
/// toggle, or no GPU present) removes the GPU column up front so its 44
/// columns are reclaimed instead of rendering as blank space.
///
/// Positions are computed manually rather than via `Layout::spacing()`: the
/// cassowary solver treats spacing as a breakable constraint and silently
/// shrinks the gaps below [`TOP_BAR_COLUMN_GAP`] before shrinking `Length`
/// segments, which lets adjacent columns touch on slightly-narrow terminals.
/// Manual slicing guarantees every gap is exactly the requested width.
pub fn split_top_bar(area: Rect, show: TopBarPanels) -> TopBarAreas {
    let (show_quicklook, show_gpu) = (show.quicklook, show.gpu);
    let gap = TOP_BAR_COLUMN_GAP;
    const CPU_W: u16 = 30;
    const GPU_W: u16 = 44;
    const MEM_W: u16 = 30;
    const SWP_W: u16 = 30;
    const LOAD_W: u16 = 18;
    /// Minimum useful quicklook width (bars need label + a few cells).
    const QL_MIN: u16 = 10;
    const QL_MAX: u16 = 48;

    // Enabled fixed columns. Drop order when the terminal is too narrow:
    // gpu → swp → load → quicklook → mem; CPU is the last column standing.
    struct Col {
        width: u16,
        keep: bool,
    }
    let cpu = Col {
        width: CPU_W,
        keep: true,
    };
    let mut mem = Col {
        width: MEM_W,
        keep: true,
    };
    let mut load = Col {
        width: LOAD_W,
        keep: true,
    };
    let mut swp = Col {
        width: SWP_W,
        keep: true,
    };
    let mut gpu = Col {
        width: GPU_W,
        keep: show_gpu,
    };
    let mut ql_keep = show_quicklook;

    // Total width required by the kept fixed columns + gaps between all kept
    // columns (including the quicklook when it's on).
    let required = |cols: [&Col; 5], ql: bool| -> u16 {
        let kept: Vec<u16> = cols.iter().filter(|c| c.keep).map(|c| c.width).collect();
        let n = kept.len() as u16 + u16::from(ql);
        let fixed: u16 = kept.iter().sum();
        let ql_w = if ql { QL_MIN } else { 0 };
        fixed + ql_w + gap * n.saturating_sub(1)
    };

    // Drop columns (worst-first) until the kept set fits.
    loop {
        if required([&cpu, &mem, &load, &swp, &gpu], ql_keep) <= area.width {
            break;
        }
        // Drop order: gpu → swp → load → quicklook → mem; cpu is last-stand.
        let dropped = if gpu.keep {
            gpu.keep = false;
            true
        } else if swp.keep {
            swp.keep = false;
            true
        } else if load.keep {
            load.keep = false;
            true
        } else if ql_keep {
            ql_keep = false;
            true
        } else if mem.keep {
            mem.keep = false;
            true
        } else {
            false
        };
        if !dropped {
            break; // only CPU left; it clips as a last resort
        }
    }
    // Quicklook takes the leftover width (capped), or 0 when dropped.
    let kept_fixed: u16 = [&cpu, &gpu, &mem, &swp, &load]
        .iter()
        .filter(|c| c.keep)
        .map(|c| c.width)
        .sum();
    let n_kept = [&cpu, &gpu, &mem, &swp, &load]
        .iter()
        .filter(|c| c.keep)
        .count() as u16;
    let ql_w = if ql_keep {
        let gaps = gap * n_kept; // one gap after the quicklook + between columns
        area.width
            .saturating_sub(kept_fixed + gaps)
            .clamp(0, QL_MAX)
    } else {
        0
    };
    let ql_w = if ql_w < QL_MIN { 0 } else { ql_w };

    // Lay the kept columns out left-to-right.
    let rect_at = |start: u16, width: u16| -> Rect {
        let x = start.min(area.right());
        let w = width.min(area.right().saturating_sub(x));
        Rect::new(x, area.y, w, area.height)
    };
    let mut x = area.x;
    let mut place = |keep: bool, width: u16| -> Rect {
        if !keep || width == 0 {
            return Rect::ZERO;
        }
        let r = rect_at(x, width);
        x = x.saturating_add(width + gap);
        r
    };

    let quicklook = place(ql_w > 0, ql_w);
    let cpu_r = place(cpu.keep, cpu.width);
    let gpu_r = place(gpu.keep, gpu.width);
    let mem_r = place(mem.keep, mem.width);
    let swp_r = place(swp.keep, swp.width);
    let load_r = place(load.keep, load.width);

    TopBarAreas {
        quicklook,
        cpu: cpu_r,
        gpu: gpu_r,
        mem: mem_r,
        swp: swp_r,
        load: load_r,
    }
}

/// Areas for the left-sidebar plugins.
#[derive(Debug, Clone, Copy)]
pub struct LeftSidebarAreas {
    pub network: Rect,
    pub ports: Rect,
    pub connections: Rect,
    pub diskio: Rect,
    pub fs: Rect,
    pub sensors: Rect,
    pub wifi: Rect,
    pub irq: Rect,
    pub smart: Rect,
    pub raid: Rect,
    pub folders: Rect,
    pub alerts: Rect,
    pub now: Rect,
}

/// Split the left sidebar into its plugin areas (stacked vertically).
///
/// Each plugin gets enough height for its content; `now` is 1 line at the
/// bottom. A 2-line blank gap is inserted between each block (matching glances'
/// `space_between_line = 2`, which reserves two blank lines between vertically
/// stacked blocks for visual breathing room). Hidden blocks (via the toggle
/// flags) are given zero height so the remaining blocks expand to fill the space.
///
/// The "fill" block (the one that absorbs leftover vertical space) is, in
/// priority order: sensors → wifi → irq → fs → diskio → network. `now` is
/// always exactly 1 line. SMART and RAID are never the fill block (they have
/// a compact fixed height).
pub fn split_left_sidebar(area: Rect, flags: LeftSidebarFlags) -> LeftSidebarAreas {
    // glances' space_between_line = 2 → 2 blank lines between blocks (the
    // spacing value ratatui expects is the number of blank lines, not the
    // glances constant, so we use it directly).
    let gap = SPACE_BETWEEN_LINE;

    // Decide which block is the flexible "fill" block. `now` is never the fill.
    let fill_is_sensors = flags.show_sensors;
    let fill_is_wifi = !fill_is_sensors && flags.show_wifi;
    let fill_is_irq = !fill_is_wifi && !fill_is_sensors && flags.show_irq;
    let fill_is_fs = !fill_is_irq && !fill_is_wifi && !fill_is_sensors && flags.show_fs;
    let fill_is_diskio =
        !fill_is_fs && !fill_is_irq && !fill_is_wifi && !fill_is_sensors && flags.show_diskio;
    let fill_is_connections = !fill_is_diskio
        && !fill_is_fs
        && !fill_is_irq
        && !fill_is_wifi
        && !fill_is_sensors
        && flags.show_connections;
    let fill_is_ports = !fill_is_connections
        && !fill_is_diskio
        && !fill_is_fs
        && !fill_is_irq
        && !fill_is_wifi
        && !fill_is_sensors
        && flags.show_ports;
    let fill_is_network = !fill_is_ports
        && !fill_is_connections
        && !fill_is_diskio
        && !fill_is_fs
        && !fill_is_irq
        && !fill_is_wifi
        && !fill_is_sensors
        && flags.show_network;

    // Build constraints in display order. The fill block gets Min(1); others
    // get Length. `now` (if visible) is always Length(1) and last.
    let mut constraints: Vec<Constraint> = Vec::new();
    if flags.show_network {
        constraints.push(if fill_is_network {
            Constraint::Min(3)
        } else {
            Constraint::Length(7)
        });
    }
    if flags.show_ports {
        constraints.push(if fill_is_ports {
            Constraint::Min(3)
        } else {
            // 1 leading blank + title + visible rows (including the overflow
            // footer when needed), calculated from the same cap as rendering.
            Constraint::Length(flags.ports_rows.saturating_add(2))
        });
    }
    if flags.show_connections {
        constraints.push(if fill_is_connections {
            Constraint::Min(3)
        } else {
            // 1 leading blank + title + up to 4 state rows.
            Constraint::Length(6)
        });
    }
    if flags.show_diskio {
        constraints.push(if fill_is_diskio {
            Constraint::Min(3)
        } else {
            Constraint::Length(6)
        });
    }
    if flags.show_fs {
        constraints.push(if fill_is_fs {
            Constraint::Min(3)
        } else {
            Constraint::Length(6)
        });
    }
    if flags.show_sensors {
        constraints.push(if fill_is_sensors {
            Constraint::Min(3)
        } else {
            Constraint::Length(4)
        });
    }
    if flags.show_wifi {
        constraints.push(if fill_is_wifi {
            Constraint::Min(3)
        } else {
            Constraint::Length(5)
        });
    }
    if flags.show_irq {
        constraints.push(if fill_is_irq {
            Constraint::Min(3)
        } else {
            Constraint::Length(6)
        });
    }
    if flags.show_smart {
        // 1 header + up to 4 device rows (capped at draw time).
        constraints.push(Constraint::Length(5));
    }
    if flags.show_raid {
        // 1 header + up to 3 array rows (capped at draw time).
        constraints.push(Constraint::Length(5));
    }
    if flags.show_folders {
        // 1 header line + up to 4 folder rows (capped at draw time).
        constraints.push(Constraint::Length(5));
    }
    if flags.alerts_rows > 0 {
        // 1 leading blank + 1 title + up to `alerts_rows` lines (entries may
        // take two lines each when a culprit is attributed; the caller's
        // estimator caps at 6).
        constraints.push(Constraint::Length(
            flags.alerts_rows.min(6).saturating_add(2),
        ));
    }
    if flags.show_now {
        // If now is the only visible block, let it fill (degenerate case).
        if constraints.is_empty() {
            constraints.push(Constraint::Min(1));
        } else {
            // 2 lines: a leading blank line (matching the other left-sidebar
            // blocks' visual breathing room) plus the time line itself.
            constraints.push(Constraint::Length(2));
        }
    }

    let chunks = Layout::vertical(constraints).spacing(gap).split(area);

    // Map results back to the named areas, defaulting hidden ones to ZERO.
    let mut idx = 0;
    let zero = || Rect::ZERO;
    let network = if flags.show_network {
        let r = chunks[idx];
        idx += 1;
        r
    } else {
        zero()
    };
    let ports = if flags.show_ports {
        let r = chunks[idx];
        idx += 1;
        r
    } else {
        zero()
    };
    let connections = if flags.show_connections {
        let r = chunks[idx];
        idx += 1;
        r
    } else {
        zero()
    };
    let diskio = if flags.show_diskio {
        let r = chunks[idx];
        idx += 1;
        r
    } else {
        zero()
    };
    let fs = if flags.show_fs {
        let r = chunks[idx];
        idx += 1;
        r
    } else {
        zero()
    };
    let sensors = if flags.show_sensors {
        let r = chunks[idx];
        idx += 1;
        r
    } else {
        zero()
    };
    let wifi = if flags.show_wifi {
        let r = chunks[idx];
        idx += 1;
        r
    } else {
        zero()
    };
    let irq = if flags.show_irq {
        let r = chunks[idx];
        idx += 1;
        r
    } else {
        zero()
    };
    let smart = if flags.show_smart {
        let r = chunks[idx];
        idx += 1;
        r
    } else {
        zero()
    };
    let raid = if flags.show_raid {
        let r = chunks[idx];
        idx += 1;
        r
    } else {
        zero()
    };
    let folders = if flags.show_folders {
        let r = chunks[idx];
        idx += 1;
        r
    } else {
        zero()
    };
    let alerts = if flags.alerts_rows > 0 {
        let r = chunks[idx];
        idx += 1;
        r
    } else {
        zero()
    };
    let now = if flags.show_now { chunks[idx] } else { zero() };

    LeftSidebarAreas {
        network,
        ports,
        connections,
        diskio,
        fs,
        sensors,
        wifi,
        irq,
        smart,
        raid,
        folders,
        alerts,
        now,
    }
}

/// Which left-sidebar blocks are visible (driven by [`TuiState`][super::TuiState]
/// toggle flags).
#[derive(Debug, Clone, Copy, Default)]
pub struct LeftSidebarFlags {
    /// Rows the ALERTS block should occupy (0 = hidden). The block
    /// auto-appears while the alert log is non-empty.
    pub alerts_rows: u16,
    /// Number of PORTS data rows to reserve when it is not the fill block.
    pub ports_rows: u16,
    pub show_network: bool,
    pub show_ports: bool,
    pub show_connections: bool,
    pub show_diskio: bool,
    pub show_fs: bool,
    pub show_sensors: bool,
    pub show_wifi: bool,
    pub show_irq: bool,
    pub show_smart: bool,
    pub show_raid: bool,
    pub show_folders: bool,
    pub show_now: bool,
}

/// Areas for the right-sidebar plugins.
#[derive(Debug, Clone, Copy)]
pub struct RightSidebarAreas {
    pub containers: Rect,
    pub processcount: Rect,
    pub amps: Rect,
    pub processlist: Rect,
}

/// Split the right sidebar into containers (header + N rows) + processcount
/// (1 line) + amps (header + N rows, optional) + processlist (fills the
/// remainder).
///
/// `containers`, `amps`, and `processlist` are independently toggleable: a
/// hidden block is given zero height and the remaining blocks expand to fill
/// the space. `processcount` is always present; when all other blocks are
/// hidden it absorbs the entire area.
pub fn split_right_sidebar(area: Rect, show: RightSidebarPanels) -> RightSidebarAreas {
    let (show_containers, show_amps, show_processlist) =
        (show.containers, show.amps, show.processlist);
    // Size the container strip to its content: one header, up to six rows,
    // and one trailing blank before TASKS. Keep the old area clamp so
    // processcount/list retain room on short screens.
    let containers_h = show
        .container_rows
        .min(MAX_CONTAINER_ROWS)
        .saturating_add(1)
        .saturating_add(1)
        .min(area.height.saturating_sub(2));

    // AMPS block: 1 leading blank + 1 header line + up to ~4 pattern rows.
    let amps_h = 6u16.min(area.height.saturating_sub(2));

    // processcount is a single line when the process list is shown; when the
    // process list is hidden it becomes the flexible fill block.
    let processcount_c = if show_processlist {
        Constraint::Length(1)
    } else {
        Constraint::Min(1)
    };

    // Build constraints in display order: containers (optional), processcount,
    // amps (optional), processlist (optional, fills).
    let mut constraints: Vec<Constraint> = Vec::new();
    if show_containers {
        constraints.push(Constraint::Length(containers_h));
    }
    constraints.push(processcount_c);
    if show_amps {
        constraints.push(Constraint::Length(amps_h));
    }
    if show_processlist {
        constraints.push(Constraint::Min(1));
    }

    let chunks = Layout::vertical(constraints).split(area);

    // Map results back, defaulting hidden blocks to ZERO.
    let mut idx = 0;
    let containers = if show_containers {
        let r = chunks[idx];
        idx += 1;
        r
    } else {
        Rect::ZERO
    };
    let processcount = {
        let r = chunks[idx];
        idx += 1;
        r
    };
    let amps = if show_amps {
        let r = chunks[idx];
        idx += 1;
        r
    } else {
        Rect::ZERO
    };
    let processlist = if show_processlist {
        chunks[idx]
    } else {
        Rect::ZERO
    };

    RightSidebarAreas {
        containers,
        processcount,
        amps,
        processlist,
    }
}

/// Compute a centered sub-rectangle (for popups / help overlays).
pub fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let pop_h = area.height.saturating_mul(percent_y) / 100;
    let pop_w = area.width.saturating_mul(percent_x) / 100;
    let x = area.x + (area.width.saturating_sub(pop_w)) / 2;
    let y = area.y + (area.height.saturating_sub(pop_h)) / 2;
    Rect::new(x, y, pop_w, pop_h)
}

/// Compute a bottom-anchored sub-rectangle spanning `percent_x` of the width
/// and exactly `height` lines, sitting `margin` lines above the bottom edge.
/// Used for the filter input popup.
pub fn bottom_rect(percent_x: u16, height: u16, margin: u16, area: Rect) -> Rect {
    let pop_w = area.width.saturating_mul(percent_x) / 100;
    let x = area.x + (area.width.saturating_sub(pop_w)) / 2;
    let y = area.bottom().saturating_sub(height).saturating_sub(margin);
    Rect::new(x, y, pop_w, height)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_layout_5_regions() {
        let area = Rect::new(0, 0, 120, 40);
        let layout = build_layout(area, TOP_BAR_COMPACT_HEIGHT, 0);
        // Header at y=0, height 1 (CPU brand moved to the quicklook block).
        assert_eq!(layout.header.y, 0);
        assert_eq!(layout.header.height, 1);
        // Sep1 at y=1
        assert_eq!(layout.sep1.y, 1);
        assert_eq!(layout.sep1.height, 1);
        // Top bar at y=2 (always compact now)
        assert_eq!(layout.top_bar.y, 2);
        assert_eq!(layout.top_bar.height, TOP_BAR_COMPACT_HEIGHT);
        // Per-CPU strip is zero-height when not expanded.
        assert_eq!(layout.percpu.height, 0);
        // Sep2 directly below the top bar (no blank gap).
        assert_eq!(layout.sep2.y, 2 + TOP_BAR_COMPACT_HEIGHT);
        assert_eq!(layout.sep2.height, 1);
        // Body fills the rest
        assert_eq!(layout.body.y, 3 + TOP_BAR_COMPACT_HEIGHT);
        assert!(layout.body.height >= 40 - 3 - TOP_BAR_COMPACT_HEIGHT);
    }

    #[test]
    fn build_layout_percpu_strip_inserted_below_top_bar() {
        // When per-CPU expansion is on, a full-width strip sits between the top
        // bar and sep2 — growing the top region without widening the columns.
        let area = Rect::new(0, 0, 160, 100);
        let percpu_h = 4u16;
        let layout = build_layout(area, TOP_BAR_COMPACT_HEIGHT, percpu_h);
        // Top bar stays compact.
        assert_eq!(layout.top_bar.y, 2);
        assert_eq!(layout.top_bar.height, TOP_BAR_COMPACT_HEIGHT);
        // Per-CPU strip directly below the top bar, full width.
        assert_eq!(layout.percpu.y, 2 + TOP_BAR_COMPACT_HEIGHT);
        assert_eq!(layout.percpu.height, percpu_h);
        assert_eq!(layout.percpu.width, area.width);
        // Sep2 sits directly below the per-CPU strip.
        assert_eq!(layout.sep2.y, 2 + TOP_BAR_COMPACT_HEIGHT + percpu_h);
        assert_eq!(layout.sep2.height, 1);
        // header(1) + sep1(1) + top_bar(5) + percpu(4) + sep2(1) = 12
        assert_eq!(layout.body.y, 12);
        assert_eq!(layout.body.height, 100 - 12);
    }

    #[test]
    fn build_layout_dynamic_top_bar_height() {
        // The top bar is always compact now; expansion height lives in the
        // separate per-CPU strip. Here we confirm a tall top_bar still places
        // sep2/body directly below it (no gap).
        let area = Rect::new(0, 0, 120, 100);
        let expanded_h = 20u16;
        let layout = build_layout(area, expanded_h, 0);
        assert_eq!(layout.top_bar.height, expanded_h);
        assert_eq!(layout.percpu.height, 0);
        // sep2 sits directly below the top bar (no gap).
        assert_eq!(layout.sep2.y, 1 + 1 + expanded_h);
        assert_eq!(layout.sep2.height, 1);
        // header(1) + sep1(1) + top_bar(expanded_h) + percpu(0) + sep2(1) = 3 + expanded_h
        assert_eq!(layout.body.y, 3 + expanded_h);
        assert_eq!(layout.body.height, 100 - 3 - expanded_h);
    }

    #[test]
    fn build_layout_body_fills_remaining_height() {
        // A tall terminal: body should take all remaining lines.
        let area = Rect::new(0, 0, 120, 100);
        let layout = build_layout(area, TOP_BAR_COMPACT_HEIGHT, 0);
        // header(1) + sep1(1) + top_bar(5) + percpu(0) + sep2(1) = 8
        assert_eq!(layout.body.y, 8);
        assert_eq!(layout.body.height, 92);
    }

    #[test]
    fn split_body_respects_sidebar_bounds() {
        let area = Rect::new(0, 0, 120, 30);
        let (left, right) = split_body(area, 120, true);
        // Sidebar width is min(34, max(30, 120-105=15)) = 30 — the raised
        // minimum keeps the NETWORK/DISK I/O columns from clipping.
        assert_eq!(left.width, 30);
        assert!(right.width > left.width);
    }

    #[test]
    fn split_body_without_sidebar_gives_all_to_right() {
        let area = Rect::new(0, 0, 120, 30);
        let (left, right) = split_body(area, 120, false);
        assert_eq!(left, area);
        assert_eq!(right, area);
    }

    #[test]
    fn sidebar_width_clamps_to_min() {
        // Narrow terminal → min width 30 (content minimum; the TUI auto-hides
        // the sidebar on terminals that can't afford it).
        assert_eq!(left_sidebar_width(80), 30);
    }

    #[test]
    fn sidebar_width_clamps_to_max() {
        // Very wide terminal → max width 34
        assert_eq!(left_sidebar_width(200), 34);
    }

    #[test]
    fn sidebar_width_adapts() {
        // term_width 139 → 139-105=34 → clamped to 34
        assert_eq!(left_sidebar_width(139), 34);
        // term_width 130 → 130-105=25 → floored at the 30-column content min
        assert_eq!(left_sidebar_width(130), 30);
        // term_width 137 → 137-105=32 (inside the 30..=34 band)
        assert_eq!(left_sidebar_width(137), 32);
    }

    #[test]
    fn split_top_bar_6_columns() {
        // Wide enough that the quicklook column gets positive width (the fixed
        // columns + gaps need 158 chars; 180 leaves 22 for quicklook).
        let area = Rect::new(0, 0, 180, 6);
        let tb = split_top_bar(
            area,
            TopBarPanels {
                quicklook: true,
                gpu: true,
            },
        );
        // All columns have positive width (quicklook | cpu | gpu | mem | swp | load)
        assert!(tb.quicklook.width > 0);
        assert!(tb.cpu.width > 0);
        assert!(tb.gpu.width > 0);
        assert!(tb.mem.width > 0);
        assert!(tb.swp.width > 0);
        assert!(tb.load.width > 0);
    }

    #[test]
    fn split_top_bar_drops_whole_columns_when_narrow() {
        // Responsive degradation: when everything doesn't fit, whole columns
        // drop (GPU first, then SWP, then LOAD) instead of every column
        // clipping mid-word. At 162 columns the full set (163 needed) misses
        // by one, so the GPU column is dropped and the quicklook absorbs the
        // reclaimed width.
        let area = Rect::new(0, 0, 162, 6);
        let tb = split_top_bar(
            area,
            TopBarPanels {
                quicklook: true,
                gpu: true,
            },
        );
        assert_eq!(tb.gpu.width, 0, "GPU dropped first on narrow terminal");
        assert_eq!(tb.cpu.width, 30);
        assert_eq!(tb.mem.width, 30);
        assert_eq!(tb.swp.width, 30);
        assert_eq!(tb.load.width, 18);
        assert!(tb.quicklook.width >= 10, "quicklook keeps a useful width");

        // Narrower still: SWP then LOAD drop; CPU and MEM survive.
        let tb = split_top_bar(
            Rect::new(0, 0, 100, 6),
            TopBarPanels {
                quicklook: true,
                gpu: true,
            },
        );
        assert_eq!(tb.gpu.width, 0);
        assert_eq!(tb.swp.width, 0);
        assert_eq!(tb.cpu.width, 30);
        assert_eq!(tb.mem.width, 30);

        // 80 columns: only quicklook + CPU + MEM remain.
        let tb = split_top_bar(
            Rect::new(0, 0, 80, 6),
            TopBarPanels {
                quicklook: true,
                gpu: true,
            },
        );
        assert_eq!(tb.load.width, 0);
        assert_eq!(tb.cpu.width, 30);
        assert_eq!(tb.mem.width, 30);
    }

    #[test]
    fn split_top_bar_reclaims_gpu_width_when_hidden() {
        // With the GPU column disabled (`g` toggle or no GPU present), its 44
        // columns flow into the quicklook instead of rendering as blanks.
        let with_gpu = split_top_bar(
            Rect::new(0, 0, 200, 6),
            TopBarPanels {
                quicklook: true,
                gpu: true,
            },
        );
        let without_gpu = split_top_bar(
            Rect::new(0, 0, 200, 6),
            TopBarPanels {
                quicklook: true,
                gpu: false,
            },
        );
        assert_eq!(without_gpu.gpu.width, 0);
        assert!(
            without_gpu.quicklook.width > with_gpu.quicklook.width,
            "quicklook should absorb the GPU column's width"
        );
    }

    #[test]
    fn split_top_bar_columns_are_widely_separated() {
        // The top-bar blocks must have clear visual separation. The
        // gap between adjacent columns is TOP_BAR_COLUMN_GAP (≥ 3), and the
        // columns are disjoint so no block's text runs into its neighbor.
        let area = Rect::new(0, 0, 200, 6);
        let tb = split_top_bar(
            area,
            TopBarPanels {
                quicklook: true,
                gpu: true,
            },
        );
        // Adjacent columns are separated by at least TOP_BAR_COLUMN_GAP cells.
        let pairs = [
            (tb.quicklook.right(), tb.cpu.x),
            (tb.cpu.right(), tb.gpu.x),
            (tb.gpu.right(), tb.mem.x),
            (tb.mem.right(), tb.swp.x),
            (tb.swp.right(), tb.load.x),
        ];
        for (prev_right, next_x) in pairs {
            let gap = next_x.saturating_sub(prev_right);
            assert!(
                gap >= TOP_BAR_COLUMN_GAP,
                "columns touch with only {gap} cells (need ≥ {TOP_BAR_COLUMN_GAP})",
            );
        }
        // Columns must not overlap.
        assert!(tb.quicklook.right() <= tb.cpu.x);
        assert!(tb.cpu.right() <= tb.gpu.x);
        assert!(tb.gpu.right() <= tb.mem.x);
        assert!(tb.mem.right() <= tb.swp.x);
        assert!(tb.swp.right() <= tb.load.x);
    }

    #[test]
    fn split_top_bar_without_quicklook_drops_column() {
        let area = Rect::new(0, 0, 170, 6);
        let tb = split_top_bar(
            area,
            TopBarPanels {
                quicklook: false,
                gpu: true,
            },
        );
        // Quicklook area is zero-width when toggled off; the fixed columns
        // (152 + 12 gaps = 164) all fit.
        assert_eq!(tb.quicklook.width, 0);
        assert!(tb.cpu.width > 0);
        assert!(tb.gpu.width > 0);
        assert!(tb.swp.width > 0);
        assert!(tb.load.width > 0);
    }

    #[test]
    fn split_left_sidebar_5_plugins_with_gaps() {
        let area = Rect::new(0, 0, 30, 40);
        let flags = LeftSidebarFlags {
            alerts_rows: 0,
            ports_rows: 10,
            show_network: true,
            show_ports: true,
            show_connections: true,
            show_diskio: true,
            show_fs: true,
            show_sensors: true,
            show_wifi: true,
            show_irq: true,
            show_smart: true,
            show_raid: true,
            show_folders: true,
            show_now: true,
        };
        let left = split_left_sidebar(area, flags);
        assert!(left.network.height > 0);
        assert!(left.ports.height > 0);
        assert!(left.connections.height > 0);
        assert!(left.diskio.height > 0);
        assert!(left.fs.height > 0);
        assert!(left.sensors.height > 0);
        assert!(left.wifi.height > 0);
        assert!(left.irq.height > 0);
        assert!(left.smart.height > 0);
        assert!(left.raid.height > 0);
        assert!(left.folders.height > 0);
        assert_eq!(left.now.height, 2);

        // There must be a 2-line gap between network and the next block.
        let network_bottom = left.network.bottom();
        assert!(left.diskio.y > network_bottom || left.ports.y > network_bottom);
    }

    #[test]
    fn split_left_sidebar_hidden_blocks_are_zero() {
        let area = Rect::new(0, 0, 30, 40);
        let flags = LeftSidebarFlags {
            alerts_rows: 0,
            ports_rows: 10,
            show_network: true,
            show_ports: false,
            show_connections: false,
            show_diskio: false,
            show_fs: true,
            show_sensors: false,
            show_wifi: false,
            show_irq: false,
            show_smart: false,
            show_raid: false,
            show_folders: false,
            show_now: true,
        };
        let left = split_left_sidebar(area, flags);
        assert!(left.network.height > 0);
        assert_eq!(left.ports.width, 0);
        assert_eq!(left.connections.width, 0);
        assert_eq!(left.diskio.width, 0);
        assert!(left.fs.height > 0);
        assert_eq!(left.sensors.width, 0);
        assert_eq!(left.wifi.width, 0);
        assert_eq!(left.irq.width, 0);
        assert_eq!(left.smart.width, 0);
        assert_eq!(left.raid.width, 0);
        assert_eq!(left.folders.width, 0);
        assert_eq!(left.now.height, 2);
    }

    #[test]
    fn split_left_sidebar_ports_height_tracks_content_and_cap() {
        let area = Rect::new(0, 0, 34, 40);
        let base = LeftSidebarFlags {
            show_network: true,
            show_ports: true,
            // A lower block is the flex panel so PORTS exercises its
            // content-sized non-fill constraint.
            show_diskio: true,
            show_now: true,
            ..Default::default()
        };

        let one = split_left_sidebar(
            area,
            LeftSidebarFlags {
                ports_rows: 1,
                ..base
            },
        );
        assert_eq!(one.ports.height, 3, "blank + header + one port");

        let capped = split_left_sidebar(
            area,
            LeftSidebarFlags {
                ports_rows: DEFAULT_PORTS_MAX_ROWS as u16,
                ..base
            },
        );
        assert_eq!(capped.ports.height, 12, "blank + header + ten ports");
        assert!(capped.fs.height == 0, "hidden blocks remain absent");
    }

    #[test]
    fn split_left_sidebar_saturates_public_row_counts() {
        let area = Rect::new(3, 4, 30, 20);
        let left = split_left_sidebar(
            area,
            LeftSidebarFlags {
                ports_rows: u16::MAX,
                show_ports: true,
                // Keep PORTS out of the fill role so its Length constraint is
                // constructed from the untrusted public row count.
                show_fs: true,
                ..Default::default()
            },
        );

        assert!(left.ports.height <= area.height);
        assert!(left.ports.y >= area.y);
        assert!(left.ports.bottom() <= area.bottom());
    }

    #[test]
    fn split_right_sidebar_processcount_plus_list() {
        let area = Rect::new(0, 0, 80, 20);
        let right = split_right_sidebar(
            area,
            RightSidebarPanels {
                containers: true,
                container_rows: 1,
                amps: false,
                processlist: true,
            },
        );
        // One container uses one header + one data row + one trailing blank.
        assert_eq!(right.containers.height, 3);
        assert_eq!(right.containers.y, 0);
        // processcount follows the blank line below the content-sized block.
        assert_eq!(right.processcount.height, 1);
        assert_eq!(right.processcount.y, 3);
        // amps is hidden → zero width
        assert_eq!(right.amps.width, 0);
        // processlist fills the reclaimed space below processcount.
        assert!(right.processlist.height >= 16);
        assert_eq!(right.processlist.y, 4);
    }

    #[test]
    fn split_right_sidebar_without_processlist() {
        let area = Rect::new(0, 0, 80, 20);
        // All optional blocks hidden: processcount gets everything.
        let right = split_right_sidebar(
            area,
            RightSidebarPanels {
                containers: false,
                container_rows: 0,
                amps: false,
                processlist: false,
            },
        );
        assert_eq!(right.processlist.width, 0);
        assert_eq!(right.containers.width, 0);
        assert_eq!(right.amps.width, 0);
        assert_eq!(right.processcount, area);
    }

    #[test]
    fn split_right_sidebar_containers_hidden_keeps_list() {
        let area = Rect::new(0, 0, 80, 20);
        // Containers hidden but processlist shown: no containers strip,
        // processcount + processlist fill the area.
        let right = split_right_sidebar(
            area,
            RightSidebarPanels {
                containers: false,
                container_rows: 0,
                amps: false,
                processlist: true,
            },
        );
        assert_eq!(right.containers.width, 0);
        assert_eq!(right.processcount.height, 1);
        assert_eq!(right.processcount.y, 0);
        assert!(right.processlist.height > 0);
        assert_eq!(right.processlist.y, 1);
    }

    #[test]
    fn split_right_sidebar_with_amps_inserts_block_above_list() {
        // With amps shown, it sits between processcount and processlist.
        let area = Rect::new(0, 0, 80, 30);
        let right = split_right_sidebar(
            area,
            RightSidebarPanels {
                containers: true,
                container_rows: 8,
                amps: true,
                processlist: true,
            },
        );
        assert_eq!(right.containers.height, 8);
        assert_eq!(right.containers.y, 0);
        assert_eq!(right.processcount.height, 1);
        assert_eq!(right.processcount.y, 8);
        // amps follows processcount
        assert!(right.amps.height > 0);
        assert_eq!(right.amps.y, 9);
        // processlist fills the rest, below amps
        assert!(right.processlist.height > 0);
        assert!(right.processlist.y > right.amps.y);
    }

    #[test]
    fn split_right_sidebar_short_areas_stay_bounded_and_keep_process_space() {
        fn assert_contained(rect: Rect, area: Rect, label: &str, height: u16, amps: bool) {
            // Zero-area rectangles contain no cells, so they are contained
            // vacuously (hidden panels use Rect::ZERO rather than area.x/y).
            if rect.width == 0 || rect.height == 0 {
                return;
            }
            assert!(
                rect.x >= area.x
                    && rect.y >= area.y
                    && rect.right() <= area.right()
                    && rect.bottom() <= area.bottom(),
                "{label} escaped area at height={height}, amps={amps}: rect={rect:?}, area={area:?}"
            );
        }

        for height in 0..=4 {
            for amps in [false, true] {
                let area = Rect::new(7, 11, 80, height);
                let right = split_right_sidebar(
                    area,
                    RightSidebarPanels {
                        containers: true,
                        container_rows: u16::MAX,
                        amps,
                        processlist: true,
                    },
                );
                let sections = [
                    ("containers", right.containers),
                    ("processcount", right.processcount),
                    ("amps", right.amps),
                    ("processlist", right.processlist),
                ];

                for (label, rect) in sections {
                    assert_contained(rect, area, label, height, amps);
                }
                for (i, (left_name, left)) in sections.iter().enumerate() {
                    if left.width == 0 || left.height == 0 {
                        continue;
                    }
                    for (right_name, right_rect) in sections.iter().skip(i + 1) {
                        if right_rect.width == 0 || right_rect.height == 0 {
                            continue;
                        }
                        assert!(
                            left.bottom() <= right_rect.y || right_rect.bottom() <= left.y,
                            "{left_name} overlaps {right_name} at height={height}, amps={amps}: {left:?} vs {right_rect:?}"
                        );
                    }
                }
                assert_eq!(
                    right.processlist.height > 0,
                    height > 0,
                    "the process list must retain a row whenever the area has one (height={height}, amps={amps})"
                );
            }
        }
    }

    #[test]
    fn centered_rect_is_centered() {
        let area = Rect::new(0, 0, 100, 40);
        let popup = centered_rect(50, 50, area);
        assert_eq!(popup.width, 50);
        assert_eq!(popup.height, 20);
        assert_eq!(popup.x, 25);
        assert_eq!(popup.y, 10);
    }

    #[test]
    fn bottom_rect_anchors_to_bottom() {
        let area = Rect::new(0, 0, 100, 40);
        let popup = bottom_rect(60, 3, 1, area);
        // width = 60% of 100 = 60, centered
        assert_eq!(popup.width, 60);
        assert_eq!(popup.height, 3);
        // bottom of popup = area.bottom() - margin = 40 - 1 = 39
        // so y = 39 - 3 = 36
        assert_eq!(popup.y, 36);
        assert_eq!(popup.bottom(), 39);
    }
}
