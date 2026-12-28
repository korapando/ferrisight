//! Braille area charts — the zoom-graph engine (`B` view).
//!
//! Each terminal cell holds a 2×4 grid of braille dots (U+2800 block), giving
//! 2× horizontal and 4× vertical resolution over ordinary block characters.
//! [`braille_area_cells`] renders a **filled area chart**: every dot-column
//! is one (max-pooled) sample bucket, filled from the baseline up to the
//! scaled value — the same shape btop draws.
//!
//! The functions here are pure (data in, cells out) so they are unit-testable
//! without a terminal; the TUI layer wraps the cells in colored spans.

/// Unicode braille pattern base (all dots blank).
const BRAILLE_BASE: u32 = 0x2800;

/// Bit for the dot at `(x, y)` within a braille cell, where `x` ∈ {0,1} is
/// the dot column and `y` ∈ {0..3} is the dot row **from the top**.
///
/// Braille dot numbering (bit values):
/// ```text
/// (0,0)=0x01  (1,0)=0x08
/// (0,1)=0x02  (1,1)=0x10
/// (0,2)=0x04  (1,2)=0x20
/// (0,3)=0x40  (1,3)=0x80
/// ```
fn dot_bit(x: usize, y: usize) -> u32 {
    match (x, y) {
        (0, 0) => 0x01,
        (0, 1) => 0x02,
        (0, 2) => 0x04,
        (0, 3) => 0x40,
        (1, 0) => 0x08,
        (1, 1) => 0x10,
        (1, 2) => 0x20,
        (1, 3) => 0x80,
        _ => 0,
    }
}

/// One rendered cell of the chart: the braille character plus the maximum
/// value it covers (for severity coloring by the caller).
pub type GraphCell = (char, f64);

/// Render `data` (oldest → newest) as a filled braille area chart of
/// `width` × `height` **cells**, scaling values into the `[lo, hi]` domain.
///
/// Returns `height` rows (top row first) of `width` cells each. Every cell is
/// `(char, value)` where `value` is the largest sample covered by that cell's
/// two dot-columns — callers color cells with it. Cells above the area are
/// blank braille (renders as empty space of consistent width).
///
/// - Samples are bucketed into `width × 2` dot-columns, **max-pooled** (a
///   1-tick spike always shows).
/// - When there are fewer samples than dot-columns, the chart is left-aligned
///   (history grows rightward), matching the sparklines.
/// - Values are clamped into `[lo, hi]`; a zero/negative domain yields an
///   empty chart rather than a panic.
/// - Every column holding a finite sample lights at least one dot, so a
///   flat-zero series reads as a baseline rather than as no data at all.
///   Non-finite samples (the holes a driver leaves when it stops reporting a
///   field) light nothing.
pub fn braille_area_cells(
    data: &[f64],
    width: usize,
    height: usize,
    lo: f64,
    hi: f64,
) -> Vec<Vec<GraphCell>> {
    let blank = char::from_u32(BRAILLE_BASE).unwrap_or(' ');
    let mut rows = vec![vec![(blank, 0.0); width]; height];
    if width == 0 || height == 0 || data.is_empty() || hi <= lo {
        return rows;
    }

    let dot_cols = width * 2;
    let dot_rows = height * 4;

    // Bucket samples into dot-columns (max-pooled). Fewer samples than
    // columns → one sample per column, left-aligned.
    let col_value = |col: usize| -> Option<f64> {
        if data.len() >= dot_cols {
            let start = col * data.len() / dot_cols;
            let end = (((col + 1) * data.len()) / dot_cols)
                .max(start + 1)
                .min(data.len());
            Some(
                data[start..end]
                    .iter()
                    .copied()
                    .fold(f64::NEG_INFINITY, f64::max),
            )
        } else {
            data.get(col).copied()
        }
    };

    // Cell-bit grid, filled column by column from the baseline upward.
    let mut bits = vec![vec![0u32; width]; height];
    for col in 0..dot_cols {
        let Some(v) = col_value(col) else { continue };
        let norm = ((v - lo) / (hi - lo)).clamp(0.0, 1.0);
        // Number of lit dots in this column (round, min 1 for any column
        // that carries a reading — including a reading of exactly zero).
        //
        // The baseline is what separates "measured, and it was nothing" from
        // "not measured". Without it an idle GPU's utilisation chart is
        // pixel-for-pixel identical to a chart with no data behind it, and
        // idle is what a GPU mostly is. Non-finite values are the exception:
        // a NaN is a hole the driver left, and a hole must stay empty.
        let mut lit = (norm * dot_rows as f64).round() as usize;
        if lit == 0 && v.is_finite() {
            lit = 1;
        }
        let cell_x = col / 2;
        let dot_x = col % 2;
        for k in 0..lit.min(dot_rows) {
            // k-th dot from the BOTTOM of the chart.
            let dot_row_from_top = dot_rows - 1 - k;
            let cell_y = dot_row_from_top / 4;
            let dot_y = dot_row_from_top % 4;
            bits[cell_y][cell_x] |= dot_bit(dot_x, dot_y);
        }
        // Track the max value per cell for coloring.
        for row in &mut rows {
            let (_, val) = &mut row[cell_x];
            if v > *val {
                *val = v;
            }
        }
    }

    for (y, row) in rows.iter_mut().enumerate() {
        for (x, cell) in row.iter_mut().enumerate() {
            cell.0 = char::from_u32(BRAILLE_BASE + bits[y][x]).unwrap_or(' ');
        }
    }
    rows
}

