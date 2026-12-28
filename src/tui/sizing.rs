//! How tall a panel needs to be, before anything is drawn.
//!
//! Height depends on content — the number of cores, whether any GPU is
//! present — so the layout pass has to ask these before it can split the
//! screen. Kept apart from the drawing that consumes them.

use serde_json::Value;

use super::format::u64_at;

/// Width (in chars) of a single per-CPU core cell: `"{idx}: {bar} {pct}"` →
/// `"{:>3}: {bar(3)} {:>3}%"` = 3 + 1 + 1 + 3 + 1 + 3 + 1 = 13. The 3-char
/// index keeps the grid aligned on ≥100-core machines (a 2-char index
/// overflowed at core 100 and shifted every later cell in the row).
pub(crate) const PERCPU_CELL_W: usize = 13;

/// Gap (in chars) between per-CPU core cells in the same row.
pub(crate) const PERCPU_CELL_GAP: usize = 3;

/// The number of per-CPU core cells that fit in one row of the full-width
/// per-CPU strip.
///
/// Each cell is `PERCPU_CELL_W` chars wide (`"{idx}: {bar} {pct}"`); cells are
/// separated by a 3-char gap, so a row holds `1 + (width - cell) / (cell + gap)`
/// cells. The last cell needs no trailing gap, so this accounts for the gaps
/// between cells (not after the last). Shared by [`compute_percpu_height`] and
/// [`draw_percpu_full_width`] so the height estimate matches the renderer.
pub(crate) fn percpu_cols_per_row(width: usize) -> usize {
    if width < PERCPU_CELL_W {
        return 1;
    }
    // First cell takes CELL_W; each additional cell takes GAP + CELL_W.
    1 + (width - PERCPU_CELL_W) / (PERCPU_CELL_W + PERCPU_CELL_GAP)
}

/// Height of the full-width GPU expansion strip (`G` key): one row per GPU
/// plus up to 3 top GPU-memory process rows, capped at a third of the
/// terminal. Zero when collapsed or no GPU is present.
pub(crate) fn compute_gpuex_height(term_height: u16, snapshot: &Value, show: bool) -> u16 {
    if !show {
        return 0;
    }
    let gpus = snapshot
        .get("gpu")
        .and_then(|g| g.get("gpus"))
        .and_then(|g| g.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    if gpus == 0 {
        return 0;
    }
    let procs = snapshot
        .get("gpu")
        .and_then(|g| g.get("gpu_processes"))
        .and_then(|g| g.as_array())
        .map(|a| a.len().min(3))
        .unwrap_or(0);
    ((gpus + procs) as u16).min(term_height / 3)
}

/// Compute the height of the full-width per-CPU strip (shown when the `1`-key
/// expansion is on).
///
/// Returns `0` when expansion is off or there are no cores. Otherwise the
/// cores are distributed horizontally (htop-style, as many per row as the full
/// terminal width allows — ~13 chars per cell), so the row count is
/// `ceil(num_cores / cols_per_row)`. The strip is capped at half the terminal
/// height so the process list never collapses entirely. The aggregate CPU
/// header lines stay in the compact top bar; this height is just the core rows.
pub(crate) fn compute_percpu_height(
    term_height: u16,
    term_width: u16,
    snapshot: &Value,
    show_percpu: bool,
) -> u16 {
    if !show_percpu {
        return 0;
    }
    // Number of logical cores (percpu array length, falling back to cpu.cpucore).
    let num_cores = snapshot
        .get("percpu")
        .and_then(|c| c.as_array())
        .map(|a| a.len() as u16)
        .or_else(|| u64_at(snapshot, "cpu", "cpucore").map(|n| n as u16))
        .unwrap_or(0);
    if num_cores == 0 {
        return 0;
    }
    // Use the same cols-per-row computation as the renderer so the height
    // estimate matches exactly (no clipping from a mismatched row count).
    let cols_per_row = percpu_cols_per_row((term_width as usize).saturating_sub(2)) as u16;
    let core_rows = num_cores.div_ceil(cols_per_row);
    // Cap at half the terminal height (leave room for the body). Reserve at
    // least one row as a floor so the strip is always visible when there are
    // cores (even on a short terminal).
    let cap = (term_height / 2).max(core_rows.min(1));
    core_rows.min(cap)
}
