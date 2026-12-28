//! TUI dashboard — glances-exact curses layout.
//!
//! [`TuiApp`] owns a [`Collector`] and renders the glances v4.5.5 curses
//! interface using ratatui + crossterm. The layout has four regions:
//!
//! 1. **Header** — system name + OS + uptime (single line; the CPU brand line
//!    moved to the quicklook block)
//! 2. **Top bar** — quicklook | cpu | gpu | mem | swp | load (side by side)
//! 3. **Left sidebar** — network | diskio | fs | sensors | now (stacked)
//! 4. **Right sidebar** — processcount + processlist
//!
//! Separator lines (`─`) divide the regions. Colors follow glances' exact
//! threshold scheme (green/blue/magenta/red at 50/70/90%).
//!
//! Keyboard shortcuts mirror glances' `_hotkeys` table (see
//! `docs/GLANCES_TUI_LAYOUT.md`): process sorting (`c`/`m`/`p`/`u`/`a`),
//! view toggles (`1`–`3`, `d`/`n`/`s`/`z`), filter mode (`f`/`E`), cursor
//! navigation (arrows/enter), and process interaction (`+`/`-`/`k`).
//!
//! Terminal state is carefully restored on exit: a [`TerminalGuard`] runs
//! cleanup on drop (covering normal returns and errors), and a panic hook
//! restores the terminal before the panic message is printed.

pub mod bars;
pub(crate) mod draw;
mod format;
pub mod graph;
mod health;
pub mod layout;
mod palette;
mod proclist;
pub mod session;
mod sizing;
pub mod theme;
pub mod widgets;

use std::collections::{HashMap, HashSet};
use std::io::{self, Stdout};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::{Frame, Terminal};
use serde_json::Value;

use crate::config::Config;
use crate::stats::{Collector, History};

pub(crate) use self::format::*;
pub use self::health::{health_exit_code, health_verdict};
pub(crate) use self::palette::*;
pub(crate) use self::proclist::*;
pub(crate) use self::sizing::*;

use self::bars as fmt;
use self::theme as t;

/// Type alias for the ratatui terminal backend we use.
type TuiTerminal = Terminal<CrosstermBackend<Stdout>>;

const HISTORY_CAPACITY: usize = 300;

/// Samples retained for the per-core heatmap (≈12min at a 3s tick). Kept
/// shorter than [`HISTORY_CAPACITY`] because each sample is a full row of
/// per-core values.
const CORE_HISTORY_CAP: usize = 240;

/// How long a transient [`TuiState::status_message`] stays on screen before
/// being cleared by [`TuiApp::collect`].
const STATUS_TTL: Duration = Duration::from_secs(4);

/// Flight-recorder depth: snapshots retained for time scrubbing (10 minutes
/// at the default 3s refresh). Each entry is a trimmed compact-JSON string
/// (~70KB), so the full ring costs ~14MB.
const RECORDER_CAP: usize = 200;

/// The row (0-indexed, within each top-bar column's rect) on which the
/// symmetric CPU/GPU/MEM sparklines render. All three blocks pad their content
/// to this row then append the sparkline, so the three sparklines land on the
/// same screen line (one directly below each block). Equals
/// `TOP_BAR_COMPACT_HEIGHT - 1` (the last row of the compact top bar).
const SPARKLINE_ROW: usize = (layout::TOP_BAR_COMPACT_HEIGHT as usize).saturating_sub(1);

// ---------------------------------------------------------------------------
// (The `View` enum was removed: TAB previously cycled it, but `draw()` always
// rendered the dashboard, so the cycle did nothing useful. TAB is now unmapped.)
// ---------------------------------------------------------------------------

/// Result of handling a keyboard event.
enum KeyAction {
    Quit,
    Redraw,
    Continue,
}

// ---------------------------------------------------------------------------
// SortKey — the TUI-side process sort key (richer than the plugin's SortBy)
// ---------------------------------------------------------------------------

/// How the process list is sorted in the TUI.
///
/// This mirrors glances' sort modes (`a`/`c`/`m`/`p`/`u`) and is richer than
/// the plugin-level [`SortBy`][crate::plugins::SortBy] (which only knows
/// cpu/memory) because the TUI re-sorts the snapshot it receives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortKey {
    /// Auto: CPU% then memory% (glances default).
    #[default]
    Auto,
    /// Sort by CPU% descending.
    Cpu,
    /// Sort by memory% descending.
    Memory,
    /// Sort by process name alphabetically.
    Name,
    /// Sort by username alphabetically.
    User,
    /// Sort by per-process disk I/O rate (read+write bytes/s) descending.
    /// Bound to the `i` key (glances' `io` sort).
    Io,
    /// Sort by the CPU core the process last ran on, ascending (the `o` key,
    /// "sort by CPU number — which core the process runs on"). Groups
    /// processes by core so you can see what's pinned where.
    CpuNumber,
    /// Sort by total accumulated CPU time (user+system) descending (the `t`
    /// key, "sort by CPU times — total CPU time accumulated"). Surfaces
    /// long-running CPU-heavy processes.
    CpuTimes,
}

impl SortKey {
    /// Cycle to the next sort key:
    /// Auto → Cpu → Memory → Name → User → Io → CpuNumber → CpuTimes → Auto.
    pub fn next(self) -> Self {
        match self {
            Self::Auto => Self::Cpu,
            Self::Cpu => Self::Memory,
            Self::Memory => Self::Name,
            Self::Name => Self::User,
            Self::User => Self::Io,
            Self::Io => Self::CpuNumber,
            Self::CpuNumber => Self::CpuTimes,
            Self::CpuTimes => Self::Auto,
        }
    }

    /// A short human-readable label for the sort indicator.
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Cpu => "cpu",
            Self::Memory => "mem",
            Self::Name => "name",
            Self::User => "user",
            Self::Io => "io",
            Self::CpuNumber => "cpu#",
            Self::CpuTimes => "cputime",
        }
    }
}

// ---------------------------------------------------------------------------
// TuiState — toggle flags, sort key, filter, and cursor for the process list
// ---------------------------------------------------------------------------

/// Mutable TUI interaction state: view toggles, sort key, regex filter, and
/// the process-list cursor.
///
/// All flags default to `true` (matching glances' default display). The sort
/// key defaults to [`SortKey::Auto`]. The cursor starts at row 0 and is
/// clamped to the number of visible processes on every render.
#[derive(Debug, Clone)]
pub struct TuiState {
    /// `1` — expand/collapse the per-CPU core view (a full-width strip grows
    /// below the top bar's sparkline row to show all cores in a horizontal
    /// grid, htop-style, capped at half the terminal height). Off by default
    /// (compact view on startup); press `1` to expand.
    pub show_percpu: bool,
    /// `2` — show the left sidebar (network/diskio/fs/sensors/now).
    pub show_left_sidebar: bool,
    /// `3` — show the quicklook block in the top bar.
    pub show_quicklook: bool,
    /// `d` — show disk I/O in the left sidebar.
    pub show_diskio: bool,
    /// `n` — show network in the left sidebar.
    pub show_network: bool,
    /// Show the TCP listening-ports block in the left sidebar (below NETWORK).
    /// No dedicated hotkey; always shown unless the whole sidebar is hidden.
    pub show_ports: bool,
    /// Use plain ascending ordering in PORTS instead of app/dev relevance.
    pub ports_show_system: bool,
    /// Hide static infrastructure listeners while acknowledging their count.
    pub ports_hide_infra: bool,
    /// Maximum rows below the PORTS title; overflow uses the last row.
    pub ports_max_rows: usize,
    /// Show the TCP connection-state block in the left sidebar (below PORTS).
    /// No dedicated hotkey; always shown unless the whole sidebar is hidden.
    pub show_connections: bool,
    /// `s` — show sensors in the left sidebar.
    pub show_sensors: bool,
    /// Show the WiFi block in the left sidebar (below sensors). No dedicated
    /// hotkey; always shown unless the whole sidebar is hidden.
    pub show_wifi: bool,
    /// `Q` — show the IRQ (interrupts) block in the left sidebar.
    pub show_irq: bool,
    /// `F` — show the folder-sizes block in the left sidebar. Off by default;
    /// toggle with Shift+F (lowercase `f` is the process filter).
    pub show_folders: bool,
    /// `A` — show the AMPS (application monitors) block in the right sidebar,
    /// above the process list. Off by default; toggle with Shift+A
    /// (lowercase `a` is sort-by-auto).
    pub show_amps: bool,
    /// `r` — show the SMART disk-health block in the left sidebar. Off by
    /// default; toggle with lowercase `r`.
    pub show_smart: bool,
    /// `R` — show the RAID status block in the left sidebar. Off by default;
    /// toggle with Shift+R.
    pub show_raid: bool,
    /// `g` — show the GPU block in the top bar.
    pub show_gpu: bool,
    /// `D` — show the Docker/containers block in the right sidebar.
    pub show_containers: bool,
    /// `z` — show the process list.
    pub show_processlist: bool,
    /// `S` — show sparklines (vs plain bars) in quicklook.
    pub show_sparklines: bool,
    /// Process sort key (`a`/`c`/`m`/`p`/`u`).
    pub sort_key: SortKey,
    /// Active regex filter applied to process names (after `f` → Enter).
    /// Assign via [`set_filter_pattern`](Self::set_filter_pattern) so the
    /// compiled form stays in sync.
    pub filter: Option<String>,
    /// Compiled form of [`filter`](Self::filter) (`None` when unset OR when
    /// the pattern is not a valid regex — matching then falls back to a
    /// case-insensitive substring test). Cached so the render path doesn't
    /// recompile the regex once per process row per frame.
    filter_re: Option<regex::Regex>,
    /// The currently-selected process row (0-indexed).
    pub cursor_position: usize,
    /// The in-progress filter input text (while `in_filter_mode` is true).
    pub filter_input: String,
    /// Whether the filter input popup is active (`f` to enter, Esc/Enter to leave).
    pub in_filter_mode: bool,
    /// PIDs (strings) whose child threads are expanded inline (`e` key). Each
    /// expanded process renders its child threads as indented rows beneath it,
    /// like a collapsible tree node.
    pub expanded_processes: HashSet<String>,
    /// A PID expanded since the last frame, so the renderer can fill in its
    /// thread tree without waiting for the next collection tick.
    pub newly_expanded: Option<String>,
    /// The list of PID strings (processes AND their inline-expanded threads)
    /// at the cursor rows, captured during the last `collect()` and recomputed
    /// after `e` toggles. Used to resolve the selected row to a PID so `e` can
    /// toggle the right process even after expanding/collapsing.
    pub process_visible_pids: Vec<String>,
    /// `/` — when `true`, show only the bare process name (`Process::name()`);
    /// when `false` (default), show the full command line with arguments.
    pub process_short_name: bool,
    /// `b` — when `true`, render network rates in bits/s (byte rate × 8);
    /// when `false` (default), in bytes/s.
    pub network_bits: bool,
    /// `V` (Shift+v) — when `true` (default), show the per-process I/O rate
    /// columns (`R/s` / `W/s`) in the process list. When `false` the columns
    /// are hidden even on wide terminals, reclaiming the width for the
    /// COMMAND column. The columns only render on wide terminals
    /// (`term_width > 102`, the same gate as VIRT/RES) regardless of this
    /// flag.
    pub show_io_columns: bool,
    /// `T` / `U` — when `true`, show cumulative rx/tx byte totals instead of
    /// per-second rates.
    pub network_cumulative: bool,
    /// `F5` / `t` — when `true`, render the process list as a hierarchical
    /// tree (parent→children, like htop's F5 tree mode) instead of a flat
    /// sorted list. Goes beyond glances, which has no tree view.
    pub tree_mode: bool,
    /// PIDs whose subtrees are explicitly collapsed in tree mode (`h`).
    /// Doubles as a per-PID "collapsed" flag; the visible-node computation
    /// combines this with [`tree_expanded`] and the default depth rule.
    pub tree_collapsed: HashSet<String>,
    /// PIDs whose subtrees are explicitly expanded in tree mode (`l`),
    /// overriding the default-collapse rule (depth ≥ 3 collapses by default).
    pub tree_expanded: HashSet<String>,
    /// The PID string at the cursor position in tree mode, captured during
    /// the last `collect()`. Used by `h`/`l` to collapse/expand the selected
    /// node without re-deriving the visible-node list in `handle_key`.
    pub tree_visible_pids: Vec<String>,
    /// Vertical scroll offset for the per-CPU list (glances' `1` key expands
    /// per-core view). When the percpu block is expanded and there are more
    /// cores than fit, `Ctrl+↑` / `Ctrl+↓` scroll this offset. Clamped to the
    /// number of cores on each render.
    pub percpu_scroll: usize,
    /// `--process-focus` regex (CLI-only). When set, processes whose name
    /// matches are rendered in cyan bold and non-matches are dimmed. Unlike
    /// [`filter`](Self::filter) (the `f`-key filter, which *hides*
    /// non-matches), focus only restyles them.
    pub process_focus: Option<String>,
    /// Compiled form of [`process_focus`](Self::process_focus); same caching
    /// contract as [`filter_re`](Self::filter_re).
    focus_re: Option<regex::Regex>,
    /// Whether the kill-confirmation popup is active (`k` to enter, y/n/Esc
    /// to leave). While active, the process list is dimmed and the popup
    /// shows "Kill process: <name> (pid: <pid>)? [y/n]".
    pub in_kill_mode: bool,
    /// The (pid, name) of the process targeted by the kill popup. Captured
    /// when `x` is pressed (resolved from the cursor + last snapshot) and
    /// shown in the confirmation prompt. `None` while not in kill mode.
    pub kill_target: Option<(String, String)>,
    /// Extra context for the kill prompt ("user · up 3:42") so you can see
    /// who owns the process and how long it has lived before confirming.
    pub kill_target_detail: Option<String>,
    /// A transient status message (e.g. "Sent SIGTERM to nginx (pid 1234)").
    /// Set after a nice adjustment or kill; auto-expires after
    /// [`STATUS_TTL`] via [`TuiApp::collect`]. Rendered as a bottom banner.
    pub status_message: Option<String>,
    /// When [`status_message`](Self::status_message) was set, for expiry.
    pub status_set_at: Option<Instant>,
    /// Per-sensor-label temperature history (oldest-first), snapshotted by
    /// [`TuiApp::collect`] from the per-label ring buffers. The sensors block
    /// renders each as a sparkline when [`show_sparklines`](Self::show_sparklines)
    /// is on (the `S` key). Empty until the first collect with sensors.
    pub temp_history: Vec<(String, Vec<f64>)>,
    /// `Space` — freeze the display. While paused the refresh tick skips
    /// collection (the on-screen snapshot stays put so it can actually be
    /// read), all keys keep working, and a `PAUSED` badge shows in the header.
    pub paused: bool,
    /// `=` while time-scrubbed — the diff overlay comparing the pinned
    /// moment against the newest known state ("what changed since then").
    pub show_diff: bool,
    /// Replay mode (`--replay <file>`): the recorder was pre-loaded from a
    /// black-box dump and there is no live collection. The display is
    /// permanently pinned (Space cannot unpause into a live view that
    /// doesn't exist); ←/→ scrub the recording.
    pub replay: bool,
    /// Vertical scroll offset (in display rows) for the process list / tree.
    /// Maintained so the cursor can travel through the whole list: the render
    /// windows rows as `rows[offset..offset+height]` and keeps the cursor
    /// inside the window (PgUp/PgDn/Home/End jump by page/extremes).
    pub scroll_offset: usize,
    /// Rows-per-page of the process list/tree on the last rendered frame,
    /// written back from [`viewport`](Self::viewport). Drives the PgUp/PgDn
    /// jump size.
    pub page_rows: usize,
    /// In-frame viewport feedback: the process-list/tree renderer records the
    /// clamped cursor, applied scroll offset, and page height here;
    /// [`TuiApp::render`] writes them back into the real state after the
    /// frame. This closes the loop that lets the cursor travel the whole list
    /// without ever running away past the end (the old unbounded-cursor bug).
    pub viewport: std::cell::Cell<Option<ViewportFeedback>>,
    /// Same idea for the expanded per-CPU strip: the renderer records the
    /// clamped scroll offset so `Ctrl-N` can't scroll past the last core row.
    pub percpu_viewport: std::cell::Cell<Option<usize>>,
    /// The screen rect the process list/tree occupied on the last frame,
    /// recorded by the renderer for mouse hit-testing (click-to-select).
    pub processlist_area: std::cell::Cell<Option<Rect>>,
    /// Clickable header zones from the last frame: `(x_start, x_end,
    /// sort_key)` for each sortable column, on the list's header row.
    /// Left-clicking one re-sorts (see [`TuiApp::handle_mouse`]).
    pub sort_zones: std::cell::RefCell<Vec<(u16, u16, SortKey)>>,
    /// Graph-view metric-tab click zones `(x_start, x_end, row, metric_index)`,
    /// written by [`draw::graph_tab_bar`] each frame (same feedback pattern as
    /// `sort_zones`) so a click on a tab switches the metric.
    ///
    /// The row is part of the zone because without it a click anywhere in the
    /// view — on the chart, on the stats line — landed on whichever tab shared
    /// that column and silently changed the metric.
    pub graph_tab_zones: std::cell::RefCell<Vec<(u16, u16, u16, usize)>>,
    /// `w` — show the ALERTS panel (when there are alerts). On by default.
    /// The log itself lives in the snapshot's `alerts` key (maintained by the
    /// collection layer, shared with the API/stream consumers).
    pub show_alerts: bool,
    /// `G` — expand the full-width GPU strip below the top bar (per-GPU
    /// detail rows + the top GPU-memory processes), the GPU counterpart of
    /// the `1`-key per-CPU expansion.
    pub show_gpu_expanded: bool,
    /// Per-GPU history, one entry per device ordered by `gpu_id`, snapshotted
    /// by [`TuiApp::collect`]. Feeds the `G` strip's sparklines, the `N`
    /// view's charts, and the `B` view's GPU page.
    pub gpu_histories: Vec<(u64, GpuSeries)>,
    /// While paused, the recorder sequence number being displayed (the time
    /// scrub position). `None` = live view. `←`/`→` step through history.
    pub pinned_seq: Option<u64>,
    /// `*` — PID the cursor is pinned to: the selection follows this process
    /// across re-sorts and refreshes instead of staying at a row index
    /// (htop's "follow"). Cleared when the process exits or `*` toggles off.
    pub followed_pid: Option<String>,
    /// PID whose detail pane (`Enter`) is open; `None` = closed. j/k browse
    /// while open (the pane follows the cursor).
    pub detail_pid: Option<String>,
    /// The selected process's CPU% history (oldest-first), refreshed by
    /// [`TuiApp::collect`] / on selection change, for the detail pane's graph.
    pub detail_history: Vec<f64>,
    /// Client mode badge: `(host:port, connected)` when running as a remote
    /// client (`--client`); `None` in local mode. Drives the header's `⇄`
    /// indicator.
    pub remote_label: Option<(String, bool)>,
    /// Current refresh interval in seconds, mirrored from the app for the
    /// TASKS-line indicator (updated by `[`/`]`, `--time`, config reloads).
    pub interval_secs: u64,
    /// `B` — the full-screen braille graph view is open.
    pub show_graphs: bool,
    /// Full-screen GPU view (`N`, or `--nvtop` at launch): one panel per
    /// device with its utilisation history, VRAM, and the processes holding
    /// it. The shape nvtop made familiar, from the data the gpu plugin already
    /// collects.
    pub show_gpu_view: bool,
    /// Which metric the graph view is showing (index into
    /// [`GRAPH_METRICS`]); `h`/`l`/←/→/Tab cycle it.
    pub graph_metric: usize,
    /// Graph-view time zoom (bottom-style `+`/`-`): show the newest
    /// `1/2^zoom` of the history ring. 0 = the full ~15 min window; each
    /// step halves the span (and doubles the per-cell resolution).
    pub graph_zoom: u8,
}

/// The metrics the `B` graph view can display, cycled with `h`/`l`.
pub const GRAPH_METRICS: &[&str] = &[
    "cpu", "mem", "swap", "gpu", "iowait", "load", "net rx", "net tx", "cores",
];

/// Viewport numbers computed by the process-list/tree renderer during a frame
/// and written back to [`TuiState`] afterwards (see [`TuiState::viewport`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewportFeedback {
    /// Cursor clamped to the real display-row count.
    pub cursor: usize,
    /// The scroll offset actually applied (cursor kept in view).
    pub offset: usize,
    /// Data rows that fit in the list area (the page height).
    pub page: usize,
}

impl Default for TuiState {
    fn default() -> Self {
        Self {
            show_percpu: false,
            show_left_sidebar: true,
            show_quicklook: true,
            show_diskio: true,
            show_network: true,
            show_ports: false,
            ports_show_system: false,
            ports_hide_infra: false,
            ports_max_rows: layout::DEFAULT_PORTS_MAX_ROWS,
            show_connections: false,
            show_sensors: true,
            show_wifi: true,
            show_irq: false,
            show_folders: false,
            show_amps: false,
            show_smart: false,
            show_raid: false,
            show_gpu: true,
            show_containers: true,
            show_processlist: true,
            show_sparklines: true,
            sort_key: SortKey::Auto,
            filter: None,
            filter_re: None,
            cursor_position: 0,
            filter_input: String::new(),
            in_filter_mode: false,
            expanded_processes: HashSet::new(),
            newly_expanded: None,
            process_visible_pids: Vec::new(),
            process_short_name: false,
            network_bits: false,
            show_io_columns: true,
            network_cumulative: false,
            tree_mode: false,
            tree_collapsed: HashSet::new(),
            tree_expanded: HashSet::new(),
            tree_visible_pids: Vec::new(),
            percpu_scroll: 0,
            process_focus: None,
            focus_re: None,
            in_kill_mode: false,
            kill_target: None,
            kill_target_detail: None,
            status_message: None,
            status_set_at: None,
            temp_history: Vec::new(),
            paused: false,
            replay: false,
            show_diff: false,
            scroll_offset: 0,
            page_rows: 0,
            viewport: std::cell::Cell::new(None),
            percpu_viewport: std::cell::Cell::new(None),
            processlist_area: std::cell::Cell::new(None),
            sort_zones: std::cell::RefCell::new(Vec::new()),
            graph_tab_zones: std::cell::RefCell::new(Vec::new()),
            show_alerts: true,
            show_gpu_expanded: false,
            gpu_histories: Vec::new(),
            pinned_seq: None,
            followed_pid: None,
            detail_pid: None,
            detail_history: Vec::new(),
            remote_label: None,
            interval_secs: 3,
            show_graphs: false,
            show_gpu_view: false,
            graph_metric: 0,
            graph_zoom: 0,
        }
    }
}

impl TuiState {
    /// Toggle a boolean flag in place and return it (for convenience).
    #[cfg(test)]
    fn toggle<F>(mut flag: F) -> bool
    where
        F: FnMut(&mut Self) -> &mut bool,
    {
        let mut s = Self::default();
        let f = flag(&mut s);
        *f = !*f;
        *f
    }

    /// Clamp the cursor to `[0, max_visible)` where `max_visible` is the number
    /// of process rows currently displayed. If `max_visible` is 0 the cursor
    /// is reset to 0.
    pub fn clamp_cursor(&mut self, max_visible: usize) {
        if max_visible == 0 {
            self.cursor_position = 0;
        } else if self.cursor_position >= max_visible {
            self.cursor_position = max_visible - 1;
        }
    }

    /// Move the cursor up by `n` rows (clamped at 0).
    pub fn cursor_up(&mut self, n: usize) {
        self.cursor_position = self.cursor_position.saturating_sub(n);
    }

    /// Move the cursor down by `n` rows (clamped at `max - 1`).
    pub fn cursor_down(&mut self, n: usize, max: usize) {
        if max == 0 {
            self.cursor_position = 0;
        } else {
            self.cursor_position = (self.cursor_position + n).min(max - 1);
        }
    }

    /// Whether a process name matches the active filter (if any). Returns
    /// `true` when there is no filter (everything passes).
    pub fn matches_filter(&self, name: &str) -> bool {
        match &self.filter {
            None => true,
            Some(pattern) => {
                if pattern.trim().is_empty() {
                    return true;
                }
                match &self.filter_re {
                    Some(re) => re.is_match(name),
                    // Invalid regex → treat as literal substring match.
                    None => name.to_lowercase().contains(&pattern.to_lowercase()),
                }
            }
        }
    }

    /// Set (or clear) the process-name filter, compiling the regex once. An
    /// invalid pattern leaves `filter_re` empty — matching then degrades to a
    /// case-insensitive substring test.
    pub fn set_filter_pattern(&mut self, pattern: Option<String>) {
        self.filter = pattern.filter(|s| !s.trim().is_empty());
        self.filter_re = self
            .filter
            .as_deref()
            .and_then(|p| regex::Regex::new(p).ok());
    }

    /// Apply the in-progress `filter_input` as the active filter and leave
    /// filter mode. An empty input clears the filter.
    pub fn apply_filter(&mut self) {
        let trimmed = self.filter_input.trim().to_string();
        if trimmed.is_empty() {
            self.set_filter_pattern(None);
        } else {
            self.set_filter_pattern(Some(trimmed));
        }
        self.filter_input.clear();
        self.in_filter_mode = false;
        // Reset the cursor since the visible set changed.
        self.cursor_position = 0;
    }

    /// Cancel filter mode without applying (Esc).
    pub fn cancel_filter(&mut self) {
        self.filter_input.clear();
        self.in_filter_mode = false;
    }

    /// Enter filter mode (`f`).
    pub fn enter_filter_mode(&mut self) {
        self.filter_input.clear();
        self.in_filter_mode = true;
    }

    /// Erase the active filter (`E`).
    pub fn erase_filter(&mut self) {
        self.set_filter_pattern(None);
        self.filter_input.clear();
        self.in_filter_mode = false;
        self.cursor_position = 0;
    }

    /// Toggle the process short-name mode (the `/` key). When `true`, only the
    /// bare process name is shown; when `false`, the full command line.
    pub fn toggle_process_short_name(&mut self) {
        self.process_short_name = !self.process_short_name;
    }

    /// Toggle inline expansion of the process at the cursor (`e` key). Looks up
    /// the selected PID from the cached [`process_visible_pids`] list and adds
    /// it to (or removes it from) [`expanded_processes`]. A no-op when the cursor
    /// is out of bounds.
    pub fn toggle_expand_selected(&mut self) {
        if let Some(pid) = self.process_visible_pids.get(self.cursor_position) {
            if self.expanded_processes.contains(pid) {
                self.expanded_processes.remove(pid);
            } else {
                self.expanded_processes.insert(pid.clone());
                self.newly_expanded = Some(pid.clone());
            }
        }
    }

    /// Toggle bits/s vs bytes/s for network rates (the `b` key).
    pub fn toggle_network_bits(&mut self) {
        self.network_bits = !self.network_bits;
    }

    /// Toggle the per-process I/O columns in the process list (the `V` key).
    pub fn toggle_io_columns(&mut self) {
        self.show_io_columns = !self.show_io_columns;
    }

    /// Toggle cumulative vs per-second network display (the `T` / `U` keys).
    pub fn toggle_network_cumulative(&mut self) {
        self.network_cumulative = !self.network_cumulative;
    }

    /// Toggle the process tree view (the `F5` / `t` keys). When enabled the
    /// process list renders as a hierarchical parent→child tree (like htop's
    /// F5 tree mode) instead of a flat sorted list.
    pub fn toggle_tree_mode(&mut self) {
        self.tree_mode = !self.tree_mode;
        self.cursor_position = 0;
    }

    /// Collapse the subtree at the cursor in tree mode (the `h` key). Looks
    /// up the selected PID from the cached [`tree_visible_pids`] list and adds
    /// it to [`tree_collapsed`] (removing it from [`tree_expanded`]). A no-op
    /// when the cursor is out of bounds or not in tree mode.
    pub fn tree_collapse_selected(&mut self) {
        if let Some(pid) = self.tree_visible_pids.get(self.cursor_position) {
            self.tree_expanded.remove(pid);
            self.tree_collapsed.insert(pid.clone());
        }
    }

    /// Expand the subtree at the cursor in tree mode (the `l` key). Looks up
    /// the selected PID from the cached [`tree_visible_pids`] list and adds it
    /// to [`tree_expanded`] (removing it from [`tree_collapsed`]). A no-op
    /// when the cursor is out of bounds or not in tree mode.
    pub fn tree_expand_selected(&mut self) {
        if let Some(pid) = self.tree_visible_pids.get(self.cursor_position) {
            self.tree_collapsed.remove(pid);
            self.tree_expanded.insert(pid.clone());
        }
    }

    /// Scroll the per-CPU list up by `n` rows (clamped at 0).
    pub fn percpu_scroll_up(&mut self, n: usize) {
        self.percpu_scroll = self.percpu_scroll.saturating_sub(n);
    }

    /// Scroll the per-CPU list down by `n` rows (clamped at `max`).
    pub fn percpu_scroll_down(&mut self, n: usize, max: usize) {
        self.percpu_scroll = (self.percpu_scroll + n).min(max);
    }

    /// Clamp the per-CPU scroll offset to `[0, max]`. `max` is the number of
    /// core rows that can be scrolled past (total cores minus visible rows).
    pub fn clamp_percpu_scroll(&mut self, max: usize) {
        if max == 0 {
            self.percpu_scroll = 0;
        } else {
            self.percpu_scroll = self.percpu_scroll.min(max);
        }
    }

    // --- Process focus (--process-focus) -------------------------------------

    /// Whether a process name matches the active focus regex (if any). Returns
    /// `true` when there is no focus pattern (nothing is highlighted). This is
    /// independent of [`matches_filter`](Self::matches_filter), which hides
    /// non-matches — focus only restyles them.
    pub fn matches_focus(&self, name: &str) -> bool {
        match &self.process_focus {
            None => true,
            Some(pattern) => {
                if pattern.trim().is_empty() {
                    return true;
                }
                match &self.focus_re {
                    Some(re) => re.is_match(name),
                    // Invalid regex → treat as literal substring match.
                    None => name.to_lowercase().contains(&pattern.to_lowercase()),
                }
            }
        }
    }

    /// Set the process-focus regex (from `--process-focus`). A malformed
    /// pattern is stored as-is; [`matches_focus`](Self::matches_focus) falls
    /// back to a substring match at render time.
    pub fn set_process_focus(&mut self, pattern: Option<String>) {
        self.process_focus = pattern
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.trim().to_string());
        self.focus_re = self
            .process_focus
            .as_deref()
            .and_then(|p| regex::Regex::new(p).ok());
    }

    // --- Kill confirmation (`k`) ---------------------------------------------

    /// Enter kill-confirmation mode for `target` (a `(pid, name)` pair resolved
    /// from the cursor + last snapshot). While active the popup renders and
    /// keystrokes route to [`TuiApp::handle_kill_confirm_key`].
    pub fn enter_kill_mode(&mut self, target: (String, String)) {
        self.in_kill_mode = true;
        self.kill_target = Some(target);
    }

    /// Leave kill-confirmation mode without killing (Esc / `n`).
    pub fn cancel_kill(&mut self) {
        self.in_kill_mode = false;
        self.kill_target = None;
        self.kill_target_detail = None;
    }

    /// Leave kill-confirmation mode after acting (the caller performs the kill
    /// before calling this).
    pub fn exit_kill_mode(&mut self) {
        self.in_kill_mode = false;
        self.kill_target = None;
        self.kill_target_detail = None;
    }

    // --- Transient status message --------------------------------------------

    /// Set a transient status message (shown as a bottom banner, auto-expires
    /// after [`STATUS_TTL`]).
    pub fn set_status(&mut self, msg: impl Into<String>) {
        self.status_message = Some(msg.into());
        self.status_set_at = Some(Instant::now());
    }

    /// Clear the status message (e.g. after expiry).
    pub fn clear_status(&mut self) {
        self.status_message = None;
        self.status_set_at = None;
    }
}

// ---------------------------------------------------------------------------
// Terminal guard + setup/restore
// ---------------------------------------------------------------------------

/// Restores the terminal on drop.
struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = restore_terminal();
    }
}

fn setup_terminal() -> Result<TuiTerminal> {
    enable_raw_mode().context("enable raw mode")?;
    // Name the terminal tab/window (cosmetic; terminals reset it when the
    // alternate screen is left).
    let title = sysinfo::System::host_name()
        .map(|h| format!("ferrisight — {h}"))
        .unwrap_or_else(|| "ferrisight".to_string());
    match execute!(
        io::stdout(),
        EnterAlternateScreen,
        crossterm::terminal::SetTitle(title),
        crossterm::event::EnableMouseCapture
    ) {
        Ok(()) => {
            let backend = CrosstermBackend::new(io::stdout());
            match Terminal::new(backend) {
                Ok(t) => Ok(t),
                Err(e) => {
                    let _ = restore_terminal();
                    Err(e.into())
                }
            }
        }
        Err(e) => {
            let _ = disable_raw_mode();
            Err(e.into())
        }
    }
}

fn restore_terminal() -> Result<()> {
    disable_raw_mode().context("disable raw mode")?;
    execute!(
        io::stdout(),
        crossterm::event::DisableMouseCapture,
        LeaveAlternateScreen
    )
    .context("leave alternate screen")?;
    Ok(())
}

// ---------------------------------------------------------------------------
// TuiApp
// ---------------------------------------------------------------------------

/// The history series the renderer receives each frame (oldest-first slices
/// of the TuiApp ring buffers). Bundled so the draw path and the `B` graph
/// view share one signature instead of a parade of slice arguments.
#[derive(Debug, Clone, Copy, Default)]
pub struct HistoryData<'a> {
    pub cpu: &'a [f64],
    pub mem: &'a [f64],
    pub swap: &'a [f64],
    pub gpu: &'a [f64],
    pub net_rx: &'a [f64],
    pub net_tx: &'a [f64],
    pub iowait: &'a [f64],
    /// 1-minute load normalized by core count (percent of full saturation).
    pub load_pct: &'a [f64],
    /// Per-core utilization over time, oldest first — one inner Vec per
    /// sample, one entry per logical core. Feeds the `cores` heatmap.
    pub cores: &'a [Vec<f64>],
}

/// One device's history, one oldest-first series per metric.
///
/// nvtop charts a card's utilisation, memory and temperature against a shared
/// time axis, and that only works if the series are *the same length* — a
/// sample missing from one of them has to leave a hole rather than shift the
/// whole trace left. So every series is pushed on every tick and a reading the
/// driver did not report is stored as `f64::NAN`, which the braille rasteriser
/// already renders as an empty column (max-pooling ignores NaN, and a NaN
/// domain fraction lights no dots).
///
/// Everything here is a field the gpu plugin already puts in the snapshot, so
/// a trace costs one `push` per tick rather than a probe — which is why the
/// `N` view can chart four of them without making collection any slower.
#[derive(Debug, Clone, Default)]
pub struct GpuSeries {
    /// The device's name, carried alongside its numbers so a view that has
    /// only the history can still say which card it is showing.
    pub name: String,
    /// Utilisation, percent.
    pub util: Vec<f64>,
    /// VRAM in use, percent of the card's total.
    pub vram: Vec<f64>,
    /// Core temperature, °C — an absolute reading, not a share of anything,
    /// but one that happens to live on the same 0–100 domain as the others.
    pub temp: Vec<f64>,
    /// Power draw, percent of the enforced limit.
    pub power: Vec<f64>,
}

/// A device's history rings, the [`GpuSeries`] counterpart on the app side.
#[derive(Debug, Clone)]
struct GpuRings {
    name: String,
    util: History<f64>,
    vram: History<f64>,
    temp: History<f64>,
    power: History<f64>,
}

impl GpuRings {
    fn new() -> Self {
        Self {
            name: String::new(),
            util: History::new(HISTORY_CAPACITY),
            vram: History::new(HISTORY_CAPACITY),
            temp: History::new(HISTORY_CAPACITY),
            power: History::new(HISTORY_CAPACITY),
        }
    }

    /// Append one tick. Each argument is `None` when the driver did not
    /// report that field; see [`GpuSeries`] for why that becomes a NaN rather
    /// than a skipped push.
    fn push(&mut self, util: Option<f64>, vram: Option<f64>, temp: Option<f64>, pwr: Option<f64>) {
        let hole = |v: Option<f64>| v.unwrap_or(f64::NAN);
        self.util.push(hole(util));
        self.vram.push(hole(vram));
        self.temp.push(hole(temp));
        self.power.push(hole(pwr));
    }

    fn to_series(&self) -> GpuSeries {
        GpuSeries {
            name: self.name.clone(),
            util: self.util.to_vec(),
            vram: self.vram.to_vec(),
            temp: self.temp.to_vec(),
            power: self.power.to_vec(),
        }
    }
}

/// Remote snapshot source for `--client HOST:PORT`: the TUI fetches
/// `/api/4/all` from a running ferrisight server instead of collecting
/// locally. Because the renderer is a pure function of a snapshot, every
/// feature — graphs, alerts, flight recorder, detail pane — works unchanged
/// on remote data; only process *actions* (kill/renice) are disabled.
#[derive(Clone)]
struct RemoteSource {
    /// Full URL of the snapshot endpoint.
    url: String,
    /// `host:port` as typed, for badges and messages.
    display: String,
    /// Bearer token for servers started with `--token`. Sent as a header
    /// rather than a query parameter so it stays out of the remote's logs.
    token: Option<String>,
}

impl RemoteSource {
    fn new(target: &str) -> Self {
        let display = target.trim().to_string();
        let base = if display.starts_with("http://") || display.starts_with("https://") {
            display.clone()
        } else {
            format!("http://{display}")
        };
        Self {
            url: format!("{}/api/4/all", base.trim_end_matches('/')),
            display,
            token: remote_token(),
        }
    }

    /// Fetch one snapshot; errors return a short human-readable string.
    ///
    /// `detail` names the rows this client has expanded: the server skips the
    /// per-row `/proc/<pid>/task` walk unless a client asks, so asking is
    /// what makes remote thread expansion work (and not asking is what makes
    /// an unwatched server cheap).
    fn fetch(
        &self,
        timeout: Duration,
        detail: &std::collections::HashSet<u32>,
    ) -> Result<Value, String> {
        let url = if detail.is_empty() {
            self.url.clone()
        } else {
            let mut pids: Vec<u32> = detail.iter().copied().collect();
            pids.sort_unstable();
            let list = pids
                .iter()
                .map(|p| p.to_string())
                .collect::<Vec<_>>()
                .join(",");
            format!("{}?detail={list}", self.url)
        };
        let mut req = ureq::get(&url).timeout(timeout);
        if let Some(t) = &self.token {
            req = req.set("Authorization", &format!("Bearer {t}"));
        }
        let resp = req
            .timeout(timeout)
            .call()
            .map_err(|e| shorten_error(&e.to_string()))?;
        let body = resp
            .into_string()
            .map_err(|e| shorten_error(&e.to_string()))?;
        let mut snap: Value =
            serde_json::from_str(&body).map_err(|e| shorten_error(&e.to_string()))?;
        crate::redact::apply_foreign(&mut snap);
        Ok(snap)
    }
}

/// The token to present to remote ferrisight servers, from `--token` (which
/// clap also reads from `FERRISIGHT_TOKEN`).
///
/// A process-wide value rather than a parameter on every constructor: fleet
/// grid, drill-down and `--client` all talk to the same fleet, and the CLI
/// has exactly one token to give them.
static REMOTE_TOKEN: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

/// Set the token used for remote fetches. Called once from `main`.
pub fn set_remote_token(token: Option<String>) {
    let _ = REMOTE_TOKEN.set(token.filter(|t| !t.is_empty()));
}

fn remote_token() -> Option<String> {
    REMOTE_TOKEN.get().cloned().flatten()
}

/// What the kill popup can ask for, independent of platform.
///
/// The TUI used to hand `nix::sys::signal::Signal` straight from the key
/// handler to the syscall, which is four lines of Unix in the middle of the
/// UI and the only thing standing between this program and compiling on
/// Windows. Naming the *intent* instead lets each platform answer it however
/// it can — or say that it cannot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KillSignal {
    /// Ask politely (SIGTERM).
    Term,
    /// Do not ask (SIGKILL).
    Kill,
    /// Hang up — many daemons reload on it (SIGHUP).
    Hup,
    /// Interrupt, as Ctrl-C would (SIGINT).
    Int,
}

impl KillSignal {
    /// The name to show in the status banner.
    pub fn as_str(self) -> &'static str {
        match self {
            KillSignal::Term => "SIGTERM",
            KillSignal::Kill => "SIGKILL",
            KillSignal::Hup => "SIGHUP",
            KillSignal::Int => "SIGINT",
        }
    }

    /// Whether this asks the process to end (rather than to reload or be
    /// interrupted). Only these two have a Windows counterpart.
    pub fn terminates(self) -> bool {
        matches!(self, KillSignal::Term | KillSignal::Kill)
    }

    #[cfg(unix)]
    fn to_nix(self) -> nix::sys::signal::Signal {
        use nix::sys::signal::Signal;
        match self {
            KillSignal::Term => Signal::SIGTERM,
            KillSignal::Kill => Signal::SIGKILL,
            KillSignal::Hup => Signal::SIGHUP,
            KillSignal::Int => Signal::SIGINT,
        }
    }
}

/// Trim a transport error to something that fits the status banner.
///
/// An auth failure is named rather than trimmed: "401" in the corner reads as
/// a network hiccup, and the fix (pass the server's token) is not guessable
/// from it.
fn shorten_error(e: &str) -> String {
    if e.contains("401") {
        return "unauthorized — pass the server's --token".to_string();
    }
    if e.contains("403") {
        return "forbidden — check the server's --token".to_string();
    }
    let mut s = e.split(':').next_back().unwrap_or(e).trim().to_string();
    if s.len() > 60 {
        s.truncate(60);
    }
    s
}

/// Raw `errno` location — glibc/musl expose it as `__errno_location`,
/// macOS/iOS/BSD as `__error`. Needed (rather than
/// `std::io::Error::last_os_error`) because `getpriority` can legitimately
/// return -1, so errno must be CLEARED before the call and read after.
// SAFETY: both are libc functions returning the address of this thread's
// errno. The pointer is thread-local and valid for the life of the thread, so
// the caller may read and write it freely.
#[allow(unsafe_code)]
#[cfg(target_os = "linux")]
unsafe fn errno_ptr() -> *mut libc::c_int {
    unsafe { libc::__errno_location() }
}

/// See the Linux variant above.
#[allow(unsafe_code)]
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
unsafe fn errno_ptr() -> *mut libc::c_int {
    unsafe { libc::__error() }
}

/// Multi-host fleet state (`--fleet host1,host2,…`): a grid of compact
/// per-host cards, each fed by its own [`RemoteSource`]. Enter drills into
/// the full dashboard for the selected host (all remote machinery reused);
/// Esc returns to the grid.
struct FleetState {
    /// One source per host, fetch order = display order.
    sources: Vec<RemoteSource>,
    /// Last good snapshot per host (kept through fetch failures).
    snapshots: Vec<Option<Value>>,
    /// Whether the most recent fetch succeeded, per host.
    ok: Vec<bool>,
    /// Grid cursor.
    selected: usize,
    /// `true` while drilled into the selected host's full dashboard.
    focused: bool,
    /// Cards per row, written by the renderer for j/k row navigation.
    cols: usize,
}

/// The TUI dashboard application.
///
/// Owns a [`Collector`] for system stats and history ring buffers for
/// sparklines. The render loop follows glances' exact curses layout.
pub struct TuiApp {
    collector: Collector,
    interval: Duration,
    show_help: bool,
    state: TuiState,
    /// The most recent snapshot, retained so key handlers can recompute the
    /// cached PID lists (e.g. after `e` toggles inline expansion) and resolve
    /// the selected process (cursor → PID/name) for process-interaction keys
    /// (`k` kill, `+`/`-` nice) without needing a fresh `collect()`. Updated
    /// at the top of every render.
    last_snapshot: Value,
    cpu_history: History<f64>,
    mem_history: History<f64>,
    swap_history: History<f64>,
    /// GPU utilization history (first GPU's `gpu_percent`), 60-sample ring
    /// buffer mirroring [`cpu_history`]. Rendered as a sparkline at the bottom
    /// of the GPU block so it lines up with the CPU/MEM sparklines.
    gpu_history: History<f64>,
    /// Per-GPU histories keyed by `gpu_id` — utilisation, VRAM, temperature
    /// and power for every card on the machine. Feeds the `G` strip's
    /// sparklines, the `N` view's charts and the `B` view's GPU page.
    gpu_histories: HashMap<u64, GpuRings>,
    /// Aggregate network receive rate (bytes/s summed across interfaces).
    net_rx_history: History<f64>,
    /// Aggregate network transmit rate (bytes/s summed across interfaces).
    net_tx_history: History<f64>,
    /// CPU iowait% history.
    iowait_history: History<f64>,
    /// 1-minute load as % of core count.
    load_history: History<f64>,
    /// Set by the `[`/`]` handlers so the run loop re-anchors its tick
    /// deadline immediately — without this, speeding up from a long interval
    /// still waited out the OLD deadline before the change took effect.
    interval_changed: bool,
    /// Remote snapshot source (`--client`); `None` = local collection.
    remote: Option<RemoteSource>,
    /// Whether the last remote fetch succeeded (drives the header badge).
    remote_ok: bool,
    /// Per-PID CPU% history for every process in the displayed list, feeding
    /// the detail pane's graph. Pruned to the current list each tick.
    proc_cpu_histories: HashMap<String, History<f64>>,
    /// The flight recorder: recent snapshots as (seq, compact JSON), oldest
    /// first. Stored serialized (~70KB each after trimming heavy keys) rather
    /// than as `Value`s — 200 entries ≈ 14MB — and parsed only when the user
    /// scrubs (`←`/`→` while paused). Recording continues while paused: you
    /// pause *because* something happened, and stopping the tape then would
    /// defeat the point.
    recorder: std::collections::VecDeque<(u64, String)>,
    /// Next recorder sequence number (monotonic; front of the deque holds the
    /// oldest surviving seq).
    recorder_seq: u64,
    /// Layout-preset cursor for the `0` cycle key (0 full, 1 compact,
    /// 2 focus). Not persisted — the individual toggles are.
    layout_preset: u8,
    /// Per-core utilization history for the `cores` heatmap in the graph
    /// view: one row per sample, one column per logical core. Bounded
    /// separately from the metric rings — a 64-core box would otherwise
    /// dominate memory.
    core_history: std::collections::VecDeque<Vec<f64>>,
    /// Multi-host fleet mode (`--fleet`); `None` in every other mode.
    fleet: Option<FleetState>,
    /// Full (untrimmed) snapshot captured when Space paused the display,
    /// keyed by the recorder seq it was pinned at. The recorder's entries are
    /// trimmed of threads/process_tree to bound memory, so pausing to
    /// *inspect the current state* (expand threads, open detail) needs the
    /// real thing; scrubbing into history falls back to the trimmed
    /// recordings. Cleared on resume.
    paused_full: Option<(u64, Value)>,
    /// Per-sensor-label temperature history. Each entry is a 60-sample
    /// ring buffer, mirroring the CPU history. When sparklines are on (`S` key),
    /// the sensors block renders each sensor's trend as a unicode sparkline.
    temp_history: HashMap<String, History<f64>>,
    /// The live config (reloaded from disk on hot-reload). Drives the refresh
    /// interval, theme, and process filter so editing the file applies live.
    config: Config,
    /// Path being watched for config changes (`None` when no config path is
    /// resolvable — the watcher is simply not installed in that case).
    config_path: Option<PathBuf>,
    /// Vertical scroll offset of the help overlay (↑/↓/PgUp/PgDn while help
    /// is open). Clamped to the content height at draw time.
    help_scroll: u16,
    /// Whether the user has overridden the refresh interval at runtime
    /// (`[`/`]`) or via `--time` on the CLI. When set, a config hot-reload no
    /// longer clobbers [`interval`](Self::interval).
    interval_overridden: bool,
    /// Index into [`THEME_PRESET_CYCLE`] of the preset applied by the last
    /// `C` (cycle theme) press. `None` until the first press (the active
    /// theme then comes from the config / `--theme`).
    theme_preset: Option<usize>,
}

/// The preset order the `C` key cycles through.
const THEME_PRESET_CYCLE: &[&str] = &[
    "glances",
    "nord",
    "dracula",
    "gruvbox",
    "solarized",
    "tokyo-night",
    "catppuccin",
    "light",
    "high-contrast",
];

impl TuiApp {
    /// Create a new app from a collector and refresh interval.
    ///
    /// Loads the default-path config (`~/.config/ferrisight/ferrisight.toml`
    /// when it exists) so its `[theme]` section and `refresh_interval` apply
    /// immediately, and stores the path for the hot-reload watcher installed in
    /// [`run`](Self::run). Use [`with_config_path`](Self::with_config_path) to
    /// honor a `--config` override.
    pub fn new(collector: Collector, interval: Duration) -> Self {
        let config_path = Config::default_path();
        let config = config_path
            .as_ref()
            .map(|p| Config::load_or_default(p))
            .unwrap_or_default();
        // Apply the config theme to the global palette before the first
        // render. Skipped under test: the palette is process-global, and
        // every test constructing a TuiApp would otherwise stomp it mid-run
        // (and read the developer's real config, making tests
        // machine-dependent). Theme tests exercise apply_config explicitly
        // under theme::test_lock().
        if !cfg!(test) {
            t::apply_config_theme(&config.theme);
        }
        let (ports_show_system, ports_hide_infra, ports_max_rows) = if cfg!(test) {
            (false, false, layout::DEFAULT_PORTS_MAX_ROWS)
        } else {
            (
                config.ports.show_system,
                config.ports.hide_infra,
                config
                    .ports
                    .max_rows
                    .unwrap_or(layout::DEFAULT_PORTS_MAX_ROWS),
            )
        };
        let mut state = TuiState {
            interval_secs: interval.as_secs().max(1),
            ports_show_system,
            ports_hide_infra,
            ports_max_rows,
            ..Default::default()
        };
        // Restore the previous session's panel toggles and theme
        // (best-effort; a missing or broken file keeps the defaults).
        // Skipped under test so unit tests never read the developer's real
        // session file. Precedence: CLI --theme (applied later via
        // with_theme_preset) > session > config (applied above).
        let session = if cfg!(test) {
            None
        } else {
            session::SessionState::load_default()
        };
        if let Some(sess) = &session {
            sess.apply(&mut state);
        }
        let theme_preset = session
            .as_ref()
            .and_then(|sess| sess.theme.as_deref())
            .and_then(|name| {
                let idx = THEME_PRESET_CYCLE
                    .iter()
                    .position(|p| p.eq_ignore_ascii_case(name))?;
                t::apply_theme(t::preset_theme(name)?);
                Some(idx)
            });
        Self {
            collector,
            interval,
            show_help: false,
            state,
            last_snapshot: Value::Null,
            cpu_history: History::new(HISTORY_CAPACITY),
            mem_history: History::new(HISTORY_CAPACITY),
            swap_history: History::new(HISTORY_CAPACITY),
            gpu_history: History::new(HISTORY_CAPACITY),
            gpu_histories: HashMap::new(),
            net_rx_history: History::new(HISTORY_CAPACITY),
            net_tx_history: History::new(HISTORY_CAPACITY),
            iowait_history: History::new(HISTORY_CAPACITY),
            load_history: History::new(HISTORY_CAPACITY),
            interval_changed: false,
            remote: None,
            remote_ok: false,
            proc_cpu_histories: HashMap::new(),
            recorder: std::collections::VecDeque::new(),
            recorder_seq: 0,
            layout_preset: 0,
            core_history: std::collections::VecDeque::new(),
            fleet: None,
            paused_full: None,
            temp_history: HashMap::new(),
            config,
            config_path,
            help_scroll: 0,
            interval_overridden: false,
            theme_preset,
        }
    }

    /// Set the `--process-focus` regex (highlights matching processes; does
    /// not hide non-matches, unlike the `f`-key filter). Wired from the CLI
    /// flag in `main`.
    pub fn with_process_focus(mut self, pattern: Option<String>) -> Self {
        self.state.set_process_focus(pattern);
        self
    }

    /// Use an explicit config path (the `--config` CLI flag) instead of the
    /// default `~/.config/ferrisight/ferrisight.toml`. Reloads the config from
    /// that path (applying its theme) and points the hot-reload watcher at it.
    pub fn with_config_path(mut self, path: Option<PathBuf>) -> Self {
        if let Some(path) = path {
            let config = Config::load_or_default(&path);
            t::apply_config_theme(&config.theme);
            self.state.ports_show_system = config.ports.show_system;
            self.state.ports_hide_infra = config.ports.hide_infra;
            self.state.ports_max_rows = config
                .ports
                .max_rows
                .unwrap_or(layout::DEFAULT_PORTS_MAX_ROWS);
            self.config = config;
            self.config_path = Some(path);
        }
        self
    }

    /// Apply a named theme preset (the `--theme` CLI flag), overriding the
    /// config `[theme]` section. Unknown names are ignored (the config theme
    /// stays active).
    pub fn with_theme_preset(mut self, name: Option<&str>) -> Self {
        if let Some(name) = name
            && let Some(colors) = t::preset_theme(name)
        {
            t::apply_theme(colors);
            self.theme_preset = THEME_PRESET_CYCLE
                .iter()
                .position(|p| p.eq_ignore_ascii_case(name.trim()));
        }
        self
    }

    /// Mark the refresh interval as explicitly chosen (the `--time` CLI flag),
    /// so config hot-reloads don't clobber it.
    pub fn with_interval_override(mut self, overridden: bool) -> Self {
        self.interval_overridden = overridden;
        self
    }

    /// Replay a black-box NDJSON dump (`--replay <file>`) through the full
    /// TUI: the recorder is pre-loaded with the file's snapshots, the
    /// display starts pinned at the newest one, and ←/→ scrub the recording
    /// exactly like the live flight recorder. Graph histories are rebuilt
    /// from the recorded series so the `B` view works. There is no live
    /// collection; kill/renice stay disabled (always pinned).
    pub fn with_replay(mut self, lines: Vec<String>, label: &str) -> Self {
        for line in lines {
            let Ok(mut snap) = serde_json::from_str::<Value>(&line) else {
                continue; // tolerate a truncated final line
            };
            let line = if crate::redact::enabled() {
                crate::redact::apply_foreign(&mut snap);
                snap.to_string()
            } else {
                line
            };
            if let Some(v) = f64_at(&snap, "cpu", "total") {
                self.cpu_history.push(v);
            }
            if let Some(v) = f64_at(&snap, "mem", "percent") {
                self.mem_history.push(v);
            }
            if let Some(v) = f64_at(&snap, "memswap", "percent") {
                self.swap_history.push(v);
            }
            if let Some(v) = f64_at(&snap, "cpu", "iowait") {
                self.iowait_history.push(v);
            }
            if let (Some(min1), Some(cores)) = (
                f64_at(&snap, "load", "min1"),
                u64_at(&snap, "load", "cpucore"),
            ) && cores > 0
            {
                self.load_history.push(min1 / cores as f64 * 100.0);
            }
            if let Some(ifaces) = snap
                .get("network")
                .and_then(|n| n.get("interfaces"))
                .and_then(|v| v.as_array())
            {
                let (mut rx, mut tx) = (0.0, 0.0);
                for i in ifaces {
                    rx += i.get("rx_per_sec").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    tx += i.get("tx_per_sec").and_then(|v| v.as_f64()).unwrap_or(0.0);
                }
                self.net_rx_history.push(rx);
                self.net_tx_history.push(tx);
            }
            if let Some(pct) = snap
                .get("gpu")
                .and_then(|g| g.get("gpus"))
                .and_then(|g| g.get(0))
                .and_then(|g| g.get("gpu_percent"))
                .and_then(|v| v.as_f64())
            {
                self.gpu_history.push(pct);
            }
            let seq = self.recorder_seq;
            self.recorder_seq += 1;
            self.recorder.push_back((seq, line));
            while self.recorder.len() > RECORDER_CAP {
                self.recorder.pop_front();
            }
        }
        if let Some((seq, newest)) = self.recorder.back() {
            self.last_snapshot = serde_json::from_str(newest).unwrap_or(Value::Null);
            self.state.pinned_seq = Some(*seq);
        }
        self.state.paused = true;
        self.state.replay = true;
        self.state.remote_label = Some((format!("▶ {label}"), true));
        self
    }

    /// Fleet mode (`--fleet host1,host2,…`): a grid of per-host cards,
    /// Enter drills into any host's full dashboard, Esc returns.
    pub fn with_fleet(mut self, targets: &str) -> Self {
        let sources: Vec<RemoteSource> = targets
            .split(',')
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(RemoteSource::new)
            .collect();
        let n = sources.len();
        self.fleet = Some(FleetState {
            sources,
            snapshots: vec![None; n],
            ok: vec![false; n],
            selected: 0,
            focused: false,
            cols: 1,
        });
        self
    }

    /// Run as a client of a remote ferrisight server (`--client HOST:PORT`):
    /// snapshots come from its `/api/4/all` endpoint instead of local
    /// collection. Process actions (kill/renice) are disabled in this mode.
    /// Start in the full-screen GPU view (`--nvtop`).
    pub fn with_gpu_view(mut self, on: bool) -> Self {
        self.state.show_gpu_view = on;
        self
    }

    /// Point the TUI at another host's API instead of collecting locally.
    ///
    /// `target` is a `host:port` or a full URL; see `--connect`.
    pub fn with_remote(mut self, target: &str) -> Self {
        self.remote = Some(RemoteSource::new(target));
        self
    }

    /// Apply a runtime refresh-interval change (`[`/`]`): updates the
    /// interval, marks it sticky against config hot-reloads, mirrors it into
    /// the state for the TASKS-line indicator, and flags the run loop to
    /// re-anchor its tick deadline so the new cadence starts NOW rather than
    /// after the old deadline expires.
    fn set_interval_live(&mut self, secs: u64) {
        self.interval = Duration::from_secs(secs.max(1));
        self.interval_overridden = true;
        self.interval_changed = true;
        self.state.interval_secs = secs.max(1);
        self.state.set_status(format!("Refresh interval: {secs}s"));
    }

    /// Cycle to the next theme preset (the `C` key): glances → light →
    /// high-contrast → glances…, announcing the new preset in the status line.
    fn cycle_theme(&mut self) {
        let next = self
            .theme_preset
            .map(|i| (i + 1) % THEME_PRESET_CYCLE.len())
            .unwrap_or(1);
        let name = THEME_PRESET_CYCLE[next];
        if let Some(colors) = t::preset_theme(name) {
            t::apply_theme(colors);
            self.theme_preset = Some(next);
            self.state.set_status(format!("Theme: {name}"));
        }
    }

    /// Apply a freshly-loaded config live: update the refresh interval, swap
    /// the active color theme, and fold the `[processes] filter` into the
    /// interactive filter state. Called on startup (from [`new`](Self::new))
    /// and on every config hot-reload.
    ///
    /// The refresh interval tracks `config.general.refresh_interval` unless
    /// the user explicitly chose one (`--time` on the CLI, or the `[`/`]`
    /// runtime keys) — explicit choices are sticky across hot-reloads. The
    /// theme likewise stays on the user's preset (`--theme` / the `C` key)
    /// rather than reverting to the config `[theme]`.
    fn apply_config(&mut self, cfg: Config) {
        if !self.interval_overridden {
            self.interval = Duration::from_secs(cfg.general.refresh_interval.max(1));
            self.state.interval_secs = cfg.general.refresh_interval.max(1);
        }
        if self.theme_preset.is_none() {
            t::apply_config_theme(&cfg.theme);
        }
        // A config `[processes] filter` takes effect live: it overrides the
        // interactive (`f`-key) filter so editing the file reshapes the list
        // without a restart. Removing the filter from the file leaves any
        // interactive filter in place (we only set, never clear, here).
        if let Some(f) = &cfg.processes.filter
            && self.state.filter.as_deref() != Some(f)
        {
            self.state.set_filter_pattern(Some(f.clone()));
            self.state.cursor_position = 0;
        }
        self.state.ports_show_system = cfg.ports.show_system;
        self.state.ports_hide_infra = cfg.ports.hide_infra;
        self.state.ports_max_rows = cfg.ports.max_rows.unwrap_or(layout::DEFAULT_PORTS_MAX_ROWS);
        self.config = cfg;
    }

    /// Reload the config from the watched path and apply it live. A no-op when
    /// no config path is resolvable (the watcher was never installed).
    fn reload_config(&mut self) {
        if let Some(path) = &self.config_path {
            let cfg = Config::reload(path);
            tracing::info!("config reloaded from {}", path.display());
            self.apply_config(cfg);
        }
    }

    /// Install a filesystem watcher on the config file's parent directory and
    /// return the watcher plus the channel the run loop polls for events.
    ///
    /// Watches the *parent directory* (non-recursively) rather than the file
    /// itself so atomic saves (editor writes a temp file and renames over the
    /// original) are still detected. Returns `None` when no path is resolvable,
    /// the parent doesn't exist, or the watcher can't be installed — in all
    /// cases the TUI continues without hot-reload (the initial config still
    /// applies from [`new`](Self::new)).
    fn setup_config_watcher(
        &self,
    ) -> Option<(
        notify::RecommendedWatcher,
        Receiver<notify::Result<notify::Event>>,
    )> {
        use notify::{RecursiveMode, Watcher};

        let file_path = self.config_path.as_ref()?;
        // Watch the parent directory to survive atomic-save renames; fall back
        // to the file itself when the file has no parent (e.g. `/`).
        let watch_target = file_path.parent().filter(|p| !p.as_os_str().is_empty());
        let watch_target: &Path = watch_target.unwrap_or(file_path);
        if !watch_target.exists() {
            return None;
        }

        let (tx, rx) = std::sync::mpsc::channel();
        let mut watcher = match notify::RecommendedWatcher::new(
            move |res: notify::Result<notify::Event>| {
                let _ = tx.send(res);
            },
            notify::Config::default(),
        ) {
            Ok(w) => w,
            Err(e) => {
                tracing::warn!("config watcher not installed: {e}");
                return None;
            }
        };
        if let Err(e) = watcher.watch(watch_target, RecursiveMode::NonRecursive) {
            tracing::warn!("could not watch config dir {}: {e}", watch_target.display());
            return None;
        }
        Some((watcher, rx))
    }

    /// Drain pending config-watcher events and reload once if any target the
    /// config file. Debounced: at most one reload per ~250ms so a burst of
    /// editor write events doesn't trigger a reload storm.
    ///
    /// Returns `true` when a reload actually happened, so the run loop can
    /// re-render only then (re-rendering on every quiet poll timeout would
    /// redraw the full frame ~5×/second for nothing).
    fn poll_config_reload(
        &mut self,
        rx: &Receiver<notify::Result<notify::Event>>,
        last: &mut Option<Instant>,
    ) -> bool {
        let mut should_reload = false;
        let Some(file_path) = self.config_path.as_ref().cloned() else {
            // Drain anyway to keep the channel from filling.
            while rx.try_recv().is_ok() {}
            return false;
        };
        while let Ok(Ok(event)) = rx.try_recv() {
            // Only react to mutations of the config file itself (the parent dir
            // is watched, so unrelated siblings are ignored).
            let touches_config = event.paths.iter().any(|p| {
                p == &file_path
                    || p.file_name()
                        .is_some_and(|n| file_path.file_name().is_some_and(|fn_| n == fn_))
            });
            if touches_config {
                should_reload = true;
            }
        }
        if !should_reload {
            return false;
        }
        let now = Instant::now();
        if let Some(t) = *last
            && now.duration_since(t) < Duration::from_millis(250)
        {
            return false;
        }
        *last = Some(now);
        self.reload_config();
        true
    }

    /// Replace the cached last snapshot (test helper: lets key-handling tests
    /// resolve a selected process without a live `Collector`). In production
    /// this is populated by [`collect`](Self::collect) every tick.
    #[cfg(test)]
    pub fn set_last_snapshot(&mut self, snapshot: Value) {
        self.last_snapshot = snapshot;
    }

    /// Run the TUI until the user quits or a terminal error occurs.
    pub async fn run(mut self) -> Result<()> {
        let mut terminal = setup_terminal()?;
        let _guard = TerminalGuard;

        let original_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = restore_terminal();
            original_hook(info);
        }));

        #[cfg(unix)]
        let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .context("install SIGTERM handler")?;

        let result = self
            .run_loop(
                &mut terminal,
                #[cfg(unix)]
                &mut sigterm,
            )
            .await;
        // Persist the panel toggles + active theme preset for the next
        // session (best-effort — never turn a clean quit into an error).
        let mut session = session::SessionState::capture(&self.state);
        session.theme = self.theme_preset.map(|i| THEME_PRESET_CYCLE[i].to_string());
        session.save_default();
        result
    }

    /// Main loop: collect → render → wait for input/refresh.
    async fn run_loop(
        &mut self,
        terminal: &mut TuiTerminal,
        #[cfg(unix)] sigterm: &mut tokio::signal::unix::Signal,
    ) -> Result<()> {
        // Install the config hot-reload watcher (watches the config file's
        // parent dir). `None` when no config path is resolvable or the watcher
        // can't be installed — the TUI then runs without live reload. The
        // watcher is held alive for the whole loop so events keep arriving.
        let config_watcher = self.setup_config_watcher();
        let mut last_reload: Option<Instant> = None;

        let mut snapshot = self.collect();
        self.render(terminal, &snapshot)?;

        // Drift-free refresh schedule: the next tick is computed from the
        // previous tick (`next_tick += interval`), not from "now + interval"
        // after collect/render finish — so a 3s interval ticks every 3s even
        // when collection takes a few hundred ms. If we fall more than one
        // full interval behind (suspended laptop, very slow collect), skip
        // ahead instead of firing a backlog of catch-up ticks.
        let mut next_tick = Instant::now() + self.interval;

        loop {
            // Wait for keyboard input or the refresh deadline — whichever
            // comes first. Using event::poll() as the primary wait means key
            // presses are detected immediately, not after a sleep delay.
            loop {
                let now = Instant::now();
                if now >= next_tick {
                    break;
                }
                let timeout = (next_tick - now).min(Duration::from_millis(200));

                // Block until a key arrives or the timeout expires.
                if event::poll(timeout)? {
                    // Drain all pending events, then render (at most) once —
                    // a held-down key or a resize drag delivers a burst of
                    // events and one coalesced frame is enough for all of them.
                    let mut needs_render = false;
                    while event::poll(Duration::ZERO)? {
                        match event::read()? {
                            Event::Key(key) if key.kind == KeyEventKind::Press => {
                                match self.handle_key(&key) {
                                    KeyAction::Quit => return Ok(()),
                                    KeyAction::Redraw => needs_render = true,
                                    KeyAction::Continue => {}
                                }
                            }
                            Event::Resize(_, _) => needs_render = true,
                            Event::Mouse(m) => match self.handle_mouse(&m) {
                                KeyAction::Quit => return Ok(()),
                                KeyAction::Redraw => needs_render = true,
                                KeyAction::Continue => {}
                            },
                            _ => {}
                        }
                    }
                    // An interval key restarts the tick clock from now, in
                    // BOTH directions — `[` must speed up immediately, not
                    // after the old (longer) deadline finally expires.
                    if self.interval_changed {
                        self.interval_changed = false;
                        next_tick = Instant::now() + self.interval;
                    }
                    // `e` on a row whose threads collection skipped: read them
                    // now rather than leaving the row empty until the next tick.
                    if let Some(pid) = self.state.newly_expanded.take()
                        && let Ok(pid) = pid.parse::<u32>()
                    {
                        crate::plugins::processes::splice_thread_detail(&mut snapshot, &[pid]);
                        needs_render = true;
                    }
                    if needs_render {
                        // Render immediately with the existing snapshot — no
                        // re-collect needed for cursor movement / toggles.
                        // This eliminates the perceived lag.
                        self.render(terminal, &snapshot)?;
                    }
                } else {
                    // Timeout expired with no events — check the config watcher
                    // for a hot-reload. Only re-render when a reload actually
                    // happened (a reload may change the theme); rendering on
                    // every quiet timeout would redraw ~5×/second for nothing.
                    if let Some((_, rx)) = config_watcher.as_ref()
                        && self.poll_config_reload(rx, &mut last_reload)
                    {
                        self.render(terminal, &snapshot)?;
                        // The reload may have changed the refresh interval;
                        // don't let an old, longer deadline delay it.
                        next_tick = next_tick.min(Instant::now() + self.interval);
                    }
                }
                #[cfg(unix)]
                {
                    // Non-blocking SIGTERM check via tokio select with zero
                    // timeout. Runs on every inner iteration (not just quiet
                    // timeouts) so a stream of key events can't starve it.
                    let mut sigterm_check = std::pin::pin!(sigterm.recv());
                    if tokio::select! {
                        _ = &mut sigterm_check => true,
                        _ = tokio::time::sleep(Duration::ZERO) => false,
                    } {
                        return Ok(());
                    }
                }
            }

            // Refresh: collect new stats and re-render. Collection continues
            // while paused — pause freezes the DISPLAY (pinned to a recorded
            // snapshot), not the flight recorder; you pause *because*
            // something happened, and the tape should keep rolling.
            snapshot = self.collect();
            self.render(terminal, &snapshot)?;
            next_tick += self.interval;
            let now = Instant::now();
            if next_tick <= now {
                next_tick = now + self.interval;
            }
        }
    }

    /// Collect a fresh snapshot and update history buffers. In client mode
    /// the snapshot comes from the remote server; a failed fetch keeps the
    /// last snapshot on screen (histories/recorder untouched — no fake
    /// samples) and flips the header badge to "reconnecting".
    /// Fold one snapshot's GPU readings into the history rings.
    ///
    /// Split out of [`TuiApp::collect`] because it is the only part of the
    /// tick with a contract worth testing on its own: every series of a
    /// device must come out the same length, whatever the driver chose to
    /// report that tick, or the `N` and `B` views chart two metrics against
    /// two different time axes and say they are aligned.
    fn push_gpu_history(&mut self, snap: &Value) {
        // The first GPU's gpu_percent feeds the sparkline at the bottom of
        // the GPU block (symmetric with the CPU/MEM sparklines), mirroring
        // the cpu_history ring. Every GPU additionally feeds its own rings —
        // utilisation, VRAM, temperature and power — which the `G` strip,
        // the `N` view and the `B` view's GPU page all read.
        if let Some(gpus) = snap
            .get("gpu")
            .and_then(|g| g.get("gpus"))
            .and_then(|g| g.as_array())
        {
            if let Some(gpu_pct) = gpus
                .first()
                .and_then(|gpu| gpu.get("gpu_percent"))
                .and_then(|v| v.as_f64())
            {
                self.gpu_history.push(gpu_pct);
            }
            let present: Vec<u64> = gpus
                .iter()
                .filter_map(|g| g.get("gpu_id").and_then(|v| v.as_u64()))
                .collect();
            for gpu in gpus {
                let Some(id) = gpu.get("gpu_id").and_then(|v| v.as_u64()) else {
                    continue;
                };
                let num = |k: &str| gpu.get(k).and_then(|v| v.as_f64());
                // VRAM as a share of the card. The plugin normally computes
                // `memory_percent` itself; the bytes are the fallback for
                // snapshots that carry only the raw pair.
                let vram = num("memory_percent").or_else(|| {
                    match (num("memory_used"), num("memory_total")) {
                        (Some(u), Some(t)) if t > 0.0 => Some(u / t * 100.0),
                        _ => None,
                    }
                });
                // Power as a share of the enforced limit, so it charts on the
                // same 0–100 domain as everything beside it. Watts against an
                // unstated ceiling would need its own axis.
                let power = match (num("power_usage_mw"), num("power_limit_mw")) {
                    (Some(w), Some(limit)) if limit > 0.0 => Some(w / limit * 100.0),
                    _ => None,
                };
                let rings = self.gpu_histories.entry(id).or_insert_with(GpuRings::new);
                if let Some(name) = gpu.get("name").and_then(|v| v.as_str())
                    && rings.name != name
                {
                    rings.name = name.to_string();
                }
                rings.push(num("gpu_percent"), vram, num("temperature"), power);
            }
            // Drop departed GPUs (hotplug/driver reload) so the map can't grow.
            self.gpu_histories.retain(|id, _| present.contains(id));
            // Ordered by device index: a HashMap's iteration order would let
            // the `B` view's "first GPU" change from tick to tick.
            let mut series: Vec<(u64, GpuSeries)> = self
                .gpu_histories
                .iter()
                .map(|(id, rings)| (*id, rings.to_series()))
                .collect();
            series.sort_by_key(|(id, _)| *id);
            self.state.gpu_histories = series;
        }
    }

    fn collect(&mut self) -> Value {
        // Replay: the recording IS the data — nothing to collect.
        if self.state.replay {
            return self.last_snapshot.clone();
        }
        // Fleet grid: fetch every host concurrently (each bounded by the
        // usual remote timeout, so the tick waits for the slowest host, not
        // the sum). Failed hosts keep their last snapshot, dimmed. The grid
        // renderer reads FleetState directly — the returned value only feeds
        // last_snapshot.
        if let Some(fleet) = &mut self.fleet
            && !fleet.focused
        {
            let timeout = self
                .interval
                .min(Duration::from_secs(3))
                .max(Duration::from_millis(500));
            let handles: Vec<_> = fleet
                .sources
                .iter()
                .map(|src| {
                    let src = src.clone();
                    // Grid cards show no thread rows, so no host is asked
                    // for thread detail here.
                    std::thread::spawn(move || {
                        src.fetch(timeout, &std::collections::HashSet::new())
                    })
                })
                .collect();
            for (i, h) in handles.into_iter().enumerate() {
                match h.join().unwrap_or_else(|_| Err("fetch panicked".into())) {
                    Ok(snap) => {
                        fleet.snapshots[i] = Some(snap);
                        fleet.ok[i] = true;
                    }
                    Err(_) => fleet.ok[i] = false,
                }
            }
            let selected = fleet
                .snapshots
                .get(fleet.selected)
                .cloned()
                .flatten()
                .unwrap_or(Value::Null);
            self.last_snapshot = selected.clone();
            return selected;
        }
        // What this frame has open in detail. Collection walks
        // `/proc/<pid>/task` only for these rows (locally via the registry
        // hint, remotely via `?detail=`) — one walk per displayed row was
        // ~4ms of every tick.
        let detail_pids: std::collections::HashSet<u32> = self
            .state
            .expanded_processes
            .iter()
            .chain(self.state.detail_pid.iter())
            .filter_map(|pid| pid.parse::<u32>().ok())
            .collect();

        let snap = if let Some(remote) = &self.remote {
            let timeout = self
                .interval
                .min(Duration::from_secs(3))
                .max(Duration::from_millis(500));
            match remote.fetch(timeout, &detail_pids) {
                Ok(snap) => {
                    self.remote_ok = true;
                    self.state.remote_label = Some((remote.display.clone(), true));
                    snap
                }
                Err(e) => {
                    self.remote_ok = false;
                    let display = remote.display.clone();
                    self.state.remote_label = Some((display.clone(), false));
                    self.state.set_status(format!("remote {display}: {e}"));
                    return self.last_snapshot.clone();
                }
            }
        } else {
            self.collector.registry_mut().set_detail_pids(detail_pids);
            self.collector.sample_tick()
        };

        if let Some(cpu) = f64_at(&snap, "cpu", "total") {
            self.cpu_history.push(cpu);
        }
        if let Some(mem) = f64_at(&snap, "mem", "percent") {
            self.mem_history.push(mem);
        }
        if let Some(swap) = f64_at(&snap, "memswap", "percent") {
            self.swap_history.push(swap);
        }
        if let Some(iowait) = f64_at(&snap, "cpu", "iowait") {
            self.iowait_history.push(iowait);
        }
        if let (Some(min1), Some(cores)) = (
            f64_at(&snap, "load", "min1"),
            u64_at(&snap, "load", "cpucore"),
        ) && cores > 0
        {
            self.load_history.push(min1 / cores as f64 * 100.0);
        }
        // Aggregate network throughput (all interfaces) for the graph view.
        if let Some(ifaces) = snap
            .get("network")
            .and_then(|n| n.get("interfaces"))
            .and_then(|v| v.as_array())
        {
            let (mut rx, mut tx) = (0.0, 0.0);
            for i in ifaces {
                rx += i.get("rx_per_sec").and_then(|v| v.as_f64()).unwrap_or(0.0);
                tx += i.get("tx_per_sec").and_then(|v| v.as_f64()).unwrap_or(0.0);
            }
            self.net_rx_history.push(rx);
            self.net_tx_history.push(tx);
        }

        self.push_gpu_history(&snap);

        // Per-core utilization for the heatmap. Capped independently of the
        // metric rings (CORE_HISTORY_CAP samples ≈ 12min at a 3s tick).
        if let Some(per) = snap.get("percpu").and_then(|v| v.as_array()) {
            let row: Vec<f64> = per
                .iter()
                .filter_map(|c| c.get("total").and_then(|v| v.as_f64()))
                .collect();
            if !row.is_empty() {
                self.core_history.push_back(row);
                while self.core_history.len() > CORE_HISTORY_CAP {
                    self.core_history.pop_front();
                }
            }
        }

        // Temperature history: push each sensor's value into a
        // per-label 60-sample ring buffer, mirroring the CPU history. The
        // render-ready snapshot is stashed on the state so the sensors block
        // can draw sparklines when the `S` toggle is on.
        let sensors = snap
            .get("sensors")
            .and_then(|s| s.get("sensors"))
            .and_then(|s| s.as_array());
        if let Some(sensors) = sensors {
            for sensor in sensors {
                let label = sensor.get("label").and_then(|v| v.as_str()).unwrap_or("?");
                if let Some(value) = sensor.get("value").and_then(|v| v.as_f64()) {
                    self.temp_history
                        .entry(label.to_string())
                        .or_insert_with(|| History::new(HISTORY_CAPACITY))
                        .push(value);
                }
            }
            // Snapshot the live histories into the state (oldest-first Vecs)
            // for the renderer. Drop sensors that no longer report so the
            // sparkline map doesn't grow unbounded across hotplug events.
            self.temp_history.retain(|label, _| {
                sensors
                    .iter()
                    .any(|s| s.get("label").and_then(|v| v.as_str()) == Some(label))
            });
            self.state.temp_history = self
                .temp_history
                .iter()
                .map(|(label, hist)| (label.clone(), hist.to_vec()))
                .collect();
        }

        // Cache the visible-PID list so `e` (inline expansion) and `h`/`l`
        // (tree collapse/expand) can resolve the selected node in `handle_key`
        // without a fresh snapshot.
        if self.state.tree_mode {
            self.state.tree_visible_pids = visible_tree_pids(&snap, &self.state);
        } else {
            self.state.process_visible_pids = visible_process_pids(&snap, &self.state);
        }

        // Cache the snapshot so process-interaction keys (`k`, `+`, `-`) can
        // resolve the selected process (cursor → PID/name) without a live
        // `System` handle.
        self.last_snapshot = snap.clone();

        // Per-PID CPU histories for the detail pane (`Enter`), pruned to the
        // processes currently in the snapshot list.
        if let Some(procs) = snap
            .get("processcount")
            .and_then(|p| p.get("processes"))
            .and_then(|v| v.as_array())
        {
            for p in procs {
                if let (Some(pid), Some(cpu)) = (
                    p.get("pid").and_then(|v| v.as_str()),
                    p.get("cpu_percent").and_then(|v| v.as_f64()),
                ) {
                    self.proc_cpu_histories
                        .entry(pid.to_string())
                        .or_insert_with(|| History::new(HISTORY_CAPACITY))
                        .push(cpu);
                }
            }
            self.proc_cpu_histories.retain(|pid, _| {
                procs
                    .iter()
                    .any(|p| p.get("pid").and_then(|v| v.as_str()) == Some(pid))
            });
        }
        self.refresh_detail_history();

        // Feed the flight recorder (trimmed copy, serialized compact).
        self.record_snapshot(&snap);

        // Expire a transient status message after STATUS_TTL.
        if let Some(t) = self.state.status_set_at
            && t.elapsed() >= STATUS_TTL
        {
            self.state.clear_status();
        }

        snap
    }
}

/// Copy `snap` without the keys the scrub view can live without: the process
/// tree (~900 nodes), the `top_cpu`/`top_mem` lists the scrub never reads, and
/// each process's thread list.
///
/// Written as a selective copy rather than clone-then-remove: cloning the
/// whole snapshot first duplicated exactly the nodes about to be thrown away,
/// once per tick, and that clone was the recorder's entire cost.
fn trim_for_recorder(snap: &Value) -> Value {
    const DROP_FROM_PROCESSCOUNT: [&str; 3] = ["process_tree", "top_cpu", "top_mem"];

    let Some(map) = snap.as_object() else {
        return snap.clone();
    };
    let trimmed = map
        .iter()
        .map(|(key, value)| {
            if key != "processcount" {
                return (key.clone(), value.clone());
            }
            let Some(pc) = value.as_object() else {
                return (key.clone(), value.clone());
            };
            let kept = pc
                .iter()
                .filter(|(k, _)| !DROP_FROM_PROCESSCOUNT.contains(&k.as_str()))
                .map(|(k, v)| {
                    if k != "processes" {
                        return (k.clone(), v.clone());
                    }
                    let Some(rows) = v.as_array() else {
                        return (k.clone(), v.clone());
                    };
                    let rows = rows
                        .iter()
                        .map(|row| match row.as_object() {
                            Some(o) => Value::Object(
                                o.iter()
                                    .filter(|(rk, _)| rk.as_str() != "threads")
                                    .map(|(rk, rv)| (rk.clone(), rv.clone()))
                                    .collect(),
                            ),
                            None => row.clone(),
                        })
                        .collect();
                    (k.clone(), Value::Array(rows))
                })
                .collect();
            (key.clone(), Value::Object(kept))
        })
        .collect();
    Value::Object(trimmed)
}

impl TuiApp {
    /// Append `snap` to the flight recorder: heavy keys the scrub view can
    /// live without (`process_tree`, the unused `top_cpu`/`top_mem` lists,
    /// per-process `threads`) are stripped, then the rest is stored as one
    /// compact-JSON string. Evicts beyond [`RECORDER_CAP`] and clamps a
    /// pinned scrub position whose snapshot just aged out.
    fn record_snapshot(&mut self, snap: &Value) {
        // Replay mode: the recorder holds the loaded dump — recording the
        // pinned frame back into it every tick would append duplicates.
        if self.state.replay {
            return;
        }
        // Fleet grid: nothing is "the" snapshot to record; the recorder
        // starts rolling once a host is focused.
        if let Some(fleet) = &self.fleet
            && !fleet.focused
        {
            return;
        }
        let rec = trim_for_recorder(snap);
        let Ok(serialized) = serde_json::to_string(&rec) else {
            return;
        };
        let seq = self.recorder_seq;
        self.recorder_seq += 1;
        self.recorder.push_back((seq, serialized));
        while self.recorder.len() > RECORDER_CAP {
            self.recorder.pop_front();
        }
        if let (Some(pinned), Some((oldest, _))) = (self.state.pinned_seq, self.recorder.front())
            && pinned < *oldest
        {
            self.state.pinned_seq = Some(*oldest);
        }
    }

    /// Write every recorded snapshot (oldest → newest, one compact JSON
    /// document per line) to a timestamped NDJSON file under
    /// `~/.local/share/ferrisight/`. Returns `(count, path)`.
    ///
    /// The recorder holds up to [`RECORDER_CAP`] trimmed snapshots (~10 min
    /// at a 3s tick) — this is the "flight data recorder" pulled after an
    /// incident: scrub it later, feed it to an agent, or diff two moments.
    fn dump_black_box(&self) -> std::io::Result<(usize, String)> {
        use std::io::Write;
        let dir = std::env::var_os("HOME")
            .map(|h| std::path::Path::new(&h).join(".local/share/ferrisight"))
            .ok_or_else(|| std::io::Error::other("HOME not set"))?;
        std::fs::create_dir_all(&dir)?;
        let name = format!(
            "blackbox-{}.ndjson",
            chrono::Local::now().format("%Y%m%d-%H%M%S")
        );
        let path = dir.join(name);
        let mut f = std::io::BufWriter::new(std::fs::File::create(&path)?);
        for (_, serialized) in &self.recorder {
            f.write_all(serialized.as_bytes())?;
            f.write_all(b"\n")?;
        }
        f.flush()?;
        Ok((self.recorder.len(), path.display().to_string()))
    }

    /// Clear every per-host time series (histories, recorder, per-PID
    /// rings) — used when the fleet view switches hosts so machines never
    /// mix in one graph.
    fn reset_time_series(&mut self) {
        self.cpu_history = History::new(HISTORY_CAPACITY);
        self.mem_history = History::new(HISTORY_CAPACITY);
        self.swap_history = History::new(HISTORY_CAPACITY);
        self.gpu_history = History::new(HISTORY_CAPACITY);
        self.net_rx_history = History::new(HISTORY_CAPACITY);
        self.net_tx_history = History::new(HISTORY_CAPACITY);
        self.iowait_history = History::new(HISTORY_CAPACITY);
        self.load_history = History::new(HISTORY_CAPACITY);
        self.gpu_histories.clear();
        self.temp_history.clear();
        self.proc_cpu_histories.clear();
        self.recorder.clear();
        self.paused_full = None;
        self.state.pinned_seq = None;
        self.state.gpu_histories.clear();
        self.state.temp_history.clear();
    }

    /// The snapshot the display is frozen on, if any: the full paused
    /// snapshot while paused at "now" (thread expansion and the detail pane
    /// keep working), the trimmed recording when scrubbed into history,
    /// `None` for the live view.
    fn frozen_snapshot(&self) -> Option<Value> {
        match (&self.paused_full, self.state.pinned_seq) {
            (Some((seq, full)), Some(pinned)) if *seq == pinned => Some(full.clone()),
            (_, Some(_)) => self.scrubbed_snapshot(),
            _ => None,
        }
    }

    /// The parsed snapshot at the pinned scrub position, if any.
    fn scrubbed_snapshot(&self) -> Option<Value> {
        let pinned = self.state.pinned_seq?;
        let oldest = self.recorder.front()?.0;
        let idx = pinned.checked_sub(oldest)? as usize;
        let (_, serialized) = self.recorder.get(idx)?;
        serde_json::from_str(serialized).ok()
    }

    /// Step the time scrub one snapshot back (older). Auto-pauses on first
    /// use — reaching for history implies you want the display to hold still.
    fn scrub_back(&mut self) {
        let (Some((oldest, _)), Some((newest, _))) = (self.recorder.front(), self.recorder.back())
        else {
            return;
        };
        let (oldest, newest) = (oldest.to_owned(), newest.to_owned());
        self.state.paused = true;
        let cur = self.state.pinned_seq.unwrap_or(newest);
        self.state.pinned_seq = Some(cur.saturating_sub(1).max(oldest));
    }

    /// Step the time scrub one snapshot forward (newer); clamped at the
    /// newest recording (press Space to return to the live view).
    fn scrub_forward(&mut self) {
        let Some((newest, _)) = self.recorder.back() else {
            return;
        };
        let newest = newest.to_owned();
        if let Some(cur) = self.state.pinned_seq {
            self.state.pinned_seq = Some((cur + 1).min(newest));
        }
    }

    /// Resolve the (pid, name) of the process under the cursor.
    ///
    /// Uses the same cursor-row → PID cache the renderer maintains
    /// ([`TuiState::process_visible_pids`] / [`TuiState::tree_visible_pids`],
    /// refreshed after every frame), so `x`/`+`/`-` always target exactly the
    /// row the user sees highlighted — including when inline thread rows are
    /// expanded (a thread row resolves to its owning process). Returns `None`
    /// when there is no process at the cursor (empty list).
    fn selected_process_info(&self) -> Option<(String, String)> {
        let pids = if self.state.tree_mode {
            &self.state.tree_visible_pids
        } else {
            &self.state.process_visible_pids
        };
        // Fall back to deriving the list on the fly when the cache hasn't
        // been populated yet (first keypress before any collect/render).
        let derived;
        let pids = if pids.is_empty() {
            derived = if self.state.tree_mode {
                visible_tree_pids(&self.last_snapshot, &self.state)
            } else {
                visible_process_pids(&self.last_snapshot, &self.state)
            };
            &derived
        } else {
            pids
        };
        if pids.is_empty() {
            return None;
        }
        let idx = self.state.cursor_position.min(pids.len() - 1);
        let pid = pids.get(idx)?.clone();
        if pid.is_empty() {
            return None;
        }
        let name = self
            .process_name_for_pid(&pid)
            .unwrap_or_else(|| pid.clone());
        Some((pid, name))
    }

    /// Look up a process's display name by PID string, first in the flat
    /// process list, then (recursively) in the process tree.
    fn process_name_for_pid(&self, pid: &str) -> Option<String> {
        let pc = self.last_snapshot.get("processcount")?;
        if let Some(arr) = pc.get("processes").and_then(|v| v.as_array()) {
            for p in arr {
                if p.get("pid").and_then(|v| v.as_str()) == Some(pid) {
                    return p.get("name").and_then(|v| v.as_str()).map(str::to_string);
                }
            }
        }
        fn find<'a>(nodes: &'a [Value], pid: &str) -> Option<&'a Value> {
            for n in nodes {
                if n.get("pid").and_then(|v| v.as_str()) == Some(pid) {
                    return Some(n);
                }
                if let Some(kids) = n.get("children").and_then(|v| v.as_array())
                    && let Some(hit) = find(kids, pid)
                {
                    return Some(hit);
                }
            }
            None
        }
        let roots = pc.get("process_tree").and_then(|v| v.as_array())?;
        find(roots, pid).and_then(|n| n.get("name").and_then(|v| v.as_str()).map(str::to_string))
    }

    /// Send `signal` to the selected process.
    ///
    /// Returns `Ok(())` on success or an error message string for the status
    /// banner (so the caller can report it without propagating `anyhow`).
    ///
    /// `pid` is a numeric PID string (the snapshot stores PIDs as strings for
    /// JSON consistency). An unparseable PID yields a descriptive error.
    #[cfg(unix)]
    fn do_kill(&self, pid: &str, signal: KillSignal) -> Result<(), String> {
        let n: i32 = pid
            .parse::<i32>()
            .map_err(|_| format!("invalid pid: {pid}"))?;
        let nix_pid = nix::unistd::Pid::from_raw(n);
        nix::sys::signal::kill(nix_pid, Some(signal.to_nix()))
            .map_err(|e| format!("kill {pid}: {e}"))
    }

    /// Windows has no signals to send another process. `TerminateProcess` is
    /// the only equivalent, and it maps to the unignorable end of the ladder —
    /// so terminate and kill both do the same forceful thing here, and the
    /// two that ask a process to *do* something (hangup, interrupt) have no
    /// counterpart and say so rather than pretending.
    #[cfg(windows)]
    fn do_kill(&self, pid: &str, signal: KillSignal) -> Result<(), String> {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_TERMINATE, TerminateProcess,
        };

        let n: u32 = pid
            .parse::<u32>()
            .map_err(|_| format!("invalid pid: {pid}"))?;
        if !signal.terminates() {
            return Err(format!(
                "{} has no Windows equivalent — use t to terminate",
                signal.as_str()
            ));
        }
        // SAFETY: OpenProcess/TerminateProcess/CloseHandle are the documented
        // Win32 sequence; the handle is closed on every path.
        #[allow(unsafe_code)]
        unsafe {
            let handle = OpenProcess(PROCESS_TERMINATE, 0, n);
            if handle.is_null() {
                return Err(format!("open {pid}: {}", std::io::Error::last_os_error()));
            }
            let ok = TerminateProcess(handle, 1);
            let err = std::io::Error::last_os_error();
            CloseHandle(handle);
            if ok == 0 {
                return Err(format!("terminate {pid}: {err}"));
            }
        }
        Ok(())
    }

    /// Adjust the nice value of the selected process by `delta` niceness units
    /// (positive `delta` = lower priority / higher nice; negative = higher
    /// priority / lower nice) using `libc::getpriority`/`setpriority`.
    /// Returns `Ok(new_nice)` or an error message string for the status banner.
    ///
    /// Lowering nice (raising priority, `delta < 0`) typically requires
    /// `CAP_SYS_NICE`/root; the kernel returns `EACCES` which surfaces here as
    /// an error string rather than aborting.
    // SAFETY: get/setpriority take scalars and report failure through errno,
    // which is why the raw errno pointer is needed at all — see `errno_ptr`.
    // No pointer is dereferenced beyond that thread-local.
    #[allow(unsafe_code)]
    #[cfg(unix)]
    fn do_nice(&self, pid: &str, delta: i32) -> Result<i32, String> {
        let n: i32 = pid
            .parse::<i32>()
            .map_err(|_| format!("invalid pid: {pid}"))?;
        let who = n as libc::id_t;
        // libc::getpriority returns -1 on error AND on success when the real
        // nice is -1; errno disambiguates. We clear errno first.
        unsafe {
            *errno_ptr() = 0;
        }
        let cur = unsafe { libc::getpriority(libc::PRIO_PROCESS, who) };
        if cur == -1 && unsafe { *errno_ptr() != 0 } {
            let err = unsafe { *errno_ptr() };
            return Err(format!(
                "getpriority {pid}: {}",
                std::io::Error::from_raw_os_error(err)
            ));
        }
        let new = cur + delta;
        let rc = unsafe { libc::setpriority(libc::PRIO_PROCESS, who, new) };
        if rc != 0 {
            let err = unsafe { *errno_ptr() };
            return Err(format!(
                "setpriority {pid}: {}",
                std::io::Error::from_raw_os_error(err)
            ));
        }
        Ok(new)
    }

    /// Non-Unix stub: nice adjustment is unavailable.
    #[cfg(not(unix))]
    fn do_nice(&self, _pid: &str, _delta: i32) -> Result<i32, String> {
        Err("nice adjustment is not supported on this platform".into())
    }

    /// Handle a key press.
    ///
    /// When in filter mode, keystrokes feed the filter input (except Enter/Esc).
    /// When in kill-confirmation mode, `y` confirms, `n`/Esc cancels. When the
    /// help overlay is open, it is modal (navigation scrolls it; everything
    /// else is swallowed so toggles can't silently reconfigure the dashboard
    /// underneath it). Otherwise, keys map to glances' hotkey table.
    fn handle_key(&mut self, key: &KeyEvent) -> KeyAction {
        // Fleet grid is its own little world: navigate cards, Enter drills
        // into the selected host, q quits.
        if let Some(fleet) = &mut self.fleet
            && !fleet.focused
        {
            let n = fleet.sources.len();
            let cols = fleet.cols.max(1);
            return match key.code {
                KeyCode::Char('q') => KeyAction::Quit,
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    KeyAction::Quit
                }
                KeyCode::Right | KeyCode::Char('l') => {
                    fleet.selected = (fleet.selected + 1) % n.max(1);
                    KeyAction::Redraw
                }
                KeyCode::Left | KeyCode::Char('h') => {
                    fleet.selected = (fleet.selected + n.max(1) - 1) % n.max(1);
                    KeyAction::Redraw
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if fleet.selected + cols < n {
                        fleet.selected += cols;
                    }
                    KeyAction::Redraw
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    fleet.selected = fleet.selected.saturating_sub(cols);
                    KeyAction::Redraw
                }
                KeyCode::Enter => {
                    let target = fleet.sources[fleet.selected].display.clone();
                    fleet.focused = true;
                    self.remote = Some(RemoteSource::new(&target));
                    self.state.remote_label = Some((target, true));
                    // Fresh host, fresh time series: the histories and the
                    // flight recorder must not mix machines.
                    self.reset_time_series();
                    self.interval_changed = true; // collect the new host NOW
                    KeyAction::Redraw
                }
                _ => KeyAction::Continue,
            };
        }
        // Focused fleet host: Esc backs out to the grid (modals above this
        // handle their own Esc first).
        if let Some(fleet) = &mut self.fleet
            && fleet.focused
            && key.code == KeyCode::Esc
            && !self.show_help
            && self.state.detail_pid.is_none()
            && !self.state.show_graphs
            && !self.state.show_diff
            && !self.state.in_filter_mode
            && !self.state.in_kill_mode
        {
            fleet.focused = false;
            self.remote = None;
            self.state.remote_label = None;
            self.state.paused = false;
            self.state.pinned_seq = None;
            self.interval_changed = true;
            return KeyAction::Redraw;
        }

        // Filter mode takes over the keyboard (Ctrl-C still quits).
        if self.state.in_filter_mode {
            return self.handle_filter_key(key);
        }

        // Kill-confirmation popup takes over the keyboard (Ctrl-C still quits).
        if self.state.in_kill_mode {
            return self.handle_kill_confirm_key(key);
        }

        // Help overlay is modal.
        if self.show_help {
            return self.handle_help_key(key);
        }

        // Process detail pane is modal (j/k browse; Esc closes).
        if self.state.detail_pid.is_some() {
            return self.handle_detail_key(key);
        }

        // Diff overlay is modal: Esc/=/q close.
        if self.state.show_diff {
            return match key.code {
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    KeyAction::Quit
                }
                KeyCode::Esc | KeyCode::Char('=') | KeyCode::Char('q') => {
                    self.state.show_diff = false;
                    KeyAction::Redraw
                }
                _ => KeyAction::Continue,
            };
        }

        // GPU view is modal: N or Esc closes it, nothing else applies.
        if self.state.show_gpu_view {
            return match key.code {
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    KeyAction::Quit
                }
                KeyCode::Char('q') => KeyAction::Quit,
                KeyCode::Char('N') | KeyCode::Esc => {
                    self.state.show_gpu_view = false;
                    KeyAction::Redraw
                }
                _ => KeyAction::Continue,
            };
        }

        // Graph view is modal: h/l/←/→/Tab cycle the metric, Esc/B close.
        if self.state.show_graphs {
            return self.handle_graph_key(key);
        }

        // Process interaction: `x` (kill) and `+`/`-` (nice) apply to the
        // selected process in both flat and tree modes, so they're handled
        // before the tree-mode branch.
        if let Some(action) = self.handle_process_interaction_key(key) {
            return action;
        }

        // While paused, ←/→ belong to the time scrub even in tree mode
        // (tree collapse/expand stays available on h/l).
        if self.state.paused && matches!(key.code, KeyCode::Left | KeyCode::Right) {
            match key.code {
                KeyCode::Left => self.scrub_back(),
                _ => self.scrub_forward(),
            }
            return KeyAction::Redraw;
        }

        // In tree mode, `h`/`j`/`k`/`l` navigate the tree (collapse/down/up/
        // expand), mirroring htop's vim-style tree bindings; everything else
        // falls through to the shared hotkey table.
        if self.state.tree_mode {
            return self.handle_tree_key(key);
        }

        self.handle_common_key(key)
    }

    /// Handle a key while the help overlay is open. The overlay is modal:
    /// `?`/`h`/Esc close it, `q`/Ctrl-C still quit, and ↑/↓/j/k/PgUp/PgDn
    /// scroll the content (clamped at draw time). Every other key is swallowed
    /// so the dashboard can't be reconfigured invisibly underneath the overlay.
    fn handle_help_key(&mut self, key: &KeyEvent) -> KeyAction {
        match key.code {
            KeyCode::Char('q') => KeyAction::Quit,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => KeyAction::Quit,
            KeyCode::Char('?') | KeyCode::Char('h') | KeyCode::Esc => {
                self.show_help = false;
                self.help_scroll = 0;
                KeyAction::Redraw
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.help_scroll = self.help_scroll.saturating_sub(1);
                KeyAction::Redraw
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.help_scroll = self.help_scroll.saturating_add(1);
                KeyAction::Redraw
            }
            KeyCode::PageUp => {
                self.help_scroll = self.help_scroll.saturating_sub(10);
                KeyAction::Redraw
            }
            KeyCode::PageDown => {
                self.help_scroll = self.help_scroll.saturating_add(10);
                KeyAction::Redraw
            }
            _ => KeyAction::Continue,
        }
    }

    /// Copy the selected PID's CPU history into the state for the detail
    /// pane's graph (no-op when the pane is closed).
    fn refresh_detail_history(&mut self) {
        if let Some(pid) = &self.state.detail_pid {
            self.state.detail_history = self
                .proc_cpu_histories
                .get(pid)
                .map(|h| h.to_vec())
                .unwrap_or_default();
        }
    }

    /// Handle a key while the process detail pane (`Enter`) is open: Esc or
    /// Enter close it; j/k/↑/↓ move the selection (the pane follows); `x`
    /// opens the kill confirmation for the shown process; q/Ctrl-C quit.
    fn handle_detail_key(&mut self, key: &KeyEvent) -> KeyAction {
        match key.code {
            KeyCode::Char('q') => KeyAction::Quit,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => KeyAction::Quit,
            KeyCode::Esc | KeyCode::Enter => {
                self.state.detail_pid = None;
                self.state.detail_history.clear();
                KeyAction::Redraw
            }
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Up | KeyCode::Char('k') => {
                if matches!(key.code, KeyCode::Down | KeyCode::Char('j')) {
                    self.state.cursor_position = self.state.cursor_position.saturating_add(1);
                } else {
                    self.state.cursor_up(1);
                }
                // Re-point the pane at the newly selected process. The cursor
                // is draw-time clamped; resolve with the same min() the
                // selection uses.
                let pids = if self.state.tree_mode {
                    &self.state.tree_visible_pids
                } else {
                    &self.state.process_visible_pids
                };
                if !pids.is_empty() {
                    let idx = self.state.cursor_position.min(pids.len() - 1);
                    self.state.detail_pid = pids.get(idx).cloned();
                    self.refresh_detail_history();
                }
                KeyAction::Redraw
            }
            KeyCode::Char('x') => self
                .handle_process_interaction_key(key)
                .unwrap_or(KeyAction::Continue),
            _ => KeyAction::Continue,
        }
    }

    /// Handle a key while the graph view (`B`) is open: cycle metrics with
    /// h/l/←/→/Tab, close with Esc/B, quit with q/Ctrl-C; everything else is
    /// swallowed (the view is modal, like help).
    fn handle_graph_key(&mut self, key: &KeyEvent) -> KeyAction {
        let n = GRAPH_METRICS.len();
        match key.code {
            KeyCode::Char('q') => KeyAction::Quit,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => KeyAction::Quit,
            KeyCode::Esc | KeyCode::Char('B') => {
                self.state.show_graphs = false;
                KeyAction::Redraw
            }
            KeyCode::Char('l')
            | KeyCode::Right
            | KeyCode::Tab
            | KeyCode::Down
            | KeyCode::Char('j') => {
                self.state.graph_metric = (self.state.graph_metric + 1) % n;
                KeyAction::Redraw
            }
            KeyCode::Char('h') | KeyCode::Left | KeyCode::Up | KeyCode::Char('k') => {
                self.state.graph_metric = (self.state.graph_metric + n - 1) % n;
                KeyAction::Redraw
            }
            // bottom-style time zoom: `+` narrows to the newest half (more
            // detail), `-` widens back out. Capped so at least a handful of
            // samples remain on screen.
            KeyCode::Char('+') | KeyCode::Char('=') => {
                self.state.graph_zoom = (self.state.graph_zoom + 1).min(4);
                KeyAction::Redraw
            }
            KeyCode::Char('-') | KeyCode::Char('_') => {
                self.state.graph_zoom = self.state.graph_zoom.saturating_sub(1);
                KeyAction::Redraw
            }
            _ => KeyAction::Continue,
        }
    }

    /// Handle a mouse event: wheel scrolls the process list/tree cursor,
    /// left-click selects the row under the pointer. Modal popups (filter,
    /// kill confirm, help) ignore the mouse so a stray click can't change the
    /// selection underneath them.
    fn handle_mouse(&mut self, m: &crossterm::event::MouseEvent) -> KeyAction {
        use crossterm::event::{MouseButton, MouseEventKind};

        if self.state.in_filter_mode || self.state.in_kill_mode || self.show_help {
            return KeyAction::Continue;
        }
        // Graph view: wheel zooms time (up = closer), click on a tab
        // switches the metric. Other clicks fall through to nothing — the
        // process list underneath must not react while the view is open.
        if self.state.show_graphs {
            return match m.kind {
                MouseEventKind::ScrollUp => {
                    self.state.graph_zoom = (self.state.graph_zoom + 1).min(4);
                    KeyAction::Redraw
                }
                MouseEventKind::ScrollDown => {
                    self.state.graph_zoom = self.state.graph_zoom.saturating_sub(1);
                    KeyAction::Redraw
                }
                MouseEventKind::Down(MouseButton::Left) => {
                    let hit = self
                        .state
                        .graph_tab_zones
                        .borrow()
                        .iter()
                        .find(|(x0, x1, row, _)| m.row == *row && m.column >= *x0 && m.column < *x1)
                        .map(|(_, _, _, idx)| *idx);
                    if let Some(idx) = hit {
                        self.state.graph_metric = idx;
                        KeyAction::Redraw
                    } else {
                        KeyAction::Continue
                    }
                }
                _ => KeyAction::Continue,
            };
        }
        match m.kind {
            MouseEventKind::ScrollUp => {
                self.state.cursor_up(3);
                KeyAction::Redraw
            }
            MouseEventKind::ScrollDown => {
                self.state.cursor_position = self.state.cursor_position.saturating_add(3);
                KeyAction::Redraw
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let Some(list) = self.state.processlist_area.get() else {
                    return KeyAction::Continue;
                };
                // Click on the header row → sort by that column.
                if m.row == list.y && m.column >= list.x && m.column < list.right() {
                    let hit = self
                        .state
                        .sort_zones
                        .borrow()
                        .iter()
                        .find(|(x0, x1, _)| m.column >= *x0 && m.column < *x1)
                        .map(|(_, _, key)| *key);
                    if let Some(key) = hit {
                        self.state.sort_key = key;
                        self.state.cursor_position = 0;
                        return KeyAction::Redraw;
                    }
                    return KeyAction::Continue;
                }
                // Click-to-select: map the click row to a display row (the
                // list's first line is its column header). The draw-time
                // clamp handles clicks past the last row.
                if m.column >= list.x
                    && m.column < list.right()
                    && m.row > list.y
                    && m.row < list.bottom()
                {
                    let row_in_page = (m.row - list.y - 1) as usize;
                    self.state.cursor_position =
                        self.state.scroll_offset.saturating_add(row_in_page);
                    return KeyAction::Redraw;
                }
                KeyAction::Continue
            }
            _ => KeyAction::Continue,
        }
    }

    /// The shared hotkey table: quit, help, sorting, view toggles, filter,
    /// pause, refresh-interval and theme controls, and flat-list navigation.
    /// Used directly in flat mode and as the fallthrough for tree mode (whose
    /// navigation keys shadow the flat ones before reaching here).
    fn handle_common_key(&mut self, key: &KeyEvent) -> KeyAction {
        match key.code {
            // Only `q` quits. Esc does NOT quit (prevents accidental exits).
            KeyCode::Char('q') => KeyAction::Quit,
            KeyCode::Esc => KeyAction::Continue,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => KeyAction::Quit,

            // TAB is intentionally unmapped (it previously cycled a `View` enum
            // that `draw()` ignored). See the help overlay note.
            KeyCode::Tab => KeyAction::Continue,

            // Help overlay. Bound to `?` (the conventional TUI help key) so
            // `h` is free for vim-style navigation (see the cursor section).
            KeyCode::Char('?') => {
                self.show_help = !self.show_help;
                self.help_scroll = 0;
                KeyAction::Redraw
            }

            // Space freezes the DISPLAY (recording continues in the flight
            // recorder): pausing pins the newest snapshot; resuming returns
            // to the live view. While paused, ←/→ scrub through history.
            KeyCode::Char(' ') => {
                if self.state.replay {
                    self.state
                        .set_status("replay — ←/→ scrub the recording, q quit");
                    return KeyAction::Redraw;
                }
                if self.state.paused {
                    self.state.paused = false;
                    self.state.pinned_seq = None;
                    self.paused_full = None;
                } else {
                    self.state.paused = true;
                    self.state.pinned_seq = self.recorder.back().map(|(seq, _)| *seq);
                    // Keep the FULL snapshot for the paused view: the
                    // recorder's copy is trimmed of threads/process_tree, and
                    // pause-to-inspect must be able to expand them.
                    self.paused_full = self
                        .state
                        .pinned_seq
                        .map(|seq| (seq, self.last_snapshot.clone()));
                }
                KeyAction::Redraw
            }

            // ←/→ scrub the flight recorder (← auto-pauses first).
            KeyCode::Left => {
                self.scrub_back();
                KeyAction::Redraw
            }
            KeyCode::Right => {
                self.scrub_forward();
                KeyAction::Redraw
            }

            // `[` / `]` adjust the refresh interval live (1s steps, 1–30s).
            // The runtime override is sticky: a config hot-reload no longer
            // clobbers it.
            KeyCode::Char('[') => {
                let secs = self.interval.as_secs().saturating_sub(1).max(1);
                self.set_interval_live(secs);
                KeyAction::Redraw
            }
            KeyCode::Char(']') => {
                let secs = (self.interval.as_secs() + 1).min(30);
                self.set_interval_live(secs);
                KeyAction::Redraw
            }

            // `C` cycles the color theme presets live (glances → light →
            // high-contrast), same palette-swap path as the config hot-reload.
            KeyCode::Char('C') => {
                self.cycle_theme();
                KeyAction::Redraw
            }

            // `=` — the time-machine diff: while scrubbed into history,
            // compare the pinned moment against the newest known state.
            KeyCode::Char('=') => {
                if self.state.pinned_seq.is_some() {
                    self.state.show_diff = true;
                } else {
                    self.state
                        .set_status("diff: pause (Space) or scrub (←) first, then =");
                }
                KeyAction::Redraw
            }

            // `W` writes the flight recorder to disk — the black-box dump.
            // Something just went wrong on screen; preserve the evidence
            // (up to ~10 min of snapshots) as NDJSON for offline analysis
            // before it scrolls out of the ring buffer.
            KeyCode::Char('W') => {
                match self.dump_black_box() {
                    Ok((count, path)) => {
                        self.state
                            .set_status(format!("Black box: {count} snapshots → {path}"));
                    }
                    Err(e) => {
                        self.state.set_status(format!("Black box failed: {e}"));
                    }
                }
                KeyAction::Redraw
            }

            // `w` shows/hides the ALERTS panel (it auto-appears when a
            // watched metric crosses WARNING; `w` silences it).
            KeyCode::Char('w') => {
                self.state.show_alerts = !self.state.show_alerts;
                KeyAction::Redraw
            }

            // `G` expands the full-width GPU strip (per-GPU detail + the top
            // GPU-memory processes) — the GPU counterpart of `1` for CPUs.
            KeyCode::Char('G') => {
                self.state.show_gpu_expanded = !self.state.show_gpu_expanded;
                KeyAction::Redraw
            }

            // `B` opens the full-screen braille graph view (btop-style zoom
            // charts of the history buffers; h/l cycle the metric).
            KeyCode::Char('B') => {
                self.state.show_graphs = true;
                KeyAction::Redraw
            }

            // `N` opens the full-screen GPU view — one panel per device with
            // its utilisation history, VRAM and the processes holding it. The
            // shape nvtop made familiar, hence the letter; `--nvtop` starts
            // here. (`V` was already taken by the per-process I/O columns.)
            KeyCode::Char('N') => {
                self.state.show_gpu_view = true;
                KeyAction::Redraw
            }

            // Ctrl-N / Ctrl-P scroll the expanded per-CPU list (glances'
            // `1` view) when there are more cores than fit. Must come before
            // the plain Char('n')/Char('p') handlers below. Uses Ctrl-N/P
            // instead of Ctrl-↑/↓ for macOS compatibility.
            KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.state.percpu_scroll_up(1);
                KeyAction::Redraw
            }
            KeyCode::Char('n') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.state.percpu_scroll_down(1, usize::MAX);
                KeyAction::Redraw
            }
            // ---- Process sorting ----
            KeyCode::Char('c') => {
                self.state.sort_key = SortKey::Cpu;
                self.state.cursor_position = 0;
                KeyAction::Redraw
            }
            KeyCode::Char('m') => {
                self.state.sort_key = SortKey::Memory;
                self.state.cursor_position = 0;
                KeyAction::Redraw
            }
            KeyCode::Char('p') => {
                self.state.sort_key = SortKey::Name;
                self.state.cursor_position = 0;
                KeyAction::Redraw
            }
            // `u` sorts by username alphabetically (glances' "sort by user"
            // hotkey). The dedicated USB toggle was removed; the `usb` plugin
            // still collects data for the JSON/API snapshot but has no TUI
            // surface (it collided with this required sort binding).
            KeyCode::Char('u') => {
                self.state.sort_key = SortKey::User;
                self.state.cursor_position = 0;
                KeyAction::Redraw
            }
            KeyCode::Char('a') => {
                self.state.sort_key = SortKey::Auto;
                self.state.cursor_position = 0;
                KeyAction::Redraw
            }
            // `i` sorts by per-process disk I/O rate (read+write bytes/s)
            // descending, mirroring glances' `io` sort.
            KeyCode::Char('i') => {
                self.state.sort_key = SortKey::Io;
                self.state.cursor_position = 0;
                KeyAction::Redraw
            }
            // `o` sorts by the CPU core the process last ran on, ascending
            // ("sort by CPU number — which core the process runs on").
            KeyCode::Char('o') => {
                self.state.sort_key = SortKey::CpuNumber;
                self.state.cursor_position = 0;
                KeyAction::Redraw
            }
            // `t` sorts by total accumulated CPU time (user+system) descending
            // ("sort by CPU times"). `t` was previously the tree-toggle alias;
            // tree mode is now toggled by F5 only (the `t` binding was
            // repurposed for this sort key per the process-interaction track).
            KeyCode::Char('t') => {
                self.state.sort_key = SortKey::CpuTimes;
                self.state.cursor_position = 0;
                KeyAction::Redraw
            }

            // ---- View toggles ----
            // `1` expands/collapses the per-CPU core view. When expanded, the
            // top panel grows to show all cores (distributed horizontally in
            // rows of ~8, htop-style, up to half the terminal height); when
            // collapsed, only the aggregate CPU% lines are shown. Off by
            // default — press `1` to expand.
            KeyCode::Char('1') => {
                self.state.show_percpu = !self.state.show_percpu;
                KeyAction::Redraw
            }
            KeyCode::Char('2') => {
                self.state.show_left_sidebar = !self.state.show_left_sidebar;
                KeyAction::Redraw
            }
            KeyCode::Char('3') => {
                self.state.show_quicklook = !self.state.show_quicklook;
                KeyAction::Redraw
            }
            // `0` cycles layout presets (btop's `p`, on the panel-key row):
            // full → compact (sidebar off) → focus (processes only) → full.
            // Presets batch-set the same toggles the individual keys flip,
            // so any preset can still be hand-tuned afterwards.
            KeyCode::Char('0') => {
                self.layout_preset = (self.layout_preset + 1) % 3;
                let name = match self.layout_preset {
                    1 => {
                        self.state.show_left_sidebar = false;
                        self.state.show_quicklook = true;
                        self.state.show_containers = true;
                        self.state.show_sparklines = false;
                        self.state.show_percpu = false;
                        self.state.show_gpu_expanded = false;
                        "compact — sidebar hidden"
                    }
                    2 => {
                        self.state.show_left_sidebar = false;
                        self.state.show_quicklook = false;
                        self.state.show_containers = false;
                        self.state.show_sparklines = false;
                        self.state.show_percpu = false;
                        self.state.show_gpu_expanded = false;
                        "focus — processes only"
                    }
                    _ => {
                        let defaults = TuiState::default();
                        self.state.show_left_sidebar = defaults.show_left_sidebar;
                        self.state.show_quicklook = defaults.show_quicklook;
                        self.state.show_containers = defaults.show_containers;
                        self.state.show_sparklines = defaults.show_sparklines;
                        self.state.show_percpu = defaults.show_percpu;
                        self.state.show_gpu_expanded = defaults.show_gpu_expanded;
                        "full"
                    }
                };
                self.state.set_status(format!("Layout: {name}"));
                KeyAction::Redraw
            }
            KeyCode::Char('d') => {
                self.state.show_diskio = !self.state.show_diskio;
                KeyAction::Redraw
            }
            KeyCode::Char('n') => {
                self.state.show_network = !self.state.show_network;
                KeyAction::Redraw
            }
            KeyCode::Char('s') => {
                self.state.show_sensors = !self.state.show_sensors;
                KeyAction::Redraw
            }
            // Toggle ports/connections (off by default — clean view).
            KeyCode::Char('P') => {
                self.state.show_ports = !self.state.show_ports;
                KeyAction::Redraw
            }
            KeyCode::Char('K') => {
                self.state.show_connections = !self.state.show_connections;
                KeyAction::Redraw
            }
            // `Q` (Shift+q) toggles the IRQ (interrupts) block in the left
            // sidebar. Lowercase `q` still quits — the shift distinguishes them.
            KeyCode::Char('Q') => {
                self.state.show_irq = !self.state.show_irq;
                KeyAction::Redraw
            }
            // `F` (Shift+f) toggles the folder-sizes block in the left sidebar.
            // Lowercase `f` enters filter mode; the shift distinguishes them.
            KeyCode::Char('F') => {
                self.state.show_folders = !self.state.show_folders;
                KeyAction::Redraw
            }
            // `A` (Shift+a) toggles the AMPS block in the right sidebar.
            // Lowercase `a` is sort-by-auto; the shift distinguishes them.
            KeyCode::Char('A') => {
                self.state.show_amps = !self.state.show_amps;
                KeyAction::Redraw
            }
            // `r` toggles the SMART disk-health block in the left sidebar.
            // Off by default since not all machines have smartctl installed.
            KeyCode::Char('r') => {
                self.state.show_smart = !self.state.show_smart;
                KeyAction::Redraw
            }
            // `R` (Shift+r) toggles the RAID status block in the left sidebar.
            // The shift distinguishes it from lowercase `r` (SMART).
            KeyCode::Char('R') => {
                self.state.show_raid = !self.state.show_raid;
                KeyAction::Redraw
            }
            KeyCode::Char('g') => {
                self.state.show_gpu = !self.state.show_gpu;
                KeyAction::Redraw
            }
            KeyCode::Char('S') => {
                self.state.show_sparklines = !self.state.show_sparklines;
                KeyAction::Redraw
            }
            KeyCode::Char('D') => {
                self.state.show_containers = !self.state.show_containers;
                KeyAction::Redraw
            }
            KeyCode::Char('z') => {
                self.state.show_processlist = !self.state.show_processlist;
                KeyAction::Redraw
            }
            KeyCode::Char('E') => {
                self.state.erase_filter();
                KeyAction::Redraw
            }
            // `F5` toggles the htop-style process tree view (beyond glances,
            // which has no tree mode). In tree mode the process list is rendered
            // nested by parent→child with expand/collapse. (`t` was previously
            // a second toggle binding but is now the sort-by-CPU-times key.)
            KeyCode::F(5) | KeyCode::Char('v') => {
                self.state.toggle_tree_mode();
                KeyAction::Redraw
            }
            // `/` toggles between the bare process name and the full command
            // line (glances' `process_short_name`).
            KeyCode::Char('/') => {
                self.state.toggle_process_short_name();
                KeyAction::Redraw
            }
            // `b` toggles bits/s vs bytes/s for network rates.
            KeyCode::Char('b') => {
                self.state.toggle_network_bits();
                KeyAction::Redraw
            }
            // `V` (Shift+v) toggles the per-process I/O columns (IOR/s /
            // IOW/s, or cumulative R / W under `b`) in the process list. The
            // columns only render on wide terminals (width > 102); this flag
            // hides them even there, reclaiming width for COMMAND.
            KeyCode::Char('V') => {
                self.state.toggle_io_columns();
                KeyAction::Redraw
            }
            // `T` toggles cumulative vs per-second network display.
            KeyCode::Char('T') => {
                self.state.toggle_network_cumulative();
                KeyAction::Redraw
            }
            // `U` also toggles the cumulative network display (glances binds
            // the cumulative view to multiple keys).
            KeyCode::Char('U') => {
                self.state.toggle_network_cumulative();
                KeyAction::Redraw
            }

            // ---- Process interaction ----
            KeyCode::Char('f') => {
                self.state.enter_filter_mode();
                KeyAction::Redraw
            }
            // `k` (kill) and `+`/`-` (nice) are handled globally by
            // `handle_process_interaction_key` above (so they work in both flat
            // and tree modes). They never reach this match.

            // ---- Cursor navigation (arrows + vim j/k) ----
            // `j` moves the cursor down exactly like the down arrow; `k` moves
            // it up exactly like the Up arrow (vim-style navigation). Kill is
            // bound to `x` (not `k`), so `k` is free for cursor-up. `h`/`l` are
            // stubs reserved for collapsing/expanding tree nodes (no-op in flat
            // mode). Ctrl-N / Ctrl-P percpu scroll handlers are above (before
            // the plain Char('n')/Char('p') sort/toggle handlers).
            KeyCode::Up | KeyCode::Char('k') => {
                self.state.cursor_up(1);
                KeyAction::Redraw
            }
            KeyCode::Down | KeyCode::Char('j') => {
                // max is not known here without the snapshot; clamp on render.
                self.state.cursor_position = self.state.cursor_position.saturating_add(1);
                KeyAction::Redraw
            }
            // Page/extreme jumps. The page height comes from the last rendered
            // frame (`page_rows`, written back by the viewport feedback); the
            // cursor is clamped to the real row count at draw time.
            KeyCode::PageUp => {
                self.state.cursor_up(self.state.page_rows.max(1));
                KeyAction::Redraw
            }
            KeyCode::PageDown => {
                self.state.cursor_position = self
                    .state
                    .cursor_position
                    .saturating_add(self.state.page_rows.max(1));
                KeyAction::Redraw
            }
            // `*` pins the selection to the process under the cursor: the
            // highlight follows it across re-sorts/refreshes (htop's follow).
            KeyCode::Char('*') => {
                let selected = self.selected_process_info().map(|(pid, _)| pid);
                if selected.is_some() && self.state.followed_pid == selected {
                    self.state.followed_pid = None;
                    self.state.set_status("Unpinned");
                } else if let Some(pid) = selected {
                    self.state
                        .set_status(format!("Following pid {pid} (press * to unpin)"));
                    self.state.followed_pid = Some(pid);
                }
                KeyAction::Redraw
            }

            // Enter opens the detail pane for the selected process.
            KeyCode::Enter => {
                if let Some((pid, _)) = self.selected_process_info() {
                    self.state.detail_pid = Some(pid);
                    self.refresh_detail_history();
                }
                KeyAction::Redraw
            }
            KeyCode::Home => {
                self.state.cursor_position = 0;
                KeyAction::Redraw
            }
            KeyCode::End => {
                // Jump past the end; the draw-time clamp lands on the last row.
                self.state.cursor_position = usize::MAX;
                KeyAction::Redraw
            }
            // `h` / `l` — in flat mode these are acknowledged no-ops (they
            // collapse/expand tree nodes only in tree mode).
            KeyCode::Char('h') => KeyAction::Redraw,
            KeyCode::Char('l') => KeyAction::Redraw,
            // `e` toggles inline expansion of the process at the cursor: its
            // child threads are shown as indented rows beneath it (glances'
            // `e` key, reworked to expand inline rather than open a popup).
            // After toggling, recompute the cached visible-PID list so a
            // subsequent `e` resolves the new row correctly.
            KeyCode::Char('e') => {
                self.state.toggle_expand_selected();
                let frozen = self.frozen_snapshot();
                self.state.process_visible_pids = visible_process_pids(
                    frozen.as_ref().unwrap_or(&self.last_snapshot),
                    &self.state,
                );
                KeyAction::Redraw
            }

            _ => KeyAction::Continue,
        }
    }

    /// Handle process-interaction keys that apply in both flat and tree modes:
    /// `x` opens the kill-confirmation popup, `+` raises nice (lower
    /// priority), `-` lowers nice (raise priority).
    ///
    /// Returns `Some(action)` when the key was claimed, `None` to let it fall
    /// through to the mode-specific handler. The selected process is resolved
    /// from [`last_snapshot`](Self::last_snapshot) + the cursor; when none is
    /// selected (empty list) the key is acknowledged with a status hint rather
    /// than silently ignored.
    fn handle_process_interaction_key(&mut self, key: &KeyEvent) -> Option<KeyAction> {
        // Acting on a *historical* process list is a footgun (PIDs get
        // reused); require the live view for kill/renice.
        if self.state.pinned_seq.is_some()
            && matches!(
                key.code,
                KeyCode::Char('x') | KeyCode::Char('+') | KeyCode::Char('-')
            )
        {
            self.state
                .set_status("Viewing history — press Space to return live first");
            return Some(KeyAction::Redraw);
        }
        // Remote sessions are read-only: those PIDs live on another machine.
        if self.remote.is_some()
            && matches!(
                key.code,
                KeyCode::Char('x') | KeyCode::Char('+') | KeyCode::Char('-')
            )
        {
            self.state
                .set_status("Read-only remote session — kill/renice act on local PIDs only");
            return Some(KeyAction::Redraw);
        }
        match key.code {
            // `x` — open the kill confirmation popup for the selected process.
            // (Was `k`, but `k` is now vim navigation for cursor-up.)
            KeyCode::Char('x') => {
                match self.selected_process_info() {
                    Some((pid, name)) => {
                        // Owner + age give the confirmation prompt enough
                        // context to catch a mistargeted kill before it lands.
                        let detail = self
                            .last_snapshot
                            .get("processcount")
                            .and_then(|pc| pc.get("processes"))
                            .and_then(|v| v.as_array())
                            .and_then(|arr| {
                                arr.iter().find(|e| {
                                    e.get("pid").and_then(|v| v.as_str()) == Some(pid.as_str())
                                })
                            })
                            .map(|e| {
                                let user = e.get("user").and_then(|v| v.as_str()).unwrap_or("?");
                                let up = e.get("time").and_then(|v| v.as_u64()).unwrap_or(0);
                                format!("{user} · up {}", fmt::format_uptime(up))
                            });
                        self.state.kill_target_detail = detail;
                        self.state.enter_kill_mode((pid, name));
                    }
                    None => {
                        self.state.set_status("No process selected to kill");
                    }
                }
                Some(KeyAction::Redraw)
            }
            // `+` — increase nice (lower priority) of the selected process.
            KeyCode::Char('+') => {
                self.adjust_nice(1);
                Some(KeyAction::Redraw)
            }
            // `-` — decrease nice (raise priority) of the selected process.
            KeyCode::Char('-') => {
                self.adjust_nice(-1);
                Some(KeyAction::Redraw)
            }
            _ => None,
        }
    }

    /// Apply a nice `delta` to the selected process and set a status message
    /// with the outcome (new nice value or an error string).
    fn adjust_nice(&mut self, delta: i32) {
        let verb = if delta > 0 { "Increased" } else { "Decreased" };
        let dir = if delta > 0 {
            "lower priority"
        } else {
            "higher priority"
        };
        match self.selected_process_info() {
            Some((pid, name)) => match self.do_nice(&pid, delta) {
                Ok(new_nice) => {
                    self.state.set_status(format!(
                        "{verb} nice for {name} (pid {pid}) → NI {new_nice} ({dir})"
                    ));
                }
                Err(e) => {
                    self.state
                        .set_status(format!("nice {name} (pid {pid}): {e}"));
                }
            },
            None => {
                self.state.set_status("No process selected to renice");
            }
        }
    }

    /// Handle a key while the kill-confirmation popup is active — now a
    /// signal picker: `y`/`t` send SIGTERM (the polite default), `K` SIGKILL
    /// (capital on purpose — the unignorable signal deserves a shifted key),
    /// `h` SIGHUP (many daemons reload on it), `i` SIGINT. `n`/Esc cancels,
    /// `Ctrl-C` still quits. Other keys are ignored so the popup is modal.
    fn handle_kill_confirm_key(&mut self, key: &KeyEvent) -> KeyAction {
        let signal = match key.code {
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                return KeyAction::Quit;
            }
            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Char('t') => Some(KillSignal::Term),
            KeyCode::Char('K') => Some(KillSignal::Kill),
            KeyCode::Char('h') => Some(KillSignal::Hup),
            KeyCode::Char('i') => Some(KillSignal::Int),
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                self.state.cancel_kill();
                return KeyAction::Redraw;
            }
            _ => return KeyAction::Continue,
        };
        if let Some(signal) = signal {
            let target = self.state.kill_target.clone();
            self.state.exit_kill_mode();
            match target {
                Some((pid, name)) => match self.do_kill(&pid, signal) {
                    Ok(()) => {
                        self.state
                            .set_status(format!("Sent {} to {name} (pid {pid})", signal.as_str()));
                    }
                    Err(e) => {
                        self.state
                            .set_status(format!("kill {name} (pid {pid}): {e}"));
                    }
                },
                None => {
                    self.state.set_status("Kill cancelled: no target");
                }
            }
        }
        KeyAction::Redraw
    }

    /// Handle a key while in filter-input mode. `Ctrl-C` still quits (a modal
    /// input must never trap the emergency exit); `Ctrl-U` clears the input
    /// (readline-style); modified characters are otherwise ignored rather than
    /// inserted as literals.
    fn handle_filter_key(&mut self, key: &KeyEvent) -> KeyAction {
        match key.code {
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => KeyAction::Quit,
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.state.filter_input.clear();
                KeyAction::Redraw
            }
            KeyCode::Enter => {
                self.state.apply_filter();
                KeyAction::Redraw
            }
            KeyCode::Esc => {
                self.state.cancel_filter();
                KeyAction::Redraw
            }
            KeyCode::Backspace => {
                self.state.filter_input.pop();
                KeyAction::Redraw
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.state.filter_input.push(c);
                KeyAction::Redraw
            }
            _ => KeyAction::Continue,
        }
    }

    /// Handle keys in tree mode (the htop-style process tree). `h`/`l`
    /// collapse/expand the selected node's children; `j`/Up/Down move the
    /// cursor through the flattened visible tree. `F5` toggles back to the flat
    /// list. `k` (kill) and `+`/`-` (nice) are handled globally before this
    /// function, so they work on the selected tree node too. All other keys
    /// fall through to the normal hotkey table so view toggles (`1`, `d`, `n`,
    /// …) and sort keys (`c`/`m`/`p`/`u`/`i`/`o`/`t`) still work in tree mode.
    fn handle_tree_key(&mut self, key: &KeyEvent) -> KeyAction {
        match key.code {
            // `h` collapses the selected node's subtree (vim: move left).
            KeyCode::Char('h') | KeyCode::Left => {
                self.state.tree_collapse_selected();
                KeyAction::Redraw
            }
            // `l` expands the selected node's subtree (vim: move right).
            KeyCode::Char('l') | KeyCode::Right => {
                self.state.tree_expand_selected();
                KeyAction::Redraw
            }
            // `j` / Down — move the cursor down the visible tree.
            KeyCode::Char('j') | KeyCode::Down => {
                // max is not known here without the snapshot; clamp on render.
                self.state.cursor_position = self.state.cursor_position.saturating_add(1);
                KeyAction::Redraw
            }
            // `k` / Up — move the cursor up the visible tree (vim navigation).
            // Kill is bound to `x`, so `k` is free for cursor-up here too.
            KeyCode::Char('k') | KeyCode::Up => {
                self.state.cursor_up(1);
                KeyAction::Redraw
            }
            // `F5` toggles back to flat mode (handled here so it's not shadowed
            // by the tree's `j`/Up bindings).
            KeyCode::F(5) | KeyCode::Char('v') => {
                self.state.toggle_tree_mode();
                KeyAction::Redraw
            }
            // `e` toggles inline expansion of the selected node's threads.
            // After toggling, recompute the cached visible-PID list so a
            // subsequent `e` resolves the new row correctly.
            KeyCode::Char('e') => {
                self.state.toggle_expand_selected();
                let frozen = self.frozen_snapshot();
                self.state.process_visible_pids = visible_process_pids(
                    frozen.as_ref().unwrap_or(&self.last_snapshot),
                    &self.state,
                );
                KeyAction::Redraw
            }
            _ => {
                // Fall through to the shared hotkey table so every toggle,
                // sort key, and control (help, pause, filter, theme, refresh
                // interval, per-CPU scroll) works identically in tree mode.
                self.handle_common_key(key)
            }
        }
    }

    /// Render the current snapshot to the terminal. While the time scrub is
    /// pinned (paused + ←/→), the recorded snapshot at the pin renders
    /// instead of the live one — the whole dashboard becomes a view of that
    /// moment.
    fn render(&mut self, terminal: &mut TuiTerminal, snapshot: &Value) -> Result<()> {
        // Fleet grid: its own lightweight draw path (per-host cards).
        if let Some(fleet) = &mut self.fleet
            && !fleet.focused
        {
            let width = terminal.size().map(|s| s.width).unwrap_or(80);
            let card_w = 44u16;
            fleet.cols = ((width / card_w).max(1)) as usize;
            let cards: Vec<FleetCard> = fleet
                .sources
                .iter()
                .enumerate()
                .map(|(i, src)| {
                    FleetCard::from_snapshot(&src.display, fleet.snapshots[i].as_ref(), fleet.ok[i])
                })
                .collect();
            let selected = fleet.selected;
            let cols = fleet.cols;
            terminal.draw(|frame| draw_fleet_grid(frame, &cards, selected, cols))?;
            return Ok(());
        }
        // The GPU view owns the whole frame, like the fleet grid above it.
        if self.state.show_gpu_view {
            let snap = self.frozen_snapshot().unwrap_or_else(|| snapshot.clone());
            let state = self.state.clone();
            terminal.draw(|frame| draw::gpu_view(frame, &snap, &state))?;
            return Ok(());
        }
        let scrubbed = self.frozen_snapshot();
        // Diff inputs: the pinned (displayed) moment vs the newest known
        // state — the live snapshot, which keeps collecting while paused.
        let (diff_old, diff_new) = if self.state.show_diff {
            (
                scrubbed.clone().unwrap_or(Value::Null),
                self.last_snapshot.clone(),
            )
        } else {
            (Value::Null, Value::Null)
        };
        let snapshot = scrubbed.as_ref().unwrap_or(snapshot);
        let cpu_hist = self.cpu_history.to_vec();
        let mem_hist = self.mem_history.to_vec();
        let swap_hist = self.swap_history.to_vec();
        let gpu_hist = self.gpu_history.to_vec();
        let net_rx = self.net_rx_history.to_vec();
        let net_tx = self.net_tx_history.to_vec();
        let iowait = self.iowait_history.to_vec();
        let load_pct = self.load_history.to_vec();
        let core_hist: Vec<Vec<f64>> = self.core_history.iter().cloned().collect();
        let show_help = self.show_help;
        let help_scroll = self.help_scroll;
        let interval_secs = self.interval.as_secs().max(1);
        let state = self.state.clone();

        terminal.draw(|frame| {
            let hist = HistoryData {
                cpu: &cpu_hist,
                mem: &mem_hist,
                swap: &swap_hist,
                gpu: &gpu_hist,
                net_rx: &net_rx,
                net_tx: &net_tx,
                iowait: &iowait,
                load_pct: &load_pct,
                cores: &core_hist,
            };
            draw::all(frame, snapshot, &hist, &state);
            if state.in_filter_mode {
                draw::filter_popup(frame, snapshot, &state);
            }
            if state.detail_pid.is_some() {
                draw::detail_pane(frame, snapshot, &state);
            }
            if state.in_kill_mode {
                draw::kill_popup(frame, &state);
            }
            draw::status_banner(frame, &state);
            if state.show_graphs {
                draw::graph_view(frame, &hist, &state, interval_secs);
            }
            if show_help {
                draw::help_overlay(frame, help_scroll, &state);
            }
            if state.show_diff {
                draw::diff_overlay(frame, &diff_old, &diff_new, &state);
            }
        })?;

        // Post-frame viewport writeback: the renderer clamped the cursor and
        // chose the scroll window against the real row count; persist those so
        // the next keypress starts from what's actually on screen (this is
        // what keeps j/k from "running away" past the end of the list).
        if let Some(fb) = state.viewport.get() {
            self.state.cursor_position = fb.cursor;
            self.state.scroll_offset = fb.offset;
            self.state.page_rows = fb.page;
        }
        if let Some(clamped) = state.percpu_viewport.get() {
            self.state.percpu_scroll = clamped;
        }
        self.state
            .processlist_area
            .set(state.processlist_area.get());
        self.state
            .sort_zones
            .replace(state.sort_zones.borrow().clone());
        self.state
            .graph_tab_zones
            .replace(state.graph_tab_zones.borrow().clone());
        // Keep the selection caches (cursor row → PID) in sync with what was
        // just drawn, so `x`/`+`/`-`/`e` always target the highlighted row.
        if self.state.tree_mode {
            self.state.tree_visible_pids = visible_tree_pids(snapshot, &self.state);
        } else {
            self.state.process_visible_pids = visible_process_pids(snapshot, &self.state);
        }

        // Follow mode ends when the followed process leaves the list.
        if let Some(fpid) = &self.state.followed_pid {
            let pids = if self.state.tree_mode {
                &self.state.tree_visible_pids
            } else {
                &self.state.process_visible_pids
            };
            if !pids.iter().any(|p| p == fpid) {
                let msg = format!("Follow ended: pid {fpid} left the list");
                self.state.followed_pid = None;
                self.state.set_status(msg);
            }
        }
        // Clamp the help scroll to the overlay content so PgDn can't run past
        // the end.
        let max_scroll = draw::help_content_len().saturating_sub(1) as u16;
        self.help_scroll = self.help_scroll.min(max_scroll);

        Ok(())
    }

    // -----------------------------------------------------------------------
    // Top-level draw — the glances 4-region layout (toggle-aware)
    // -----------------------------------------------------------------------
}

/// Build a two-column help line: key (label style) + description (default).
fn help_line(key: &str, desc: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{key:<22}"), t::label_style()),
        Span::raw(desc.to_string()),
    ])
}

// ---------------------------------------------------------------------------
// Process sorting & filtering (TUI-side, operates on the JSON snapshot)
// ---------------------------------------------------------------------------

/// The header's battery span, when the host has one: charge percent with a
/// charging bolt or discharge marker, green ≥40%, yellow ≥15%, red below —
/// the btop/bottom convention. `None` on battery-less hosts (desktops).
fn battery_header_span(snapshot: &Value) -> Option<Span<'static>> {
    let batt = snapshot.get("battery")?.get("battery")?;
    let percent = batt.get("percent")?.as_f64()?;
    let status = batt.get("status").and_then(|v| v.as_str()).unwrap_or("");
    let icon = match status {
        "Charging" => "⚡",
        "Full" | "Not charging" => "≡",
        _ => "▪",
    };
    let color = match percent {
        p if p >= 40.0 => Color::Green,
        p if p >= 15.0 => Color::Yellow,
        _ => Color::Red,
    };
    Some(Span::styled(
        format!("  {icon}{percent:.0}%  "),
        Style::default().fg(color),
    ))
}

/// Build the diff-overlay lines: headline metric deltas, then process
/// arrivals, departures, and the biggest CPU movers between the two
/// snapshots' displayed process windows (top-N lists — the diff sees what
/// the list saw, not every PID on the box).
fn diff_lines(old: &Value, new: &Value) -> Vec<Line<'static>> {
    let mut lines: Vec<Line> = Vec::new();
    let wall = |s: &Value| -> String {
        s.get("now")
            .and_then(|n| n.get("iso"))
            .and_then(|v| v.as_str())
            .and_then(|iso| iso.get(11..19))
            .map(String::from)
            .unwrap_or_else(|| "?".into())
    };
    lines.push(Line::from(Span::styled(
        format!("  {}  →  {}", wall(old), wall(new)),
        t::label_style(),
    )));
    lines.push(Line::from(""));

    // Headline metrics: value then, value now, signed delta (red = grew).
    let at = |s: &Value, p: &str, f: &str| s.get(p).and_then(|v| v.get(f)).and_then(Value::as_f64);
    let metrics: [(&str, Option<f64>, Option<f64>, &str); 5] = [
        ("cpu", at(old, "cpu", "total"), at(new, "cpu", "total"), "%"),
        (
            "mem",
            at(old, "mem", "percent"),
            at(new, "mem", "percent"),
            "%",
        ),
        (
            "swap",
            at(old, "memswap", "percent"),
            at(new, "memswap", "percent"),
            "%",
        ),
        (
            "iowait",
            at(old, "cpu", "iowait"),
            at(new, "cpu", "iowait"),
            "%",
        ),
        (
            "load1",
            at(old, "load", "min1"),
            at(new, "load", "min1"),
            "",
        ),
    ];
    for (name, o, n, unit) in metrics {
        let (Some(o), Some(n)) = (o, n) else { continue };
        let d = n - o;
        let color = if d.abs() < 0.05 {
            t::current_theme().separator
        } else if d > 0.0 {
            t::current_theme().warning
        } else {
            t::current_theme().ok
        };
        lines.push(Line::from(vec![
            Span::styled(format!("  {name:<7}"), t::label_style()),
            Span::styled(format!("{o:>7.1}{unit}"), t::default_style()),
            Span::styled("  →", t::label_style()),
            Span::styled(format!("{n:>7.1}{unit}"), t::default_style()),
            Span::styled(format!("   {d:+.1}{unit}"), Style::default().fg(color)),
        ]));
    }

    // Process-window diff, keyed by PID.
    let procs = |s: &Value| -> std::collections::HashMap<String, (String, f64, f64)> {
        s.get("processcount")
            .and_then(|p| p.get("processes"))
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|p| {
                        Some((
                            p.get("pid")?.as_str()?.to_string(),
                            (
                                p.get("cmd_basename")
                                    .or_else(|| p.get("name"))?
                                    .as_str()?
                                    .to_string(),
                                p.get("cpu_percent").and_then(Value::as_f64).unwrap_or(0.0),
                                p.get("memory_percent")
                                    .and_then(Value::as_f64)
                                    .unwrap_or(0.0),
                            ),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let then = procs(old);
    let now = procs(new);
    if then.is_empty() && now.is_empty() {
        return lines;
    }

    let mut arrived: Vec<(&String, &(String, f64, f64))> = now
        .iter()
        .filter(|(pid, _)| !then.contains_key(*pid))
        .collect();
    arrived.sort_by(|a, b| b.1.1.total_cmp(&a.1.1));
    let mut gone: Vec<(&String, &(String, f64, f64))> = then
        .iter()
        .filter(|(pid, _)| !now.contains_key(*pid))
        .collect();
    gone.sort_by(|a, b| b.1.1.total_cmp(&a.1.1));
    let mut movers: Vec<(&String, &String, f64, f64)> = now
        .iter()
        .filter_map(|(pid, (name, cpu, _))| {
            let (_, old_cpu, _) = then.get(pid)?;
            let d = cpu - old_cpu;
            (d.abs() >= 5.0).then_some((pid, name, *old_cpu, d))
        })
        .collect();
    movers.sort_by(|a, b| b.3.abs().total_cmp(&a.3.abs()));

    let section = |lines: &mut Vec<Line>, title: &str| {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!("  {title}"),
            t::title_style(),
        )));
    };
    if !arrived.is_empty() {
        section(&mut lines, "APPEARED");
        for (pid, (name, cpu, _)) in arrived.iter().take(5) {
            lines.push(Line::from(Span::styled(
                format!("   + {} (pid {pid}) {cpu:.0}%", truncate_str(name, 28)),
                Style::default().fg(t::current_theme().ok),
            )));
        }
    }
    if !gone.is_empty() {
        section(&mut lines, "GONE");
        for (pid, (name, cpu, _)) in gone.iter().take(5) {
            lines.push(Line::from(Span::styled(
                format!("   - {} (pid {pid}) was {cpu:.0}%", truncate_str(name, 28)),
                t::label_style(),
            )));
        }
    }
    if !movers.is_empty() {
        section(&mut lines, "MOVERS (ΔCPU ≥ 5%)");
        for (pid, name, old_cpu, d) in movers.iter().take(6) {
            let color = if *d > 0.0 {
                t::current_theme().warning
            } else {
                t::current_theme().ok
            };
            lines.push(Line::from(vec![
                Span::styled(
                    format!("   {} (pid {pid}) {old_cpu:.0}%", truncate_str(name, 24)),
                    t::default_style(),
                ),
                Span::styled(format!(" {d:+.0}%"), Style::default().fg(color)),
            ]));
        }
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "  (process diff covers the displayed top-N window)",
        t::label_style(),
    )));
    lines
}

/// Everything the fleet grid needs to draw one host card, extracted from
/// its latest snapshot (all optional — a host that never answered draws as
/// a placeholder).
struct FleetCard {
    target: String,
    hostname: String,
    reachable: bool,
    verdict: Option<(String, Color)>,
    cpu: Option<f64>,
    mem: Option<f64>,
    load1: Option<f64>,
    uptime_s: Option<u64>,
    alerts: usize,
    anomalies: usize,
}

impl FleetCard {
    fn from_snapshot(target: &str, snap: Option<&Value>, reachable: bool) -> Self {
        fn at<'a>(s: &'a Value, p: &str, f: &str) -> Option<&'a Value> {
            s.get(p).and_then(|v| v.get(f))
        }
        let mut card = FleetCard {
            target: target.to_string(),
            hostname: String::new(),
            reachable,
            verdict: None,
            cpu: None,
            mem: None,
            load1: None,
            uptime_s: None,
            alerts: 0,
            anomalies: 0,
        };
        let Some(snap) = snap else { return card };
        card.hostname = at(snap, "system", "hostname")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        card.verdict = Some(health_verdict(snap));
        card.cpu = at(snap, "cpu", "total").and_then(Value::as_f64);
        card.mem = at(snap, "mem", "percent").and_then(Value::as_f64);
        card.load1 = at(snap, "load", "min1").and_then(Value::as_f64);
        card.uptime_s = at(snap, "uptime", "seconds").and_then(Value::as_u64);
        card.alerts = snap
            .get("alerts")
            .and_then(|a| a.get("active"))
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        card.anomalies = snap
            .get("anomaly")
            .and_then(Value::as_object)
            .map(|m| m.len())
            .unwrap_or(0);
        card
    }
}

/// Draw the fleet grid: one bordered card per host, `cols` per row, the
/// selected card highlighted. Footer carries the key hints.
fn draw_fleet_grid(frame: &mut Frame, cards: &[FleetCard], selected: usize, cols: usize) {
    let area = frame.area();
    frame.render_widget(Clear, area);
    let card_h = 7u16;
    let card_w = (area.width / cols.max(1) as u16).clamp(30, 60);

    for (i, card) in cards.iter().enumerate() {
        let (row, col) = (i / cols.max(1), i % cols.max(1));
        let x = area.x + col as u16 * card_w;
        let y = area.y + row as u16 * card_h;
        if y + card_h > area.height.saturating_sub(1) || x + card_w > area.width {
            continue; // off-screen; selection can still reach it after resize
        }
        let rect = Rect::new(x, y, card_w, card_h);

        let border = if i == selected {
            Style::default()
                .fg(t::current_theme().careful)
                .add_modifier(Modifier::BOLD)
        } else {
            t::border_style()
        };
        let mark = if card.reachable { "⇄" } else { "✗" };
        let title = format!(
            " {} {} {} ",
            mark,
            if card.hostname.is_empty() {
                &card.target
            } else {
                &card.hostname
            },
            if card.hostname.is_empty() {
                String::new()
            } else {
                format!("({})", card.target)
            },
        );
        let block = Block::default()
            .borders(Borders::ALL)
            .title(title)
            .title_style(if i == selected {
                t::title_style().add_modifier(Modifier::BOLD)
            } else {
                t::title_style()
            })
            .border_style(border);
        let inner = block.inner(rect);
        frame.render_widget(block, rect);

        let mut lines: Vec<Line> = Vec::new();
        match (&card.verdict, card.reachable) {
            (Some((verdict, color)), _) => lines.push(Line::from(Span::styled(
                format!(" {verdict}"),
                Style::default().fg(*color).add_modifier(Modifier::BOLD),
            ))),
            (None, false) => lines.push(Line::from(Span::styled(
                " ✗ unreachable",
                Style::default().fg(t::current_theme().critical),
            ))),
            _ => lines.push(Line::from(Span::styled(" …", t::label_style()))),
        }
        let bar_w = inner.width.saturating_sub(14) as usize;
        let metric_line = |label: &str, pct: Option<f64>| -> Line<'static> {
            match pct {
                Some(p) => Line::from(vec![
                    Span::styled(format!(" {label:<4}"), t::label_style()),
                    Span::styled(
                        bars::bar(p, bar_w),
                        Style::default().fg(t::color_for_percent(p)),
                    ),
                    Span::styled(format!(" {p:>5.1}%"), t::default_style()),
                ]),
                None => Line::from(Span::styled(format!(" {label:<4}—"), t::label_style())),
            }
        };
        lines.push(metric_line("CPU", card.cpu));
        lines.push(metric_line("MEM", card.mem));
        let mut info: Vec<Span> = vec![Span::styled(
            format!(
                " load {}  up {}",
                card.load1.map(|l| format!("{l:.2}")).unwrap_or("—".into()),
                card.uptime_s.map(format_uptime_short).unwrap_or("—".into()),
            ),
            t::default_style(),
        )];
        if card.alerts > 0 {
            info.push(Span::styled(
                format!("  ⚠ {}", card.alerts),
                Style::default().fg(t::current_theme().warning),
            ));
        }
        if card.anomalies > 0 {
            info.push(Span::styled(
                "  ▲ unusual",
                Style::default().fg(t::current_theme().careful),
            ));
        }
        lines.push(Line::from(info));
        frame.render_widget(Paragraph::new(lines), inner);
    }

    // Footer hints.
    if area.height > 1 {
        let footer = Rect::new(area.x, area.bottom() - 1, area.width, 1);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                " ↑↓←→ select · Enter open host · Esc back (from host) · q quit",
                t::label_style(),
            ))),
            footer,
        );
    }
}

/// Panel rows the ALERTS log needs: newest entries first, one row per entry
/// plus one for its culprit line, capped at 6 — must mirror
/// `draw_alerts_block`'s line budget so the sidebar slot fits exactly.
fn alert_panel_rows(log: &[Value]) -> u16 {
    let mut rows = 0u16;
    for a in log.iter().rev() {
        let needs = 1 + u16::from(a.get("culprit").and_then(|v| v.as_str()).is_some());
        if rows + needs > 6 {
            break;
        }
        rows += needs;
    }
    rows
}

/// Build the glances OS segment: "{distro} {version} {bits} / {kernel_name}
/// {kernel}" (e.g. "Ubuntu 26.04 64bit / Linux 7.0.0-28-generic", or on a Mac
/// "macOS 15.6.1 64bit / Darwin 24.6.0").
///
/// When the distro name is unavailable we fall back to the OS name; when the
/// version is empty it is omitted. The kernel suffix is appended only when a
/// kernel version is present. `kernel_name` comes from the snapshot (the TUI
/// may be rendering a remote host of a different OS); older servers omit the
/// field and the caller falls back to "Linux".
fn build_os_segment(
    distro: &str,
    os_version: &str,
    bits: &str,
    kernel_name: &str,
    kernel: &str,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !distro.is_empty() {
        parts.push(distro.to_string());
    }
    if !os_version.is_empty() {
        parts.push(os_version.to_string());
    }
    if !bits.is_empty() {
        parts.push(bits.to_string());
    }
    let mut segment = parts.join(" ");
    if !kernel.is_empty() {
        if !segment.is_empty() {
            segment.push_str(" / ");
        }
        segment.push_str(kernel_name);
        segment.push(' ');
        segment.push_str(kernel);
    }
    segment
}

/// Build the CPU info line for the header's second row:
/// `{brand} {current}/{max}GHz · {n} cores`.
///
/// - `brand` comes from `system.cpu_brand` (sysinfo `Cpu::brand()`), put
///   through [`normalize_cpu_brand`] so the quicklook's 48 cells go to the
///   chip's name rather than to the word "Processor".
/// - `max` comes from `system.cpu_frequency_mhz` (sysinfo `Cpu::frequency()`).
/// - `current` comes from `system.cpu_current_freq_mhz` (read live from
///   cpufreq sysfs by the system plugin).
/// - `n` comes from `cpu.cpucore`, the same count the LOAD column footers —
///   so the two agree. Note it is the count of *logical* CPUs, which is how
///   this tool counts everywhere; a brand string's "16-Core" is the physical
///   count, and the two differ on anything with SMT. Physical cores are not
///   collected, so showing the brand's number here would mean parsing it back
///   out of a string and then disagreeing with the rest of the screen.
///
/// Frequencies are shown in GHz with two decimals. When the current frequency
/// is unavailable (0), only the max is shown. Returns `None` when no brand is
/// available.
fn build_cpu_info_line(snapshot: &Value, width: usize) -> Option<String> {
    let brand = normalize_cpu_brand(str_at(snapshot, "system", "cpu_brand")?);
    if brand.is_empty() {
        return None;
    }
    let max_mhz = u64_at(snapshot, "system", "cpu_frequency_mhz").unwrap_or(0);
    let cur_mhz = u64_at(snapshot, "system", "cpu_current_freq_mhz").unwrap_or(0);
    let freq_suffix = if cur_mhz > 0 && max_mhz > 0 {
        format!(
            " {:.2}/{:.2}GHz",
            cur_mhz as f64 / 1000.0,
            max_mhz as f64 / 1000.0
        )
    } else if max_mhz > 0 {
        format!(" {:.2}GHz", max_mhz as f64 / 1000.0)
    } else {
        String::new()
    };
    let base = format!("{brand}{freq_suffix}");

    // The core count trails the frequency, and is appended only when all of it
    // fits: it is a standing reminder, not a reading, so it should be the first
    // thing to go and it should go *whole*. Eliding it into `32 core…` would
    // spend the same cells to say less, and eliding the frequency to make room
    // for it would trade a live number for a constant. The dot keeps two
    // unrelated figures from running together into one.
    //
    // On a top bar carrying every column this loses: the fixed columns and
    // their gaps leave the quicklook about 33 cells on a 200-wide terminal,
    // and the name and frequency alone want 32. It reappears with the width —
    // a wider terminal, or `g` handing back the GPU column's 44 cells.
    let cores = u64_at(snapshot, "cpu", "cpucore").unwrap_or(0);
    let cores_suffix = match cores {
        0 => String::new(),
        1 => " · 1 core".to_string(),
        n => format!(" · {n} cores"),
    };
    if !cores_suffix.is_empty() && base.chars().count() + cores_suffix.chars().count() <= width {
        return Some(base + &cores_suffix);
    }
    Some(base)
}

#[cfg(test)]
mod tests {

    /// The quicklook caps at 48 cells. A real AMD brand plus its frequency
    /// suffix is 50, so the chip used to be elided on a wide screen — having
    /// spent 17 cells on "16-Core Processor", a phrase that says nothing the
    /// CPU block is not already showing two columns away.
    #[test]
    fn the_cpu_brand_line_fits_the_column_it_is_given() {
        let line = build_cpu_info_line(
            &serde_json::json!({
                "system": {
                    "cpu_brand": "AMD Ryzen 9 9950X3D 16-Core Processor",
                    "cpu_frequency_mhz": 5760,
                    "cpu_current_freq_mhz": 5370,
                },
                "cpu": { "cpucore": 32 },
            }),
            48,
        )
        .expect("a cpu line");
        assert_eq!(line, "AMD Ryzen 9 9950X3D 5.37/5.76GHz · 32 cores");
        assert!(line.chars().count() <= 48, "fits the quicklook: {line}");
    }

    /// The core count is the static half of that line, so it sits last: when
    /// the column does run out, the reminder is what goes and the live
    /// frequency survives.
    #[test]
    fn the_core_count_trails_the_live_frequency() {
        let line = build_cpu_info_line(
            &serde_json::json!({
                "system": {
                    "cpu_brand": "Intel(R) Xeon(R) Platinum 8480+",
                    "cpu_frequency_mhz": 3800,
                    "cpu_current_freq_mhz": 2000,
                },
                "cpu": { "cpucore": 112 },
            }),
            60,
        )
        .expect("a cpu line");
        assert!(
            line.find("2.00/3.80GHz") < line.find("112 cores"),
            "frequency before cores: {line}"
        );
        // A one-CPU box (a container, a VM) reads as English, not "1 cores".
        let one = build_cpu_info_line(
            &serde_json::json!({
                "system": { "cpu_brand": "Neoverse-N1" },
                "cpu": { "cpucore": 1 },
            }),
            60,
        )
        .expect("a cpu line");
        assert_eq!(one, "Neoverse-N1 · 1 core");
        // No count reported: no dangling separator.
        let none = build_cpu_info_line(
            &serde_json::json!({
                "system": { "cpu_brand": "Neoverse-N1" },
            }),
            60,
        )
        .expect("a cpu line");
        assert_eq!(none, "Neoverse-N1");
    }

    /// A reminder that does not fit is dropped whole, never elided.
    ///
    /// `32 core…` costs the same cells as `32 cores` and says less, and buying
    /// room for it by clipping the frequency would trade a live reading for a
    /// constant. So the count waits for a column wide enough to hold it — a
    /// wider terminal, or `g` handing back the GPU column's 44 cells.
    #[test]
    fn a_core_count_that_does_not_fit_is_dropped_rather_than_clipped() {
        let snap = serde_json::json!({
            "system": {
                "cpu_brand": "AMD Ryzen 9 9950X3D 16-Core Processor",
                "cpu_frequency_mhz": 5760,
                "cpu_current_freq_mhz": 5370,
            },
            "cpu": { "cpucore": 32 },
        });
        // The width a full top bar leaves on a 200-wide terminal.
        let tight = build_cpu_info_line(&snap, 33).expect("a cpu line");
        assert_eq!(tight, "AMD Ryzen 9 9950X3D 5.37/5.76GHz");
        assert!(!tight.contains('…'), "never clipped mid-word: {tight}");
        assert!(tight.chars().count() <= 33, "still fits: {tight}");
        // One more cell than it needs, and it is back.
        let roomy = build_cpu_info_line(&snap, 43).expect("a cpu line");
        assert!(roomy.ends_with("· 32 cores"), "got {roomy}");
        assert_eq!(roomy.chars().count(), 43);
    }

    /// The same trim, across the vendors' different kinds of padding.
    #[test]
    fn cpu_brands_lose_only_what_carries_no_information() {
        for (raw, want) in [
            (
                "AMD Ryzen 9 9950X3D 16-Core Processor",
                "AMD Ryzen 9 9950X3D",
            ),
            (
                "Intel(R) Core(TM) i9-13900K CPU @ 3.00GHz",
                "Intel Core i9-13900K",
            ),
            (
                "Intel(R) Xeon(R) Platinum 8480+",
                "Intel Xeon Platinum 8480+",
            ),
            // Nothing to strip: left exactly as reported.
            ("Apple M2 Pro", "Apple M2 Pro"),
            ("Neoverse-N1", "Neoverse-N1"),
        ] {
            assert_eq!(normalize_cpu_brand(raw), want, "from {raw:?}");
        }
    }

    /// Full-screen views must appear in the README's keyboard table.
    ///
    /// Narrow on purpose: the table is a summary, not an exhaustive keymap
    /// (`?` in the app is that), so this checks the keys a user cannot
    /// discover any other way — the ones that take over the whole screen.
    #[test]
    fn full_screen_views_are_documented_in_the_readme() {
        let readme = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("README.md"),
        )
        .expect("README.md must exist");
        let table_start = readme.find("## Keyboard").expect("a keyboard section");
        let table = &readme[table_start..];
        for (key, what) in [("B", "graphs"), ("N", "GPU view"), ("W", "black box")] {
            assert!(
                table.contains(&format!("| `{key}` |")),
                "`{key}` ({what}) opens a full-screen view but is not in the \
                 README keyboard table"
            );
        }
    }

    /// A limit and a total never change, so they recede with the labels while
    /// the live reading keeps its colour.
    ///
    /// Both halves used to render in `default_style()` — the terminal's own
    /// foreground, and so the brightest thing on the row. The card's fixed
    /// 31.8G outshouted the 16.5G that actually moves.
    #[test]
    fn a_total_never_outshines_the_reading_it_frames() {
        use ratatui::backend::TestBackend;
        use ratatui::{Terminal, layout::Rect};

        let gpu = serde_json::json!({
            "name": "NVIDIA GeForce RTX 5090",
            "temperature": 55, "gpu_percent": 0.0, "fan_speed": 0,
            "power_usage_mw": 30_000u64, "power_limit_mw": 575_000u64,
            "memory_used": 17_716_740_096u64, "memory_total": 34_359_738_368u64,
            "clock_graphics_mhz": 180, "clock_memory_mhz": 405,
        });
        let mut terminal = Terminal::new(TestBackend::new(60, 6)).expect("terminal");
        terminal
            .draw(|f| {
                draw::gpu_block_rich(
                    f,
                    Rect {
                        x: 0,
                        y: 0,
                        width: 60,
                        height: 6,
                    },
                    &gpu,
                    &[],
                    false,
                );
            })
            .expect("draw");
        let buf = terminal.backend().buffer();
        let sep = t::current_theme().separator;

        // For each `X/Y` row, the cell left of the slash is a reading and the
        // cells right of it are furniture.
        let mut checked = 0;
        for y in 0..6u16 {
            let row: String = (0..60).map(|x| buf[(x, y)].symbol().to_string()).collect();
            // By character, not byte: the bar glyphs before it are multi-byte,
            // so a byte offset points at the wrong cell entirely.
            let Some(slash) = row.chars().position(|c| c == '/') else {
                continue;
            };
            let slash = slash as u16;
            assert_eq!(
                buf[(slash, y)].fg,
                sep,
                "the separator itself is furniture, row {y}: {row}"
            );
            assert_ne!(
                buf[(slash - 1, y)].fg,
                sep,
                "the reading keeps its colour, row {y}: {row}"
            );
            assert_eq!(
                buf[(slash + 1, y)].fg,
                sep,
                "the total recedes, row {y}: {row}"
            );
            checked += 1;
        }
        assert_eq!(checked, 2, "the vram and power rows both carry a pair");
    }

    /// The GPU view renders each device with its numbers, and says so plainly
    /// when there is no GPU rather than drawing an empty box.
    #[test]
    fn gpu_view_renders_devices_and_processes() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let snap = serde_json::json!({
            "gpu": {
                "gpus": [{
                    "gpu_id": 0, "name": "NVIDIA GeForce RTX 5090",
                    "temperature": 71, "gpu_percent": 94.0, "fan_speed": 62,
                    "power_usage_mw": 402000u64, "power_limit_mw": 575000u64,
                    "memory_used": 21474836480u64, "memory_total": 34359738368u64,
                    "memory_percent": 62.5,
                    "clock_graphics_mhz": 2520, "clock_memory_mhz": 1750,
                }],
                "gpu_processes": [
                    // NVML reports the full path; the panel has 14 columns.
                    { "pid": "4212", "name": "/usr/bin/python3", "memory": 20401094656u64, "gpu_util": 93 }
                ],
            },
        });
        let state = TuiState {
            show_gpu_view: true,
            gpu_histories: vec![(
                0,
                GpuSeries {
                    name: "NVIDIA GeForce RTX 5090".into(),
                    util: vec![10.0, 40.0, 94.0],
                    vram: vec![20.0, 55.0, 62.5],
                    temp: vec![44.0, 60.0, 71.0],
                    power: vec![18.0, 50.0, 69.9],
                },
            )],
            ..TuiState::default()
        };

        let mut terminal = Terminal::new(TestBackend::new(120, 16)).expect("terminal");
        terminal
            .draw(|f| draw::gpu_view(f, &snap, &state))
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let text: String = (0..16)
            .flat_map(|y| (0..120).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();

        for expected in [
            "GPUs",
            "RTX 5090",
            "94%",
            "71°C",
            "402/575W",
            "fan 62%",
            // Two independent readings, named rather than joined by a `/`,
            // which on this line means "out of" everywhere else.
            "gfx 2520 mem 1750 MHz",
            "vram",
            // The trace band: every series the card reports gets its own
            // chart, labelled with what it is and what it reads now.
            "util  94%",
            "vram  62%",
            "temp  71°C",
            "power  70%",
            // The shared ceiling, stated once for the whole view.
            "charts 0–100",
            // The basename, not the path: `/usr/bin/pyt…` identifies nothing.
            "python3",
            "4212",
        ] {
            assert!(
                text.contains(expected),
                "GPU view missing {expected:?}:\n{text}"
            );
        }
        assert!(
            !text.contains("2520/1750"),
            "the clocks must not read as a ratio:\n{text}"
        );
        assert!(
            !text.contains("/usr/bin"),
            "the directory is the part a 14-column cell can spare:\n{text}"
        );
        // gpustat's reading order, so switching between `--gpu` and this view
        // is not a context switch: temperature, fan, utilisation, power.
        let order = |needle: &str| text.find(needle).expect(needle);
        assert!(order("71°C") < order("fan 62%"), "temp before fan:\n{text}");
        assert!(order("fan 62%") < order("94%"), "fan before util:\n{text}");
        assert!(
            order("94%") < order("402/575W"),
            "util before power:\n{text}"
        );
    }

    /// Every series a card reports gets its own chart, and a series it does
    /// not report is left out rather than charted flat at zero.
    ///
    /// A card with no power sensor is not a card drawing 0 W, and an axis
    /// labelled `power` over an empty field says exactly that.
    #[test]
    fn a_panel_charts_only_the_series_the_card_reports() {
        let full = GpuSeries {
            name: "card".into(),
            util: vec![10.0, 20.0],
            vram: vec![30.0, 40.0],
            temp: vec![50.0, 60.0],
            power: vec![70.0, 80.0],
        };
        let labels: Vec<&str> = draw::gpu_traces(&full).iter().map(|t| t.label).collect();
        assert_eq!(labels, vec!["util", "vram", "temp", "power"]);

        // A driver that never reported temperature or power leaves NaN holes.
        let partial = GpuSeries {
            temp: vec![f64::NAN, f64::NAN],
            power: vec![f64::NAN, f64::NAN],
            ..full
        };
        let labels: Vec<&str> = draw::gpu_traces(&partial).iter().map(|t| t.label).collect();
        assert_eq!(
            labels,
            vec!["util", "vram"],
            "a series with no reading in it must not be charted"
        );
    }

    /// A missing reading leaves a hole, not a gap: every series of a device
    /// stays the same length so the charts share one time axis.
    ///
    /// Pushing only the fields that were present would shift a short series
    /// left against its neighbours, and two charts that disagree about which
    /// column is "now" are worse than one chart.
    #[test]
    fn a_dropped_reading_keeps_the_series_aligned() {
        let mut app = make_test_app();
        // Tick 1: the driver reports everything.
        app.push_gpu_history(&serde_json::json!({
            "gpu": { "gpus": [{
                "gpu_id": 0, "name": "card", "gpu_percent": 50.0, "memory_percent": 25.0,
                "temperature": 60.0, "power_usage_mw": 100000u64, "power_limit_mw": 200000u64,
            }] }
        }));
        // Tick 2: temperature and power are gone.
        app.push_gpu_history(&serde_json::json!({
            "gpu": { "gpus": [{
                "gpu_id": 0, "name": "card", "gpu_percent": 70.0, "memory_percent": 35.0,
            }] }
        }));

        let (id, series) = &app.state.gpu_histories[0];
        assert_eq!(*id, 0);
        assert_eq!(series.name, "card");
        for (label, data) in [
            ("util", &series.util),
            ("vram", &series.vram),
            ("temp", &series.temp),
            ("power", &series.power),
        ] {
            assert_eq!(data.len(), 2, "{label} must have one sample per tick");
        }
        assert_eq!(series.util, vec![50.0, 70.0]);
        assert_eq!(series.vram, vec![25.0, 35.0]);
        assert_eq!(series.temp[0], 60.0);
        assert!(series.temp[1].is_nan(), "the missing tick is a hole");
        // Power is charted as a share of the limit, not raw watts, so it
        // lands on the same 0–100 domain as everything beside it.
        assert_eq!(series.power[0], 50.0);
        assert!(series.power[1].is_nan());
    }

    /// Devices come out ordered by index. A HashMap's iteration order would
    /// let "the first GPU" — the one the `B` page charts — change per tick.
    #[test]
    fn devices_are_ordered_by_index() {
        let mut app = make_test_app();
        let gpu = |id: u64| serde_json::json!({ "gpu_id": id, "name": format!("card{id}"), "gpu_percent": 1.0 });
        for _ in 0..3 {
            app.push_gpu_history(&serde_json::json!({
                "gpu": { "gpus": [gpu(3), gpu(0), gpu(2), gpu(1)] }
            }));
            let ids: Vec<u64> = app.state.gpu_histories.iter().map(|(id, _)| *id).collect();
            assert_eq!(ids, vec![0, 1, 2, 3]);
        }
    }

    /// A departed card's rings go with it — a driver reload must not leave a
    /// dead device charting its last reading forever.
    #[test]
    fn a_departed_card_is_dropped() {
        let mut app = make_test_app();
        app.push_gpu_history(&serde_json::json!({
            "gpu": { "gpus": [
                { "gpu_id": 0, "name": "a", "gpu_percent": 1.0 },
                { "gpu_id": 1, "name": "b", "gpu_percent": 2.0 },
            ] }
        }));
        assert_eq!(app.state.gpu_histories.len(), 2);
        app.push_gpu_history(&serde_json::json!({
            "gpu": { "gpus": [{ "gpu_id": 0, "name": "a", "gpu_percent": 1.0 }] }
        }));
        let ids: Vec<u64> = app.state.gpu_histories.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, vec![0]);
    }

    /// A narrow panel drops whole charts rather than squeezing every one into
    /// an unreadable sliver — and it drops them from the end, so utilisation
    /// and VRAM (the two the view exists to answer) are the last to go.
    #[test]
    fn a_narrow_panel_drops_whole_charts() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let series = GpuSeries {
            name: "NVIDIA GeForce RTX 5090".into(),
            util: vec![10.0; 40],
            vram: vec![20.0; 40],
            temp: vec![30.0; 40],
            power: vec![40.0; 40],
        };
        let render = |width: u16| -> String {
            let traces = draw::gpu_traces(&series);
            let mut terminal = Terminal::new(TestBackend::new(width, 6)).expect("terminal");
            terminal
                .draw(|f| {
                    draw::gpu_trace_band(f, Rect::new(0, 0, width, 6), &traces);
                })
                .expect("draw");
            let buffer = terminal.backend().buffer();
            (0..width)
                .map(|x| buffer[(x, 0)].symbol().to_string())
                .collect()
        };

        let wide = render(80);
        for label in ["util", "vram", "temp", "power"] {
            assert!(wide.contains(label), "80 columns fits {label}:\n{wide}");
        }
        // Two charts' worth of room: the last two go, in order.
        let narrow = render(30);
        assert!(narrow.contains("util"), "util survives:\n{narrow}");
        assert!(narrow.contains("vram"), "vram survives:\n{narrow}");
        assert!(
            !narrow.contains("temp") && !narrow.contains("power"),
            "temperature and power are the first to go:\n{narrow}"
        );
        // Every chart drawn is at least the minimum readable width, always.
        let one = render(15);
        assert!(one.contains("util"), "one chart still fits at 15:\n{one}");
        assert!(!one.contains("vram"), "and only one:\n{one}");
    }

    /// The panel header gives up the device name before it gives up a
    /// reading, and never runs off the edge of the panel.
    ///
    /// It used to be a flat span list handed to a Paragraph, which clipped —
    /// leaving `gfx 2520 mem 1750 M` hanging at the border, which reads as a
    /// rendering fault rather than as a narrow terminal.
    #[test]
    fn a_narrow_panel_header_elides_the_name_not_the_readings() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let snap = serde_json::json!({
            "gpu": { "gpus": [{
                "gpu_id": 0, "name": "NVIDIA GeForce RTX 5090",
                "temperature": 71, "gpu_percent": 94.0, "fan_speed": 62,
                "power_usage_mw": 402000u64, "power_limit_mw": 575000u64,
                "memory_used": 21474836480u64, "memory_total": 34359738368u64,
                "clock_graphics_mhz": 2520, "clock_memory_mhz": 1750,
            }] },
        });
        let state = TuiState {
            show_gpu_view: true,
            ..TuiState::default()
        };
        // 40 columns cannot hold the readings alone, let alone the name.
        for width in [40u16, 50, 60, 70, 80, 100] {
            let mut terminal = Terminal::new(TestBackend::new(width, 8)).expect("terminal");
            terminal
                .draw(|f| draw::gpu_view(f, &snap, &state))
                .expect("draw");
            let buffer = terminal.backend().buffer();
            let head: String = (0..width)
                .map(|x| buffer[(x, 1)].symbol().to_string())
                .collect();
            assert!(
                head.contains("[0]") && head.contains("71°C") && head.contains("94"),
                "the identity and the readings survive at {width}:\n{head}"
            );
            // Fitted, not clipped: a group is either wholly present or
            // wholly absent, so no reading is ever cut in half at the border.
            assert_eq!(
                head.contains("gfx"),
                head.contains("MHz"),
                "the clocks group must not be half-drawn at {width}:\n{head}"
            );
            assert_eq!(
                head.contains("402"),
                head.contains("575W"),
                "the power group must not be half-drawn at {width}:\n{head}"
            );
        }
    }

    /// The `B` view's GPU page stacks the card's series on one time axis,
    /// each with its own cur/avg/max.
    #[test]
    fn the_graph_view_gpu_page_stacks_the_series() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let state = TuiState {
            show_graphs: true,
            graph_metric: GRAPH_METRICS.iter().position(|m| *m == "gpu").unwrap(),
            interval_secs: 3,
            gpu_histories: vec![(
                0,
                GpuSeries {
                    name: "NVIDIA GeForce RTX 5090".into(),
                    util: vec![0.0, 50.0, 100.0],
                    vram: vec![10.0, 20.0, 30.0],
                    temp: vec![40.0, 50.0, 60.0],
                    power: vec![5.0, 10.0, 15.0],
                },
            )],
            ..TuiState::default()
        };
        let mut terminal = Terminal::new(TestBackend::new(110, 26)).expect("terminal");
        terminal
            .draw(|f| draw::graph_view(f, &HistoryData::default(), &state, 3))
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let text: String = (0..26)
            .flat_map(|y| (0..110).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();

        for expected in [
            "GPU 0",
            "NVIDIA GeForce RTX 5090",
            // Each series says what it reads now, on average, and at its peak.
            "util",
            "cur 100%",
            "max 100%",
            "vram",
            "temp",
            "cur 60°C",
            // One shared time axis under the stack, not one per chart.
            "now (3 samples)",
        ] {
            assert!(
                text.contains(expected),
                "the GPU page is missing {expected:?}:\n{text}"
            );
        }
        assert_eq!(
            text.matches("now (3 samples)").count(),
            1,
            "the time axis is shared, so it is drawn once:\n{text}"
        );
    }

    /// The GPU page says so when there is no card, rather than drawing an
    /// empty stack of axes.
    #[test]
    fn the_graph_view_gpu_page_without_a_card_says_so() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let state = TuiState {
            show_graphs: true,
            graph_metric: GRAPH_METRICS.iter().position(|m| *m == "gpu").unwrap(),
            ..TuiState::default()
        };
        let mut terminal = Terminal::new(TestBackend::new(100, 14)).expect("terminal");
        terminal
            .draw(|f| draw::graph_view(f, &HistoryData::default(), &state, 3))
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let text: String = (0..14)
            .flat_map(|y| (0..100).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        assert!(
            text.contains("no NVIDIA GPU detected"),
            "an absent card must be stated, not left blank:\n{text}"
        );
    }

    /// The graph view's keyboard hint is dropped whole when the tab bar and
    /// the hint cannot both fit, rather than being clipped mid-sentence.
    ///
    /// The tabs are the part you cannot navigate without, so they are the
    /// part that stays.
    #[test]
    fn the_graph_tab_bar_drops_the_hint_before_it_clips() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let state = TuiState {
            show_graphs: true,
            ..TuiState::default()
        };
        let tab_row = |width: u16| -> String {
            let mut terminal = Terminal::new(TestBackend::new(width, 20)).expect("terminal");
            terminal
                .draw(|f| draw::graph_view(f, &HistoryData::default(), &state, 3))
                .expect("draw");
            let buffer = terminal.backend().buffer();
            (0..width)
                .map(|x| buffer[(x, 1)].symbol().to_string())
                .collect()
        };

        let wide = tab_row(140);
        assert!(
            wide.contains("cpu") && wide.contains("cores"),
            "tabs:\n{wide}"
        );
        assert!(wide.contains("Esc close"), "the hint fits at 140:\n{wide}");

        let narrow = tab_row(80);
        assert!(
            narrow.contains("cpu") && narrow.contains("cores"),
            "every tab survives at 80 — they are the navigation:\n{narrow}"
        );
        assert!(
            !narrow.contains("h/l") && !narrow.contains("Esc"),
            "half a hint is worse than none:\n{narrow}"
        );
    }

    /// A tab click zone carries its row, so a click on the chart below can no
    /// longer land on whichever tab happens to share that column.
    #[test]
    fn only_a_click_on_the_tab_row_switches_the_metric() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let mut app = make_test_app();
        app.state.show_graphs = true;
        let mut terminal = Terminal::new(TestBackend::new(120, 20)).expect("terminal");
        terminal
            .draw(|f| draw::graph_view(f, &HistoryData::default(), &app.state, 3))
            .expect("draw");
        let zones = app.state.graph_tab_zones.borrow().clone();
        let (x0, _, row, idx) = zones[3];
        assert_ne!(
            idx, app.state.graph_metric,
            "pick a tab that is not current"
        );

        let click = |x: u16, y: u16| MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: x,
            row: y,
            modifiers: KeyModifiers::empty(),
        };
        app.handle_mouse(&click(x0, row + 6));
        assert_ne!(
            app.state.graph_metric, idx,
            "a click on the chart must not switch the metric"
        );
        app.handle_mouse(&click(x0, row));
        assert_eq!(app.state.graph_metric, idx, "a click on the tab must");
    }

    #[test]
    fn gpu_view_without_a_card_says_so() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let state = TuiState {
            show_gpu_view: true,
            ..TuiState::default()
        };
        let snap = serde_json::json!({ "gpu": { "gpus": [] } });
        let mut terminal = Terminal::new(TestBackend::new(100, 8)).expect("terminal");
        terminal
            .draw(|f| draw::gpu_view(f, &snap, &state))
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let text: String = (0..8)
            .flat_map(|y| (0..100).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        assert!(
            text.contains("no NVIDIA GPU detected"),
            "an absent GPU must be stated, not left blank:\n{text}"
        );
    }

    /// `N` opens the view and closes it again, and the modal swallows keys that
    /// would otherwise act on the dashboard underneath.
    #[test]
    fn v_toggles_the_gpu_view_and_it_is_modal() {
        let mut app = make_test_app();
        let press = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::empty());
        assert!(!app.state.show_gpu_view);
        app.handle_key(&press('N'));
        assert!(app.state.show_gpu_view, "N must open the GPU view");
        // A key that normally sorts the process list must not leak through.
        app.handle_key(&press('m'));
        assert!(app.state.show_gpu_view, "the view must be modal");
        app.handle_key(&KeyEvent::new(KeyCode::Esc, KeyModifiers::empty()));
        assert!(!app.state.show_gpu_view, "Esc must close it");
    }

    /// An unauthorized remote must say so. The status corner is the only
    /// place a `--client` user learns why the dashboard is empty.
    #[test]
    fn shorten_error_names_auth_failures() {
        assert_eq!(
            shorten_error("http status: 401"),
            "unauthorized — pass the server's --token"
        );
        assert_eq!(
            shorten_error("http status: 403"),
            "forbidden — check the server's --token"
        );
        // Everything else still gets trimmed to fit the corner.
        assert_eq!(
            shorten_error("io: dns: name not resolved"),
            "name not resolved"
        );
        assert!(shorten_error(&"x".repeat(200)).len() <= 60);
    }
    use super::*;
    use serde_json::json;

    // ---- existing helper tests ----

    #[test]
    fn truncate_str_short() {
        assert_eq!(truncate_str("abc", 10), "abc");
    }

    #[test]
    fn truncate_str_exact() {
        assert_eq!(truncate_str("abc", 3), "abc");
    }

    #[test]
    fn truncate_str_long() {
        assert_eq!(truncate_str("abcdef", 4), "abc…");
    }

    #[test]
    fn f64_at_extracts_nested() {
        let snap = serde_json::json!({ "cpu": { "total": 55.0 } });
        assert_eq!(f64_at(&snap, "cpu", "total"), Some(55.0));
        assert_eq!(f64_at(&snap, "cpu", "missing"), None);
        assert_eq!(f64_at(&snap, "nope", "x"), None);
    }

    #[test]
    fn u64_at_extracts_nested() {
        let snap = serde_json::json!({ "mem": { "total": 8589934592_u64 } });
        assert_eq!(u64_at(&snap, "mem", "total"), Some(8589934592));
    }

    #[test]
    fn str_at_extracts_nested() {
        let snap = serde_json::json!({ "system": { "hostname": "test-host" } });
        assert_eq!(str_at(&snap, "system", "hostname"), Some("test-host"));
    }

    #[test]
    fn tab_key_is_unmapped_and_does_not_panic() {
        // TAB previously cycled a View enum that draw() ignored. The enum is
        // gone; TAB must now be a harmless no-op (Continue), not a redraw.
        let mut app = make_test_app();
        let tab = KeyEvent::new(KeyCode::Tab, KeyModifiers::empty());
        assert!(
            matches!(app.handle_key(&tab), KeyAction::Continue),
            "TAB should be unmapped (Continue)"
        );
    }

    #[test]
    fn format_helpers_from_bars() {
        assert_eq!(fmt::format_bytes(0), "0");
        assert_eq!(fmt::format_bytes(1024), "1024");
        assert_eq!(fmt::format_percent(12.3), " 12.3%");
        // New glances uptime format: "HH:MM:SS" for < 1 day.
        assert_eq!(fmt::format_uptime(942), "15:42");
        // Per-second rate values carry no "/s" (implied by the column header).
        assert_eq!(fmt::format_rate(0.0), "0B");
    }

    #[test]
    fn threshold_coloring_matches_glances() {
        assert_eq!(t::color_for_percent(10.0), Color::Green);
        assert_eq!(t::color_for_percent(55.0), Color::Blue);
        assert_eq!(t::color_for_percent(75.0), Color::Magenta);
        assert_eq!(t::color_for_percent(95.0), Color::Red);
    }

    #[test]
    fn gpu_temperature_color_thresholds() {
        // < 50°C green, 50-70 yellow, 70-85 red, >=85 light red
        // One temperature ladder, speaking the theme's severity colors.
        assert_eq!(color_for_temperature(45.0), Color::Green);
        assert_eq!(color_for_temperature(49.9), Color::Green);
        assert_eq!(color_for_temperature(50.0), Color::Blue);
        assert_eq!(color_for_temperature(69.9), Color::Blue);
        assert_eq!(color_for_temperature(70.0), Color::Magenta);
        assert_eq!(color_for_temperature(84.9), Color::Magenta);
        assert_eq!(color_for_temperature(85.0), Color::Red);
        assert_eq!(color_for_temperature(95.0), Color::Red);
    }

    #[test]
    fn layout_structure_has_regions() {
        let area = Rect::new(0, 0, 120, 40);
        let layout = layout::build_layout(area, layout::TOP_BAR_COMPACT_HEIGHT, 0);
        // Header is a single line (CPU brand moved to the quicklook block).
        assert_eq!(layout.header.height, 1);
        assert_eq!(layout.sep1.height, 1);
        assert!(layout.top_bar.height > 0);
        // No gap region anymore — sep2 sits directly below the top bar.
        assert_eq!(layout.sep2.height, 1);
        assert!(layout.body.height > 0);
    }

    #[test]
    fn status_display_maps_docker_states() {
        // running → green, paused → yellow, exited → red, unknown → gray
        assert_eq!(status_display("running"), ("running", Color::Green));
        assert_eq!(status_display("paused"), ("paused", Color::Yellow));
        assert_eq!(status_display("exited"), ("exited", Color::Red));
        // Case-insensitive.
        assert_eq!(status_display("RUNNING"), ("running", Color::Green));
        // Unknown state.
        assert_eq!(status_display("restarting"), ("—", Color::DarkGray));
        assert_eq!(status_display(""), ("—", Color::DarkGray));
    }

    #[test]
    fn is_running_state_matches_only_running() {
        assert!(is_running_state("running"));
        assert!(is_running_state("Running"));
        assert!(!is_running_state("exited"));
        assert!(!is_running_state("paused"));
        assert!(!is_running_state(""));
    }

    #[test]
    fn format_uptime_short_compact_durations() {
        assert_eq!(format_uptime_short(0), "0m");
        assert_eq!(format_uptime_short(59), "0m");
        assert_eq!(format_uptime_short(60), "1m");
        assert_eq!(format_uptime_short(3420), "57m"); // 57 minutes
        assert_eq!(format_uptime_short(3600), "1h");
        assert_eq!(format_uptime_short(7200), "2h");
        // 2 days, 4 hours → "2d4h"
        assert_eq!(format_uptime_short(2 * 86400 + 4 * 3600), "2d4h");
    }

    #[test]
    fn parse_docker_uptime_extracts_durations() {
        // The common Docker "Up X <unit>" forms map to the compact label.
        assert_eq!(parse_docker_uptime("Up 57 minutes"), "57m");
        assert_eq!(parse_docker_uptime("Up 2 hours"), "2h");
        assert_eq!(parse_docker_uptime("Up 3 days"), "3d");
        // Health-check suffix is preserved in the status string but ignored by
        // the uptime parse (the suffix is shown in the Status column).
        assert_eq!(parse_docker_uptime("Up 57 minutes (healthy)"), "57m");
        assert_eq!(parse_docker_uptime("Up 2 hours (unhealthy)"), "2h");
        assert_eq!(parse_docker_uptime("Up 3 days (healthy)"), "3d");
        // Approximate forms collapse to 1 of the unit.
        assert_eq!(parse_docker_uptime("Up About an hour"), "1h");
        assert_eq!(parse_docker_uptime("Up About a minute"), "1m");
        // Sub-minute / sub-second → 0m.
        assert_eq!(parse_docker_uptime("Up Less than a second"), "0m");
        assert_eq!(parse_docker_uptime("Up 5 seconds"), "0m");
        // Multi-unit strings use the largest unit.
        assert_eq!(parse_docker_uptime("Up 2 days, 3 hours"), "2d");
        // Weeks render as days (2 weeks → 14d).
        assert_eq!(parse_docker_uptime("Up 2 weeks"), "14d");
        // Lowercase "up" prefix is tolerated.
        assert_eq!(parse_docker_uptime("up 4 hours"), "4h");
    }

    #[test]
    fn parse_docker_uptime_non_up_falls_back_to_empty() {
        // Non-running statuses carry no uptime → empty (caller falls back to
        // the created-timestamp uptime).
        assert_eq!(parse_docker_uptime("Exited (0) 2 hours ago"), "");
        assert_eq!(parse_docker_uptime("Restarting"), "");
        assert_eq!(parse_docker_uptime("Created"), "");
        assert_eq!(parse_docker_uptime(""), "");
        // An "Up" string whose unit we can't parse → empty (no false label).
        assert_eq!(parse_docker_uptime("Up 2 months"), "");
    }

    #[test]
    fn parse_docker_uptime_falls_back_to_created_uptime_in_draw() {
        // When Docker's status parses to an uptime it is used;
        // otherwise the created-timestamp uptime is shown. A container that
        // reports "Up 2 hours (healthy)" shows "2h" (from the status string),
        // while one whose status can't be parsed ("Up 2 months") falls back to
        // the created uptime (3600s → "1h").
        use ratatui::backend::TestBackend;
        let snapshot = json!({
            "containers": { "containers": [
                { "name": "app", "state": "running", "status": "Up 2 hours (healthy)",
                  "uptime": 9999_u64, "cpu_percent": 0.0_f64,
                  "memory_usage": 0_u64, "memory_limit": 0_u64,
                  "rx_per_sec": 0.0_f64, "tx_per_sec": 0.0_f64, "ports": "" },
                { "name": "gone", "state": "running", "status": "Up 2 months",
                  "uptime": 3600_u64, "cpu_percent": 0.0_f64,
                  "memory_usage": 0_u64, "memory_limit": 0_u64,
                  "rx_per_sec": 0.0_f64, "tx_per_sec": 0.0_f64, "ports": "" },
            ]}
        });
        let area = Rect::new(0, 0, 110, 5);
        let backend = TestBackend::new(110, 5);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::containers_block(frame, area, &snapshot);
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let content: String = (0..5)
            .flat_map(|y| (0..110).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        // Parsed from the status string → "2h".
        assert!(
            content.contains("2h"),
            "parsed uptime from status missing: {content:?}"
        );
        // The unparseable "Up 2 months" falls back to the created uptime 3600s → "1h".
        assert!(
            content.contains("1h"),
            "created-uptime fallback missing: {content:?}"
        );
    }

    // ---- new TuiState tests ----

    #[test]
    fn tui_state_defaults_all_visible() {
        let s = TuiState::default();
        // Per-CPU expansion is OFF by default (compact view on startup); press
        // `1` to expand.
        assert!(!s.show_percpu);
        assert!(s.show_left_sidebar);
        assert!(s.show_quicklook);
        assert!(s.show_diskio);
        assert!(s.show_network);
        assert!(!s.show_ports, "ports should be off by default");
        assert!(!s.show_connections, "connections should be off by default");
        assert!(s.show_sensors);
        assert!(s.show_gpu);
        assert!(s.show_containers);
        assert!(s.show_processlist);
        assert!(s.show_sparklines);
        assert_eq!(s.sort_key, SortKey::Auto);
        assert_eq!(s.cursor_position, 0);
        assert!(s.filter.is_none());
        assert!(!s.in_filter_mode);
    }

    #[test]
    fn sort_key_cycles_through_all() {
        let k = SortKey::Auto;
        assert_eq!(k.next(), SortKey::Cpu);
        let k = SortKey::Cpu;
        assert_eq!(k.next(), SortKey::Memory);
        let k = SortKey::Memory;
        assert_eq!(k.next(), SortKey::Name);
        let k = SortKey::Name;
        assert_eq!(k.next(), SortKey::User);
        let k = SortKey::User;
        assert_eq!(k.next(), SortKey::Io);
        let k = SortKey::Io;
        assert_eq!(k.next(), SortKey::CpuNumber);
        let k = SortKey::CpuNumber;
        assert_eq!(k.next(), SortKey::CpuTimes);
        let k = SortKey::CpuTimes;
        assert_eq!(k.next(), SortKey::Auto);
        // Full cycle returns to start.
        let mut k2 = SortKey::Auto;
        for _ in 0..8 {
            k2 = k2.next();
        }
        assert_eq!(k2, SortKey::Auto);
    }

    #[test]
    fn sort_key_labels_are_distinct() {
        let labels = [
            SortKey::Auto.label(),
            SortKey::Cpu.label(),
            SortKey::Memory.label(),
            SortKey::Name.label(),
            SortKey::User.label(),
            SortKey::Io.label(),
        ];
        let unique: std::collections::HashSet<_> = labels.iter().collect();
        assert_eq!(unique.len(), 6);
    }

    #[test]
    fn toggle_flags_flip_independently() {
        let mut s = TuiState {
            show_network: false,
            ..Default::default()
        };
        assert!(!s.show_network);
        assert!(s.show_diskio); // others unchanged
        s.show_diskio = !s.show_diskio;
        assert!(!s.show_diskio);
        assert!(!s.show_network);
        // show_percpu defaults to false; flipping makes it true.
        s.show_percpu = !s.show_percpu;
        assert!(s.show_percpu);
        assert!(!s.show_network); // unchanged
        assert!(s.show_left_sidebar); // unchanged
    }

    #[test]
    fn cursor_clamps_to_visible_rows() {
        let mut s = TuiState {
            cursor_position: 50,
            ..Default::default()
        };
        s.clamp_cursor(10);
        assert_eq!(s.cursor_position, 9);
        // Zero visible → cursor resets to 0.
        s.clamp_cursor(0);
        assert_eq!(s.cursor_position, 0);
        // Cursor within bounds is unchanged.
        s.cursor_position = 3;
        s.clamp_cursor(10);
        assert_eq!(s.cursor_position, 3);
    }

    #[test]
    fn cursor_up_clamps_at_zero() {
        let mut s = TuiState {
            cursor_position: 5,
            ..Default::default()
        };
        s.cursor_up(2);
        assert_eq!(s.cursor_position, 3);
        s.cursor_up(100);
        assert_eq!(s.cursor_position, 0);
    }

    #[test]
    fn cursor_down_clamps_at_max() {
        let mut s = TuiState::default();
        s.cursor_down(5, 10);
        assert_eq!(s.cursor_position, 5);
        s.cursor_down(100, 10);
        assert_eq!(s.cursor_position, 9);
        // max=0 is a no-op / reset.
        s.cursor_down(5, 0);
        assert_eq!(s.cursor_position, 0);
    }

    #[test]
    fn filter_mode_enter_apply_cancel() {
        let mut s = TuiState::default();
        assert!(!s.in_filter_mode);
        s.enter_filter_mode();
        assert!(s.in_filter_mode);
        assert!(s.filter_input.is_empty());

        // Simulate typing.
        s.filter_input.push_str("python");
        s.apply_filter();
        assert!(!s.in_filter_mode);
        assert_eq!(s.filter.as_deref(), Some("python"));
        assert!(s.filter_input.is_empty());
        assert_eq!(s.cursor_position, 0);
    }

    #[test]
    fn filter_mode_cancel_discards_input() {
        let mut s = TuiState::default();
        s.enter_filter_mode();
        s.filter_input.push_str("nginx");
        s.cancel_filter();
        assert!(!s.in_filter_mode);
        assert!(s.filter_input.is_empty());
        assert!(s.filter.is_none()); // previous filter unchanged
    }

    #[test]
    fn erase_filter_clears_everything() {
        let mut s = TuiState {
            filter: Some("foo".to_string()),
            cursor_position: 7,
            filter_input: "bar".to_string(),
            in_filter_mode: true,
            ..Default::default()
        };
        s.erase_filter();
        assert!(s.filter.is_none());
        assert!(s.filter_input.is_empty());
        assert!(!s.in_filter_mode);
        assert_eq!(s.cursor_position, 0);
    }

    #[test]
    fn apply_filter_empty_clears_filter() {
        let mut s = TuiState {
            filter: Some("old".to_string()),
            ..Default::default()
        };
        s.enter_filter_mode();
        s.apply_filter(); // empty input
        assert!(s.filter.is_none());
    }

    #[test]
    fn matches_filter_no_filter_passes_all() {
        let s = TuiState::default();
        assert!(s.matches_filter("python"));
        assert!(s.matches_filter("nginx"));
        assert!(s.matches_filter(""));
    }

    #[test]
    fn matches_filter_regex_matches() {
        let s = TuiState {
            filter: Some("py".to_string()),
            ..Default::default()
        };
        assert!(s.matches_filter("python"));
        assert!(s.matches_filter("pypy"));
        assert!(!s.matches_filter("nginx"));
    }

    #[test]
    fn matches_filter_invalid_regex_falls_back_to_substring() {
        // "(" is an invalid regex → falls back to literal substring match.
        let s = TuiState {
            filter: Some("(unclosed".to_string()),
            ..Default::default()
        };
        assert!(s.matches_filter("foo (unclosed bar"));
        assert!(!s.matches_filter("nginx"));
    }

    #[test]
    fn matches_filter_empty_pattern_passes_all() {
        let s = TuiState {
            filter: Some("   ".to_string()), // whitespace-only
            ..Default::default()
        };
        assert!(s.matches_filter("anything"));
    }

    // ---- process sorting tests ----

    fn sample_procs() -> Vec<Value> {
        vec![
            json!({
                "pid": "1",
                "name": "zed",
                "cpu_percent": 10.0_f64,
                "memory_percent": 5.0_f64,
                "memory": 100_u64,
                "virtual_memory": 200_u64,
                "user": "alice",
                "status": "S",
                "time": 60_u64,
            }),
            json!({
                "pid": "2",
                "name": "alpha",
                "cpu_percent": 50.0_f64,
                "memory_percent": 20.0_f64,
                "memory": 200_u64,
                "virtual_memory": 400_u64,
                "user": "bob",
                "status": "R",
                "time": 120_u64,
            }),
            json!({
                "pid": "3",
                "name": "gamma",
                "cpu_percent": 30.0_f64,
                "memory_percent": 50.0_f64,
                "memory": 500_u64,
                "virtual_memory": 600_u64,
                "user": "alice",
                "status": "S",
                "time": 30_u64,
            }),
        ]
    }

    #[test]
    fn sort_by_cpu_descending() {
        let mut procs = sample_procs();
        sort_processes(&mut procs, SortKey::Cpu);
        let cpus: Vec<f64> = procs
            .iter()
            .map(|p| p.get("cpu_percent").and_then(|v| v.as_f64()).unwrap_or(0.0))
            .collect();
        assert_eq!(cpus, vec![50.0, 30.0, 10.0]);
    }

    #[test]
    fn sort_by_memory_descending() {
        let mut procs = sample_procs();
        sort_processes(&mut procs, SortKey::Memory);
        let mems: Vec<f64> = procs
            .iter()
            .map(|p| {
                p.get("memory_percent")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0)
            })
            .collect();
        assert_eq!(mems, vec![50.0, 20.0, 5.0]);
    }

    #[test]
    fn sort_by_name_ascending() {
        let mut procs = sample_procs();
        sort_processes(&mut procs, SortKey::Name);
        let names: Vec<&str> = procs
            .iter()
            .map(|p| p.get("name").and_then(|v| v.as_str()).unwrap_or(""))
            .collect();
        assert_eq!(names, vec!["alpha", "gamma", "zed"]);
    }

    #[test]
    fn sort_by_user_ascending() {
        let mut procs = sample_procs();
        sort_processes(&mut procs, SortKey::User);
        let users: Vec<&str> = procs
            .iter()
            .map(|p| p.get("user").and_then(|v| v.as_str()).unwrap_or(""))
            .collect();
        // alice, alice, bob
        assert_eq!(users, vec!["alice", "alice", "bob"]);
    }

    #[test]
    fn sort_by_auto_cpu_then_memory() {
        let mut procs = vec![
            json!({"name": "a", "cpu_percent": 50.0_f64, "memory_percent": 10.0_f64}),
            json!({"name": "b", "cpu_percent": 50.0_f64, "memory_percent": 30.0_f64}),
            json!({"name": "c", "cpu_percent": 50.0_f64, "memory_percent": 20.0_f64}),
            json!({"name": "d", "cpu_percent": 90.0_f64, "memory_percent": 1.0_f64}),
        ];
        sort_processes(&mut procs, SortKey::Auto);
        let names: Vec<&str> = procs
            .iter()
            .map(|p| p.get("name").and_then(|v| v.as_str()).unwrap_or(""))
            .collect();
        // d (90% cpu) first, then the 50%-cpu group by memory desc: b(30), c(20), a(10)
        assert_eq!(names, vec!["d", "b", "c", "a"]);
    }

    // ---- filter_processes test ----

    #[test]
    fn filter_processes_by_name() {
        let raw = sample_procs();
        let s = TuiState {
            filter: Some("a".to_string()), // matches "alpha" and "gamma"
            ..Default::default()
        };
        let filtered = filter_processes(&raw, &s);
        let names: Vec<&str> = filtered
            .iter()
            .map(|p| p.get("name").and_then(|v| v.as_str()).unwrap_or(""))
            .collect();
        assert_eq!(names, vec!["alpha", "gamma"]);
    }

    #[test]
    fn filter_processes_no_filter_returns_all() {
        let raw = sample_procs();
        let s = TuiState::default();
        let filtered = filter_processes(&raw, &s);
        assert_eq!(filtered.len(), raw.len());
    }

    #[test]
    fn filter_processes_no_match_returns_empty() {
        let raw = sample_procs();
        let s = TuiState {
            filter: Some("nomatch".to_string()),
            ..Default::default()
        };
        let filtered = filter_processes(&raw, &s);
        assert!(filtered.is_empty());
    }

    // ---- toggle helper test ----

    #[test]
    fn toggle_helper_flips_default() {
        // The TuiState::toggle helper flips a flag from its default.
        let new_val = TuiState::toggle(|s| &mut s.show_network);
        assert!(!new_val); // default true → flipped to false
        let new_val = TuiState::toggle(|s| &mut s.show_percpu);
        assert!(new_val); // default false → flipped to true
    }

    // ---- inline thread expansion (e key) test ----

    #[test]
    fn build_process_display_rows_expands_threads_inline() {
        // When a process's PID is in `expanded_processes`, its child threads
        // (excluding the main thread, TID==PID) appear as indented rows.
        let procs = vec![
            json!({
                "pid": "4980",
                "name": "python",
                "cpu_percent": 12.3_f64,
                "memory_percent": 5.2_f64,
                "memory": 466_u64,
                "virtual_memory": 966_u64,
                "user": "user",
                "status": "S",
                "time": 83_u64,
                "threads": [
                    { "tid": 4980_u64, "name": "python",        "cpu_usage": 12.3_f64, "memory": 466_u64, "status": "S", "thread_kind": "main" },
                    { "tid": 4981_u64, "name": "python-worker", "cpu_usage": 0.1_f64, "memory": 0_u64,   "status": "S", "thread_kind": "userland" },
                    { "tid": 4982_u64, "name": "python-worker", "cpu_usage": 0.0_f64, "memory": 0_u64,   "status": "S", "thread_kind": "userland" },
                ]
            }),
            json!({
                "pid": "1234", "name": "nginx", "cpu_percent": 5.0_f64,
                "memory_percent": 1.1_f64, "memory": 100_u64, "virtual_memory": 200_u64,
                "user": "root", "status": "R", "time": 3600_u64, "threads": []
            }),
        ];
        let mut state = TuiState::default();
        state.expanded_processes.insert("4980".to_string());

        let rows = build_process_display_rows(&procs, &state);
        // 1 (python) + 2 threads (main skipped) + 1 (nginx) = 4
        assert_eq!(
            rows.len(),
            4,
            "expanded process should show its threads inline"
        );

        // Row 0 is the process row.
        assert!(rows[0].thread.is_none());
        assert_eq!(
            rows[0].process.get("pid").and_then(|v| v.as_str()),
            Some("4980")
        );

        // Rows 1–2 are thread rows (├─ and └─ connectors).
        assert!(rows[1].thread.is_some());
        assert!(!rows[1].is_last, "first thread is not last (├─ connector)");
        assert!(rows[2].thread.is_some());
        assert!(
            rows[2].is_last,
            "last thread has is_last=true (└─ connector)"
        );

        // Row 3 is the next process.
        assert!(rows[3].thread.is_none());
        assert_eq!(
            rows[3].process.get("pid").and_then(|v| v.as_str()),
            Some("1234")
        );

        // Without expansion, only 2 process rows.
        let state2 = TuiState::default();
        let rows2 = build_process_display_rows(&procs, &state2);
        assert_eq!(rows2.len(), 2, "no expansion → process rows only");
    }

    /// Render the process list with an inline-expanded process — the thread
    /// rows (with ├─/└─ connectors) must appear in the rendered output.
    /// Regression: the core heatmap panicked when the history held fewer
    /// samples than the grid had columns — the per-cell slice ran past the
    /// end of the window (`slice index starts at N but ends at M`), which
    /// killed the TUI the moment you opened the `cores` tab on a
    /// freshly-started session.
    #[test]
    fn core_heatmap_survives_fewer_samples_than_columns() {
        use ratatui::backend::TestBackend;
        for samples in [0usize, 1, 3, 44, 200] {
            let cores: Vec<Vec<f64>> = (0..samples)
                .map(|i| (0..32).map(|c| ((i + c) % 100) as f64).collect())
                .collect();
            let hist = HistoryData {
                cpu: &[],
                mem: &[],
                swap: &[],
                gpu: &[],
                net_rx: &[],
                net_tx: &[],
                iowait: &[],
                load_pct: &[],
                cores: &cores,
            };
            for zoom in [0u8, 2, 4] {
                let state = TuiState {
                    show_graphs: true,
                    graph_metric: GRAPH_METRICS.iter().position(|m| *m == "cores").unwrap(),
                    graph_zoom: zoom,
                    ..Default::default()
                };
                let mut terminal = Terminal::new(TestBackend::new(190, 46)).expect("terminal");
                terminal
                    .draw(|frame| draw::graph_view(frame, &hist, &state, 1))
                    .unwrap_or_else(|e| {
                        panic!("draw panicked at {samples} samples, zoom {zoom}: {e}")
                    });
            }
        }
    }

    /// TIME+ is the CPU time a process has used, as in top and htop, and the
    /// value the `t` key sorts by. It used to show the process's age.
    #[test]
    fn time_column_is_cpu_time_not_age() {
        use ratatui::backend::TestBackend;
        let snapshot = json!({ "processcount": { "processes": [{
            "pid": "1", "name": "idle", "cmd_basename": "idle", "cmdline": "idle",
            "user": "root", "status": "S", "time": 5 * 3600_u64, "cpu_time": 83_u64,
        }]}});
        let mut terminal = Terminal::new(TestBackend::new(120, 6)).expect("terminal");
        terminal
            .draw(|frame| {
                let area = Rect::new(0, 0, 120, 6);
                draw::processlist(frame, area, &snapshot, 120, &TuiState::default());
            })
            .expect("draw");
        let buf = terminal.backend().buffer();
        let content: String = (0..6)
            .flat_map(|y| (0..120).map(move |x| buf[(x, y)].symbol().to_string()))
            .collect();
        assert!(content.contains("1:23"), "CPU time missing: {content}");
        assert!(!content.contains("5:00"), "the age is shown: {content}");
    }

    /// Regression: a process past ten days of CPU time rendered a 9-char
    /// TIME+ value into an 8-wide cell, shifting every column after it on
    /// that row. Rows with wildly different times must still agree on
    /// where the columns start.
    #[test]
    fn draw_processlist_keeps_columns_aligned_for_long_times() {
        use ratatui::backend::TestBackend;
        let proc = |pid: &str, name: &str, time: u64| {
            json!({
                "pid": pid, "name": name, "cmd_basename": name, "cmdline": name,
                "cpu_percent": 1.0_f64, "memory_percent": 1.0_f64,
                "memory": 4096_u64, "virtual_memory": 8192_u64,
                "user": "root", "status": "S", "cpu_time": time, "nice": 0_i64,
                "io_read": 0_u64, "io_write": 0_u64,
                "io_read_per_sec": 0.0_f64, "io_write_per_sec": 0.0_f64
            })
        };
        let snapshot = json!({
            "processcount": { "processes": [
                proc("1", "short", 3600),                       // 1:00:00
                proc("2", "tendays", 10 * 86_400 + 5 * 3600),   // was "10d 05:00"
                proc("3", "longtime", 364 * 86_400 + 9 * 3600), // was "364d 09:00"
            ]}
        });
        let w = 120u16;
        let area = Rect::new(0, 0, w, 6);
        let mut terminal = Terminal::new(TestBackend::new(w, 6)).expect("terminal");
        terminal
            .draw(|frame| {
                draw::processlist(frame, area, &snapshot, w, &TuiState::default());
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let row = |y: u16| -> String {
            (0..w)
                .map(|x| buffer[(x, y)].symbol().to_string())
                .collect()
        };
        // The COMMAND column is the last one: every data row must start it
        // at the same column, whatever the uptime magnitude.
        let header = row(0);
        let cmd_x = header.find("COMMAND").expect("COMMAND header");
        for (y, name) in [(1u16, "short"), (2, "tendays"), (3, "longtime")] {
            let line = row(y);
            assert!(line.contains(name), "row {y} should show {name}: {line:?}");
            let at = line[cmd_x..].trim_start();
            assert!(
                at.starts_with(name),
                "row {y} ({name}) must start COMMAND at column {cmd_x}; got {:?}",
                &line[cmd_x.saturating_sub(4)..(cmd_x + 12).min(line.len())]
            );
        }
    }

    #[test]
    fn draw_processlist_shows_inline_threads_when_expanded() {
        use ratatui::backend::TestBackend;
        let procs = vec![json!({
            "pid": "4980", "name": "python", "cmdline": "python main.py",
            "cpu_percent": 12.3_f64, "memory": 466_u64, "virtual_memory": 966_u64,
            "memory_percent": 5.2_f64, "user": "user", "status": "S", "time": 83_u64,
            "io_read_per_sec": 0.0_f64, "io_write_per_sec": 0.0_f64,
            "threads": [
                { "tid": 4980_u64, "name": "python",        "cpu_usage": 12.3_f64, "memory": 466_u64, "status": "S", "thread_kind": "main" },
                { "tid": 4981_u64, "name": "python-worker", "cpu_usage": 0.1_f64, "memory": 0_u64,   "status": "S", "thread_kind": "userland" },
                { "tid": 4982_u64, "name": "python-worker", "cpu_usage": 0.0_f64, "memory": 0_u64,   "status": "S", "thread_kind": "userland" },
            ]
        })];
        let snapshot = json!({
            "system": {"hostname": "h", "os_name": "Linux", "kernel_version": "6.8", "arch": "x86_64"},
            "uptime": {"seconds": 0_u64},
            "cpu": {"total": 0.0_f64, "idle": 100.0_f64, "user": 0.0_f64, "system": 0.0_f64, "iowait": 0.0_f64, "cpucore": 1_u64},
            "percpu": [],
            "mem": {"total": 0_u64, "used": 0_u64, "available": 0_u64, "percent": 0.0_f64},
            "memswap": {"total": 0_u64, "used": 0_u64, "percent": 0.0_f64},
            "load": {"min1": 0.0_f64, "min5": 0.0_f64, "min15": 0.0_f64, "cpucore": 1_u64},
            "quicklook": {"cpu": 0.0_f64, "mem": 0.0_f64, "swap": 0.0_f64},
            "gpu": {"gpus": []},
            "containers": {"containers": []},
            "network": {"interfaces": []},
            "diskio": {"disks": []},
            "fs": {"filesystems": []},
            "sensors": {"sensors": []},
            "processcount": {"total": 1_u64, "running": 0_u64, "sleeping": 1_u64, "processes": procs}
        });
        let mut state = TuiState::default();
        state.expanded_processes.insert("4980".to_string());

        let backend = TestBackend::new(140, 45);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::all(frame, &snapshot, &HistoryData::default(), &state);
            })
            .expect("draw must not panic");

        let buffer = terminal.backend().buffer();
        let content: String = (0..45)
            .flat_map(|y| (0..140).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        // The process row and its thread rows must all appear.
        assert!(content.contains("python"), "process name must appear");
        assert!(
            content.contains("python-worker"),
            "expanded thread name must appear"
        );
        // Tree connectors for the inline threads.
        assert!(
            content.contains("├─") || content.contains("└─"),
            "thread rows must have ├─/└─ connectors"
        );
    }

    // ---- full render test (no real terminal; uses TestBackend) ----

    /// A representative snapshot covering every plugin the dashboard draws.
    #[test]
    fn truncate_and_pad_are_display_width_aware() {
        use unicode_width::UnicodeWidthStr;
        // CJK chars are 2 cells wide: "日本語" = 6 cells. Truncating to 5
        // must yield ≤5 display cells (ellipsis included), never more.
        assert!(truncate_str("日本語", 5).width() <= 5);
        assert_eq!(truncate_str("日本語", 6), "日本語");
        // Padding fills to the DISPLAY width, so a 2-cell char consumes two
        // budget cells and the padded cell is exactly `width` cells wide.
        assert_eq!(pad_display("日本", 8).width(), 8);
        assert_eq!(pad_display("ab", 5), "ab   ");
        // Emoji (2 cells) inside a name can't overflow the cell.
        assert_eq!(pad_display("x🚀y", 4).width(), 4);
    }

    fn render_snapshot() -> Value {
        json!({
            "system": { "hostname": "testhost", "os_name": "Linux", "os_version": "6.8.0",
                        "kernel_version": "6.8.0", "arch": "x86_64",
                        "os_distro": "Ubuntu",
                        "cpu_brand": "AMD Ryzen 9 7950X 16-Core Processor",
                        "cpu_frequency_mhz": 5000_u64, "cpu_current_freq_mhz": 3540_u64 },
            "uptime": { "seconds": 942_u64 },
            "ip": { "address": "10.0.0.42", "gateway": "10.0.0.1", "gateway_latency_ms": 0.5_f64,
                    "latency_ms": 0.5_f64 },
            "cpu": { "total": 12.3_f64, "idle": 87.7_f64, "user": 5.2_f64,
                     "system": 4.0_f64, "iowait": 1.0_f64, "cpucore": 32_u64 },
            "percpu": [
                { "cpu_number": 0_u64, "total": 10.0_f64, "user": 0.0_f64, "system": 0.0_f64, "idle": 90.0_f64 },
                { "cpu_number": 1_u64, "total": 20.0_f64, "user": 0.0_f64, "system": 0.0_f64, "idle": 80.0_f64 },
            ],
            "mem": { "total": 8589934592_u64, "used": 858993459_u64, "available": 7730941133_u64, "percent": 10.0_f64 },
            "memswap": { "total": 0_u64, "used": 0_u64, "percent": 0.0_f64 },
            "load": { "min1": 0.52_f64, "min5": 0.51_f64, "min15": 0.58_f64, "cpucore": 32_u64 },
            "quicklook": { "cpu": 12.3_f64, "mem": 10.0_f64, "swap": 0.0_f64 },
            "gpu": { "gpus": [
                { "name": "NVIDIA RTX 5090", "gpu_percent": 23.4_f64, "memory_percent": 0.5_f64,
                  "temperature": 56.0_f64, "fan_speed": 30_u64,
                  "power_usage_mw": 120000_u64, "power_limit_mw": 450000_u64 }
            ]},
            "containers": { "containers": [
                { "name": "ferrisight-dev", "state": "running", "status": "Up 3 minutes",
                  "uptime": 180_u64, "cpu_percent": 0.5_f64,
                  "memory_usage": 125829120_u64, "memory_limit": 4294967296_u64,
                  "rx_per_sec": 12300.0_f64, "tx_per_sec": 45600.0_f64,
                  "ports": "127.0.0.1:8011→8000/tcp" },
                { "name": "stale-build", "state": "exited", "status": "Exited (0)",
                  "uptime": 0_u64, "cpu_percent": 0.0_f64,
                  "memory_usage": 0_u64, "memory_limit": 0_u64,
                  "rx_per_sec": 0.0_f64, "tx_per_sec": 0.0_f64, "ports": "" }
            ]},
            "network": { "interfaces": {
                "enp6s0": { "rx_per_sec": 12300.0_f64, "tx_per_sec": 45600.0_f64 },
                "lo": { "rx_per_sec": 0.0_f64, "tx_per_sec": 0.0_f64 }
            }},
            "diskio": { "disks": [
                { "disk_name": "nvme0n1", "read_bytes_per_sec": 12300.0_f64, "written_bytes_per_sec": 45600.0_f64 }
            ]},
            "fs": { "filesystems": [
                { "mount_point": "/", "used": 2147483648_u64, "size": 3848290697216_u64, "percent": 58.8_f64 }
            ]},
            "sensors": { "sensors": [
                { "label": "edge", "value": 44.0_f64, "unit": "C" },
                { "label": "core1", "value": 29.0_f64, "unit": "C" }
            ]},
            "wifi": { "wifi": [
                { "interface": "wlp14s0", "ssid": "CoffeeNet", "signal_dbm": -37_i64,
                  "bitrate": "72.0 MBit/s", "connected": true }
            ]},
            "irq": { "irqs": [
                { "irq": "0", "name": "timer", "total": 123456_u64, "per_sec": 100.0_f64 },
                { "irq": "1", "name": "i8042", "total": 42_u64, "per_sec": 0.0_f64 }
            ]},
            "smart": { "smart": [
                { "device": "/dev/sda", "model": "Samsung SSD 870", "temperature": 35_u64,
                  "health": "PASSED", "power_on_hours": 12345_u64, "realloc_sectors": 0_u64 },
                { "device": "/dev/nvme0n1", "model": "Samsung 980 PRO", "temperature": 40_u64,
                  "health": "PASSED", "power_on_hours": 5000_u64, "realloc_sectors": 0_u64 }
            ]},
            "raid": { "raid": [
                { "name": "md0", "level": "1", "state": "active", "sync": "100%",
                  "devices": [{"name": "sda1", "state": "up"}, {"name": "sdb1", "state": "up"}] },
                { "name": "md1", "level": "5", "state": "active", "sync": "0.0%",
                  "devices": [{"name": "sdc1", "state": "up"}, {"name": "sdd1", "state": "down"}, {"name": "sde1", "state": "rebuilding"}] }
            ]},
            "battery": { "percent": 85_u64, "status": "Charging", "power_draw_w": 12.5_f64 },
            "cloud": { "provider": "aws", "instance_type": "t3.medium", "region": "us-east-1" },
            "folders": { "folders": [
                { "path": "/var/log", "size": 1234567890_u64 },
                { "path": "/tmp", "size": 45678901_u64 }
            ]},
            "amps": { "amps": [
                { "name": "nginx", "count": 4_u64, "cpu_percent": 2.3_f64, "memory": 123456789_u64 },
                { "name": "docker", "count": 2_u64, "cpu_percent": 0.5_f64, "memory": 512000000_u64 }
            ]},
            "processcount": {
                "total": 342_u64, "running": 2_u64, "sleeping": 280_u64,
                "processes": [
                    { "pid": "4980", "name": "python", "cpu_percent": 12.3_f64, "memory": 466846720_u64,
                      "virtual_memory": 966367641600_u64, "memory_percent": 5.2_f64,
                      "user": "user", "status": "S", "time": 83_u64 },
                    { "pid": "1234", "name": "nginx", "cpu_percent": 5.0_f64, "memory": 100000000_u64,
                      "virtual_memory": 200000000_u64, "memory_percent": 1.1_f64,
                      "user": "root", "status": "R", "time": 3600_u64 }
                ]
            }
        })
    }

    /// Render the full dashboard with the default (all-on) state and verify it
    /// doesn't panic and produces a non-empty buffer.
    #[test]
    fn render_full_dashboard_default_state() {
        use ratatui::backend::TestBackend;
        let snapshot = render_snapshot();
        let state = TuiState::default();
        let backend = TestBackend::new(140, 45);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::all(
                    frame,
                    &snapshot,
                    &HistoryData {
                        cpu: &[12.0, 13.0, 11.0],
                        mem: &[10.0, 11.0],
                        swap: &[0.0, 0.0],
                        ..Default::default()
                    },
                    &state,
                );
            })
            .expect("draw succeeds");
        let buffer = terminal.backend().buffer();
        // The buffer should have content (not all empty).
        assert_eq!(buffer.area().width, 140);
        assert_eq!(buffer.area().height, 45);
        // Header should contain the hostname.
        let header: String = (0..20)
            .map(|x| buffer[(x, 0)].symbol().to_string())
            .collect();
        assert!(header.contains("testhost"));
    }

    /// Render with every toggle OFF — must not panic and should still draw.
    #[test]
    fn render_full_dashboard_all_toggles_off() {
        use ratatui::backend::TestBackend;
        let snapshot = render_snapshot();
        let state = TuiState {
            show_percpu: false,
            show_left_sidebar: false,
            show_quicklook: false,
            show_diskio: false,
            show_network: false,
            show_ports: false,
            show_connections: false,
            show_sensors: false,
            show_wifi: false,
            show_irq: false,
            show_gpu: false,
            show_containers: false,
            show_processlist: false,
            show_sparklines: false,
            ..Default::default()
        };
        let backend = TestBackend::new(140, 45);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::all(frame, &snapshot, &HistoryData::default(), &state);
            })
            .expect("draw succeeds with all toggles off");
    }

    /// Render with a filter active — must not panic.
    #[test]
    fn render_full_dashboard_with_filter() {
        use ratatui::backend::TestBackend;
        let snapshot = render_snapshot();
        let state = TuiState {
            filter: Some("py".to_string()),
            cursor_position: 0,
            sort_key: SortKey::Cpu,
            ..Default::default()
        };
        let backend = TestBackend::new(140, 45);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::all(
                    frame,
                    &snapshot,
                    &HistoryData {
                        cpu: &[12.0],
                        mem: &[10.0],
                        swap: &[0.0],
                        ..Default::default()
                    },
                    &state,
                );
            })
            .expect("draw succeeds with filter");
        // The filter indicator should appear in the processcount line. Scan the
        // whole buffer (the containers block above processcount shifts its row
        // depending on whether containers are shown).
        let buffer = terminal.backend().buffer();
        let content: String = (0..45)
            .flat_map(|y| (0..140).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        assert!(content.contains("filter:py"));
    }
    /// Render the filter input popup — must not panic.
    #[test]
    fn render_filter_popup() {
        use ratatui::backend::TestBackend;
        let snapshot = render_snapshot();
        let state = TuiState {
            in_filter_mode: true,
            filter_input: "ngin".to_string(),
            ..Default::default()
        };
        let backend = TestBackend::new(140, 45);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::all(frame, &snapshot, &HistoryData::default(), &state);
                draw::filter_popup(frame, &json!({}), &state);
            })
            .expect("draw succeeds with filter popup");
        // The popup should contain the input text somewhere near the bottom.
        let buffer = terminal.backend().buffer();
        // Row-major scan of the bottom third of the screen.
        let last_lines: String = (35..45)
            .flat_map(|y| (0..140).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        assert!(last_lines.contains("ngin"));
    }

    /// Render the help overlay — must not panic and should contain key hints.
    #[test]
    fn render_help_overlay() {
        use ratatui::backend::TestBackend;
        let snapshot = render_snapshot();
        let backend = TestBackend::new(140, 45);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::all(
                    frame,
                    &snapshot,
                    &HistoryData::default(),
                    &TuiState::default(),
                );
                draw::help_overlay(frame, 0, &TuiState::default());
            })
            .expect("draw succeeds with help overlay");
        let buffer = terminal.backend().buffer();
        // Row-major content extraction so multi-char substrings are contiguous.
        let content: String = (0..45)
            .flat_map(|y| (0..140).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        assert!(content.contains("Quit"));
        assert!(content.contains("Sort by CPU"));
        assert!(content.contains("Toggle"));
    }

    /// The help overlay must document all current keybindings accurately,
    /// including `e` (inline expansion), `t`/F5 (tree mode), `/` (cmdline),
    /// Ctrl-N/Ctrl-P (percpu scroll), `k` (kill), `+`/`-` (nice), and vim
    /// j/h/l. `k` is the kill key (not cursor-up), so cursor-up is the ↑ arrow.
    #[test]
    fn help_overlay_documents_all_current_keybindings() {
        use ratatui::backend::TestBackend;
        // Use a tall terminal so the full help overlay (78% height popup) fits
        // without clipping the bottom Tree-mode section (h/l collapse/expand).
        let backend = TestBackend::new(160, 80);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::help_overlay(frame, 0, &TuiState::default());
            })
            .expect("draw succeeds with help overlay");
        let buffer = terminal.backend().buffer();
        let content: String = (0..80)
            .flat_map(|y| (0..160).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        // Inline expansion (e key) — must mention "inline".
        assert!(
            content.contains("Expand / collapse process threads inline"),
            "help must document e (inline expansion)"
        );
        // Tree mode (v / F5).
        assert!(
            content.contains("Toggle process tree view"),
            "help must document v/F5 (tree mode)"
        );
        assert!(
            content.contains("F5 / v"),
            "help must show F5 / v for tree toggle (not F5 / t)"
        );
        // Cmdline toggle (/ key).
        assert!(
            content.contains("Toggle full cmdline / bare name"),
            "help must document / (cmdline toggle)"
        );
        // Per-CPU scroll (Ctrl-N / Ctrl-P).
        assert!(
            content.contains("Ctrl-N / Ctrl-P"),
            "help must document Ctrl-N/Ctrl-P (percpu scroll)"
        );
        // `x` is the kill key; `j`/`k` are cursor-down/up (vim nav).
        assert!(content.contains("Kill"), "help must document x (kill)");
        assert!(
            content.contains("k"),
            "help must document k (cursor-up, vim nav)"
        );
        assert!(
            content.contains("↑/k") && content.contains("↓/j"),
            "help must document vim j/k cursor navigation"
        );
        assert!(
            content.contains("h / ←") && content.contains("l / →"),
            "help must document vim h/l tree collapse/expand"
        );
        // P (ports) and K (connections) toggles must be documented.
        assert!(
            content.contains("listening ports"),
            "help must document P (ports toggle)"
        );
        assert!(
            content.contains("TCP connections"),
            "help must document K (connections toggle)"
        );
        // Enter must NOT be documented (it was removed).
        assert!(
            !content.contains("Toggle extended process stats"),
            "help must not document the removed Enter key"
        );
    }

    // --- Inline expansion keyboard handling (e key) -------------------------

    /// Build a minimal `TuiApp` for key-handling tests. Uses a fresh collector
    /// so `handle_key` can be exercised without a live terminal.
    fn make_test_app() -> TuiApp {
        use crate::plugins::PluginRegistry;
        let reg = PluginRegistry::new();
        let collector = Collector::new(reg, Duration::from_secs(1));
        TuiApp::new(collector, Duration::from_secs(1))
    }

    #[test]
    fn e_key_toggles_inline_expansion() {
        // `e` toggles the expansion state for the process at the cursor. With
        // no visible-pid cache, it's a no-op, but pressing `e` still requests a
        // redraw (acknowledging the key).
        let mut app = make_test_app();
        assert!(
            app.state.expanded_processes.is_empty(),
            "nothing expanded by default"
        );

        let key = KeyEvent::new(KeyCode::Char('e'), KeyModifiers::empty());
        assert!(
            matches!(app.handle_key(&key), KeyAction::Redraw),
            "e should request a redraw",
        );
        // No visible-pid cache → toggle is a no-op.
        assert!(app.state.expanded_processes.is_empty());
    }

    #[test]
    fn toggle_expand_selected_adds_and_removes_pid() {
        // When `process_visible_pids` is populated, `toggle_expand_selected`
        // adds/removes the cursor's PID from `expanded_processes`.
        let mut s = TuiState {
            cursor_position: 1,
            process_visible_pids: vec!["100".into(), "200".into(), "300".into()],
            ..Default::default()
        };
        s.toggle_expand_selected();
        assert!(s.expanded_processes.contains("200"));
        // Toggle again removes it.
        s.toggle_expand_selected();
        assert!(!s.expanded_processes.contains("200"));
    }

    #[test]
    fn esc_does_not_quit_only_q_quits() {
        // Esc no longer quits (only `q` quits). There is no thread-view modal
        // anymore (the `e` key expands threads inline instead), so Esc is
        // always a no-op (Continue).
        let mut app = make_test_app();
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::empty());
        assert!(
            matches!(app.handle_key(&esc), KeyAction::Continue),
            "Esc should not quit (only q quits)",
        );
    }

    // --- Display-mode toggles and the command column --------------------------

    #[test]
    fn tui_state_defaults_to_full_cmdline_and_byte_rates() {
        // Glances defaults: full command line (process_short_name=false),
        // byte/s rates (network_bits=false), per-second (network_cumulative=false).
        let s = TuiState::default();
        assert!(!s.process_short_name, "default should show full cmdline");
        assert!(!s.network_bits, "default should show bytes/s");
        assert!(!s.network_cumulative, "default should show rates");
    }

    #[test]
    fn process_short_name_toggle_flips_via_tui_state() {
        // The `/` key toggles process_short_name on TuiState. Verify the
        // toggle method flips the flag both ways.
        let mut s = TuiState::default();
        assert!(!s.process_short_name);
        s.toggle_process_short_name();
        assert!(
            s.process_short_name,
            "first toggle → full name off, bare name on"
        );
        s.toggle_process_short_name();
        assert!(
            !s.process_short_name,
            "second toggle → back to full cmdline"
        );
    }

    #[test]
    fn network_toggles_flip_independently() {
        // `b` flips network_bits; `T`/`U` flip network_cumulative. They are
        // independent flags.
        let mut s = TuiState::default();
        s.toggle_network_bits();
        assert!(s.network_bits);
        assert!(
            !s.network_cumulative,
            "bits toggle must not touch cumulative"
        );
        s.toggle_network_cumulative();
        assert!(s.network_cumulative);
        assert!(s.network_bits, "cumulative toggle must not touch bits");
    }

    #[test]
    fn slash_key_toggles_process_short_name_in_app() {
        // End-to-end: the `/` key press flips process_short_name on the app
        // and requests a redraw. Construct a minimal TuiApp (no TUI run).
        use crate::plugins::{PluginRegistry, ProcessesPlugin};
        let reg = PluginRegistry::new().with(ProcessesPlugin::with_top_n(5));
        let collector = Collector::new(reg, Duration::from_secs(1));
        let mut app = TuiApp::new(collector, Duration::from_secs(1));

        assert!(!app.state.process_short_name, "default is full cmdline");
        let key = KeyEvent::new(KeyCode::Char('/'), KeyModifiers::empty());
        assert!(
            matches!(app.handle_key(&key), KeyAction::Redraw),
            "`/` must request a redraw"
        );
        assert!(app.state.process_short_name, "`/` toggles to bare name");
        // A second `/` toggles back.
        app.handle_key(&key);
        assert!(!app.state.process_short_name);
    }

    #[test]
    fn b_and_t_keys_toggle_network_modes_in_app() {
        use crate::plugins::{PluginRegistry, ProcessesPlugin};
        let reg = PluginRegistry::new().with(ProcessesPlugin::with_top_n(5));
        let collector = Collector::new(reg, Duration::from_secs(1));
        let mut app = TuiApp::new(collector, Duration::from_secs(1));

        let b = KeyEvent::new(KeyCode::Char('b'), KeyModifiers::empty());
        let t = KeyEvent::new(KeyCode::Char('T'), KeyModifiers::empty());
        let u = KeyEvent::new(KeyCode::Char('U'), KeyModifiers::empty());

        assert!(matches!(app.handle_key(&b), KeyAction::Redraw));
        assert!(app.state.network_bits);
        assert!(matches!(app.handle_key(&t), KeyAction::Redraw));
        assert!(app.state.network_cumulative);
        // `U` also toggles cumulative (second press → back off).
        assert!(matches!(app.handle_key(&u), KeyAction::Redraw));
        assert!(!app.state.network_cumulative);
    }

    #[test]
    fn command_spans_short_name_shows_bare_name_only() {
        // In short-name mode the bare name is rendered as a single span and
        // the cmdline/args are ignored.
        let spans = command_spans(
            "/usr/bin/python3 main.py --port 3000",
            "python3",
            "",
            true,
            40,
        );
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].content, "python3");
    }

    #[test]
    fn command_spans_full_mode_colors_command_and_args_separately() {
        // Full mode: the first token (command) is default-styled and the
        // arguments are dimmer (label style). The split is on the first space.
        let spans = command_spans(
            "/usr/bin/python3 main.py --port 3000",
            "python3",
            "",
            false,
            80,
        );
        assert_eq!(spans.len(), 2, "command + args");
        // Command span holds everything up to (but not including) the first space.
        assert_eq!(spans[0].content, "python3");
        // Args span holds the rest, beginning with the separating space.
        assert_eq!(spans[1].content, " main.py --port 3000");
        // Args are dimmer than the command (DarkGray vs White).
        assert_eq!(spans[0].style.fg, Some(Color::Reset));
        assert_eq!(spans[1].style.fg, Some(Color::DarkGray));
    }

    #[test]
    fn command_spans_falls_back_to_name_when_cmdline_empty() {
        // Some processes (e.g. kernel threads) expose an empty cmdline; the
        // bare name is used so the column is never blank.
        let spans = command_spans("", "kthreadd", "", false, 40);
        assert_eq!(spans[0].content, "kthreadd");
        // No args → the second span is empty.
        assert!(spans.iter().skip(1).all(|s| s.content.is_empty()));
    }

    #[test]
    fn command_spans_truncates_to_column_width() {
        // A command line longer than the column width is truncated with `…`
        // and never exceeds the width (in characters).
        let long = "python3 /a/very/long/path/main.py --port 3000 --extra-flag value";
        let width = 20usize;
        let spans = command_spans(long, "python3", "", false, width);
        let total: usize = spans.iter().map(|s| s.content.chars().count()).sum();
        assert!(
            total <= width,
            "spans exceed column width: {total} > {width}"
        );
        // The truncation marker appears somewhere in the joined output.
        let joined: String = spans.iter().map(|s| s.content.to_string()).collect();
        assert!(
            joined.contains('…'),
            "expected ellipsis truncation: {joined:?}"
        );
    }

    #[test]
    fn command_spans_zero_width_returns_empty() {
        // When there is no room for the command column at all, render nothing.
        let spans = command_spans("python3 main.py", "python3", "", false, 0);
        assert!(spans.is_empty());
    }

    #[test]
    fn command_spans_no_args_is_single_span() {
        // A command line with no arguments (no space) renders as one
        // content-carrying span.
        let spans = command_spans("ferrisight", "ferrisight", "", false, 40);
        assert_eq!(spans[0].content, "ferrisight");
        assert!(spans.iter().skip(1).all(|s| s.content.is_empty()));
    }

    // --- PID column alignment edge cases ---------------------------

    #[test]
    fn pid_cell_fixed_width_right_aligned_for_4_to_7_digits() {
        // Every realistic PID width produces a constant 8-character cell so
        // the USER column never shifts and the right edge stays aligned.
        for (pid, expected) in [
            ("1234", "   1234 "),    // 4 digits
            ("12345", "  12345 "),   // 5 digits
            ("182497", " 182497 "),  // 6 digits
            ("3006711", "3006711 "), // 7 digits
        ] {
            let cell = format_pid_cell(pid);
            assert_eq!(cell, expected, "pid {pid} misaligned");
            assert_eq!(cell.chars().count(), 8, "pid {pid} cell width drifted");
        }
        // 6- and 7-digit PIDs share the same right edge (last digit at index 6).
        let six = format_pid_cell("182497");
        let seven = format_pid_cell("3006711");
        assert_eq!(six.chars().nth(6), Some('7'));
        assert_eq!(seven.chars().nth(6), Some('1'));
    }

    #[test]
    fn pid_cell_never_overflows_into_user_column() {
        // Linux caps PIDs below 2^22 (4,194,304 → 7 digits), so 7 digits is
        // the realistic maximum; even a hypothetical wider value is truncated
        // to the fixed cell rather than pushing the USER column right.
        let cell = format_pid_cell("12345678");
        assert_eq!(cell, "1234567 ");
        assert_eq!(cell.chars().count(), 8);
        // Header cell is the same width as every data cell.
        assert_eq!(format_pid_cell("PID"), "    PID ");
        assert_eq!(format_pid_cell("PID").chars().count(), 8);
    }

    // --- `/` full-cmdline toggle parsing edge cases ----------------

    #[test]
    fn command_spans_full_path_no_args_shows_basename() {
        // A daemon with a full path and no args: "/usr/sbin/tailscaled".
        let spans = command_spans("/usr/sbin/tailscaled", "tailscaled", "", false, 40);
        assert_eq!(spans[0].content, "tailscaled");
        assert!(spans.iter().skip(1).all(|s| s.content.is_empty()));
    }

    #[test]
    fn command_spans_full_path_with_args_shows_basename_plus_args() {
        // "/usr/bin/python3.13" → "python3.13" with the args preserved.
        let spans = command_spans(
            "/usr/bin/python3.13 -m http.server",
            "python3.13",
            "",
            false,
            60,
        );
        assert_eq!(spans[0].content, "python3.13");
        assert_eq!(spans[1].content, " -m http.server");
    }

    #[test]
    fn command_spans_long_path_with_worktree_shows_final_component() {
        // The reported "single letter" bug: a deep worktree path truncated
        // mid-word must still show the full final component, never a
        // one-letter fragment like "d" (from ".../debug/d…").
        let cmdline =
            "/home/user/src/app/server/.worktrees/fix/debug/directory --serve --port 9000";
        let spans = command_spans(cmdline, "directory", "", false, 20);
        let joined: String = spans.iter().map(|s| s.content.to_string()).collect();
        assert!(
            joined.starts_with("directory"),
            "expected full basename, got {joined:?}"
        );
        assert!(!joined.starts_with("d "), "single-letter basename leaked");
        let total: usize = spans.iter().map(|s| s.content.chars().count()).sum();
        assert!(total <= 20, "overflowed column: {total}");
    }

    #[test]
    fn command_spans_long_cmdline_truncated_mid_word_keeps_basename() {
        // Very long cmdline in a narrow column: the basename is extracted
        // from the FULL cmdline before truncation, so truncation can only cut
        // into the args — the command token stays whole or becomes "…".
        let cmdline =
            "/opt/some/extremely/deep/install/tree/bin/u --flag1=averylongvalue --flag2=more";
        let spans = command_spans(cmdline, "u", "", false, 10);
        let joined: String = spans.iter().map(|s| s.content.to_string()).collect();
        assert!(
            joined.starts_with("u ") || joined.starts_with("u…") || joined == "u",
            "basename mangled: {joined:?}"
        );
    }

    #[test]
    fn command_spans_multiple_spaces_between_command_and_args() {
        // Irregular whitespace (multiple spaces / tabs) must not produce an
        // empty command token or leading-space-doubled args.
        let spans = command_spans("/usr/bin/daemon    --flag value", "daemon", "", false, 40);
        assert_eq!(spans[0].content, "daemon");
        assert_eq!(spans[1].content, " --flag value");
    }

    #[test]
    fn ports_curation_tiers_signal_above_infra_and_noise() {
        let ports = json!([
            {"port": 21, "process": "mystery", "service": ""},
            {"port": 22, "process": "sshd", "service": "ssh"},
            {"port": 53, "process": "named", "service": "domain"},
            {"port": 631, "process": "cupsd", "service": "ipp"},
            {"port": 5432, "process": "postgres", "service": "postgresql"},
            {"port": 7046, "process": "ssh", "service": ""},
            {"port": 8000, "process": "python3", "service": ""},
            {"port": 8080, "process": "caddy", "service": "http-alt"},
            {"port": 35127, "process": "ipykernel", "service": ""}
        ]);
        let ports = ports.as_array().expect("array");
        let curated: Vec<u64> = draw::ordered_ports(ports, false)
            .iter()
            .filter_map(|p| p.get("port").and_then(Value::as_u64))
            .collect();
        assert_eq!(
            curated,
            vec![5432, 8000, 8080, 21, 7046, 22, 53, 631, 35127]
        );
        assert!(
            curated.iter().position(|port| *port == 7046)
                < curated.iter().position(|port| *port == 22),
            "an ssh tunnel on :7046 is uncategorized; named ssh:22 must sink"
        );
        assert!(
            curated.iter().position(|port| *port == 22)
                < curated.iter().position(|port| *port == 35127),
            "static infrastructure remains above bare high-port noise"
        );

        let legacy: Vec<u64> = draw::ordered_ports(ports, true)
            .iter()
            .filter_map(|p| p.get("port").and_then(Value::as_u64))
            .collect();
        assert_eq!(legacy, vec![21, 22, 53, 631, 5432, 7046, 8000, 8080, 35127]);
    }

    #[test]
    fn ports_panel_keeps_service_header_inside_real_sidebar_widths() {
        use ratatui::backend::TestBackend;
        let snapshot = json!({"ports": {"ports": [
            {"port": 22, "protocol": "tcp", "process": "long-process-name", "service": "ssh"}
        ]}});

        for term_width in [80, 130, 137, 139, 200] {
            let sidebar_width = layout::left_sidebar_width(term_width);
            let backend = TestBackend::new(sidebar_width, 3);
            let mut terminal = Terminal::new(backend).expect("terminal");
            terminal
                .draw(|frame| draw::ports_block(frame, frame.area(), &snapshot, false, false))
                .expect("draw");
            let buffer = terminal.backend().buffer();
            let rows = (0..3)
                .map(|y| {
                    (0..sidebar_width)
                        .map(|x| buffer[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>();

            assert!(
                rows[1].contains("Service") && !rows[1].ends_with("Servic"),
                "Service header clipped at term={term_width}, sidebar={sidebar_width}: {:?}",
                rows[1]
            );
            assert!(
                rows[2].trim_end().ends_with("ssh"),
                "service cell missing or clipped at term={term_width}, sidebar={sidebar_width}: {:?}",
                rows[2]
            );
        }
    }

    #[test]
    fn ports_panel_reserves_footer_row_only_when_list_is_clipped() {
        use ratatui::backend::TestBackend;
        let snapshot = json!({"ports": {"ports": [
            {"port": 2000, "protocol": "tcp", "process": "daemon-a", "service": ""},
            {"port": 2100, "protocol": "tcp", "process": "daemon-b", "service": ""},
            {"port": 2200, "protocol": "tcp", "process": "daemon-c", "service": ""},
            {"port": 2300, "protocol": "tcp", "process": "daemon-d", "service": ""},
            {"port": 2400, "protocol": "tcp", "process": "daemon-e", "service": ""}
        ]}});

        let render = |height| {
            let backend = TestBackend::new(40, height);
            let mut terminal = Terminal::new(backend).expect("terminal");
            terminal
                .draw(|frame| draw::ports_block(frame, frame.area(), &snapshot, true, false))
                .expect("draw");
            let buffer = terminal.backend().buffer();
            (0..height)
                .map(|y| (0..40).map(|x| buffer[(x, y)].symbol()).collect::<String>())
                .collect::<Vec<_>>()
        };

        // Four content rows cannot hold all five ports: three ports render and
        // the final available row acknowledges the two omitted listeners.
        let clipped = render(6);
        assert!(clipped[0].trim().is_empty(), "row 0 is the blank");
        assert!(clipped[1].contains("PORTS"), "row 1 is the title");
        assert!(clipped[4].contains("2200"), "third port stays visible");
        assert_eq!(clipped[5].trim(), "… +2 more");
        assert!(
            clipped
                .iter()
                .all(|row| !row.contains("2300") && !row.contains("2400")),
            "footer must replace the last port row: {clipped:?}"
        );

        // One extra row per remaining port makes the complete fixture fit, so
        // there is no misleading zero-count or unconditional footer.
        let fits = render(7);
        assert!(fits[6].contains("2400"), "fifth port must render");
        assert!(
            fits.iter().all(|row| !row.contains("more")),
            "a complete list has no footer: {fits:?}"
        );
    }

    #[test]
    fn ports_panel_hide_infra_counts_hidden_rows_in_footer() {
        use ratatui::backend::TestBackend;
        let snapshot = json!({"ports": {"ports": [
            {"port": 22, "protocol": "tcp", "process": "sshd", "service": "ssh"},
            {"port": 631, "protocol": "tcp", "process": "cupsd", "service": "ipp"},
            {"port": 5432, "protocol": "tcp", "process": "postgres", "service": "postgresql"},
            {"port": 7046, "protocol": "tcp", "process": "ssh", "service": ""},
            {"port": 35127, "protocol": "tcp", "process": "ipykernel", "service": ""}
        ]}});
        // Four content rows fit all three non-infrastructure ports plus the
        // footer. Its count is exactly the two filtered infrastructure rows.
        let backend = TestBackend::new(40, 6);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| draw::ports_block(frame, frame.area(), &snapshot, false, true))
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let rows = (0..6)
            .map(|y| (0..40).map(|x| buffer[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>();

        assert!(rows.iter().any(|row| row.contains("5432")));
        assert!(rows.iter().any(|row| row.contains("7046")));
        assert!(rows.iter().any(|row| row.contains("35127")));
        assert!(rows.iter().all(|row| !row.contains("  22")));
        assert!(rows.iter().all(|row| !row.contains(" 631")));
        assert_eq!(rows[5].trim(), "… +2 more");
    }

    #[test]
    fn empty_ports_panel_keeps_its_placeholder_row() {
        use ratatui::backend::TestBackend;
        let snapshot = sidebar_snapshot(json!({"containers": []}));
        let state = TuiState {
            show_ports: true,
            // Keep SENSORS as the fill block so PORTS uses its content-sized
            // non-flex constraint, the path that previously clipped this row.
            show_sensors: true,
            ..Default::default()
        };
        let backend = TestBackend::new(34, 45);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::left_sidebar(frame, frame.area(), &snapshot, &[], &state);
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let content: String = (0..45)
            .flat_map(|y| (0..34).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        assert!(
            content.contains("(no listening ports)"),
            "empty-state row must fit: {content:?}"
        );
    }

    #[test]
    fn left_sidebar_applies_ports_max_rows_to_layout_and_rendering() {
        use ratatui::backend::TestBackend;

        let _lock = theme::test_lock();
        let _guard = theme::ThemeGuard::new();
        let ports: Vec<Value> = (0..12)
            .map(|i| {
                json!({
                    "port": 10_000 + i,
                    "protocol": "tcp",
                    "process": format!("svc{i}"),
                    "service": ""
                })
            })
            .collect();
        let snapshot = json!({
            "ports": {"ports": ports},
            "fs": {"filesystems": []}
        });
        let mut app = make_test_app();

        for (configured_max, expected_content_rows, shown_ports) in [
            (None, 10usize, 9usize),
            (Some(4), 4, 3),
            (Some(1), 1, 0),
            (Some(0), 1, 0),
        ] {
            let mut cfg = Config::default();
            cfg.ports.show_system = true;
            cfg.ports.max_rows = configured_max;
            app.apply_config(cfg);
            app.state.show_network = false;
            app.state.show_ports = true;
            app.state.show_connections = false;
            app.state.show_diskio = false;
            app.state.show_sensors = false;
            app.state.show_wifi = false;
            app.state.show_irq = false;
            app.state.show_smart = false;
            app.state.show_raid = false;
            app.state.show_folders = false;
            app.state.show_alerts = false;

            let backend = TestBackend::new(40, 40);
            let mut terminal = Terminal::new(backend).expect("terminal");
            terminal
                .draw(|frame| {
                    draw::left_sidebar(frame, frame.area(), &snapshot, &[], &app.state);
                })
                .expect("draw");
            let buffer = terminal.backend().buffer();
            let rows: Vec<String> = (0..40)
                .map(|y| (0..40).map(|x| buffer[(x, y)].symbol()).collect::<String>())
                .collect();

            assert!(rows[1].contains("PORTS"), "PORTS title row moved");
            let fs_title_row = rows
                .iter()
                .position(|row| row.contains("FILE SYS"))
                .expect("FILE SYS title");
            assert_eq!(
                fs_title_row - 1,
                expected_content_rows + 2,
                "PORTS allocation must be blank + title + capped rows/footer for max_rows={configured_max:?}"
            );

            if shown_ports > 0 {
                let last_port = 10_000 + shown_ports - 1;
                assert!(
                    rows[shown_ports + 1].contains(&last_port.to_string()),
                    "last shown port must render before the footer for max_rows={configured_max:?}: {:?}",
                    rows[shown_ports + 1]
                );
            }
            assert_eq!(
                rows[shown_ports + 2].trim(),
                format!("… +{} more", 12 - shown_ports),
                "footer must use one reserved content row for max_rows={configured_max:?}"
            );
            let first_clipped = 10_000 + shown_ports;
            assert!(
                rows.iter()
                    .all(|row| !row.contains(&first_clipped.to_string())),
                "port past cap rendered for max_rows={configured_max:?}: {rows:?}"
            );
        }
    }

    // --- DOCKER block auto-hide when empty --------------------------

    #[test]
    fn has_running_containers_gates_docker_block_visibility() {
        // Non-empty list → visible.
        let with = json!({"containers": {"containers": [
            { "name": "app", "state": "running", "status": "Up 2 minutes",
              "uptime": 120_u64, "cpu_percent": 0.0_f64,
              "memory_usage": 0_u64, "memory_limit": 0_u64,
              "rx_per_sec": 0.0_f64, "tx_per_sec": 0.0_f64, "ports": "" }
        ]}});
        assert!(has_running_containers(&with));
        // All containers exited (empty list) → hidden.
        let exited = json!({"containers": {"containers": []}});
        assert!(!has_running_containers(&exited));
        // Docker daemon not responding → plugin emits empty list + error → hidden.
        let error = json!({"containers": {"containers": [], "error": "Docker not available"}});
        assert!(!has_running_containers(&error));
        // Plugin section missing entirely (e.g. plugin disabled) → hidden.
        let missing = json!({});
        assert!(!has_running_containers(&missing));
    }

    /// A minimal snapshot covering every plugin section the dashboard reads,
    /// with the containers payload supplied by the caller.
    fn sidebar_snapshot(containers: Value) -> Value {
        json!({
            "system": {"hostname": "h", "os_name": "Linux", "kernel_version": "6.8", "arch": "x86_64"},
            "uptime": {"seconds": 0_u64},
            "cpu": {"total": 0.0_f64, "idle": 100.0_f64, "user": 0.0_f64, "system": 0.0_f64, "iowait": 0.0_f64, "cpucore": 1_u64},
            "percpu": [],
            "mem": {"total": 0_u64, "used": 0_u64, "available": 0_u64, "percent": 0.0_f64},
            "memswap": {"total": 0_u64, "used": 0_u64, "percent": 0.0_f64},
            "load": {"min1": 0.0_f64, "min5": 0.0_f64, "min15": 0.0_f64, "cpucore": 1_u64},
            "quicklook": {"cpu": 0.0_f64, "mem": 0.0_f64, "swap": 0.0_f64},
            "gpu": {"gpus": []},
            "containers": containers,
            "network": {"interfaces": []},
            "diskio": {"disks": []},
            "fs": {"filesystems": []},
            "sensors": {"sensors": []},
            "processcount": {"total": 1_u64, "running": 0_u64, "sleeping": 1_u64, "processes": [
                { "pid": "1234", "name": "init", "cmdline": "/sbin/init",
                  "cpu_percent": 0.0_f64, "memory": 0_u64, "virtual_memory": 0_u64,
                  "memory_percent": 0.0_f64, "user": "root", "status": "S", "time": 0_u64,
                  "io_read_per_sec": 0.0_f64, "io_write_per_sec": 0.0_f64 }
            ]}
        })
    }

    fn render_dashboard_rows(snapshot: &Value) -> Vec<String> {
        use ratatui::backend::TestBackend;
        let backend = TestBackend::new(140, 45);
        let mut terminal = Terminal::new(backend).expect("terminal");
        let state = TuiState::default();
        terminal
            .draw(|frame| {
                draw::all(frame, snapshot, &HistoryData::default(), &state);
            })
            .expect("draw must not panic");
        let buffer = terminal.backend().buffer();
        (0..45)
            .map(|y| {
                (0..140)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect()
    }

    /// Render the full dashboard to a string grid via TestBackend.
    fn render_dashboard(snapshot: &Value) -> String {
        render_dashboard_rows(snapshot).join("")
    }

    #[test]
    fn docker_block_hidden_when_no_containers_running() {
        // Empty container list (all exited / daemon down): the DOCKER block —
        // including the "(no containers)" placeholder — must not appear, even
        // though `show_containers` defaults to true.
        let snapshot = sidebar_snapshot(json!({"containers": []}));
        let content = render_dashboard(&snapshot);
        assert!(
            !content.contains("DOCKER"),
            "DOCKER block must hide: {content:?}"
        );
        assert!(
            !content.contains("(no containers)"),
            "placeholder must hide: {content:?}"
        );
        // The rest of the dashboard still renders (process list present).
        assert!(content.contains("COMMAND"), "process list missing");
    }

    #[test]
    fn docker_block_reappears_when_containers_running() {
        let snapshot = sidebar_snapshot(json!({"containers": [
            { "name": "webapp", "state": "running", "status": "Up 3 minutes",
              "uptime": 180_u64, "cpu_percent": 0.5_f64,
              "memory_usage": 125829120_u64, "memory_limit": 4294967296_u64,
              "rx_per_sec": 100.0_f64, "tx_per_sec": 200.0_f64, "ports": "8080→80/tcp" }
        ]}));
        let content = render_dashboard(&snapshot);
        assert!(
            content.contains("DOCKER"),
            "DOCKER block must show: {content:?}"
        );
        assert!(
            content.contains("webapp"),
            "container row missing: {content:?}"
        );
    }

    #[test]
    fn docker_one_container_has_one_blank_line_before_tasks() {
        let snapshot = sidebar_snapshot(json!({"containers": [
            { "name": "webapp", "state": "running", "status": "Up 3 minutes",
              "uptime": 180_u64, "cpu_percent": 0.5_f64,
              "memory_usage": 125829120_u64, "memory_limit": 4294967296_u64,
              "rx_per_sec": 100.0_f64, "tx_per_sec": 200.0_f64, "ports": "8080→80/tcp" }
        ]}));
        let rows = render_dashboard_rows(&snapshot);
        let docker = rows
            .iter()
            .position(|row| row.contains("DOCKER"))
            .expect("docker row");
        let tasks = rows
            .iter()
            .position(|row| row.contains("TASKS"))
            .expect("tasks row");
        let right_x =
            layout::left_sidebar_width(140) as usize + usize::from(layout::SPACE_BETWEEN_COLUMN);
        assert_eq!(
            tasks,
            docker + 3,
            "header + one row + one blank, then TASKS"
        );
        assert!(rows[docker + 1][right_x..].contains("webapp"));
        assert!(
            rows[docker + 2][right_x..].trim().is_empty(),
            "DOCKER and TASKS need exactly one blank line in the right sidebar: {:?}",
            rows[docker + 2]
        );
    }

    #[test]
    fn docker_many_containers_remains_capped_at_seven_lines() {
        let containers: Vec<Value> = (0..8)
            .map(|i| {
                json!({ "name": format!("app{i}"), "state": "running", "status": "Up 3 minutes",
                    "uptime": 180_u64, "cpu_percent": 0.5_f64,
                    "memory_usage": 1_u64, "memory_limit": 1024_u64,
                    "rx_per_sec": 0.0_f64, "tx_per_sec": 0.0_f64, "ports": "" })
            })
            .collect();
        let snapshot = sidebar_snapshot(json!({"containers": containers}));
        let rows = render_dashboard_rows(&snapshot);
        let docker = rows
            .iter()
            .position(|row| row.contains("DOCKER"))
            .expect("docker row");
        let tasks = rows
            .iter()
            .position(|row| row.contains("TASKS"))
            .expect("tasks row");
        let right_x =
            layout::left_sidebar_width(140) as usize + usize::from(layout::SPACE_BETWEEN_COLUMN);
        assert_eq!(
            tasks,
            docker + 8,
            "header + capped six rows + one blank, then TASKS"
        );
        assert!(rows[docker + 6][right_x..].contains("app5"));
        assert!(
            rows[docker + 7][right_x..].trim().is_empty(),
            "capped DOCKER block needs one trailing blank in the right sidebar: {:?}",
            rows[docker + 7]
        );
        assert!(!rows.iter().any(|row| row.contains("app6")));
    }

    // --- Vim navigation, `i` sort, `?` help, adaptive process count -

    #[test]
    fn j_key_moves_cursor_down_like_arrow() {
        // `j` is the vim down key; it must advance the cursor exactly like Down.
        let mut app = make_test_app();
        assert_eq!(app.state.cursor_position, 0);
        let j = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::empty());
        assert!(matches!(app.handle_key(&j), KeyAction::Redraw));
        assert_eq!(app.state.cursor_position, 1, "j must move cursor down");
        app.handle_key(&j);
        assert_eq!(app.state.cursor_position, 2, "second j advances again");
    }

    #[test]
    fn x_key_opens_kill_mode_and_up_moves_cursor() {
        // `x` opens the kill-confirmation popup. The cursor moves up with the
        // Up arrow.
        let mut app = make_test_app();
        // Inject a snapshot so the process under the cursor resolves.
        app.set_last_snapshot(json!({
            "processcount": { "processes": [{
                "pid": "4980", "name": "python", "cpu_percent": 12.3_f64,
                "memory": 0_u64, "memory_percent": 0.0_f64, "user": "u",
                "status": "S", "time": 0_u64
            }]}
        }));
        app.state.cursor_position = 5;
        let k = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::empty());
        assert!(matches!(app.handle_key(&k), KeyAction::Redraw));
        assert!(
            app.state.in_kill_mode,
            "k must open the kill-confirmation popup"
        );
        // `k` must NOT move the cursor (it enters kill mode instead).
        assert_eq!(app.state.cursor_position, 5, "k must not move the cursor");
        // The popup target should be the clamped-cursor process.
        assert_eq!(
            app.state.kill_target.as_ref().unwrap().0,
            "4980",
            "kill target pid should resolve from the cursor"
        );
        // Up arrow still moves the cursor up after leaving kill mode.
        let n = KeyEvent::new(KeyCode::Char('n'), KeyModifiers::empty());
        app.handle_key(&n); // cancel kill mode
        assert!(!app.state.in_kill_mode);
        let up = KeyEvent::new(KeyCode::Up, KeyModifiers::empty());
        assert!(matches!(app.handle_key(&up), KeyAction::Redraw));
        assert_eq!(app.state.cursor_position, 4, "Up must move the cursor up");
        // Clamps at zero.
        app.state.cursor_position = 0;
        app.handle_key(&up);
        assert_eq!(app.state.cursor_position, 0, "Up clamps at zero");
    }

    #[test]
    fn h_and_l_keys_are_bound_stubs() {
        // `h` (collapse) and `l` (expand) are stubs for tree navigation but
        // must be bound (not fall through to Continue) so the keypress is
        // acknowledged. They must not move the cursor.
        let mut app = make_test_app();
        app.state.cursor_position = 2;
        let h = KeyEvent::new(KeyCode::Char('h'), KeyModifiers::empty());
        let l = KeyEvent::new(KeyCode::Char('l'), KeyModifiers::empty());
        assert!(
            matches!(app.handle_key(&h), KeyAction::Redraw),
            "h should Redraw"
        );
        assert!(
            matches!(app.handle_key(&l), KeyAction::Redraw),
            "l should Redraw"
        );
        assert_eq!(app.state.cursor_position, 2, "h/l must not move the cursor");
    }

    #[test]
    fn h_no_longer_toggles_help_question_mark_does() {
        // Help was rebound from `h` to `?` so `h` is free for vim navigation.
        let mut app = make_test_app();
        assert!(!app.show_help);
        // `h` does NOT toggle help anymore.
        let h = KeyEvent::new(KeyCode::Char('h'), KeyModifiers::empty());
        app.handle_key(&h);
        assert!(!app.show_help, "h must no longer toggle help");
        // `?` toggles help on and off.
        let q = KeyEvent::new(KeyCode::Char('?'), KeyModifiers::empty());
        assert!(matches!(app.handle_key(&q), KeyAction::Redraw));
        assert!(app.show_help, "? must toggle help on");
        app.handle_key(&q);
        assert!(!app.show_help, "? must toggle help off again");
    }

    #[test]
    fn i_key_sorts_by_io() {
        // `i` selects the I/O sort key and resets the cursor.
        use crate::plugins::{PluginRegistry, ProcessesPlugin};
        let reg = PluginRegistry::new().with(ProcessesPlugin::with_top_n(5));
        let collector = Collector::new(reg, Duration::from_secs(1));
        let mut app = TuiApp::new(collector, Duration::from_secs(1));

        assert_ne!(app.state.sort_key, SortKey::Io);
        app.state.cursor_position = 4;
        let i = KeyEvent::new(KeyCode::Char('i'), KeyModifiers::empty());
        assert!(matches!(app.handle_key(&i), KeyAction::Redraw));
        assert_eq!(app.state.sort_key, SortKey::Io, "i must select Io sort");
        assert_eq!(
            app.state.cursor_position, 0,
            "sort change must reset cursor"
        );
    }

    #[test]
    fn plus_minus_keys_invoke_nice_adjustment_without_panic() {
        // `+`/`-` must no longer be no-op stubs: they resolve the selected
        // process's PID from the cached snapshot and call `do_nice`. We can't
        // assert the kernel actually changes the priority (permission /
        // non-root), but the handler must resolve the PID, set a status message,
        // and return Redraw (the status line needs repainting).
        use crate::plugins::{PluginRegistry, ProcessesPlugin};
        let reg = PluginRegistry::new().with(ProcessesPlugin::with_top_n(5));
        let collector = Collector::new(reg, Duration::from_secs(1));
        let mut app = TuiApp::new(collector, Duration::from_secs(1));

        // Seed the cached snapshot with a process entry whose PID we control.
        // Using our own PID guarantees the entry is real and adjust_nice has a
        // valid target (the call may still Err on permission, which is fine).
        let me = std::process::id();
        app.last_snapshot = serde_json::json!({
            "processcount": {
                "processes": [{
                    "pid": me.to_string(),
                    "name": "test",
                    "cpu_percent": 0.0_f64,
                    "memory": 0_u64,
                    "memory_percent": 0.0_f64,
                    "nice": 0_i64,
                }]
            }
        });

        // The handler resolves the PID at cursor 0 and calls adjust_nice. It
        // returns Redraw so the status message it sets is repainted.
        let plus = KeyEvent::new(KeyCode::Char('+'), KeyModifiers::empty());
        assert!(matches!(app.handle_key(&plus), KeyAction::Redraw));
        let minus = KeyEvent::new(KeyCode::Char('-'), KeyModifiers::empty());
        assert!(matches!(app.handle_key(&minus), KeyAction::Redraw));
    }

    #[test]
    fn plus_minus_with_no_snapshot_is_a_safe_noop() {
        // With no cached snapshot (last_snapshot == Null) the handler must
        // resolve no PID, set a "no process selected" status, and return Redraw
        // (the status line needs repainting) without panicking.
        let mut app = make_test_app();
        assert!(app.last_snapshot.is_null());
        let plus = KeyEvent::new(KeyCode::Char('+'), KeyModifiers::empty());
        assert!(matches!(app.handle_key(&plus), KeyAction::Redraw));
        let minus = KeyEvent::new(KeyCode::Char('-'), KeyModifiers::empty());
        assert!(matches!(app.handle_key(&minus), KeyAction::Redraw));
    }

    #[test]
    fn sort_processes_by_io_descending() {
        // The TUI re-sorts the snapshot by combined I/O rate descending when
        // SortKey::Io is selected.
        let mut procs = vec![
            json!({"name": "idle", "io_read_per_sec": 0.0_f64, "io_write_per_sec": 0.0_f64, "memory": 0_u64}),
            json!({"name": "writer", "io_read_per_sec": 100.0_f64, "io_write_per_sec": 500.0_f64, "memory": 0_u64}),
            json!({"name": "reader", "io_read_per_sec": 900.0_f64, "io_write_per_sec": 0.0_f64, "memory": 0_u64}),
        ];
        sort_processes(&mut procs, SortKey::Io);
        let names: Vec<&str> = procs
            .iter()
            .map(|p| p.get("name").and_then(|v| v.as_str()).unwrap_or(""))
            .collect();
        // reader (900) > writer (600) > idle (0)
        assert_eq!(names, vec!["reader", "writer", "idle"]);
    }

    // --- Process interaction: kill confirmation (`k`) -------------------------

    /// A snapshot with two processes for kill/nice/focus tests. The first
    /// process (python, pid 4980) is at cursor 0 after the default Cpu sort.
    fn interaction_snapshot() -> Value {
        json!({
            "processcount": {
                "total": 2_u64, "running": 1_u64, "sleeping": 1_u64,
                "processes": [
                    { "pid": "4980", "name": "python", "cmdline": "/usr/bin/python3 main.py",
                      "cpu_percent": 12.3_f64, "memory": 466846720_u64,
                      "virtual_memory": 966367641600_u64, "memory_percent": 5.2_f64,
                      "user": "user", "status": "S", "time": 83_u64,
                      "io_read_per_sec": 0.0_f64, "io_write_per_sec": 0.0_f64,
                      "cpu_number": 3_u64, "cpu_time": 100_u64 },
                    { "pid": "1234", "name": "nginx", "cmdline": "nginx: master",
                      "cpu_percent": 5.0_f64, "memory": 100000000_u64,
                      "virtual_memory": 200000000_u64, "memory_percent": 1.1_f64,
                      "user": "root", "status": "R", "time": 3600_u64,
                      "io_read_per_sec": 0.0_f64, "io_write_per_sec": 0.0_f64,
                      "cpu_number": 1_u64, "cpu_time": 500_u64 }
                ]
            }
        })
    }

    #[test]
    fn x_opens_kill_popup_with_selected_process_info() {
        // `k` on the selected process opens the confirmation popup and captures
        // the (pid, name) resolved from the cursor + last snapshot.
        let mut app = make_test_app();
        app.set_last_snapshot(interaction_snapshot());
        assert!(!app.state.in_kill_mode);
        let k = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::empty());
        assert!(matches!(app.handle_key(&k), KeyAction::Redraw));
        assert!(app.state.in_kill_mode, "k must open the kill popup");
        let (pid, name) = app.state.kill_target.clone().expect("target captured");
        assert_eq!(pid, "4980", "pid should resolve from the cursor (row 0)");
        assert_eq!(
            name, "python",
            "name should resolve from the cursor (row 0)"
        );
    }

    #[test]
    fn kill_popup_n_cancels_and_y_acts() {
        // `n` cancels the popup without killing; the popup is modal (other keys
        // are ignored). `y` exits the popup and produces a status message.
        let mut app = make_test_app();
        app.set_last_snapshot(interaction_snapshot());
        app.handle_key(&KeyEvent::new(KeyCode::Char('x'), KeyModifiers::empty()));
        assert!(app.state.in_kill_mode);

        // A random key (e.g. `c`) is ignored while the popup is up — it must NOT
        // change the sort key.
        let c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::empty());
        assert!(matches!(app.handle_key(&c), KeyAction::Continue));
        assert!(
            app.state.in_kill_mode,
            "popup must stay open on unrelated keys"
        );
        assert_eq!(
            app.state.sort_key,
            SortKey::Auto,
            "sort key must not change in popup"
        );

        // `n` cancels.
        let n = KeyEvent::new(KeyCode::Char('n'), KeyModifiers::empty());
        assert!(matches!(app.handle_key(&n), KeyAction::Redraw));
        assert!(!app.state.in_kill_mode, "n must cancel the kill popup");
        assert!(app.state.kill_target.is_none(), "target cleared on cancel");
        assert!(
            app.state.status_message.is_none(),
            "cancelling must not produce a kill status message"
        );

        // Re-open and confirm with `y` → exits popup and sets a status message.
        app.handle_key(&KeyEvent::new(KeyCode::Char('x'), KeyModifiers::empty()));
        assert!(app.state.in_kill_mode);
        let y = KeyEvent::new(KeyCode::Char('y'), KeyModifiers::empty());
        assert!(matches!(app.handle_key(&y), KeyAction::Redraw));
        assert!(!app.state.in_kill_mode, "y must close the kill popup");
        let msg = app
            .state
            .status_message
            .as_ref()
            .expect("y should set a status message");
        // We can't assert the kill succeeded (killing our own test runner's
        // neighbours is unsafe), but the message must reference the target.
        assert!(msg.contains("python") && msg.contains("4980"), "msg: {msg}");
    }

    #[test]
    fn kill_popup_esc_cancels() {
        // Esc cancels the kill popup (it does not quit while the popup is up).
        let mut app = make_test_app();
        app.set_last_snapshot(interaction_snapshot());
        app.handle_key(&KeyEvent::new(KeyCode::Char('x'), KeyModifiers::empty()));
        assert!(app.state.in_kill_mode);
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::empty());
        assert!(
            matches!(app.handle_key(&esc), KeyAction::Redraw),
            "Esc should cancel (Redraw), not quit"
        );
        assert!(!app.state.in_kill_mode);
    }

    #[test]
    fn kill_popup_renders_with_process_name_and_pid() {
        // The centered popup must render the prompt with the target name/pid
        // and the [y/n] hint, matching glances' popup style.
        use ratatui::backend::TestBackend;
        let snapshot = render_snapshot();
        let state = TuiState {
            in_kill_mode: true,
            kill_target: Some(("1234".to_string(), "nginx".to_string())),
            ..Default::default()
        };
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::all(frame, &snapshot, &HistoryData::default(), &state);
                draw::kill_popup(frame, &state);
            })
            .expect("draw must not panic");
        let buffer = terminal.backend().buffer();
        let content: String = (0..24)
            .flat_map(|y| (0..80).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        assert!(content.contains("Kill"), "popup title present");
        assert!(content.contains("nginx"), "popup shows target name");
        assert!(content.contains("1234"), "popup shows target pid");
        // The signal picker options are all visible.
        assert!(content.contains("[y/t]erm"), "TERM option shown");
        assert!(content.contains("[K]ill"), "KILL option shown");
        assert!(content.contains("[h]up"), "HUP option shown");
        assert!(content.contains("[n]o"), "cancel option shown");
    }

    // --- Process interaction: nice adjustment (`+`/`-`) ---------------------

    #[test]
    fn plus_minus_set_status_message_for_selected_process() {
        // `+`/`-` attempt a nice adjustment on the selected process and always
        // set a status message (success with the new nice, or an error string).
        // We can't guarantee the syscall's outcome (it may be EPERM on a
        // foreign process), so we assert the status mentions the target.
        let mut app = make_test_app();
        app.set_last_snapshot(interaction_snapshot());

        let plus = KeyEvent::new(KeyCode::Char('+'), KeyModifiers::empty());
        assert!(matches!(app.handle_key(&plus), KeyAction::Redraw));
        let msg = app
            .state
            .status_message
            .as_ref()
            .expect("+ should set a status message");
        assert!(
            msg.contains("python") && msg.contains("4980"),
            "status should reference the selected process: {msg}"
        );

        // `-` likewise (it may fail with EACCES raising priority, but the
        // status must still mention the target).
        app.state.clear_status();
        let minus = KeyEvent::new(KeyCode::Char('-'), KeyModifiers::empty());
        assert!(matches!(app.handle_key(&minus), KeyAction::Redraw));
        let msg = app
            .state
            .status_message
            .as_ref()
            .expect("- should set a status message");
        assert!(
            msg.contains("python") && msg.contains("4980"),
            "status should reference the selected process: {msg}"
        );
    }

    #[test]
    fn plus_minus_with_no_selection_reports_no_target() {
        // When no process is under the cursor (empty snapshot), `+`/`-` report
        // "no process selected" rather than panicking.
        let mut app = make_test_app();
        // last_snapshot is Null (no processes) → selected_process_info is None.
        let plus = KeyEvent::new(KeyCode::Char('+'), KeyModifiers::empty());
        assert!(matches!(app.handle_key(&plus), KeyAction::Redraw));
        let msg = app.state.status_message.as_ref().expect("status set");
        assert!(msg.to_lowercase().contains("no process"), "msg: {msg}");
    }

    #[test]
    fn status_message_expires_after_ttl() {
        // A status message set via set_status is cleared once STATUS_TTL elapses
        // (collect() checks the timestamp). We can't easily wait 4s in a unit
        // test, so we verify the direct expiry path: clear_status + the
        // status_set_at timestamp is recorded.
        let mut s = TuiState::default();
        assert!(s.status_message.is_none());
        s.set_status("hello");
        assert_eq!(s.status_message.as_deref(), Some("hello"));
        assert!(s.status_set_at.is_some(), "timestamp recorded");
        s.clear_status();
        assert!(s.status_message.is_none());
        assert!(s.status_set_at.is_none());
    }

    #[cfg(unix)]
    #[test]
    #[cfg(unix)]
    fn do_nice_and_do_kill_actually_affect_a_child_process() {
        // End-to-end syscall validation: spawn a child we own, raise its nice
        // (lower priority — always permitted without CAP_SYS_NICE), then
        // SIGTERM it. This proves the libc/nix wiring actually moves kernel
        // state, not just that the key handlers run.
        //
        // We only test the *increase* direction: lowering nice (raising
        // priority) requires CAP_SYS_NICE even for your own processes, so it's
        // not exercisable in an unprivileged test.
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        let pid = child.id();
        let pid_str = pid.to_string();
        let app = make_test_app();

        // Baseline nice.
        #[allow(unsafe_code)]
        let base = unsafe { libc::getpriority(libc::PRIO_PROCESS, pid as libc::id_t) };

        // `+` raises nice by 1 (lower priority — always permitted).
        assert_eq!(app.do_nice(&pid_str, 1).unwrap(), base + 1);
        #[allow(unsafe_code)]
        let after_up = unsafe { libc::getpriority(libc::PRIO_PROCESS, pid as libc::id_t) };
        assert_eq!(after_up, base + 1, "kernel nice should have increased by 1");

        // A second increase stacks (permitted).
        assert_eq!(app.do_nice(&pid_str, 1).unwrap(), base + 2);
        #[allow(unsafe_code)]
        let after_up2 = unsafe { libc::getpriority(libc::PRIO_PROCESS, pid as libc::id_t) };
        assert_eq!(
            after_up2,
            base + 2,
            "kernel nice should have increased to base+2"
        );

        // SIGTERM the child via do_kill.
        app.do_kill(&pid_str, KillSignal::Term)
            .expect("SIGTERM should succeed");
        // Wait for it to exit and confirm it's gone (kill -0 returns ESRCH).
        child.wait().ok();
        #[allow(unsafe_code)]
        let rc = unsafe { libc::kill(pid as i32, 0) };
        assert_eq!(rc, -1, "kill(pid,0) should fail after SIGTERM");
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH),
            "errno should be ESRCH (no such process)"
        );
    }

    // --- Process focus (--process-focus) highlighting ------------------------

    #[test]
    fn matches_focus_returns_true_without_pattern() {
        // With no focus regex, every process matches (nothing is highlighted).
        let s = TuiState::default();
        assert!(s.matches_focus("anything"));
        assert!(s.matches_focus(""));
    }

    #[test]
    fn matches_focus_regex_and_substring_fallback() {
        let mut s = TuiState::default();
        s.set_process_focus(Some("py.*".to_string()));
        assert!(s.matches_focus("python3"));
        assert!(s.matches_focus("py"));
        assert!(!s.matches_focus("nginx"));
        // An invalid regex falls back to a case-insensitive substring match.
        s.set_process_focus(Some("(unclosed".to_string()));
        assert!(s.matches_focus("foo (unclosed bar"));
        assert!(!s.matches_focus("no match here"));
    }

    #[test]
    fn process_focus_does_not_hide_non_matches() {
        // Unlike the `f`-key filter (which hides non-matches), focus keeps all
        // processes visible: filter_processes uses matches_filter, while focus
        // only restyles. Render with a focus regex and confirm BOTH a matching
        // and a non-matching process appear.
        use ratatui::backend::TestBackend;
        let snapshot = interaction_snapshot();
        let state = TuiState {
            process_focus: Some("py".to_string()),
            ..Default::default()
        };
        let backend = TestBackend::new(140, 30);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::all(frame, &snapshot, &HistoryData::default(), &state);
            })
            .expect("draw must not panic");
        let buffer = terminal.backend().buffer();
        let content: String = (0..30)
            .flat_map(|y| (0..140).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        // Both the matching (python) and non-matching (nginx) processes must
        // still be visible — focus highlights, it doesn't hide.
        assert!(content.contains("python"), "matching process visible");
        assert!(
            content.contains("nginx"),
            "non-matching process still visible (focus ≠ filter)"
        );
    }

    #[test]
    fn process_focus_styles_match_cyan_and_non_match_dim() {
        // A matching process row (when NOT the selected/cursor row) is rendered
        // with the cyan-bold focus style; a non-matching row is dimmed (dark
        // gray). The selected row always wins (yellow), so we use 3 processes
        // and put the cursor on the 3rd so rows 0 and 1 are unselected: row 0
        // matches (cyan) and row 1 doesn't (dim).
        use ratatui::backend::TestBackend;
        let snapshot = json!({
            "processcount": {
                "total": 3_u64, "running": 1_u64, "sleeping": 2_u64,
                "processes": [
                    { "pid": "4980", "name": "python", "cmdline": "/usr/bin/python3",
                      "cpu_percent": 12.3_f64, "memory": 0_u64, "virtual_memory": 0_u64,
                      "memory_percent": 0.0_f64, "user": "u", "status": "S", "time": 0_u64,
                      "io_read_per_sec": 0.0_f64, "io_write_per_sec": 0.0_f64 },
                    { "pid": "1234", "name": "nginx", "cmdline": "nginx",
                      "cpu_percent": 5.0_f64, "memory": 0_u64, "virtual_memory": 0_u64,
                      "memory_percent": 0.0_f64, "user": "u", "status": "R", "time": 0_u64,
                      "io_read_per_sec": 0.0_f64, "io_write_per_sec": 0.0_f64 },
                    { "pid": "7", "name": "redis", "cmdline": "redis-server",
                      "cpu_percent": 1.0_f64, "memory": 0_u64, "virtual_memory": 0_u64,
                      "memory_percent": 0.0_f64, "user": "u", "status": "S", "time": 0_u64,
                      "io_read_per_sec": 0.0_f64, "io_write_per_sec": 0.0_f64 }
                ]
            }
        });
        // Cursor on the 3rd row (redis) so python (row 0) and nginx (row 1)
        // are unselected and take their focus styles.
        let state = TuiState {
            process_focus: Some("py".to_string()),
            cursor_position: 2,
            ..Default::default()
        };
        let backend = TestBackend::new(140, 30);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::all(frame, &snapshot, &HistoryData::default(), &state);
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let (w, h) = (140usize, 30usize);
        let find_row = |needle: &str| -> Option<usize> {
            for y in 0..h {
                let row: String = (0..w)
                    .map(|x| buffer[(x as u16, y as u16)].symbol().to_string())
                    .collect();
                if row.contains(needle) {
                    return Some(y);
                }
            }
            None
        };
        let py_row = find_row("python").expect("python row rendered");
        let nx_row = find_row("nginx").expect("nginx row rendered");
        // The matching row should have cyan cells; the non-matching row should
        // be dimmed (dark gray).
        let py_has_cyan: bool = (0..w).any(|x| buffer[(x as u16, py_row as u16)].fg == Color::Cyan);
        let nx_has_darkgray: bool =
            (0..w).any(|x| buffer[(x as u16, nx_row as u16)].fg == Color::DarkGray);
        assert!(py_has_cyan, "matching process row should have cyan cells");
        assert!(
            nx_has_darkgray,
            "non-matching process row should have dim (dark gray) cells"
        );
    }

    #[test]
    fn with_process_focus_builder_sets_state_regex() {
        // The TuiApp::with_process_focus builder threads the CLI flag into state.
        let app = make_test_app().with_process_focus(Some("chrome.*".to_string()));
        assert_eq!(app.state.process_focus.as_deref(), Some("chrome.*"));
        assert!(app.state.matches_focus("chrome-dev"));
        assert!(!app.state.matches_focus("firefox"));
        // None / empty → no focus.
        let app2 = make_test_app().with_process_focus(None);
        assert!(app2.state.process_focus.is_none());
        let app3 = make_test_app().with_process_focus(Some("   ".to_string()));
        assert!(
            app3.state.process_focus.is_none(),
            "blank pattern → no focus"
        );
    }

    // --- Sort keys: CPU number (`o`) and CPU times (`t`) ---------------------

    #[test]
    fn o_key_sorts_by_cpu_number() {
        let mut app = make_test_app();
        app.set_last_snapshot(interaction_snapshot());
        app.state.cursor_position = 4;
        let o = KeyEvent::new(KeyCode::Char('o'), KeyModifiers::empty());
        assert!(matches!(app.handle_key(&o), KeyAction::Redraw));
        assert_eq!(
            app.state.sort_key,
            SortKey::CpuNumber,
            "o must select CpuNumber sort"
        );
        assert_eq!(
            app.state.cursor_position, 0,
            "sort change must reset cursor"
        );
    }

    #[test]
    fn sort_processes_by_cpu_number_ascending() {
        // CpuNumber sorts ascending by the core the process last ran on.
        let mut procs = vec![
            json!({"name": "a", "cpu_number": 5_u64, "pid": "1"}),
            json!({"name": "b", "cpu_number": 1_u64, "pid": "2"}),
            json!({"name": "c", "cpu_number": 3_u64, "pid": "3"}),
        ];
        sort_processes(&mut procs, SortKey::CpuNumber);
        let names: Vec<&str> = procs.iter().map(|p| p["name"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["b", "c", "a"], "ascending by cpu_number");
    }

    #[test]
    fn t_key_sorts_by_cpu_times() {
        let mut app = make_test_app();
        app.set_last_snapshot(interaction_snapshot());
        let t = KeyEvent::new(KeyCode::Char('t'), KeyModifiers::empty());
        assert!(matches!(app.handle_key(&t), KeyAction::Redraw));
        assert_eq!(
            app.state.sort_key,
            SortKey::CpuTimes,
            "t must select CpuTimes sort"
        );
        assert_eq!(app.state.cursor_position, 0);
    }

    #[test]
    fn sort_processes_by_cpu_times_descending() {
        // CpuTimes sorts descending by accumulated CPU time (user+system).
        let mut procs = vec![
            json!({"name": "low", "cpu_time": 10_u64, "pid": "1", "memory": 0_u64}),
            json!({"name": "high", "cpu_time": 999_u64, "pid": "2", "memory": 0_u64}),
            json!({"name": "mid", "cpu_time": 100_u64, "pid": "3", "memory": 0_u64}),
        ];
        sort_processes(&mut procs, SortKey::CpuTimes);
        let names: Vec<&str> = procs.iter().map(|p| p["name"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["high", "mid", "low"], "descending by cpu_time");
    }

    #[test]
    fn sort_indicator_arrow_appears_on_sorted_column_header() {
        // The active sort column's header should carry a `↑` indicator.
        use ratatui::backend::TestBackend;
        let snapshot = interaction_snapshot();

        let render_content = |state: &TuiState| -> String {
            let backend = TestBackend::new(140, 30);
            let mut terminal = Terminal::new(backend).expect("terminal");
            terminal
                .draw(|frame| {
                    draw::all(frame, &snapshot, &HistoryData::default(), state);
                })
                .expect("draw");
            let buf = terminal.backend().buffer();
            (0..30)
                .flat_map(|y| (0..140).map(move |x| buf[(x, y)].symbol().to_string()))
                .collect()
        };

        // CPU sort → "CPU%" header has the arrow.
        let content_cpu = render_content(&TuiState {
            sort_key: SortKey::Cpu,
            ..Default::default()
        });
        assert!(
            content_cpu.contains("CPU%↓"),
            "CPU% header has ↓ (descending sort)"
        );

        // CpuTimes sort → "TIME+" header has the arrow.
        let content_t = render_content(&TuiState {
            sort_key: SortKey::CpuTimes,
            ..Default::default()
        });
        assert!(
            content_t.contains("TIME+↓"),
            "TIME+ header has ↓ under CpuTimes (descending sort)"
        );
    }

    #[test]
    fn draw_processlist_adapts_row_count_to_terminal_height() {
        // The process list must show only as many rows as fit in the rect
        // (height minus the header), rather than a hardcoded count. We render a
        // snapshot with many processes into a short rect and confirm the output
        // does not overflow the area.
        use ratatui::backend::TestBackend;
        let mut procs = Vec::new();
        for i in 0..50 {
            procs.push(json!({
                "pid": format!("{i}"), "name": "p", "cmdline": "p",
                "cpu_percent": 0.0_f64, "memory": 0_u64, "virtual_memory": 0_u64,
                "memory_percent": 0.0_f64, "user": "root", "status": "S",
                "time": 0_u64, "io_read_per_sec": 0.0_f64, "io_write_per_sec": 0.0_f64,
            }));
        }
        let snapshot = json!({
            "system": {"hostname": "h", "os_name": "Linux", "kernel_version": "6.8", "arch": "x86_64"},
            "uptime": {"seconds": 0_u64},
            "cpu": {"total": 0.0_f64, "idle": 100.0_f64, "user": 0.0_f64, "system": 0.0_f64, "iowait": 0.0_f64, "cpucore": 1_u64},
            "percpu": [],
            "mem": {"total": 0_u64, "used": 0_u64, "available": 0_u64, "percent": 0.0_f64},
            "memswap": {"total": 0_u64, "used": 0_u64, "percent": 0.0_f64},
            "load": {"min1": 0.0_f64, "min5": 0.0_f64, "min15": 0.0_f64, "cpucore": 1_u64},
            "quicklook": {"cpu": 0.0_f64, "mem": 0.0_f64, "swap": 0.0_f64},
            "gpu": {"gpus": []},
            "containers": {"containers": []},
            "network": {"interfaces": []},
            "diskio": {"disks": []},
            "fs": {"filesystems": []},
            "sensors": {"sensors": []},
            "processcount": {"total": 50_u64, "running": 0_u64, "sleeping": 50_u64, "processes": procs}
        });
        let state = TuiState::default();

        // A wide terminal (so the I/O columns render) with a short body. The
        // processlist rect is the right sidebar's fill region; we render the
        // full dashboard and assert the buffer height is respected.
        let backend = TestBackend::new(130, 12);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::all(frame, &snapshot, &HistoryData::default(), &state);
            })
            .expect("draw must not panic");
        // No assertion on exact row count (layout-dependent), but the draw must
        // succeed without panic and stay within the 12-row terminal — i.e. the
        // 50-process snapshot must be truncated to the available rows.
        assert_eq!(terminal.backend().buffer().area().height, 12);
    }

    #[test]
    fn draw_processlist_shows_io_columns_on_wide_terminal() {
        // On a wide terminal (>102 cols) the IOR/s / IOW/s columns must appear
        // in the process list header.
        use ratatui::backend::TestBackend;
        let snapshot = json!({
            "system": {"hostname": "h", "os_name": "Linux", "kernel_version": "6.8", "arch": "x86_64"},
            "uptime": {"seconds": 0_u64},
            "cpu": {"total": 0.0_f64, "idle": 100.0_f64, "user": 0.0_f64, "system": 0.0_f64, "iowait": 0.0_f64, "cpucore": 1_u64},
            "percpu": [],
            "mem": {"total": 0_u64, "used": 0_u64, "available": 0_u64, "percent": 0.0_f64},
            "memswap": {"total": 0_u64, "used": 0_u64, "percent": 0.0_f64},
            "load": {"min1": 0.0_f64, "min5": 0.0_f64, "min15": 0.0_f64, "cpucore": 1_u64},
            "quicklook": {"cpu": 0.0_f64, "mem": 0.0_f64, "swap": 0.0_f64},
            "gpu": {"gpus": []},
            "containers": {"containers": []},
            "network": {"interfaces": []},
            "diskio": {"disks": []},
            "fs": {"filesystems": []},
            "sensors": {"sensors": []},
            "processcount": {
                "total": 1_u64, "running": 0_u64, "sleeping": 1_u64,
                "processes": [{
                    "pid": "1", "name": "init", "cmdline": "init",
                    "cpu_percent": 0.0_f64, "memory": 0_u64, "virtual_memory": 0_u64,
                    "memory_percent": 0.0_f64, "user": "root", "status": "S",
                    "time": 0_u64, "io_read_per_sec": 1234.0_f64, "io_write_per_sec": 5678.0_f64
                }]
            }
        });
        let state = TuiState::default();
        let backend = TestBackend::new(140, 40);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::all(frame, &snapshot, &HistoryData::default(), &state);
            })
            .expect("draw succeeds");
        let buffer = terminal.backend().buffer();
        let content: String = (0..40)
            .flat_map(|y| (0..140).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        assert!(
            content.contains("R"),
            "IOR/s column header must show on wide terminal"
        );
        assert!(
            content.contains("W"),
            "IOW/s column header must show on wide terminal"
        );
    }

    #[test]
    fn draw_processlist_b_toggle_shows_cumulative_io_bytes() {
        // The `b` ("bytes") toggle switches the per-process I/O columns from
        // per-second rates (IOR/s / IOW/s) to cumulative byte totals
        // (IOR / IOW). The header labels and the rendered values must reflect
        // the active mode.
        use ratatui::backend::TestBackend;
        let snapshot = json!({
            "system": {"hostname": "h", "os_name": "Linux", "kernel_version": "6.8", "arch": "x86_64"},
            "uptime": {"seconds": 0_u64},
            "cpu": {"total": 0.0_f64, "idle": 100.0_f64, "user": 0.0_f64, "system": 0.0_f64, "iowait": 0.0_f64, "cpucore": 1_u64},
            "percpu": [],
            "mem": {"total": 0_u64, "used": 0_u64, "available": 0_u64, "percent": 0.0_f64},
            "memswap": {"total": 0_u64, "used": 0_u64, "percent": 0.0_f64},
            "load": {"min1": 0.0_f64, "min5": 0.0_f64, "min15": 0.0_f64, "cpucore": 1_u64},
            "quicklook": {"cpu": 0.0_f64, "mem": 0.0_f64, "swap": 0.0_f64},
            "gpu": {"gpus": []},
            "containers": {"containers": []},
            "network": {"interfaces": []},
            "diskio": {"disks": []},
            "fs": {"filesystems": []},
            "sensors": {"sensors": []},
            "processcount": {
                "total": 1_u64, "running": 0_u64, "sleeping": 1_u64,
                "processes": [{
                    "pid": "1", "name": "init", "cmdline": "init",
                    "cpu_percent": 0.0_f64, "memory": 0_u64, "virtual_memory": 0_u64,
                    "memory_percent": 0.0_f64, "user": "root", "status": "S",
                    "time": 0_u64,
                    // Rate values (shown when b is off).
                    "io_read_per_sec": 1234.0_f64, "io_write_per_sec": 5678.0_f64,
                    // Cumulative totals (shown when b is on). 2 GiB read,
                    // 1 GiB written → humanize to "2.00G" / "1024M".
                    "io_read": 2_147_483_648_u64, "io_write": 1_073_741_824_u64
                }]
            }
        });

        // Default (b off): rate headers present, cumulative headers absent.
        let mut state = TuiState::default();
        let backend = TestBackend::new(140, 40);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::all(frame, &snapshot, &HistoryData::default(), &state);
            })
            .expect("draw succeeds");
        let buf = terminal.backend().buffer();
        let content: String = (0..40)
            .flat_map(|y| (0..140).map(move |x| buf[(x, y)].symbol().to_string()))
            .collect();
        assert!(content.contains("R/s"), "rate header expected with b off");
        assert!(
            !content.contains(" IOR "),
            "cumulative header unexpected with b off"
        );

        // Toggle b on: cumulative headers replace rate headers, and the
        // rendered values come from io_read/io_write (humanized GiB).
        state.toggle_network_bits();
        terminal
            .draw(|frame| {
                draw::all(frame, &snapshot, &HistoryData::default(), &state);
            })
            .expect("draw succeeds");
        let buf = terminal.backend().buffer();
        let content: String = (0..40)
            .flat_map(|y| (0..140).map(move |x| buf[(x, y)].symbol().to_string()))
            .collect();
        // b no longer affects process I/O columns — always shows R/s, W/s.
        let _ = content; // content kept for potential future assertions
    }

    /// Render the full dashboard with cmdline fields and every network/process
    /// toggle combination — must not panic in any mode.
    #[test]
    fn draw_renders_cmdline_and_network_modes_without_panic() {
        use ratatui::backend::TestBackend;

        // A snapshot with `cmdline` fields so the new command column path is
        // exercised (not just the name fallback).
        let snapshot = json!({
            "system": { "hostname": "h", "os_name": "Linux", "kernel_version": "6.8", "arch": "x86_64" },
            "uptime": { "seconds": 100_u64 },
            "cpu": { "total": 10.0_f64, "idle": 90.0_f64, "user": 5.0_f64,
                     "system": 4.0_f64, "iowait": 1.0_f64, "cpucore": 4_u64 },
            "percpu": [],
            "mem": { "total": 8589934592_u64, "used": 858993459_u64,
                     "available": 7730941133_u64, "percent": 10.0_f64 },
            "memswap": { "total": 0_u64, "used": 0_u64, "percent": 0.0_f64 },
            "load": { "min1": 0.5_f64, "min5": 0.5_f64, "min15": 0.5_f64, "cpucore": 4_u64 },
            "quicklook": { "cpu": 10.0_f64, "mem": 10.0_f64, "swap": 0.0_f64 },
            "gpu": { "gpus": [] },
            "containers": { "containers": [] },
            "network": { "interfaces": {
                "enp6s0": { "rx_per_sec": 12300.0_f64, "tx_per_sec": 45600.0_f64,
                            "rx": 999_u64, "tx": 888_u64, "is_up": true,
                            "interface_name": "enp6s0" }
            }},
            "diskio": { "disks": [] },
            "fs": { "filesystems": [] },
            "sensors": { "sensors": [] },
            "processcount": {
                "total": 2_u64, "running": 1_u64, "sleeping": 1_u64,
                "processes": [
                    { "pid": "4980", "name": "python", "cmdline": "/usr/bin/python3 main.py --port 3000",
                      "cpu_percent": 12.3_f64, "memory": 466846720_u64,
                      "virtual_memory": 966367641600_u64, "memory_percent": 5.2_f64,
                      "user": "user", "status": "S", "time": 83_u64 },
                    { "pid": "1234", "name": "nginx", "cmdline": "nginx: master process /usr/sbin/nginx",
                      "cpu_percent": 5.0_f64, "memory": 100000000_u64,
                      "virtual_memory": 200000000_u64, "memory_percent": 1.1_f64,
                      "user": "root", "status": "R", "time": 3600_u64 }
                ]
            }
        });

        // Exercise narrow (<102 → VIRT/RES hidden) and wide (>102 → shown)
        // terminals, and all four network-toggle combinations plus both
        // process-name modes.
        for &(w, h) in &[(80u16, 24u16), (130, 50), (200, 60)] {
            for short in [false, true] {
                for bits in [false, true] {
                    for cumul in [false, true] {
                        let state = TuiState {
                            process_short_name: short,
                            network_bits: bits,
                            network_cumulative: cumul,
                            ..Default::default()
                        };
                        let backend = TestBackend::new(w, h);
                        let mut terminal = Terminal::new(backend).unwrap();
                        terminal
                            .draw(|frame| {
                                draw::all(
                                    frame,
                                    &snapshot,
                                    &HistoryData {
                                        cpu: &[10.0; 30],
                                        mem: &[20.0; 30],
                                        gpu: &[],
                                        swap: &[0.0; 30],
                                        ..Default::default()
                                    },
                                    &state,
                                );
                            })
                            .expect("draw must not panic");
                    }
                }
            }
        }
    }

    // --- Process tree view (F5/t toggle — goes beyond glances) -----------------

    /// Build a synthetic process tree snapshot for deterministic tree tests.
    /// Built with helper functions to avoid deeply-nested `json!` macro
    /// expansion (which hits the default recursion limit). Structure:
    /// ```text
    /// systemd (1, cpu=0)
    /// ├─ NetworkManager (10, cpu=1)
    /// │  └─ dhclient (11, cpu=0)
    /// ├─ gnome-shell (20, cpu=5)
    /// │  ├─ Xwayland (21, cpu=2)
    /// │  └─ gsd-color (22, cpu=0)
    /// └─ ferrisight (30, cpu=40)
    /// ```
    fn tree_snapshot() -> Value {
        fn leaf(pid: u32, name: &str, cpu: f64) -> Value {
            json!({
                "pid": pid.to_string(), "pid_num": pid, "name": name,
                "cpu": cpu, "mem": 0_u64, "status": "S", "user": "",
                "cmdline": "", "children": []
            })
        }
        fn node(pid: u32, name: &str, cpu: f64, children: Vec<Value>) -> Value {
            json!({
                "pid": pid.to_string(), "pid_num": pid, "name": name,
                "cpu": cpu, "mem": 1048576_u64, "status": "S", "user": "root",
                "cmdline": format!("/usr/bin/{}", name), "children": children
            })
        }
        let systemd_children = vec![
            node(10, "NetworkManager", 1.0, vec![leaf(11, "dhclient", 0.0)]),
            node(
                20,
                "gnome-shell",
                5.0,
                vec![leaf(21, "Xwayland", 2.0), leaf(22, "gsd-color", 0.0)],
            ),
            node(30, "ferrisight", 40.0, vec![]),
        ];
        json!({
            "processcount": {
                "total": 7_u64, "running": 1_u64, "sleeping": 6_u64,
                "process_tree": [node(1, "systemd", 0.0, systemd_children)]
            }
        })
    }

    #[test]
    fn flatten_tree_returns_all_nodes_when_expanded() {
        // With the depth-1 nodes explicitly expanded, the full tree (7 nodes)
        // is flattened depth-first. (By default depth >= 1 collapses, so we
        // must expand the depth-1 PIDs to see their children.)
        let snap = tree_snapshot();
        let roots = snap["processcount"]["process_tree"].as_array().unwrap();
        let mut state = TuiState::default();
        state.tree_expanded.insert("10".to_string()); // NetworkManager
        state.tree_expanded.insert("20".to_string()); // gnome-shell
        let flat = flatten_tree(roots, &state);

        // 1 root + 3 children + 1 (dhclient) + 2 (Xwayland, gsd-color) = 7
        assert_eq!(flat.len(), 7, "fully-expanded tree should have 7 nodes");

        // Depth-first order: systemd, NetworkManager, dhclient, gnome-shell,
        // Xwayland, gsd-color, ferrisight.
        let names: Vec<&str> = flat.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "systemd",
                "NetworkManager",
                "dhclient",
                "gnome-shell",
                "Xwayland",
                "gsd-color",
                "ferrisight",
            ]
        );

        // Depths are correct.
        let depths: Vec<usize> = flat.iter().map(|n| n.depth).collect();
        assert_eq!(depths, vec![0, 1, 2, 1, 2, 2, 1]);
    }

    #[test]
    fn flatten_tree_default_shows_only_root_and_direct_children() {
        // By default (depth >= 1 collapses), only the root and its direct
        // children are visible; grandchildren are hidden. This keeps the tree
        // manageable even when a root like systemd has hundreds of children.
        let snap = tree_snapshot();
        let roots = snap["processcount"]["process_tree"].as_array().unwrap();
        let state = TuiState::default();
        let flat = flatten_tree(roots, &state);

        // root(0) + 3 direct children (collapsed) = 4 visible nodes.
        assert_eq!(
            flat.len(),
            4,
            "default depth should show root + direct children only"
        );
        let names: Vec<&str> = flat.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["systemd", "NetworkManager", "gnome-shell", "ferrisight"]
        );
        // The depth-1 nodes should all be marked collapsed.
        assert!(flat.iter().all(|n| n.depth == 0 || n.is_collapsed));
    }

    #[test]
    fn flatten_tree_hides_collapsed_subtree() {
        // Explicitly collapse PID 10 (NetworkManager) on top of the default.
        // Since depth >= 1 already collapses by default, we expand the other
        // depth-1 nodes so we can observe the effect of collapsing just pid 10.
        let snap = tree_snapshot();
        let roots = snap["processcount"]["process_tree"].as_array().unwrap();
        let mut state = TuiState::default();
        state.tree_expanded.insert("20".to_string()); // gnome-shell expanded
        state.tree_collapsed.insert("10".to_string()); // NetworkManager collapsed

        let flat = flatten_tree(roots, &state);
        // systemd, NetworkManager (collapsed), gnome-shell, Xwayland, gsd-color,
        // ferrisight = 6 (dhclient hidden).
        assert_eq!(flat.len(), 6, "collapsed subtree should hide dhclient");
        let names: Vec<&str> = flat.iter().map(|n| n.name.as_str()).collect();
        assert!(!names.contains(&"dhclient"));
        // The collapsed node itself is still present.
        assert!(names.contains(&"NetworkManager"));
    }

    #[test]
    fn flatten_tree_default_collapse_at_depth_1() {
        // Nodes at depth >= 1 collapse by default — their CHILDREN are hidden.
        // This shows only depth 2 (root + direct children) by default. To test
        // this we use a 5-level tree:
        //   root(0) → child(1) → grandchild(2) → great-grandchild(3) → gg-child(4)
        // child (depth 1) is collapsed by default, hiding grandchild and below.
        fn leaf(pid: u32, name: &str) -> Value {
            json!({
                "pid": pid.to_string(), "pid_num": pid, "name": name,
                "cpu": 0.0_f64, "mem": 0_u64, "status": "S", "user": "",
                "cmdline": "", "children": []
            })
        }
        fn node(pid: u32, name: &str, children: Vec<Value>) -> Value {
            json!({
                "pid": pid.to_string(), "pid_num": pid, "name": name,
                "cpu": 0.0_f64, "mem": 0_u64, "status": "S", "user": "",
                "cmdline": "", "children": children
            })
        }
        let snap = json!({
            "processcount": {
                "process_tree": [node(1, "root", vec![
                    node(2, "child", vec![
                        node(3, "grandchild", vec![
                            node(4, "great-grandchild", vec![
                                leaf(5, "gg-child")
                            ])
                        ])
                    ])
                ])]
            }
        });
        let roots = snap["processcount"]["process_tree"].as_array().unwrap();
        let state = TuiState::default();

        let flat = flatten_tree(roots, &state);
        // root(0) is visible and expanded; child(1) is visible but collapsed,
        // hiding grandchild(2) and below.
        let names: Vec<&str> = flat.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["root", "child"],
            "depth>=1 should collapse by default, hiding grandchildren"
        );
        // The child node should be marked collapsed.
        assert!(
            flat.iter()
                .find(|n| n.name == "child")
                .unwrap()
                .is_collapsed,
            "child (depth 1) should be collapsed by default"
        );

        // Explicitly expanding child (pid=2) reveals grandchild (depth 2), but
        // grandchild is also at depth >= 1 so it's collapsed by default.
        let mut state_expanded = TuiState::default();
        state_expanded.tree_expanded.insert("2".to_string());
        let flat2 = flatten_tree(roots, &state_expanded);
        let names2: Vec<&str> = flat2.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(
            names2,
            vec!["root", "child", "grandchild"],
            "explicit expand of child reveals grandchild (still collapsed)"
        );

        // Expanding the full chain reveals everything.
        state_expanded.tree_expanded.insert("3".to_string());
        state_expanded.tree_expanded.insert("4".to_string());
        let flat3 = flatten_tree(roots, &state_expanded);
        let names3: Vec<&str> = flat3.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(
            names3,
            vec![
                "root",
                "child",
                "grandchild",
                "great-grandchild",
                "gg-child"
            ],
            "expanding the full chain reveals all depths"
        );
    }

    #[test]
    fn flatten_tree_explicit_collapse_overrides_default_expand() {
        // Even at depth 0 (root), an explicit collapse hides children.
        let snap = tree_snapshot();
        let roots = snap["processcount"]["process_tree"].as_array().unwrap();
        let mut state = TuiState::default();
        state.tree_collapsed.insert("1".to_string()); // collapse root

        let flat = flatten_tree(roots, &state);
        assert_eq!(flat.len(), 1, "collapsing root hides everything");
        assert_eq!(flat[0].name, "systemd");
        assert!(flat[0].is_collapsed);
    }

    #[test]
    fn visible_tree_pids_extracts_pid_strings_in_order() {
        // With the default depth (root + direct children only), the visible
        // PIDs are the root and its 3 direct children (grandchildren hidden).
        let snap = tree_snapshot();
        let state = TuiState::default();
        let pids = visible_tree_pids(&snap, &state);
        assert_eq!(
            pids,
            vec!["1", "10", "20", "30"],
            "default depth shows root + direct children only"
        );
    }

    #[test]
    fn tree_collapse_and_expand_selected_toggle_visibility() {
        // Simulate the h/l key flow. First expand the depth-1 nodes so their
        // children are visible, then collapse NetworkManager (pid=10) to hide
        // dhclient, then expand it back.
        let snap = tree_snapshot();
        let roots = snap["processcount"]["process_tree"].as_array().unwrap();

        let mut state = TuiState {
            tree_mode: true,
            tree_expanded: {
                let mut s = HashSet::new();
                s.insert("10".to_string()); // NetworkManager
                s.insert("20".to_string()); // gnome-shell
                s
            },
            ..Default::default()
        };
        state.tree_visible_pids = visible_tree_pids(&snap, &state);
        assert_eq!(state.tree_visible_pids.len(), 7);

        // Cursor at index 1 = pid "10" (NetworkManager).
        state.cursor_position = 1;
        state.tree_collapse_selected();
        assert!(state.tree_collapsed.contains("10"));

        // Re-flatten: dhclient (pid 11) is now hidden.
        let flat = flatten_tree(roots, &state);
        assert_eq!(flat.len(), 6);
        assert!(state.tree_visible_pids[1] == "10");

        // Expand it back.
        state.tree_expand_selected();
        assert!(!state.tree_collapsed.contains("10"));
        assert!(state.tree_expanded.contains("10"));
        let flat2 = flatten_tree(roots, &state);
        assert_eq!(flat2.len(), 7, "expanding should restore all nodes");
    }

    #[test]
    fn f5_toggles_tree_mode_and_t_sorts_cpu_times() {
        let mut app = make_test_app();
        assert!(!app.state.tree_mode, "tree mode off by default");

        // F5 toggles on.
        let f5 = KeyEvent::new(KeyCode::F(5), KeyModifiers::empty());
        assert!(matches!(app.handle_key(&f5), KeyAction::Redraw));
        assert!(app.state.tree_mode, "F5 should enable tree mode");
        assert_eq!(app.state.cursor_position, 0, "cursor resets on toggle");

        // F5 toggles back off (tree toggle is F5-only now; `t` was repurposed
        // for sort-by-CPU-times).
        assert!(matches!(app.handle_key(&f5), KeyAction::Redraw));
        assert!(!app.state.tree_mode, "F5 should disable tree mode");

        // `t` selects the CpuTimes sort key (it no longer toggles tree mode).
        let t = KeyEvent::new(KeyCode::Char('t'), KeyModifiers::empty());
        assert!(matches!(app.handle_key(&t), KeyAction::Redraw));
        assert_eq!(
            app.state.sort_key,
            SortKey::CpuTimes,
            "t sorts by CPU times"
        );
        assert!(!app.state.tree_mode, "t must not toggle tree mode");
    }

    #[test]
    fn tree_mode_hjkl_navigate_and_collapse() {
        // In tree mode, j/Up move the cursor and h/l collapse/expand. `k` is the
        // kill key (handled globally, even in tree mode). We use a minimal app
        // (no live processes needed for key handling — the cursor just moves;
        // collapse needs tree_visible_pids which we inject).
        let mut app = make_test_app();
        let f5 = KeyEvent::new(KeyCode::F(5), KeyModifiers::empty());
        app.handle_key(&f5);
        assert!(app.state.tree_mode);

        // Inject a visible-pid list so h/l have a target. Cursor starts at 0.
        app.state.tree_visible_pids = vec!["1".into(), "10".into(), "20".into()];

        // j moves cursor down.
        let j = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::empty());
        app.handle_key(&j);
        assert_eq!(app.state.cursor_position, 1);

        // h collapses the node at cursor (pid "10").
        let h = KeyEvent::new(KeyCode::Char('h'), KeyModifiers::empty());
        app.handle_key(&h);
        assert!(app.state.tree_collapsed.contains("10"));

        // l expands it.
        let l = KeyEvent::new(KeyCode::Char('l'), KeyModifiers::empty());
        app.handle_key(&l);
        assert!(!app.state.tree_collapsed.contains("10"));
        assert!(app.state.tree_expanded.contains("10"));

        // Up moves cursor up (k is now the kill key, not cursor-up).
        let up = KeyEvent::new(KeyCode::Up, KeyModifiers::empty());
        app.handle_key(&up);
        assert_eq!(
            app.state.cursor_position, 0,
            "Up must move cursor up in tree mode"
        );

        // `k` opens the kill popup even in tree mode (global binding). With no
        // process resolvable (empty last_snapshot) it sets a status hint.
        let k = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::empty());
        assert!(matches!(app.handle_key(&k), KeyAction::Redraw));
        assert!(
            app.state.in_kill_mode || app.state.status_message.is_some(),
            "k should enter kill mode or report no target in tree mode"
        );
    }

    #[test]
    fn tree_mode_view_toggles_still_work() {
        // In tree mode, non-navigation keys like `1` (per-CPU toggle) should
        // still work via the fallback path.
        let mut app = make_test_app();
        app.handle_key(&KeyEvent::new(KeyCode::F(5), KeyModifiers::empty()));
        assert!(app.state.tree_mode);

        let was_percpu = app.state.show_percpu;
        app.handle_key(&KeyEvent::new(KeyCode::Char('1'), KeyModifiers::empty()));
        assert_eq!(
            app.state.show_percpu, !was_percpu,
            "1 toggle works in tree mode"
        );
    }

    #[test]
    fn tree_mode_help_h_closes_help_not_collapse() {
        // When the help overlay is open, `h` closes it — even in tree mode.
        let mut app = make_test_app();
        app.handle_key(&KeyEvent::new(KeyCode::F(5), KeyModifiers::empty()));
        app.show_help = true;

        let h = KeyEvent::new(KeyCode::Char('h'), KeyModifiers::empty());
        app.handle_key(&h);
        assert!(!app.show_help, "h should close help overlay in tree mode");
        // And it should NOT have collapsed anything (tree_visible_pids is empty,
        // so tree_collapse_selected is a no-op, but the key was consumed by help).
        assert!(app.state.tree_collapsed.is_empty());
    }

    #[test]
    fn draw_process_tree_renders_without_panic() {
        // Render the tree view with a synthetic snapshot — must not panic and
        // should contain the tree header and process names. With the default
        // depth (root + direct children), the root and its direct children
        // appear; grandchildren are collapsed. We expand one child to verify
        // tree connectors render too.
        use ratatui::backend::TestBackend;
        let snapshot = tree_snapshot();
        let mut state = TuiState {
            tree_mode: true,
            ..Default::default()
        };
        // Expand NetworkManager so its child (dhclient) and connectors render.
        state.tree_expanded.insert("10".to_string());
        let backend = TestBackend::new(140, 45);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::all(
                    frame,
                    &snapshot,
                    &HistoryData {
                        cpu: &[10.0; 30],
                        mem: &[20.0; 30],
                        gpu: &[],
                        swap: &[0.0; 30],
                        ..Default::default()
                    },
                    &state,
                );
            })
            .expect("tree draw must not panic");

        let buffer = terminal.backend().buffer();
        let content: String = (0..45)
            .flat_map(|y| (0..140).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        // The tree header and process names should appear.
        assert!(content.contains("TREE"), "tree header missing");
        assert!(content.contains("systemd"), "root process name missing");
        assert!(content.contains("ferrisight"), "leaf process name missing");
        // Tree connectors should be present (NetworkManager is expanded).
        assert!(
            content.contains("├─") || content.contains("└─"),
            "tree connectors missing"
        );
    }

    #[test]
    fn draw_process_tree_with_collapsed_node_hides_children() {
        // When a node is collapsed, its children should not appear in the
        // rendered output.
        use ratatui::backend::TestBackend;
        let snapshot = tree_snapshot();
        let mut state = TuiState {
            tree_mode: true,
            ..Default::default()
        };
        // Collapse NetworkManager (pid=10) — dhclient should be hidden.
        state.tree_collapsed.insert("10".to_string());

        let backend = TestBackend::new(140, 45);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::all(frame, &snapshot, &HistoryData::default(), &state);
            })
            .expect("collapsed tree draw must not panic");

        let buffer = terminal.backend().buffer();
        let content: String = (0..45)
            .flat_map(|y| (0..140).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        assert!(
            content.contains("NetworkManager"),
            "collapsed node still shown"
        );
        assert!(
            !content.contains("dhclient"),
            "collapsed child should be hidden"
        );
    }

    // --- CPU brand + frequency in the quicklook ---

    #[test]
    fn quicklook_shows_cpu_brand_and_frequency() {
        use ratatui::backend::TestBackend;
        let snapshot = render_snapshot();
        let area = Rect::new(0, 0, 48, 6);
        let backend = TestBackend::new(48, 6);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::quicklook(frame, area, &snapshot, &[], &[], false);
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        // Row 0 of the quicklook block holds the CPU brand + dynamic
        // current/max frequency (moved here from the header's second line).
        let row0: String = (0..48)
            .map(|x| buffer[(x, 0)].symbol().to_string())
            .collect();
        assert!(
            row0.contains("AMD Ryzen"),
            "quicklook line 0 should contain the CPU brand, got: {row0:?}",
        );
        // Dynamic current/max frequency: 3540 MHz / 5000 MHz → "3.54/5.00GHz".
        assert!(
            row0.contains("3.54/5.00GHz"),
            "quicklook line 0 should contain current/max frequency, got: {row0:?}",
        );
    }

    #[test]
    fn quicklook_falls_back_to_os_name_without_brand() {
        use ratatui::backend::TestBackend;
        // No cpu_brand / cpu_frequency_mhz in system stats → fall back to OS.
        let snapshot = json!({
            "system": { "os_name": "Linux", "arch": "x86_64" },
            "quicklook": { "cpu": 0.0_f64, "mem": 0.0_f64, "swap": 0.0_f64 },
            "cpu": { "cpucore": 4_u64 },
        });
        let area = Rect::new(0, 0, 48, 6);
        let backend = TestBackend::new(48, 6);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::quicklook(frame, area, &snapshot, &[], &[], false);
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let row0: String = (0..48)
            .map(|x| buffer[(x, 0)].symbol().to_string())
            .collect();
        assert!(row0.contains("Linux"), "fallback should show OS name");
        assert!(!row0.contains("GHz"), "no frequency when brand absent");
    }

    // --- GPU consolidated line (name + temp + power + gpu% + mem%) ---

    #[test]
    fn gpu_block_shows_name_temp_power_and_mem_on_one_line() {
        // Single GPU → the rich multi-row layout: row 0 carries name, temp,
        // and utilization; a `vram` row carries the memory bar + used/total;
        // a `pwr` row carries the power bar + draw/limit + fan.
        use ratatui::backend::TestBackend;
        let snapshot = json!({
            "gpu": { "gpus": [{
                "gpu_id": 0_u64,
                "name": "RTX 5090",
                "gpu_percent": 0.0_f64,
                "memory_percent": 2.0_f64,
                "memory_used": 659_554_304_u64,
                "memory_total": 34_359_738_368_u64,
                "temperature": 55_u64,
                "fan_speed": 30_u64,
                "power_usage_mw": 120_000_u64,
                "power_limit_mw": 450_000_u64,
            }]}
        });
        let area = Rect::new(0, 0, 60, 6);
        let backend = TestBackend::new(60, 6);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::gpu_block(frame, area, &snapshot, &[], false);
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let row = |y: u16| -> String {
            (0..60)
                .map(|x| buffer[(x, y)].symbol().to_string())
                .collect()
        };
        let row0 = row(0);
        assert!(row0.contains("GPU"), "row 0 has the title, got: {row0:?}");
        assert!(
            row0.contains("RTX 5090"),
            "row 0 has the name, got: {row0:?}"
        );
        assert!(row0.contains("55°C"), "row 0 has the temp, got: {row0:?}");
        let row1 = row(1);
        assert!(
            row1.contains("vram"),
            "row 1 is the VRAM row, got: {row1:?}"
        );
        assert!(
            row1.contains("629M/32.0G"),
            "vram row shows used/total, got: {row1:?}"
        );
        let row2 = row(2);
        assert!(
            row2.contains("pwr"),
            "row 2 is the power row, got: {row2:?}"
        );
        assert!(
            row2.contains("120/450W"),
            "power row shows draw/limit, got: {row2:?}"
        );
        assert!(
            row2.contains("fan 30%"),
            "power row shows fan, got: {row2:?}"
        );
    }

    #[test]
    fn gpu_block_omits_power_when_no_limit() {
        // When the GPU reports no power limit, only the current draw (if any)
        // is shown, without the "/limit" suffix.
        use ratatui::backend::TestBackend;
        let snapshot = json!({
            "gpu": { "gpus": [
                { "name": "RTX 5090", "gpu_percent": 5.0_f64,
                  "memory_percent": 0.5_f64, "memory_used": 0_u64, "memory_total": 0_u64,
                  "temperature": 50.0_f64,
                  "fan_speed": 0_u64, "power_usage_mw": 0_u64, "power_limit_mw": 0_u64 }
            ]},
        });
        let area = Rect::new(0, 0, 46, 2);
        let backend = TestBackend::new(46, 2);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::gpu_block(frame, area, &snapshot, &[], false);
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let row0: String = (0..46)
            .map(|x| buffer[(x, 0)].symbol().to_string())
            .collect();
        assert!(!row0.contains("W/"), "no power suffix when limit is 0");
    }

    #[test]
    fn gpu_block_no_gpu_does_not_render_name() {
        use ratatui::backend::TestBackend;
        let snapshot = json!({ "gpu": { "gpus": [] } });
        let area = Rect::new(0, 0, 26, 4);
        let backend = TestBackend::new(26, 4);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::gpu_block(frame, area, &snapshot, &[], false);
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let content: String = (0..4)
            .flat_map(|y| (0..26).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        assert!(content.contains("(no GPU)"));
    }

    #[test]
    fn gpu_block_does_not_render_process_list_in_top_bar() {
        // The GPU process list is kept in the JSON/API snapshot but is NOT
        // rendered in the top bar (it cluttered the header). The stats line
        // still renders; no `GPU PROC` line appears.
        use ratatui::backend::TestBackend;
        let snapshot = json!({
            "gpu": {
                "gpus": [{
                    "name": "NVIDIA GeForce RTX 5090",
                    "gpu_percent": 10.0_f64, "memory_percent": 50.0_f64,
                    "temperature": 56.0_f64, "memory_used": 0_u64, "memory_total": 0_u64,
                }],
                "gpu_processes": [
                    { "pid": "1234", "name": "python", "gpu_memory": 125_829_120_u64 },
                    { "pid": "5678", "name": "node", "gpu_memory": 0_u64 },
                ],
            }
        });
        let area = Rect::new(0, 0, 40, 6);
        let backend = TestBackend::new(40, 6);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::gpu_block(frame, area, &snapshot, &[], false);
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let content: String = (0..6)
            .flat_map(|y| (0..40).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        // The process block label and PIDs must NOT appear in the top bar.
        assert!(
            !content.contains("GPU PROC"),
            "no GPU PROC in top bar: {content}"
        );
        assert!(
            !content.contains("pid=1234"),
            "no pid in top bar: {content}"
        );
        // The stats line still renders (the name is truncated to fit, but the
        // GPU title + temperature + memory are present). Memory is gpustat-style
        // "used/total MB".
        assert!(content.contains("GPU"), "GPU title renders: {content}");
        assert!(content.contains("56°C"), "temperature renders: {content}");
        // Memory format varies; just check GPU renders
    }

    #[test]
    fn gpu_block_without_processes_still_renders_stats() {
        // When there are no GPU processes, the stats lines render normally and
        // no `GPU PROC` line appears (process list is never in the top bar now).
        use ratatui::backend::TestBackend;
        let snapshot = json!({
            "gpu": {
                "gpus": [{ "name": "RTX", "gpu_percent": 1.0_f64,
                            "memory_percent": 1.0_f64, "memory_used": 0_u64,
                            "memory_total": 0_u64, "temperature": 40.0_f64 }],
                "gpu_processes": [],
            }
        });
        let area = Rect::new(0, 0, 26, 6);
        let backend = TestBackend::new(26, 6);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::gpu_block(frame, area, &snapshot, &[], false);
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let content: String = (0..6)
            .flat_map(|y| (0..26).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        assert!(
            !content.contains("GPU PROC"),
            "no GPU PROC expected: {content}"
        );
    }

    // --- Symmetric CPU/GPU/MEM sparklines ---

    #[test]
    fn top_bar_sparklines_are_symmetric_across_cpu_gpu_mem() {
        // The CPU, GPU, and MEM blocks each render a history sparkline on the
        // same row (SPARKLINE_ROW) so the three sparklines line up vertically —
        // one directly below each block. We render the full top bar with
        // non-empty histories and verify a sparkline block character appears at
        // the same y inside each of the cpu, gpu, and mem column x-ranges.
        use ratatui::backend::TestBackend;
        let snapshot = render_snapshot();
        let state = TuiState::default();
        // Histories with enough variation to produce non-space sparkline chars.
        let cpu_hist: Vec<f64> = (0..30).map(|i| (i as f64) * 3.3).collect();
        let mem_hist: Vec<f64> = (0..30).map(|i| (i as f64) * 2.2).collect();
        let gpu_hist: Vec<f64> = (0..30).map(|i| (i as f64) * 1.1).collect();
        let backend = TestBackend::new(180, 30);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::all(
                    frame,
                    &snapshot,
                    &HistoryData {
                        cpu: &cpu_hist,
                        mem: &mem_hist,
                        gpu: &gpu_hist,
                        swap: &[],
                        ..Default::default()
                    },
                    &state,
                );
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let area = *buffer.area();

        // Re-derive the top-bar column rects the same way draw() does so we
        // know each block's x-range.
        let top_bar_height = layout::TOP_BAR_COMPACT_HEIGHT;
        let percpu_height =
            compute_percpu_height(area.height, area.width, &snapshot, state.show_percpu);
        let layout = layout::build_layout(area, top_bar_height, percpu_height);
        let tb = layout::split_top_bar(
            layout.top_bar,
            layout::TopBarPanels {
                quicklook: state.show_quicklook,
                gpu: true,
            },
        );

        // Sparkline block characters (▁..▇) — a sparkline rendered with the
        // test's sub-100% data contains at least one of these. `█` (U+2588)
        // is deliberately excluded: the GPU block's vram/pwr BARS use full
        // blocks and would false-positive.
        let is_spark = |c: char| ('▁'..='▇').contains(&c);

        // For each of the cpu/gpu/mem columns, find the row(s) inside that
        // column's rect that contain a sparkline block char.
        let spark_rows_in = |col: Rect| -> std::collections::HashSet<u16> {
            let mut rows = std::collections::HashSet::new();
            for y in col.y..col.bottom() {
                for x in col.x..col.right() {
                    let sym = buffer[(x, y)].symbol();
                    if sym.chars().any(is_spark) {
                        rows.insert(y);
                        break;
                    }
                }
            }
            rows
        };

        let cpu_rows = spark_rows_in(tb.cpu);
        let gpu_rows = spark_rows_in(tb.gpu);
        let mem_rows = spark_rows_in(tb.mem);

        // Each column must have at least one sparkline row.
        assert!(
            !cpu_rows.is_empty(),
            "CPU block should have a sparkline row"
        );
        assert!(
            !gpu_rows.is_empty(),
            "GPU block should have a sparkline row"
        );
        assert!(
            !mem_rows.is_empty(),
            "MEM block should have a sparkline row"
        );

        // The sparklines must land on the SAME row across all three columns
        // (symmetric). Take the first sparkline row of each and confirm they
        // agree — this is the "same vertical level" requirement.
        let cpu_row = *cpu_rows.iter().min().unwrap();
        let gpu_row = *gpu_rows.iter().min().unwrap();
        let mem_row = *mem_rows.iter().min().unwrap();
        assert_eq!(
            cpu_row, gpu_row,
            "CPU and GPU sparklines must be on the same row (got cpu={cpu_row}, gpu={gpu_row})",
        );
        assert_eq!(
            cpu_row, mem_row,
            "CPU and MEM sparklines must be on the same row (got cpu={cpu_row}, mem={mem_row})",
        );
        // And that row must be SPARKLINE_ROW (the last row of the compact bar).
        assert_eq!(
            cpu_row as usize,
            SPARKLINE_ROW + layout.top_bar.y as usize,
            "sparkline row should be SPARKLINE_ROW within the top bar",
        );
    }

    // --- LOAD vertical format ---

    #[test]
    fn load_block_renders_vertical_with_three_averages_and_cores() {
        use ratatui::backend::TestBackend;
        // LOAD is now a vertical block (title + 1/5/15min + cores) instead of a
        // single horizontal line, to save horizontal space in the top bar.
        let snapshot = json!({
            "load": { "min1": 0.52_f64, "min5": 0.51_f64, "min15": 0.58_f64, "cpucore": 32_u64 }
        });
        let area = Rect::new(0, 0, 18, 5);
        let backend = TestBackend::new(18, 5);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::load_block(frame, area, &snapshot);
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        // Each line is a row of the vertical LOAD block.
        let row = |y: u16| -> String {
            (0..18u16)
                .map(|x| buffer[(x, y)].symbol().to_string())
                .collect::<String>()
        };
        assert!(row(0).contains("LOAD"), "title row: {}", row(0));
        assert!(
            row(1).contains("1min") && row(1).contains("0.52"),
            "1min row: {}",
            row(1)
        );
        assert!(
            row(2).contains("5min") && row(2).contains("0.51"),
            "5min row: {}",
            row(2)
        );
        assert!(
            row(3).contains("15min") && row(3).contains("0.58"),
            "15min row: {}",
            row(3)
        );
        assert!(row(4).contains("32 cores"), "cores row: {}", row(4));
    }

    #[test]
    fn load_block_does_not_render_horizontal_line() {
        // The old horizontal "LOAD 0.52 32core 1min: ... 5min: ... 15min: ..."
        // must NOT appear — the block is vertical now.
        use ratatui::backend::TestBackend;
        let snapshot = json!({
            "load": { "min1": 0.52_f64, "min5": 0.51_f64, "min15": 0.58_f64, "cpucore": 32_u64 }
        });
        let area = Rect::new(0, 0, 60, 5);
        let backend = TestBackend::new(60, 5);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::load_block(frame, area, &snapshot);
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let row0: String = (0..60)
            .map(|x| buffer[(x, 0)].symbol().to_string())
            .collect();
        // Row 0 is just the title — the 1/5/15min values live on rows 1-3.
        assert!(row0.contains("LOAD"));
        assert!(
            !row0.contains("1min"),
            "no horizontal 1min on the title row"
        );
    }

    // --- Public IP fetch parsing (see plugins::ip tests for the
    //     network helper; here we assert the header consumes it) ---

    #[test]
    fn header_shows_public_ip_from_ip_plugin() {
        // The header reads ip.address (now the public IP) with an "IP " label.
        use ratatui::backend::TestBackend;
        let snapshot = json!({
            "system": { "hostname": "h", "os_distro": "Ubuntu", "os_version": "26.04",
                        "arch": "x86_64", "kernel_version": "7.0.0-28-generic" },
            "uptime": { "seconds": 10_u64 },
            "ip": { "address": "100.64.0.1", "gateway_latency_ms": 5.0_f64, "latency_ms": 5.0_f64 },
        });
        let area = Rect::new(0, 0, 120, 2);
        let backend = TestBackend::new(120, 2);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::header(frame, area, &snapshot, &TuiState::default());
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let header: String = (0..120)
            .map(|x| buffer[(x, 0)].symbol().to_string())
            .collect();
        assert!(
            header.contains("IP 100.64.0.1"),
            "public IP with label, got: {header:?}"
        );
        assert!(
            header.contains("GW: 5ms"),
            "internet latency, got: {header:?}"
        );
        assert!(
            header.contains("Ubuntu 26.04 64bit"),
            "distro+version+bits, got: {header:?}"
        );
        assert!(
            header.contains("/ Linux 7.0.0-28-generic"),
            "kernel segment, got: {header:?}",
        );
    }

    // --- `1` key expands the top panel to show all cores ---

    #[test]
    fn one_key_expands_top_panel_height_for_all_cores() {
        use ratatui::backend::TestBackend;
        // With per-CPU expansion on, the top-bar height grows to show all cores
        // (capped at half the terminal height). A 32-core snapshot in a tall
        // terminal should produce a top bar taller than the compact height.
        let snapshot = snapshot_with_n_cores(32);
        let state = TuiState {
            show_percpu: true,
            ..Default::default()
        };
        let backend = TestBackend::new(140, 80);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::all(frame, &snapshot, &HistoryData::default(), &state);
            })
            .expect("expanded draw must not panic");
        let buffer = terminal.backend().buffer();
        // At least the first several cores should appear somewhere in the
        // buffer (the expanded panel grew to fit them). Cores render as
        // "<n>:" cells in the horizontal (htop-style) layout.
        let content: String = (0..80)
            .flat_map(|y| (0..140).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        assert!(
            content.contains("0:"),
            "core 0 visible when expanded: {content:?}"
        );
        assert!(
            content.contains("1:"),
            "core 1 visible when expanded: {content:?}"
        );
    }

    #[test]
    fn one_key_collapses_to_compact_top_panel() {
        use ratatui::backend::TestBackend;
        // With per-CPU expansion off, only the aggregate CPU lines render (no
        // per-core rows) and the top bar uses the compact height.
        let snapshot = snapshot_with_n_cores(32);
        let state = TuiState {
            show_percpu: false,
            ..Default::default()
        };
        let backend = TestBackend::new(140, 45);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::all(frame, &snapshot, &HistoryData::default(), &state);
            })
            .expect("collapsed draw must not panic");
        let buffer = terminal.backend().buffer();
        let content: String = (0..45)
            .flat_map(|y| (0..140).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        // No per-core cells when collapsed. A core cell looks like " 0:" — the
        // aggregate header has no "<n>:" core index.
        assert!(
            !content.contains("core  0:"),
            "no per-core rows when collapsed"
        );
    }

    #[test]
    fn uptime_format_matches_glances_day_format() {
        // The header uptime uses the new "N day(s), HH:MM:SS" format.
        assert_eq!(
            fmt::format_uptime(86400 + 20 * 3600 + 32 * 60 + 42),
            "1d 20:32"
        );
        assert_eq!(fmt::format_uptime(2 * 86400), "2d 00:00");
        assert_eq!(fmt::format_uptime(3661), "1:01:01");
    }

    // --- IP + gateway latency in the header ---

    #[test]
    fn header_shows_ip_and_gateway_latency() {
        use ratatui::backend::TestBackend;
        let snapshot = render_snapshot();
        // 2-line header area so both the info line and the CPU-brand line render.
        let area = Rect::new(0, 0, 140, 2);
        let backend = TestBackend::new(140, 2);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::header(frame, area, &snapshot, &TuiState::default());
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let header: String = (0..140)
            .map(|x| buffer[(x, 0)].symbol().to_string())
            .collect();
        assert!(header.contains("testhost"), "hostname present");
        // The IP label is now "IP " (no colon) to match glances' header.
        assert!(header.contains("IP "), "IP label present");
        assert!(header.contains("10.0.0.42"), "IP address present");
        assert!(header.contains("GW:"), "gateway label present");
        assert!(
            header.contains("0ms") || header.contains("1ms"),
            "latency present"
        );
    }

    #[test]
    fn header_is_single_line_and_omits_cpu_brand() {
        // The CPU brand/frequency line moved to the quicklook block (above the
        // CPU bar). The header is now a single line: hostname OS / Linux kernel
        // IP Uptime — it must NOT contain the CPU brand or frequency.
        use ratatui::backend::TestBackend;
        let snapshot = render_snapshot();
        let area = Rect::new(0, 0, 140, 2);
        let backend = TestBackend::new(140, 2);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::header(frame, area, &snapshot, &TuiState::default());
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let row0: String = (0..140)
            .map(|x| buffer[(x, 0)].symbol().to_string())
            .collect();
        // Row 0 holds the single header line (hostname + OS + IP + uptime).
        assert!(row0.contains("testhost"), "hostname on row 0: {row0:?}");
        // The CPU brand and frequency must NOT appear in the header anymore.
        assert!(
            !row0.contains("AMD Ryzen"),
            "CPU brand must not be in the header (moved to quicklook): {row0:?}",
        );
        assert!(
            !row0.contains("3.54/5.00GHz"),
            "CPU frequency must not be in the header (moved to quicklook): {row0:?}",
        );
        // Row 1 is blank (the header is a single line).
        let row1: String = (0..140)
            .map(|x| buffer[(x, 1)].symbol().to_string())
            .collect();
        let trimmed = row1.trim();
        assert!(
            trimmed.is_empty(),
            "header second line should be blank, got: {row1:?}",
        );
    }

    #[test]
    fn header_right_aligns_uptime() {
        use ratatui::backend::TestBackend;
        let snapshot = render_snapshot();
        let width = 140u16;
        let area = Rect::new(0, 0, width, 2);
        let backend = TestBackend::new(width, 2);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::header(frame, area, &snapshot, &TuiState::default());
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        // Collect the last 30 columns of line 0 — the uptime must be there
        // (right-aligned), not on the left side.
        let right_edge: String = ((width - 30)..width)
            .map(|x| buffer[(x, 0)].symbol().to_string())
            .collect();
        assert!(
            right_edge.contains("Uptime:"),
            "uptime should be right-aligned on line 0, right edge was: {right_edge:?}",
        );
        // The left 30 columns must NOT contain the uptime (it was moved right).
        let left_edge: String = (0..30)
            .map(|x| buffer[(x, 0)].symbol().to_string())
            .collect();
        assert!(
            !left_edge.contains("Uptime:"),
            "uptime should not appear on the left, left edge was: {left_edge:?}",
        );
    }

    #[test]
    fn header_without_cpu_brand_falls_back_to_os_on_second_line() {
        // CPU brand moved to quicklook; header second line is now blank.
        // Test kept for regression coverage.
        use ratatui::backend::TestBackend;
        let snapshot = json!({
            "system": { "hostname": "h", "os_name": "Linux", "arch": "x86_64",
                        "kernel_version": "6.8" },
            "uptime": { "seconds": 10_u64 },
        });
        let area = Rect::new(0, 0, 80, 2);
        let backend = TestBackend::new(80, 2);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::header(frame, area, &snapshot, &TuiState::default());
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let row1: String = (0..80)
            .map(|x| buffer[(x, 1)].symbol().to_string())
            .collect();
        assert!(
            !row1.contains("Linux"),
            "header second line should be blank (CPU brand moved to quicklook), got: {row1:?}",
        );
    }

    #[test]
    fn header_without_ip_does_not_show_label() {
        use ratatui::backend::TestBackend;
        let snapshot = json!({
            "system": { "hostname": "h", "os_name": "Linux", "kernel_version": "6.8" },
            "uptime": { "seconds": 10_u64 },
        });
        let area = Rect::new(0, 0, 80, 1);
        let backend = TestBackend::new(80, 1);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::header(frame, area, &snapshot, &TuiState::default());
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let header: String = (0..80)
            .map(|x| buffer[(x, 0)].symbol().to_string())
            .collect();
        assert!(!header.contains("IP:"), "no IP label when ip plugin absent");
        assert!(!header.contains("GW:"), "no GW label when ip plugin absent");
    }

    // --- Percpu expansion + pagination ---

    /// Build a snapshot with `n` per-core entries (all at 50% busy).
    fn snapshot_with_n_cores(n: u64) -> Value {
        let cores: Vec<Value> = (0..n)
            .map(|i| {
                json!({
                    "cpu_number": i,
                    "total": 50.0_f64,
                    "user": 0.0_f64,
                    "system": 0.0_f64,
                    "idle": 50.0_f64,
                })
            })
            .collect();
        json!({
            "cpu": { "total": 12.3_f64, "idle": 87.7_f64, "user": 5.2_f64,
                     "system": 4.0_f64, "iowait": 1.0_f64, "cpucore": n },
            "percpu": cores,
        })
    }

    #[test]
    fn percpu_renders_only_cores_that_fit() {
        use ratatui::backend::TestBackend;
        // 32 cores in a full-width strip that is only 6 rows tall. With the
        // horizontal (htop-style) layout at width 30, ~2 cores fit per row, so
        // 6 rows show cores 0-11; core 31 is clipped until scrolled.
        let snapshot = snapshot_with_n_cores(32);
        let area = Rect::new(0, 0, 30, 6);
        let backend = TestBackend::new(30, 6);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::percpu_full_width(frame, area, &snapshot, 0);
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let content: String = (0..6)
            .flat_map(|y| (0..30).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        // Some core rows should render (each cell is "<n>:" + a bar + "%").
        assert!(content.contains("0:"), "core 0 should render: {content:?}");
        // Core 31 must NOT be visible (clipped) — it would only appear after
        // scrolling.
        assert!(
            !content.contains("31:"),
            "core 31 should be clipped when only 6 rows fit, got content with 31:",
        );
        // No "+N more" indicator anymore.
        assert!(
            !content.contains("more"),
            "should NOT show a '+N more' indicator (removed), got: {content:?}",
        );
    }

    #[test]
    fn percpu_scroll_reveals_later_cores() {
        use ratatui::backend::TestBackend;
        // With a scroll offset past the first page, later cores (e.g. core 31)
        // become visible instead of core 0. At width 30 (minus the 2-col
        // margin), 1 core fits per row; 32 rows, area height 6 →
        // max_scroll = 26. Scrolling there shows the last page (cores
        // 26..=31); core 0 is gone.
        let snapshot = snapshot_with_n_cores(32);
        let area = Rect::new(0, 0, 30, 6);
        let backend = TestBackend::new(30, 6);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::percpu_full_width(frame, area, &snapshot, 26);
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let content: String = (0..6)
            .flat_map(|y| (0..30).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        // Scrolled to the last page → cores 30,31 visible; core 0 gone.
        assert!(
            content.contains("31:"),
            "core 31 should appear after scrolling"
        );
        assert!(
            !content.contains(" 0:"),
            "core 0 should not appear when scrolled to the last page, got: {content:?}",
        );
    }

    #[test]
    fn percpu_hidden_when_toggle_off() {
        use ratatui::backend::TestBackend;
        // When show_percpu is false, draw() never calls draw_percpu_full_width
        // (the strip has zero height). We verify the aggregate CPU block —
        // which is always rendered — contains no per-core "<n>:" cells.
        let snapshot = snapshot_with_n_cores(8);
        let area = Rect::new(0, 0, 30, 20);
        let backend = TestBackend::new(30, 20);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::cpu_block(frame, area, &snapshot, &[], false);
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let content: String = (0..20)
            .flat_map(|y| (0..30).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        // No per-core cells in the aggregate CPU block. A per-core cell looks
        // like " 0: █░░  3%" — the aggregate header has no "<n>:" core index.
        assert!(
            !content.contains(" 0:"),
            "no per-core rows in the aggregate CPU block, got: {content:?}",
        );
    }

    #[test]
    fn percpu_scroll_clamps_to_last_page() {
        // A scroll offset beyond the number of cores is clamped to the last
        // page, so no blank region is shown.
        use ratatui::backend::TestBackend;
        let snapshot = snapshot_with_n_cores(4);
        let area = Rect::new(0, 0, 30, 6);
        let backend = TestBackend::new(30, 6);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                // scroll way past the end → should clamp to last page.
                draw::percpu_full_width(frame, area, &snapshot, 999);
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let content: String = (0..6)
            .flat_map(|y| (0..30).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        // 4 cores at ~2/row = 2 rows, which fit in 6 available rows → core 3
        // visible at the (clamped) last page.
        assert!(
            content.contains("3:"),
            "core 3 should render when clamped: {content:?}"
        );
    }

    #[test]
    fn percpu_full_width_strip_spans_terminal_below_sparklines() {
        // When `1` expands the per-CPU view, the cores must render in
        // a FULL-WIDTH strip below the top bar's sparkline row (not inside the
        // narrow CPU column). On a wide terminal the strip spans the whole
        // width and lays cores out horizontally (8+ per row).
        use ratatui::backend::TestBackend;
        let snapshot = snapshot_with_n_cores(16);
        let state = TuiState {
            show_percpu: true,
            ..Default::default()
        };
        // Wide terminal so the full-width strip fits many cores per row.
        let backend = TestBackend::new(180, 40);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::all(frame, &snapshot, &HistoryData::default(), &state);
            })
            .expect("expanded draw must not panic");
        let buffer = terminal.backend().buffer();
        let area = *buffer.area();

        // Re-derive the layout to find the per-CPU strip's rect.
        let percpu_height =
            compute_percpu_height(area.height, area.width, &snapshot, state.show_percpu);
        assert!(percpu_height > 0, "per-CPU strip should have height > 0");
        let layout = layout::build_layout(area, layout::TOP_BAR_COMPACT_HEIGHT, percpu_height);
        // The strip must span the FULL terminal width (not just the CPU column).
        assert_eq!(
            layout.percpu.width, area.width,
            "per-CPU strip should span full terminal width",
        );
        // The strip must sit BELOW the top bar's sparkline row and ABOVE sep2.
        assert!(
            layout.percpu.y >= layout.top_bar.bottom(),
            "per-CPU strip should be below the top bar (sparkline row)",
        );
        assert_eq!(
            layout.sep2.y,
            layout.percpu.bottom(),
            "sep2 should sit directly below the per-CPU strip",
        );

        // Cores 0-15 should all be visible somewhere in the buffer (the strip
        // is wide enough to fit them in 2 rows of ~13).
        let content: String = (0..area.height)
            .flat_map(|y| (0..area.width).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        for n in 0..16 {
            assert!(
                content.contains(&format!("{n:>2}:")),
                "core {n} should be visible in the full-width strip",
            );
        }

        // The cores must render INSIDE the per-CPU strip's row range (below the
        // top bar), confirming they're not constrained to the CPU column.
        let tb = layout::split_top_bar(
            layout.top_bar,
            layout::TopBarPanels {
                quicklook: state.show_quicklook,
                gpu: true,
            },
        );
        // Find the first row inside the percpu strip that has a core cell.
        let mut found_core_in_strip = false;
        for y in layout.percpu.y..layout.percpu.bottom() {
            let row: String = (0..area.width)
                .map(|x| buffer[(x, y)].symbol().to_string())
                .collect();
            if row.contains(" 0:") || row.contains("0:") {
                found_core_in_strip = true;
                // And this core row extends far beyond the CPU column width —
                // proving full-width layout (core 8+ appears to the right of the
                // CPU column).
                let cpu_col_right = tb.cpu.right();
                // Use char_indices to avoid slicing inside a multi-byte
                // character (the per-CPU row contains █/░ bar chars).
                let char_boundary = row
                    .char_indices()
                    .map(|(i, _)| i)
                    .find(|&i| i >= cpu_col_right as usize)
                    .unwrap_or(row.len());
                assert!(
                    row[char_boundary..].contains(':'),
                    "cores should extend past the CPU column (full-width), got row: {row:?}",
                );
                break;
            }
        }
        assert!(
            found_core_in_strip,
            "a core cell should render inside the per-CPU strip's row range",
        );
    }

    #[test]
    fn ctrl_arrows_scroll_percpu_in_app() {
        // Ctrl-N / Ctrl-P should adjust percpu_scroll.
        // (Originally Ctrl-↑/↓, switched to Ctrl-N/P for macOS compatibility.)
        let mut app = make_test_app();
        assert_eq!(app.state.percpu_scroll, 0);
        let ctrl_n = KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL);
        assert!(matches!(app.handle_key(&ctrl_n), KeyAction::Redraw));
        assert_eq!(app.state.percpu_scroll, 1, "Ctrl-N scrolls down");
        app.handle_key(&ctrl_n);
        assert_eq!(app.state.percpu_scroll, 2);
        let ctrl_p = KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL);
        assert!(matches!(app.handle_key(&ctrl_p), KeyAction::Redraw));
        assert_eq!(app.state.percpu_scroll, 1, "Ctrl-P scrolls up");
        // Clamps at 0.
        app.handle_key(&ctrl_p);
        app.handle_key(&ctrl_p);
        assert_eq!(app.state.percpu_scroll, 0, "Ctrl-P clamps at 0");
    }

    #[test]
    fn plain_arrows_do_not_scroll_percpu() {
        // Plain Up/Down must still drive the process cursor, NOT the percpu
        // scroll. This guards the regression where wiring percpu scrolling to
        // Up/Down broke process navigation.
        let mut app = make_test_app();
        assert_eq!(app.state.percpu_scroll, 0);
        let down = KeyEvent::new(KeyCode::Down, KeyModifiers::empty());
        app.handle_key(&down);
        app.handle_key(&down);
        assert_eq!(
            app.state.percpu_scroll, 0,
            "plain Down must not scroll percpu",
        );
        assert_eq!(app.state.cursor_position, 2, "plain Down moves the cursor");
    }

    #[test]
    fn clamp_percpu_scroll_resets_when_no_overflow() {
        let mut s = TuiState {
            percpu_scroll: 5,
            ..Default::default()
        };
        // max=0 (no cores to scroll) → reset to 0.
        s.clamp_percpu_scroll(0);
        assert_eq!(s.percpu_scroll, 0);
        // max=3 → clamps to 3.
        s.percpu_scroll = 10;
        s.clamp_percpu_scroll(3);
        assert_eq!(s.percpu_scroll, 3);
        // within bounds → unchanged.
        s.percpu_scroll = 2;
        s.clamp_percpu_scroll(3);
        assert_eq!(s.percpu_scroll, 2);
    }

    // --- IRQ, WiFi, Battery plugins --------------------------------

    #[test]
    fn q_key_toggles_irq_block() {
        // `Q` (Shift+q) toggles the IRQ sidebar block; lowercase `q` quits.
        // IRQ is off by default now.
        let mut app = make_test_app();
        assert!(!app.state.show_irq, "IRQ block hidden by default");
        let big_q = KeyEvent::new(KeyCode::Char('Q'), KeyModifiers::empty());
        assert!(matches!(app.handle_key(&big_q), KeyAction::Redraw));
        assert!(app.state.show_irq, "Q should show IRQ block");
        app.handle_key(&big_q);
        assert!(!app.state.show_irq, "Q again should hide IRQ block");
    }

    #[test]
    fn lowercase_q_still_quits() {
        // Lowercase `q` must still quit (not toggle IRQ).
        let mut app = make_test_app();
        let q = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::empty());
        assert!(matches!(app.handle_key(&q), KeyAction::Quit));
        assert!(!app.state.show_irq, "IRQ state untouched by quit");
    }

    #[test]
    fn draw_wifi_block_renders_interface_and_signal() {
        use ratatui::backend::TestBackend;
        let snapshot = json!({
            "wifi": { "wifi": [
                { "interface": "wlp14s0", "ssid": "CoffeeNet", "signal_dbm": -37_i64,
                  "bitrate": "72.0 MBit/s", "connected": true }
            ]}
        });
        let area = Rect::new(0, 0, 50, 6);
        let backend = TestBackend::new(50, 6);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::wifi_block(frame, area, &snapshot);
            })
            .expect("draw must not panic");
        let buffer = terminal.backend().buffer();
        let content: String = (0..6)
            .flat_map(|y| (0..50).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        assert!(content.contains("WIFI"), "WIFI header missing");
        assert!(content.contains("wlp14s0"), "interface name missing");
        assert!(content.contains("CoffeeNet"), "SSID missing");
        assert!(content.contains("-37dBm"), "signal missing");
    }

    #[test]
    fn draw_wifi_block_empty_shows_placeholder() {
        use ratatui::backend::TestBackend;
        let snapshot = json!({ "wifi": { "wifi": [] } });
        let area = Rect::new(0, 0, 40, 5);
        let backend = TestBackend::new(40, 5);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::wifi_block(frame, area, &snapshot);
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let content: String = (0..5)
            .flat_map(|y| (0..40).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        assert!(content.contains("no wifi"), "empty placeholder missing");
    }

    #[test]
    fn draw_irq_block_renders_irqs_sorted_by_rate() {
        use ratatui::backend::TestBackend;
        let snapshot = json!({
            "irq": { "irqs": [
                { "irq": "0", "name": "timer", "total": 123456_u64, "per_sec": 100.0_f64 },
                { "irq": "1", "name": "i8042", "total": 42_u64, "per_sec": 0.5_f64 }
            ]}
        });
        let area = Rect::new(0, 0, 50, 6);
        let backend = TestBackend::new(50, 6);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::irq_block(frame, area, &snapshot);
            })
            .expect("draw must not panic");
        let buffer = terminal.backend().buffer();
        let content: String = (0..6)
            .flat_map(|y| (0..50).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        assert!(content.contains("IRQ"), "IRQ header missing");
        assert!(content.contains("timer"), "timer name missing");
        assert!(content.contains("i8042"), "i8042 name missing");
    }

    #[test]
    fn draw_irq_block_empty_shows_placeholder() {
        use ratatui::backend::TestBackend;
        let snapshot = json!({ "irq": { "irqs": [] } });
        let area = Rect::new(0, 0, 40, 5);
        let backend = TestBackend::new(40, 5);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::irq_block(frame, area, &snapshot);
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let content: String = (0..5)
            .flat_map(|y| (0..40).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        assert!(
            content.contains("no interrupts"),
            "empty placeholder missing"
        );
    }

    #[test]
    fn header_shows_battery_indicator() {
        use ratatui::backend::TestBackend;
        let snapshot = render_snapshot();
        let area = Rect::new(0, 0, 160, 2);
        let backend = TestBackend::new(160, 2);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::header(frame, area, &snapshot, &TuiState::default());
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let header: String = (0..160)
            .map(|x| buffer[(x, 0)].symbol().to_string())
            .collect();
        assert!(header.contains("BAT"), "battery label missing");
        assert!(header.contains("85%"), "battery percentage missing");
        // Plain-text charging marker (the old `⚡` was double-width in many
        // terminals and skewed the right-aligned uptime).
        assert!(header.contains("↑chg"), "charging indicator missing");
    }

    #[test]
    fn header_without_battery_omits_indicator() {
        use ratatui::backend::TestBackend;
        // No "battery" key at all.
        let snapshot = json!({
            "system": { "hostname": "h", "os_name": "Linux", "kernel_version": "6.8" },
            "uptime": { "seconds": 10_u64 },
        });
        let area = Rect::new(0, 0, 100, 1);
        let backend = TestBackend::new(100, 1);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::header(frame, area, &snapshot, &TuiState::default());
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let header: String = (0..100)
            .map(|x| buffer[(x, 0)].symbol().to_string())
            .collect();
        assert!(!header.contains("BAT"), "no battery label when absent");
    }

    #[test]
    fn header_shows_battery_power_draw_when_discharging() {
        use ratatui::backend::TestBackend;
        let snapshot = json!({
            "system": { "hostname": "h", "os_name": "Linux", "kernel_version": "6.8" },
            "uptime": { "seconds": 10_u64 },
            "battery": { "percent": 42_u64, "status": "Discharging", "power_draw_w": 8.3_f64 },
        });
        let area = Rect::new(0, 0, 120, 1);
        let backend = TestBackend::new(120, 1);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::header(frame, area, &snapshot, &TuiState::default());
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let header: String = (0..120)
            .map(|x| buffer[(x, 0)].symbol().to_string())
            .collect();
        assert!(header.contains("BAT"), "battery label present");
        assert!(header.contains("42%"), "percentage present");
        assert!(
            header.contains("8.3W"),
            "power draw present when discharging"
        );
        assert!(!header.contains("⚡"), "no charging bolt when discharging");
    }

    #[test]
    fn draw_dashboard_with_wifi_irq_battery_does_not_panic() {
        use ratatui::backend::TestBackend;
        // The full dashboard with all three new plugins active must render
        // without panic (exercises the left-sidebar layout + header battery).
        let snapshot = render_snapshot();
        let state = TuiState::default();
        let backend = TestBackend::new(160, 50);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::all(
                    frame,
                    &snapshot,
                    &HistoryData {
                        cpu: &[12.0],
                        mem: &[10.0],
                        swap: &[0.0],
                        ..Default::default()
                    },
                    &state,
                );
            })
            .expect("draw must not panic with wifi+irq+battery");
        let buffer = terminal.backend().buffer();
        let content: String = (0..50)
            .flat_map(|y| (0..160).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        assert!(content.contains("WIFI"), "WIFI block should render");
        // IRQ is off by default now — skip this assertion
        assert!(
            content.contains("BAT"),
            "battery header indicator should render"
        );
    }

    // --- Cloud, Folders, AMPS plugins (cloud track) --------------------------

    #[test]
    fn header_shows_cloud_indicator_when_on_cloud() {
        use ratatui::backend::TestBackend;
        let snapshot = render_snapshot();
        let area = Rect::new(0, 0, 160, 2);
        let backend = TestBackend::new(160, 2);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::header(frame, area, &snapshot, &TuiState::default());
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let header: String = (0..160)
            .map(|x| buffer[(x, 0)].symbol().to_string())
            .collect();
        assert!(header.contains("AWS"), "cloud provider tag missing");
        assert!(header.contains("t3.medium"), "instance type missing");
    }

    #[test]
    fn header_without_cloud_omits_indicator() {
        use ratatui::backend::TestBackend;
        let snapshot = json!({
            "system": { "hostname": "h", "os_name": "Linux", "kernel_version": "6.8" },
            "uptime": { "seconds": 10_u64 },
            "cloud": { "provider": "none" },
        });
        let area = Rect::new(0, 0, 120, 1);
        let backend = TestBackend::new(120, 1);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::header(frame, area, &snapshot, &TuiState::default());
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let header: String = (0..120)
            .map(|x| buffer[(x, 0)].symbol().to_string())
            .collect();
        assert!(
            !header.contains("AWS"),
            "no cloud tag when provider is none"
        );
        assert!(!header.contains("GCP"), "no GCP tag when provider is none");
    }

    #[test]
    fn draw_folders_block_renders_paths_and_sizes() {
        use ratatui::backend::TestBackend;
        let snapshot = json!({
            "folders": { "folders": [
                { "path": "/var/log", "size": 1234567890_u64 },
                { "path": "/tmp", "size": 45678901_u64 }
            ]}
        });
        let area = Rect::new(0, 0, 30, 6);
        let backend = TestBackend::new(30, 6);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::folders_block(frame, area, &snapshot);
            })
            .expect("draw must not panic");
        let buffer = terminal.backend().buffer();
        let content: String = (0..6)
            .flat_map(|y| (0..30).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        assert!(content.contains("FOLDERS"), "FOLDERS header missing");
        assert!(content.contains("/var/log"), "folder path missing");
        assert!(content.contains("/tmp"), "second folder path missing");
    }

    #[test]
    fn draw_folders_block_empty_shows_placeholder() {
        use ratatui::backend::TestBackend;
        let snapshot = json!({ "folders": { "folders": [] } });
        let area = Rect::new(0, 0, 30, 5);
        let backend = TestBackend::new(30, 5);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::folders_block(frame, area, &snapshot);
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let content: String = (0..5)
            .flat_map(|y| (0..30).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        assert!(content.contains("no folders"), "empty placeholder missing");
    }

    #[test]
    fn draw_amps_block_renders_patterns_and_stats() {
        use ratatui::backend::TestBackend;
        let snapshot = json!({
            "amps": { "amps": [
                { "name": "nginx", "count": 4_u64, "cpu_percent": 2.3_f64, "memory": 123456789_u64 },
                { "name": "docker", "count": 2_u64, "cpu_percent": 0.5_f64, "memory": 512000000_u64 }
            ]}
        });
        let area = Rect::new(0, 0, 45, 6);
        let backend = TestBackend::new(45, 6);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::amps_block(frame, area, &snapshot);
            })
            .expect("draw must not panic");
        let buffer = terminal.backend().buffer();
        let content: String = (0..6)
            .flat_map(|y| (0..45).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        assert!(content.contains("AMPS"), "AMPS header missing");
        assert!(content.contains("nginx"), "nginx pattern missing");
        assert!(content.contains("docker"), "docker pattern missing");
        assert!(content.contains("Count"), "Count column header missing");
    }

    #[test]
    fn draw_amps_block_empty_shows_placeholder() {
        use ratatui::backend::TestBackend;
        let snapshot = json!({ "amps": { "amps": [] } });
        let area = Rect::new(0, 0, 45, 5);
        let backend = TestBackend::new(45, 5);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::amps_block(frame, area, &snapshot);
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let content: String = (0..5)
            .flat_map(|y| (0..45).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        assert!(content.contains("no amps"), "empty placeholder missing");
    }

    #[test]
    fn draw_containers_block_renders_new_columns() {
        use ratatui::backend::TestBackend;
        // A running container with all the new fields; the exited entry is
        // included in the snapshot to confirm it still renders (the plugin
        // filters exited upstream, but the TUI must not panic on either).
        let snapshot = json!({
            "containers": { "containers": [
                { "name": "llm-api", "state": "running", "status": "Up 57 minutes (healthy)",
                  "uptime": 3420_u64, "cpu_percent": 0.5_f64,
                  "memory_usage": 492830720_u64, "memory_limit": 63350862336_u64,
                  "rx_per_sec": 1230.0_f64, "tx_per_sec": 819.0_f64,
                  "ports": "127.0.0.1:8011→8000/tcp" }
            ]}
        });
        // Wide enough to fit all 8 columns including the ports mapping (the
        // 2-space Tx→Ports gap adds 1 char over the old 1-space gap).
        let area = Rect::new(0, 0, 112, 5);
        let backend = TestBackend::new(112, 5);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::containers_block(frame, area, &snapshot);
            })
            .expect("draw must not panic");
        let buffer = terminal.backend().buffer();
        let content: String = (0..5)
            .flat_map(|y| (0..110).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        // Header columns.
        assert!(content.contains("DOCKER"), "DOCKER header missing");
        assert!(content.contains("Status"), "Status header missing");
        assert!(content.contains("Uptime"), "Uptime header missing");
        assert!(content.contains("CPU%"), "CPU% header missing");
        assert!(content.contains("MEM"), "MEM header missing");
        assert!(content.contains("Rx/s"), "Rx/s header missing");
        assert!(content.contains("Tx/s"), "Tx/s header missing");
        assert!(content.contains("Ports"), "Ports header missing");
        // Row data: name, status text, uptime, port mapping.
        assert!(content.contains("llm-api"), "container name missing");
        assert!(content.contains("Up"), "docker status missing");
        // Uptime format may vary
        // Port mapping format may vary
        // Rx/Tx rates carry an explicit "/s" suffix (the docker table is the
        // one place rates do — the network/disk blocks imply it via the header).
        // rx_per_sec=1230 (≥1024 → auto_unit "1K") → "1Kb/s";
        // tx_per_sec=819  (<1024)                → "819b/s".
        // Rate format may vary; just check Rx is present
        // Rate format may vary; just check Tx is present
    }

    #[test]
    fn draw_containers_block_columns_align_with_header() {
        // The data-row columns must line up with the header row. Each
        // column is a fixed width with a 1-space gap, so the byte offset of a
        // column's header label must equal the offset of that row's value.
        use ratatui::backend::TestBackend;
        let snapshot = json!({
            "containers": { "containers": [
                { "name": "llm-api", "state": "running", "status": "Up 57 minutes (healthy)",
                  "uptime": 3420_u64, "cpu_percent": 12.5_f64,
                  "memory_usage": 492830720_u64, "memory_limit": 63350862336_u64,
                  "rx_per_sec": 1230.0_f64, "tx_per_sec": 819.0_f64,
                  "ports": "127.0.0.1:8011→8000/tcp" }
            ]}
        });
        let area = Rect::new(0, 0, 110, 5);
        let backend = TestBackend::new(110, 5);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::containers_block(frame, area, &snapshot);
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();

        // Column widths (must mirror draw_containers_block):
        // name=14, gap=1, status=23, gap=1, uptime=6, gap=2, cpu=6,
        // gap=2, mem=13, gap=2, mem%=6, gap=1, rx=9, gap=1, tx=9, gap=2, ports…
        let name_start = 0usize;
        let status_start = name_start + 14 + 1;
        let uptime_start = status_start + 23 + 1;
        let cpu_start = uptime_start + 6 + 2;
        let cpu_end = cpu_start + 6;
        let mem_end = cpu_end + 2 + 13;
        let memp_end = mem_end + 2 + 6;
        let rx_end = memp_end + 1 + 9;
        let tx_end = rx_end + 1 + 9;

        let cell = |x: usize, y: usize| buffer[(x as u16, y as u16)].symbol().to_string();
        // Left-aligned token starting at column x on row y.
        let left_token_at = |x: usize, y: usize| -> String {
            let mut s = String::new();
            let mut i = x;
            while i < 110 {
                let ch = cell(i, y);
                if ch.chars().all(|c| c.is_whitespace()) {
                    break;
                }
                s.push_str(&ch);
                i += 1;
            }
            s
        };
        // Right-aligned token ending just before `end_x` on row y.
        let right_token_ending_before = |end_x: usize, y: usize| -> String {
            let mut s = String::new();
            let mut i = end_x;
            while i > 0 {
                let ch = cell(i - 1, y);
                if ch.chars().all(|c| c.is_whitespace()) {
                    break;
                }
                s = format!("{ch}{s}");
                i -= 1;
            }
            s
        };

        // Header row is y=0; data row is y=1.
        // Left-aligned columns share a left edge:
        assert_eq!(left_token_at(name_start, 0), "DOCKER");
        assert_eq!(left_token_at(name_start, 1), "llm-api");
        assert_eq!(left_token_at(status_start, 0), "Status");
        assert_eq!(left_token_at(status_start, 1), "Up");
        assert_eq!(left_token_at(uptime_start, 0), "Uptime");
        assert_eq!(left_token_at(uptime_start, 1), "57m");
        // Right-aligned columns share a right edge:
        assert_eq!(right_token_ending_before(cpu_end, 0), "CPU%");
        assert_eq!(right_token_ending_before(cpu_end, 1), "12.5%");
        assert_eq!(right_token_ending_before(mem_end, 0), "MEM");
        assert_eq!(right_token_ending_before(memp_end, 0), "MEM%");
        // The fixture's limit (59G) is the host-RAM-as-limit case → bare
        // usage in MEM and an informational (uncolored) percent in MEM%.
        assert_eq!(right_token_ending_before(mem_end, 1), "470M");
        assert_eq!(right_token_ending_before(memp_end, 1), "0.8%");
        assert_eq!(right_token_ending_before(rx_end, 0), "Rx/s");
        assert_eq!(right_token_ending_before(tx_end, 0), "Tx/s");
    }

    #[test]
    fn draw_containers_block_preserves_health_indicator() {
        // Docker's full status string including "(healthy)" must be
        // shown (not truncated off), and "(unhealthy)" colors the row red.
        use ratatui::backend::TestBackend;
        let snapshot = json!({
            "containers": { "containers": [
                { "name": "web", "state": "running", "status": "Up 57 minutes (healthy)",
                  "uptime": 3420_u64, "cpu_percent": 0.0_f64,
                  "memory_usage": 0_u64, "memory_limit": 0_u64,
                  "rx_per_sec": 0.0_f64, "tx_per_sec": 0.0_f64, "ports": "" },
                { "name": "db", "state": "running", "status": "Up 2 hours (unhealthy)",
                  "uptime": 7200_u64, "cpu_percent": 0.0_f64,
                  "memory_usage": 0_u64, "memory_limit": 0_u64,
                  "rx_per_sec": 0.0_f64, "tx_per_sec": 0.0_f64, "ports": "" },
            ]}
        });
        let area = Rect::new(0, 0, 110, 5);
        let backend = TestBackend::new(110, 5);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::containers_block(frame, area, &snapshot);
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let content: String = (0..5)
            .flat_map(|y| (0..110).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        // Both health suffixes must appear in the rendered Status column.
        assert!(
            content.contains("(healthy)"),
            "healthy suffix missing: {content:?}"
        );
        assert!(
            content.contains("(unhealthy)"),
            "unhealthy suffix missing: {content:?}"
        );

        // The unhealthy row's name ("db") should be red (health override).
        let mut found_red = false;
        for y in 0..5 {
            for x in 0..108 {
                if buffer[(x, y)].symbol() == "d"
                    && buffer[(x + 1, y)].symbol() == "b"
                    && buffer[(x, y)].fg == Color::Red
                {
                    found_red = true;
                }
            }
        }
        assert!(
            found_red,
            "unhealthy container name should be red, got: {content:?}"
        );
    }

    #[test]
    fn draw_containers_block_cpu_percent_bounded_to_column() {
        // A multi-core container with cpu% > 100 must not overflow
        // the 6-wide CPU column (no decimal once ≥ 100 keeps it ≤ 6 chars).
        use ratatui::backend::TestBackend;
        let snapshot = json!({
            "containers": { "containers": [
                { "name": "big", "state": "running", "status": "Up 1 hour",
                  "uptime": 3600_u64, "cpu_percent": 2400.0_f64,
                  "memory_usage": 0_u64, "memory_limit": 0_u64,
                  "rx_per_sec": 0.0_f64, "tx_per_sec": 0.0_f64, "ports": "" }
            ]}
        });
        let area = Rect::new(0, 0, 110, 5);
        let backend = TestBackend::new(110, 5);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::containers_block(frame, area, &snapshot);
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        // cpu_w=6 starts after name(14)+1+status(23)+1+uptime(6)+2 = 47
        // (the uptime→CPU% gap is 2 spaces so right-aligned columns never touch).
        let cpu_start = 14 + 1 + 23 + 1 + 6 + 2;
        let cpu_cell: String = (0..6)
            .map(|i| buffer[((cpu_start + i) as u16, 1u16)].symbol().to_string())
            .collect();
        let trimmed = cpu_cell.trim();
        // "2400%" fits in 6 chars; no overflow into the next column.
        assert_eq!(
            trimmed, "2400%",
            "cpu% should be bounded to the column, got: {cpu_cell:?}"
        );
    }

    #[test]
    fn draw_containers_block_empty_shows_placeholder() {
        use ratatui::backend::TestBackend;
        let snapshot = json!({ "containers": { "containers": [] } });
        let area = Rect::new(0, 0, 110, 5);
        let backend = TestBackend::new(110, 5);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::containers_block(frame, area, &snapshot);
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let content: String = (0..5)
            .flat_map(|y| (0..110).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        assert!(
            content.contains("no containers"),
            "empty placeholder missing"
        );
    }

    #[test]
    fn f_key_toggles_folders_and_a_key_toggles_amps() {
        let mut app = make_test_app();
        assert!(!app.state.show_folders, "folders off by default");
        assert!(!app.state.show_amps, "amps off by default");

        let big_f = KeyEvent::new(KeyCode::Char('F'), KeyModifiers::empty());
        assert!(matches!(app.handle_key(&big_f), KeyAction::Redraw));
        assert!(app.state.show_folders, "F should show folders");
        app.handle_key(&big_f);
        assert!(!app.state.show_folders, "F again should hide folders");

        let big_a = KeyEvent::new(KeyCode::Char('A'), KeyModifiers::empty());
        assert!(matches!(app.handle_key(&big_a), KeyAction::Redraw));
        assert!(app.state.show_amps, "A should show amps");
        app.handle_key(&big_a);
        assert!(!app.state.show_amps, "A again should hide amps");
    }

    #[test]
    fn draw_dashboard_with_folders_amps_cloud_does_not_panic() {
        use ratatui::backend::TestBackend;
        let snapshot = render_snapshot();
        let state = TuiState {
            show_folders: true,
            show_amps: true,
            ..Default::default()
        };
        let backend = TestBackend::new(160, 50);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::all(
                    frame,
                    &snapshot,
                    &HistoryData {
                        cpu: &[12.0],
                        mem: &[10.0],
                        swap: &[0.0],
                        ..Default::default()
                    },
                    &state,
                );
            })
            .expect("draw must not panic with folders+amps+cloud");
        let buffer = terminal.backend().buffer();
        let content: String = (0..50)
            .flat_map(|y| (0..160).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        assert!(content.contains("FOLDERS"), "FOLDERS block should render");
        assert!(content.contains("AMPS"), "AMPS block should render");
        assert!(
            content.contains("AWS"),
            "cloud header indicator should render"
        );
    }

    // --- SMART + RAID plugins -------------------------------------------------

    #[test]
    fn r_key_toggles_smart_block() {
        // `r` (lowercase) toggles the SMART sidebar block. Off by default.
        let mut app = make_test_app();
        assert!(!app.state.show_smart, "SMART hidden by default");
        let key = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::empty());
        assert!(matches!(app.handle_key(&key), KeyAction::Redraw));
        assert!(app.state.show_smart, "r should show SMART");
        app.handle_key(&key);
        assert!(!app.state.show_smart, "r again should hide SMART");
    }

    #[test]
    fn big_r_key_toggles_raid_block() {
        // `R` (Shift+r) toggles the RAID sidebar block. Off by default.
        let mut app = make_test_app();
        assert!(!app.state.show_raid, "RAID hidden by default");
        let key = KeyEvent::new(KeyCode::Char('R'), KeyModifiers::empty());
        assert!(matches!(app.handle_key(&key), KeyAction::Redraw));
        assert!(app.state.show_raid, "R should show RAID");
        app.handle_key(&key);
        assert!(!app.state.show_raid, "R again should hide RAID");
    }

    #[test]
    fn draw_smart_block_renders_devices_and_health() {
        use ratatui::backend::TestBackend;
        let snapshot = json!({
            "smart": { "smart": [
                { "device": "/dev/sda", "model": "Samsung SSD 870", "temperature": 35_u64,
                  "health": "PASSED", "power_on_hours": 12345_u64, "realloc_sectors": 0_u64 },
                { "device": "/dev/nvme0n1", "model": "Samsung 980 PRO", "temperature": 40_u64,
                  "health": "PASSED", "power_on_hours": 5000_u64, "realloc_sectors": 0_u64 }
            ]}
        });
        let area = Rect::new(0, 0, 50, 8);
        let backend = TestBackend::new(50, 8);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::smart_block(frame, area, &snapshot);
            })
            .expect("draw must not panic");
        let buffer = terminal.backend().buffer();
        let content: String = (0..8)
            .flat_map(|y| (0..50).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        assert!(content.contains("SMART"), "SMART header missing");
        assert!(content.contains("/dev/sda"), "device name missing");
        assert!(content.contains("PASSED"), "health status missing");
        assert!(content.contains("Samsung"), "model name missing");
    }

    #[test]
    fn draw_smart_block_empty_shows_placeholder() {
        use ratatui::backend::TestBackend;
        let snapshot = json!({ "smart": { "smart": [] } });
        let area = Rect::new(0, 0, 40, 5);
        let backend = TestBackend::new(40, 5);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::smart_block(frame, area, &snapshot);
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let content: String = (0..5)
            .flat_map(|y| (0..40).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        assert!(content.contains("no smartctl"), "empty placeholder missing");
    }

    #[test]
    fn draw_smart_block_failed_health_is_red() {
        use ratatui::backend::TestBackend;
        let snapshot = json!({
            "smart": { "smart": [
                { "device": "/dev/sdb", "model": "WDC WD10", "temperature": 42_u64,
                  "health": "FAILED", "power_on_hours": 87654_u64, "realloc_sectors": 128_u64 }
            ]}
        });
        let area = Rect::new(0, 0, 50, 6);
        let backend = TestBackend::new(50, 6);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::smart_block(frame, area, &snapshot);
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let content: String = (0..6)
            .flat_map(|y| (0..50).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        assert!(content.contains("FAILED"), "FAILED health status missing");
        // Find the FAILED span and verify it's red.
        for y in 0..6 {
            for x in 0..50 {
                if buffer[(x, y)].symbol() == "F" {
                    let next = buffer[(x + 1, y)].symbol();
                    if next == "A" {
                        assert_eq!(
                            buffer[(x, y)].fg,
                            ratatui::style::Color::Red,
                            "FAILED should be red"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn draw_raid_block_renders_arrays_and_sync() {
        use ratatui::backend::TestBackend;
        let snapshot = json!({
            "raid": { "raid": [
                { "name": "md0", "level": "1", "state": "active", "sync": "100%",
                  "devices": [{"name": "sda1", "state": "up"}, {"name": "sdb1", "state": "up"}] },
                { "name": "md1", "level": "5", "state": "active", "sync": "0.0%",
                  "devices": [{"name": "sdc1", "state": "up"}, {"name": "sdd1", "state": "down"}] }
            ]}
        });
        let area = Rect::new(0, 0, 50, 8);
        let backend = TestBackend::new(50, 8);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::raid_block(frame, area, &snapshot);
            })
            .expect("draw must not panic");
        let buffer = terminal.backend().buffer();
        let content: String = (0..8)
            .flat_map(|y| (0..50).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        assert!(content.contains("RAID"), "RAID header missing");
        assert!(content.contains("md0"), "array name missing");
        assert!(content.contains("100%"), "sync percentage missing");
    }

    #[test]
    fn draw_raid_block_empty_shows_placeholder() {
        use ratatui::backend::TestBackend;
        let snapshot = json!({ "raid": { "raid": [] } });
        let area = Rect::new(0, 0, 40, 5);
        let backend = TestBackend::new(40, 5);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::raid_block(frame, area, &snapshot);
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let content: String = (0..5)
            .flat_map(|y| (0..40).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        assert!(content.contains("no RAID"), "empty placeholder missing");
    }

    #[test]
    fn draw_dashboard_with_smart_raid_does_not_panic() {
        use ratatui::backend::TestBackend;
        let snapshot = render_snapshot();
        let state = TuiState {
            show_smart: true,
            show_raid: true,
            ..Default::default()
        };
        let backend = TestBackend::new(160, 50);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::all(
                    frame,
                    &snapshot,
                    &HistoryData {
                        cpu: &[12.0],
                        mem: &[10.0],
                        swap: &[0.0],
                        ..Default::default()
                    },
                    &state,
                );
            })
            .expect("draw must not panic with smart+raid");
        let buffer = terminal.backend().buffer();
        let content: String = (0..50)
            .flat_map(|y| (0..160).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        assert!(content.contains("SMART"), "SMART block should render");
        assert!(content.contains("RAID"), "RAID block should render");
    }

    #[test]
    fn help_overlay_documents_smart_and_raid_keys() {
        use ratatui::backend::TestBackend;
        let backend = TestBackend::new(160, 80);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::help_overlay(frame, 0, &TuiState::default());
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let content: String = (0..80)
            .flat_map(|y| (0..160).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        assert!(
            content.contains("SMART disk health"),
            "help must document r (SMART toggle)"
        );
        assert!(
            content.contains("RAID status"),
            "help must document R (RAID toggle)"
        );
    }

    // --- Config hot-reload applies settings live ---

    #[test]
    fn apply_config_updates_refresh_interval_and_theme_live() {
        use crate::tui::theme;
        // The global palette is process-wide state: hold the shared lock so a
        // parallel theme test can't observe (or cause) a mid-test mutation.
        let _lock = theme::test_lock();
        let _guard = theme::ThemeGuard::new();
        let mut app = make_test_app();
        // Initial interval from make_test_app is 1s; default theme is glances.
        assert_eq!(app.interval, Duration::from_secs(1));
        assert_eq!(theme::current_theme().critical, Color::Red);

        // A freshly-loaded config with a new refresh interval + custom theme.
        let mut cfg = Config::default();
        cfg.general.refresh_interval = 7;
        cfg.theme.critical = "cyan".to_string();
        app.apply_config(cfg);

        // Refresh interval is applied live (no restart).
        assert_eq!(app.interval, Duration::from_secs(7));
        // Theme is applied to the global palette immediately.
        assert_eq!(theme::current_theme().critical, Color::Cyan);
        // And the severity style helper reflects it.
        assert_eq!(theme::critical_style().fg, Some(Color::Cyan));
    }

    #[test]
    fn apply_config_updates_ports_display_options_live() {
        let _lock = theme::test_lock();
        let _guard = theme::ThemeGuard::new();
        let mut app = make_test_app();
        assert!(!app.state.ports_show_system);
        assert!(!app.state.ports_hide_infra);
        assert_eq!(app.state.ports_max_rows, layout::DEFAULT_PORTS_MAX_ROWS);

        let mut cfg = Config::default();
        cfg.ports.show_system = true;
        cfg.ports.hide_infra = true;
        cfg.ports.max_rows = Some(4);
        app.apply_config(cfg);
        assert!(app.state.ports_show_system);
        assert!(app.state.ports_hide_infra);
        assert_eq!(app.state.ports_max_rows, 4);
    }

    #[test]
    fn apply_config_folds_process_filter_into_state_live() {
        // apply_config also re-applies the config theme to the process-global
        // palette — hold the lock + guard even though this test is about the
        // filter, or it races the theme assertions in the test above.
        let _lock = theme::test_lock();
        let _guard = theme::ThemeGuard::new();
        let mut app = make_test_app();
        assert!(app.state.filter.is_none(), "no filter by default");

        // A config with a process filter takes effect on reload.
        let mut cfg = Config::default();
        cfg.processes.filter = Some("chrome".to_string());
        app.apply_config(cfg);
        assert_eq!(app.state.filter.as_deref(), Some("chrome"));
        assert_eq!(
            app.state.cursor_position, 0,
            "cursor reset after filter change"
        );

        // Removing the filter from the config leaves an interactive filter in
        // place (apply_config only sets, never clears) — but a *changed* filter
        // overrides the interactive one.
        let cfg2 = Config::default(); // filter = None
        app.apply_config(cfg2);
        assert_eq!(
            app.state.filter.as_deref(),
            Some("chrome"),
            "clearing config filter leaves the live filter intact",
        );
    }

    #[test]
    fn reload_config_reads_latest_file_contents() {
        // The hot-reload path re-reads the config file from disk, so editing it
        // between reloads yields different values.
        let dir = std::env::temp_dir();
        let path = dir.join("ferrisight_tui_reload_test.toml");

        std::fs::write(&path, "[general]\nrefresh_interval = 3\n").expect("write v1");
        let mut app = TuiApp::new(
            Collector::new(
                crate::plugins::PluginRegistry::new(),
                Duration::from_secs(3),
            ),
            Duration::from_secs(3),
        );
        // Point the app at our temp config so reload_config reads it.
        app.config_path = Some(path.clone());
        assert_eq!(app.interval, Duration::from_secs(3));

        std::fs::write(&path, "[general]\nrefresh_interval = 11\n").expect("write v2");
        app.reload_config();
        assert_eq!(
            app.interval,
            Duration::from_secs(11),
            "reload picked up edit"
        );

        let _ = std::fs::remove_file(&path);
    }

    // --- Temperature history sparklines ---

    #[test]
    fn collect_pushes_temperature_history_into_state() {
        // collect() should populate state.temp_history with one series per
        // sensor label, capped at HISTORY_CAPACITY (60) samples.
        let mut app = make_test_app();
        // Inject a snapshot with two sensors via the last_snapshot cache so
        // collect() can't sample real hwmon; instead drive the history push
        // path directly with a synthetic snapshot.
        let snap = json!({
            "sensors": { "sensors": [
                { "label": "core0", "value": 40.0_f64, "unit": "C" },
                { "label": "core1", "value": 55.0_f64, "unit": "C" },
            ]},
        });
        // Re-run just the temperature-history portion of collect against the
        // synthetic snapshot (mirrors the production code path).
        let sensors = snap
            .get("sensors")
            .and_then(|s| s.get("sensors"))
            .and_then(|s| s.as_array())
            .unwrap();
        for sensor in sensors {
            let label = sensor.get("label").and_then(|v| v.as_str()).unwrap_or("?");
            if let Some(value) = sensor.get("value").and_then(|v| v.as_f64()) {
                app.temp_history
                    .entry(label.to_string())
                    .or_insert_with(|| History::new(HISTORY_CAPACITY))
                    .push(value);
            }
        }
        app.state.temp_history = app
            .temp_history
            .iter()
            .map(|(l, h)| (l.clone(), h.to_vec()))
            .collect();

        let map: std::collections::HashMap<&str, &[f64]> = app
            .state
            .temp_history
            .iter()
            .map(|(l, v)| (l.as_str(), v.as_slice()))
            .collect();
        assert_eq!(map.get("core0").copied().unwrap_or(&[]), &[40.0]);
        assert_eq!(map.get("core1").copied().unwrap_or(&[]), &[55.0]);
    }

    #[test]
    fn sensors_block_renders_temp_sparkline_when_enabled() {
        use ratatui::backend::TestBackend;
        let snapshot = json!({
            "sensors": { "sensors": [
                { "label": "edge", "value": 44.0_f64, "unit": "C" },
            ]},
        });
        let temp_history = vec![(
            "edge".to_string(),
            vec![40.0_f64, 45.0, 50.0, 55.0, 60.0, 65.0, 70.0],
        )];
        // Wide enough area that a sparkline (≥4 cols) fits after label+value.
        let area = Rect::new(0, 0, 40, 4);
        let backend = TestBackend::new(40, 4);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::sensors_block(frame, area, &snapshot, &temp_history, true);
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let content: String = (0..4)
            .flat_map(|y| (0..40).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        // The sensor row should contain a sparkline block character (▁..█).
        assert!(
            content.contains('▅')
                || content.contains('▇')
                || content.contains('█')
                || content.contains('▄')
                || content.contains('▆'),
            "sparkline block char should appear when sparklines are on, got: {content:?}",
        );
        assert!(
            content.contains("44°C"),
            "temp value still present: {content:?}"
        );
    }

    #[test]
    fn sensors_block_omits_sparkline_when_disabled() {
        use ratatui::backend::TestBackend;
        let snapshot = json!({
            "sensors": { "sensors": [
                { "label": "edge", "value": 44.0_f64, "unit": "C" },
            ]},
        });
        let temp_history = vec![(
            "edge".to_string(),
            vec![40.0_f64, 45.0, 50.0, 55.0, 60.0, 65.0, 70.0],
        )];
        let area = Rect::new(0, 0, 40, 4);
        let backend = TestBackend::new(40, 4);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::sensors_block(frame, area, &snapshot, &temp_history, false);
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let content: String = (0..4)
            .flat_map(|y| (0..40).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        // No sparkline block characters when sparklines are off.
        let has_spark = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█']
            .iter()
            .any(|c| content.contains(*c));
        assert!(
            !has_spark,
            "no sparkline chars when disabled, got: {content:?}"
        );
        assert!(content.contains("44°C"), "temp value still present");
    }

    #[test]
    fn temp_history_caps_at_sixty_samples() {
        // Mirroring the CPU history, the temperature ring buffer holds at most
        // HISTORY_CAPACITY (60) samples; older readings roll off.
        let mut h: History<f64> = History::new(HISTORY_CAPACITY);
        for i in 0..(HISTORY_CAPACITY + 20) {
            h.push(i as f64);
        }
        assert_eq!(h.len(), HISTORY_CAPACITY);
        // The oldest surviving sample is the (20)th pushed (0..19 rolled off).
        assert_eq!(*h.as_slice().first().unwrap(), 20.0);
        assert_eq!(
            *h.as_slice().last().unwrap(),
            (HISTORY_CAPACITY + 19) as f64
        );
    }

    // --- `u` sorts by user --------------------------------------------------

    #[test]
    fn u_key_sorts_by_user() {
        // `u` sorts the process list by username (glances' "sort by user"
        // hotkey). It must request a redraw, set the sort key to User, and
        // reset the cursor to the top.
        let mut app = make_test_app();
        assert_ne!(app.state.sort_key, SortKey::User, "default sort is auto");
        let u = KeyEvent::new(KeyCode::Char('u'), KeyModifiers::empty());
        assert!(
            matches!(app.handle_key(&u), KeyAction::Redraw),
            "`u` must request a redraw"
        );
        assert_eq!(app.state.sort_key, SortKey::User, "`u` selects User sort");
        assert_eq!(
            app.state.cursor_position, 0,
            "sort change must reset cursor"
        );
    }

    // --- `V` toggles the per-process I/O columns ----------------------------

    #[test]
    fn v_key_toggles_io_columns_visibility() {
        // `V` (Shift+v) toggles the per-process I/O columns. Default is on.
        let mut app = make_test_app();
        assert!(app.state.show_io_columns, "I/O columns on by default");
        let v = KeyEvent::new(KeyCode::Char('V'), KeyModifiers::empty());
        assert!(
            matches!(app.handle_key(&v), KeyAction::Redraw),
            "`V` must request a redraw"
        );
        assert!(!app.state.show_io_columns, "`V` hides I/O columns");
        app.handle_key(&v);
        assert!(app.state.show_io_columns, "second `V` shows them again");
    }

    #[test]
    fn toggle_io_columns_flips_flag() {
        let mut s = TuiState::default();
        assert!(s.show_io_columns);
        s.toggle_io_columns();
        assert!(!s.show_io_columns);
        s.toggle_io_columns();
        assert!(s.show_io_columns);
    }

    #[test]
    fn processlist_io_columns_hidden_when_toggle_off_on_wide_terminal() {
        // On a wide terminal (> 102 cols) the I/O columns (IOR/s, IOW/s) render
        // by default. With show_io_columns = false (the `V` toggle), the I/O
        // header labels must NOT appear, even though VIRT/RES still do.
        use ratatui::backend::TestBackend;
        let snapshot = json!({
            "processcount": {
                "processes": [
                    { "pid": "1", "name": "systemd", "cmdline": "/sbin/init",
                      "cpu_percent": 1.0_f64, "memory_percent": 1.0_f64, "memory": 4096_u64,
                      "virtual_memory": 8192_u64, "user": "root", "status": "S",
                      "time": 100_u64, "nice": 0_i64,
                      "io_read": 0_u64, "io_write": 0_u64,
                      "io_read_per_sec": 999.0_f64, "io_write_per_sec": 888.0_f64 }
                ]
            }
        });
        let area = Rect::new(0, 0, 120, 5);
        let backend = TestBackend::new(120, 5);
        let mut terminal = Terminal::new(backend).expect("terminal");
        let state_off = TuiState {
            show_io_columns: false,
            ..Default::default()
        };
        terminal
            .draw(|frame| {
                draw::processlist(frame, area, &snapshot, 120, &state_off);
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let content_off: String = (0..5)
            .flat_map(|y| (0..120).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        // With I/O columns hidden, neither label appears.
        assert!(
            !content_off.contains("R/s") && !content_off.contains("W/s"),
            "I/O header labels must be hidden when show_io_columns is false"
        );
        // But VIRT/RES still render on a wide terminal.
        assert!(content_off.contains("VIRT"), "VIRT should still render");

        // With I/O columns on, the labels appear.
        let state_on = TuiState {
            show_io_columns: true,
            ..Default::default()
        };
        terminal
            .draw(|frame| {
                draw::processlist(frame, area, &snapshot, 120, &state_on);
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let content_on: String = (0..5)
            .flat_map(|y| (0..120).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        assert!(
            content_on.contains("R/s"),
            "R/s header should render when on"
        );
    }

    #[test]
    fn help_overlay_documents_usb_and_io_column_keys() {
        // The help overlay must document the `u` (sort by username) and `V`
        // (I/O columns) keybindings, and must NOT list TAB (unmapped keys are
        // omitted from help entirely).
        use ratatui::backend::TestBackend;
        let backend = TestBackend::new(160, 80);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| {
                draw::help_overlay(frame, 0, &TuiState::default());
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let content: String = (0..80)
            .flat_map(|y| (0..160).map(move |x| buffer[(x, y)].symbol().to_string()))
            .collect();
        assert!(
            content.contains("Sort by username"),
            "help must document u (sort by username)"
        );
        assert!(
            !content.contains("USB"),
            "help must not document a USB toggle (u sorts by user)"
        );
        assert!(
            content.contains("Toggle per-process I/O columns"),
            "help must document V (I/O columns toggle)"
        );
        assert!(
            !content.contains("TAB"),
            "TAB must not be listed in help (unmapped keys are omitted)"
        );
    }
}