/// Round `max` up to a "nice" chart ceiling (1/2/5 × 10^n), so rate charts
/// get axis labels like 50Mb instead of 47.3Mb. Returns at least `min_top`.
pub fn nice_ceiling(max: f64, min_top: f64) -> f64 {
    if !max.is_finite() || max <= min_top {
        return min_top;
    }
    let exp = max.log10().floor();
    let base = 10f64.powf(exp);
    let mantissa = max / base;
    let nice = if mantissa <= 1.0 {
        1.0
    } else if mantissa <= 2.0 {
        2.0
    } else if mantissa <= 5.0 {
        5.0
    } else {
        10.0
    };
    (nice * base).max(min_top)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lit_dots(rows: &[Vec<GraphCell>]) -> u32 {
        rows.iter()
            .flat_map(|r| r.iter())
            .map(|(c, _)| (*c as u32 - BRAILLE_BASE).count_ones())
            .sum()
    }

    #[test]
    fn empty_data_renders_blank_grid() {
        let rows = braille_area_cells(&[], 10, 4, 0.0, 100.0);
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].len(), 10);
        assert_eq!(lit_dots(&rows), 0);
    }

    #[test]
    fn full_scale_fills_every_dot_column() {
        // A flat 100% series over exactly width*2 samples lights the full
        // column height everywhere.
        let data = vec![100.0; 20];
        let rows = braille_area_cells(&data, 10, 4, 0.0, 100.0);
        // 10 cells × 2 dot-cols × 16 dot-rows = 320 dots.
        assert_eq!(lit_dots(&rows), 320);
    }

    #[test]
    fn half_scale_fills_bottom_half() {
        let data = vec![50.0; 20];
        let rows = braille_area_cells(&data, 10, 4, 0.0, 100.0);
        // Half of 320.
        assert_eq!(lit_dots(&rows), 160);
        // The top half must be blank, the bottom rows lit.
        assert_eq!(lit_dots(&rows[..2]), 0);
        assert_eq!(lit_dots(&rows[2..]), 160);
    }

    #[test]
    fn nonzero_value_always_lights_at_least_one_dot() {
        let data = vec![0.5; 20]; // 0.5% of a 0–100 domain: sub-dot
        let rows = braille_area_cells(&data, 10, 4, 0.0, 100.0);
        assert!(lit_dots(&rows) >= 20, "one dot per column minimum");
    }

    #[test]
    fn spike_survives_max_pooled_downsampling() {
        let mut data = vec![0.0; 300];
        data[137] = 100.0;
        let rows = braille_area_cells(&data, 20, 4, 0.0, 100.0);
        // Some cell must carry the full-scale value for coloring…
        let max_val = rows
            .iter()
            .flat_map(|r| r.iter())
            .map(|(_, v)| *v)
            .fold(0.0f64, f64::max);
        assert_eq!(max_val, 100.0);
        // …and the top row must have at least one lit dot (the spike column).
        assert!(lit_dots(&rows[..1]) > 0, "spike reaches the top row");
    }

    #[test]
    fn cells_carry_column_max_for_coloring() {
        let data = vec![10.0; 40];
        let rows = braille_area_cells(&data, 20, 4, 0.0, 100.0);
        assert!(rows.iter().flat_map(|r| r.iter()).all(|(_, v)| *v == 10.0));
    }

    /// A flat-zero series draws its baseline. Otherwise "the GPU is idle" and
    /// "there is no GPU data" render as the same empty rectangle.
    #[test]
    fn a_zero_series_draws_a_baseline() {
        let rows = braille_area_cells(&[0.0; 20], 10, 4, 0.0, 100.0);
        assert_eq!(lit_dots(&rows), 20, "one dot per dot-column, at the floor");
        assert_eq!(lit_dots(&rows[..3]), 0, "and nothing above it");
    }

    /// A hole is not a zero. A driver that stops reporting temperature leaves
    /// NaN, and NaN must draw nothing at all.
    #[test]
    fn non_finite_samples_light_nothing() {
        let rows = braille_area_cells(&[f64::NAN; 20], 10, 4, 0.0, 100.0);
        assert_eq!(lit_dots(&rows), 0);
        // Mixed: only the real samples draw, and the max-pooling that picks
        // a column's value ignores the NaNs beside them.
        let mut data = vec![f64::NAN; 20];
        data[4] = 100.0;
        let rows = braille_area_cells(&data, 10, 4, 0.0, 100.0);
        assert_eq!(lit_dots(&rows), 16, "one full dot-column, nothing else");
    }

    #[test]
    fn degenerate_domain_is_safe() {
        let rows = braille_area_cells(&[5.0, 6.0], 10, 4, 0.0, 0.0);
        assert_eq!(lit_dots(&rows), 0);
    }

    #[test]
    fn nice_ceiling_rounds_up_to_1_2_5() {
        assert_eq!(nice_ceiling(47.3, 1.0), 50.0);
        assert_eq!(nice_ceiling(3.2, 1.0), 5.0);
        assert_eq!(nice_ceiling(1.5, 1.0), 2.0);
        assert_eq!(nice_ceiling(9.9, 1.0), 10.0);
        assert_eq!(nice_ceiling(150_000.0, 1.0), 200_000.0);
        // Floors at min_top for tiny/absent maxima.
        assert_eq!(nice_ceiling(0.0, 1024.0), 1024.0);
    }
}
