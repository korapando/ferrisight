//! Progress bars, sparklines, and byte/percent/uptime/rate formatting.
//!
//! The bar and sparkline helpers produce plain `String` values (not ratatui
//! widgets) so they can be embedded inline in [`Paragraph`][ratatui::widgets::Paragraph]
//! lines alongside labels and percentages — exactly how glances composes its
//! cursor-based curses output.
//!
//! The `format_*` helpers mirror glances' `auto_unit` / `curse_add_stat`
//! formatting so the TUI output matches the upstream layout byte-for-byte.

/// Unicode block characters for sparklines, ordered from lowest to highest.
const SPARK_BLOCKS: &[char] = &['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// Filled portion of a progress bar.
const BAR_FILLED: char = '█';

/// Empty portion of a progress bar.
const BAR_EMPTY: char = '░';

/// Partial-cell fills for the progress bar's boundary cell, in eighths
/// (index 1 = ⅛ filled … index 7 = ⅞ filled). Gives `bar()` 8× the
/// resolution of whole cells, so low-but-nonzero values (2% CPU on a short
/// bar) render a sliver instead of an empty bar.
const BAR_EIGHTHS: &[char] = &[' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉'];

// ---------------------------------------------------------------------------
// Progress bar
// ---------------------------------------------------------------------------

/// Render a fixed-width progress bar from a percentage, with sub-cell
/// (eighth-block) resolution on the boundary cell.
///
/// The returned string is exactly `width` characters long. The percentage is
/// clamped to `[0, 100]` and `NaN` is treated as `0`.
///
/// ```
/// assert_eq!(ferrisight::tui::bars::bar(60.0, 10), "██████░░░░");
/// assert_eq!(ferrisight::tui::bars::bar(50.0, 3), "█▌░");
/// ```
pub fn bar(percent: f64, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let p = if percent.is_nan() {
        0.0
    } else {
        percent.clamp(0.0, 100.0) / 100.0
    };
    let cells = p * width as f64;
    let mut full = cells.floor() as usize;
    // The fractional cell, in eighths (0–8; 8 rolls over into a full cell).
    let mut eighths = ((cells - full as f64) * 8.0).round() as usize;
    if eighths == 8 {
        full += 1;
        eighths = 0;
    }
    let full = full.min(width);

    let mut s = String::with_capacity(width * 3);
    s.extend(std::iter::repeat_n(BAR_FILLED, full));
    if eighths > 0 && full < width {
        s.push(BAR_EIGHTHS[eighths]);
    }
    let used = full + usize::from(eighths > 0 && full < width);
    s.extend(std::iter::repeat_n(BAR_EMPTY, width - used));
    s
}

/// Render a quicklook-style labeled bar: `LABEL [████████░░░░] 45.2%`.
///
/// This matches glances' quicklook output format where a 4-char label (CPU,
/// MEM, SWP) is followed by a bar and a percentage. The bar width is
/// `width` characters; the returned string is `label + " " + bar + " " + pct`.
pub fn labeled_bar(label: &str, percent: f64, width: usize) -> String {
    let bar_str = bar(percent, width);
    format!(
        "{label} {bar_str} {pct:.1}%",
        pct = percent.clamp(0.0, 100.0)
    )
}

// ---------------------------------------------------------------------------
// Sparkline
// ---------------------------------------------------------------------------

/// Render a sparkline from a slice of `f64` values using unicode block
/// characters (`▁▂▃▄▅▆▇█`), auto-scaled to the data's own min/max.
///
/// The output is exactly `width` characters wide:
/// - If `data` is longer than `width`, samples are bucketed per output cell
///   and each bucket renders its **maximum** (max-pooling — a short spike is
///   preserved instead of dropped between sample points).
/// - If `data` is shorter than `width`, the output is right-padded with
///   spaces (oldest sample at the left edge, history grows rightward).
/// - Values are normalized to the data's own min/max, so the full block range
///   is always used. A flat series (min == max) renders as the middle block.
/// - Empty data returns `width` spaces.
///
/// Auto-scaling maximizes visible detail but hides absolute level (a flat
/// 100% and a flat 5% look identical). For percentage series use
/// [`sparkline_pct`] (fixed 0–100 domain); for slow-moving series like
/// temperatures use [`sparkline_min_span`] so ±1-unit noise doesn't render as
/// a full-scale zigzag.
pub fn sparkline(data: &[f64], width: usize) -> String {
    sparkline_scaled(data, width, None, 0.0)
}

/// Sparkline over a **fixed 0–100 domain** — the right scale for percentage
/// series (CPU/MEM/GPU/SWAP): a flat 100% renders all-full blocks, a flat 3%
/// renders all-low blocks, and the shape is comparable across panels.
pub fn sparkline_pct(data: &[f64], width: usize) -> String {
    sparkline_scaled(data, width, Some((0.0, 100.0)), 0.0)
}

/// Auto-scaled sparkline whose domain is widened to at least `min_span`
/// (centered on the data's midpoint). Use for series like temperatures where
/// min-max normalization would otherwise amplify a ±1° wobble into a
/// full-scale ▁█▁█ zigzag.
pub fn sparkline_min_span(data: &[f64], width: usize, min_span: f64) -> String {
    sparkline_scaled(data, width, None, min_span)
}

/// Per-cell sparkline data over the fixed 0–100 domain: each entry is the
/// block character **plus the (max-pooled) value it encodes**, so callers can
/// color every cell by its own severity — a load spike glows red inside an
/// otherwise green trace. Same bucketing/padding rules as [`sparkline_pct`];
/// padding cells carry a space and value 0.
pub fn sparkline_pct_cells(data: &[f64], width: usize) -> Vec<(char, f64)> {
    if width == 0 {
        return Vec::new();
    }
    if data.is_empty() {
        return vec![(' ', 0.0); width];
    }
    let block_for = |v: f64| -> char {
        let normalized = (v / 100.0).clamp(0.0, 1.0);
        let block_idx = (normalized * (SPARK_BLOCKS.len() - 1) as f64).round() as usize;
        SPARK_BLOCKS[block_idx.min(SPARK_BLOCKS.len() - 1)]
    };
    let mut out = Vec::with_capacity(width);
    if data.len() > width {
        for i in 0..width {
            let start = i * data.len() / width;
            let end = (((i + 1) * data.len()) / width)
                .max(start + 1)
                .min(data.len());
            let v = data[start..end]
                .iter()
                .copied()
                .fold(f64::NEG_INFINITY, f64::max);
            out.push((block_for(v), v));
        }
    } else {
        for &v in data {
            out.push((block_for(v), v));
        }
        for _ in data.len()..width {
            out.push((' ', 0.0));
        }
    }
    out
}

/// Shared sparkline core: optional fixed domain, minimum domain span, and
/// per-cell max-pooling when downsampling.
fn sparkline_scaled(
    data: &[f64],
    width: usize,
    domain: Option<(f64, f64)>,
    min_span: f64,
) -> String {
    if width == 0 {
        return String::new();
    }
    if data.is_empty() {
        return " ".repeat(width);
    }

    let dmin = data.iter().copied().fold(f64::INFINITY, f64::min);
    let dmax = data.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let (lo, hi) = match domain {
        Some((lo, hi)) => (lo, hi),
        None if (dmax - dmin) < min_span => {
            // Widen a too-narrow domain symmetrically around the midpoint so
            // small noise stays visually small.
            let mid = (dmax + dmin) / 2.0;
            (mid - min_span / 2.0, mid + min_span / 2.0)
        }
        None => (dmin, dmax),
    };
    let range = hi - lo;

    let block_for = |v: f64| -> char {
        let normalized = if range > 0.0 {
            ((v - lo) / range).clamp(0.0, 1.0)
        } else {
            0.5
        };
        let block_idx = (normalized * (SPARK_BLOCKS.len() - 1) as f64).round() as usize;
        SPARK_BLOCKS[block_idx.min(SPARK_BLOCKS.len() - 1)]
    };

    let mut s = String::with_capacity(width * 3);
    if data.len() > width {
        // Bucket per output cell, oldest → newest, rendering each bucket's
        // max so short spikes survive the downsampling.
        for i in 0..width {
            let start = i * data.len() / width;
            let end = (((i + 1) * data.len()) / width)
                .max(start + 1)
                .min(data.len());
            let v = data[start..end]
                .iter()
                .copied()
                .fold(f64::NEG_INFINITY, f64::max);
            s.push(block_for(v));
        }
    } else {
        for &v in data {
            s.push(block_for(v));
        }
        // Right-pad with spaces so the string is exactly `width` chars. Newest
        // data stays at the left edge next to its column label; a growing
        // history extends rightward instead of jumping from the right edge to
        // the left once the buffer fills.
        for _ in data.len()..width {
            s.push(' ');
        }
    }
    s
}

// ---------------------------------------------------------------------------
// Glances auto_unit formatting
// ---------------------------------------------------------------------------

/// SI suffix table (K, M, G, T, P, E, Z, Y) with their binary (1024-based)
/// divisors, matching glances' `auto_unit`.
const UNIT_SYMBOLS: &[(&str, f64)] = &[
    ("Y", 1_208_925_819_614_629_174_706_176.0),
    ("Z", 1_180_591_620_717_411_303_424.0),
    ("E", 1_152_921_504_606_846_976.0),
    ("P", 1_125_899_906_842_624.0),
    ("T", 1_099_511_627_776.0),
    ("G", 1_073_741_824.0),
    ("M", 1_048_576.0),
    ("K", 1024.0),
];

/// Human-readable byte/number formatting matching glances' `auto_unit`.
///
/// Glances uses binary (1024-based) suffixes K, M, G, T, … and adjusts decimal
/// precision by magnitude:
/// - `value <= 9.995` → 2 decimals (e.g. `4.94G`)
/// - `value < 99.95` → 1 decimal (e.g. `41.9G`)
/// - `value >= 99.95` → 0 decimals (e.g. `585M`)
/// - K → always 0 decimals (`1024K`)
/// - 0 → `0`
///
/// A translation of `auto_unit` in glances' `glances/globals.py`,
/// Copyright Nicolas Hennion, LGPL-3.0-only.
pub fn auto_unit(number: f64) -> String {
    if number == 0.0 {
        return "0".to_string();
    }
    if number.is_nan() || number < 0.0 {
        return "0".to_string();
    }

    for &(symbol, divisor) in UNIT_SYMBOLS {
        let value = number / divisor;
        if value > 1.0 {
            let decimal = if symbol == "K" {
                0
            } else if value <= 9.995 {
                2
            } else if value < 99.95 {
                1
            } else {
                0
            };
            return format!("{value:.decimal$}{symbol}");
        }
    }
    // Below 1024 → raw number with 0 decimals.
    format!("{number:.0}")
}

/// Format bytes as a human-readable string (glances `auto_unit` style).
///
/// e.g. `8.2G`, `45.6K`, `1.2T`, `0`, `500`.
pub fn format_bytes(bytes: u64) -> String {
    auto_unit(bytes as f64)
}

/// Format a percentage right-aligned to 5 characters: `"12.3%"`, `" 0.0%"`.
///
/// Glances uses `{:5.1}%` for most percentage displays.
pub fn format_percent(pct: f64) -> String {
    format!("{:5.1}%", pct.clamp(0.0, 100.0))
}

/// Format an uptime/elapsed duration compactly:
/// - `>= 1 day` → `Nd HH:MM` (e.g. `1d 20:32`)
/// - `>= 1 hour` → `H:MM:SS` (e.g. `20:32:42`)
/// - otherwise → `M:SS` (e.g. `15:42`)
pub fn format_uptime(secs: u64) -> String {
    let days = secs / 86400;
    let hours = (secs % 86400) / 3600;
    let mins = (secs % 3600) / 60;
    let s = secs % 60;
    if days > 0 {
        format!("{days}d {hours:02}:{mins:02}")
    } else if hours > 0 {
        format!("{hours}:{mins:02}:{s:02}")
    } else {
        format!("{mins}:{s:02}")
    }
}

/// Uptime for a **fixed-width table column**, never wider than 8 display
/// columns.
///
/// [`format_uptime`] is unbounded — at ten days it emits `"23d 18:14"` (9
/// chars), which overflows the process list's `{:>8}` TIME+ cell and shifts
/// every column after it on that row. Precision is traded for a hard width
/// bound as the magnitude grows, which is the right trade in a table:
///
/// | uptime      | rendered    | width |
/// |-------------|-------------|-------|
/// | 45s         | `0:45`      | 4     |
/// | 6h25m5s     | `6:25:05`   | 7     |
/// | 5d 18h14m   | `5d 18:14`  | 8     |
/// | 23d 18h     | `23d 18h`   | 7     |
/// | 365d 18h    | `365d 18h`  | 8     |
/// | 4000d       | `4000d`     | 5     |
pub fn format_uptime_col(secs: u64) -> String {
    let days = secs / 86400;
    let hours = (secs % 86400) / 3600;
    match days {
        0 => format_uptime(secs),
        1..=9 => format!("{days}d {hours:02}:{:02}", (secs % 3600) / 60),
        10..=999 => format!("{days}d {hours:02}h"),
        // Clamped so the bound holds even for nonsense inputs (a corrupt
        // start time); anything past ~27 years is meaningless anyway.
        _ => format!("{}d", days.min(9_999_999)),
    }
}

/// Episode duration for a narrow column, never wider than 5 display columns
/// (the ALERTS panel's `{:>5}` cell). An hours-long ongoing episode would
/// otherwise render `"1:30:05"` and shift the metric column.
pub fn format_duration_col(secs: u64) -> String {
    let days = secs / 86400;
    let hours = (secs % 86400) / 3600;
    let mins = (secs % 3600) / 60;
    if days >= 100 {
        format!("{}d", days.min(9999))
    } else if days > 0 {
        format!("{days}d{hours}h")
    } else if hours > 0 {
        format!("{hours}h{mins:02}")
    } else {
        format!("{mins}:{:02}", secs % 60)
    }
}

/// Format a BYTE rate (bytes per second): `12.3KB` or `0B`.
///
/// The per-second rate is implied by the column header (e.g. `Rx/s`, `Tx/s`,
/// `Read/s`), so the formatted value carries the magnitude suffix only — no
/// `/s`. The suffix is an uppercase `B` (bytes): the old glances-style
/// lowercase `b` universally reads as *bits* and mislabeled every rate on
/// screen by a factor of 8. Bit rates (the `b` toggle) use
/// [`format_rate_bits`].
pub fn format_rate(bytes_per_sec: f64) -> String {
    if bytes_per_sec.is_nan() || bytes_per_sec <= 0.0 {
        return "0B".to_string();
    }
    if bytes_per_sec < 1024.0 {
        return format!("{bytes_per_sec:.0}B");
    }
    format!("{}B", auto_unit(bytes_per_sec))
}

/// Format a BIT rate (bits per second, already multiplied by 8): `96Kb`.
/// The lowercase `b` correctly denotes bits here — used only when the
/// network block's bits/s toggle is active.
pub fn format_rate_bits(bits_per_sec: f64) -> String {
    if bits_per_sec.is_nan() || bits_per_sec <= 0.0 {
        return "0b".to_string();
    }
    if bits_per_sec < 1024.0 {
        return format!("{bits_per_sec:.0}b");
    }
    format!("{}b", auto_unit(bits_per_sec))
}

/// Format a rate (bytes per second) with an explicit `/s` suffix, e.g.
/// `12.3Kb/s` or `0b/s`.
///
/// Unlike [`format_rate`] (which omits `/s` because the column header implies
/// the per-second rate), this is used for the Docker container table, whose
/// per-row `Rx`/`Tx` values are rates that should carry the `/s` suffix
/// explicitly so they are unambiguous alongside the cumulative-looking
/// `MEM` column in the same row.
pub fn format_rate_per_sec(bytes_per_sec: f64) -> String {
    format!("{}/s", format_rate(bytes_per_sec))
}

/// Format a temperature value with its unit: `44°C`.
pub fn format_temp(value: f64, unit: &str) -> String {
    format!("{value:.0}{unit}")
}

// ---------------------------------------------------------------------------
// Legacy compat (kept for any external callers)
// ---------------------------------------------------------------------------

/// Human-readable byte count using binary suffixes (B, KiB, MiB, GiB, TiB).
///
/// Prefer [`format_bytes`] for glances-exact output; this older helper uses
/// the `iB` suffix convention.
pub fn humanize_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    const TIB: f64 = GIB * 1024.0;
    let b = bytes as f64;
    if b >= TIB {
        format!("{:.1}TiB", b / TIB)
    } else if b >= GIB {
        format!("{:.1}GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1}MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1}KiB", b / KIB)
    } else {
        format!("{bytes}B")
    }
}

/// Human-readable rate (bytes per second, `iB/s` suffix).
///
/// Prefer [`format_rate`] for glances-exact output.
pub fn humanize_rate(bytes_per_sec: f64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    if bytes_per_sec.is_nan() || bytes_per_sec < 0.0 {
        return "0B/s".to_string();
    }
    if bytes_per_sec >= GIB {
        format!("{:.1}GiB/s", bytes_per_sec / GIB)
    } else if bytes_per_sec >= MIB {
        format!("{:.1}MiB/s", bytes_per_sec / MIB)
    } else if bytes_per_sec >= KIB {
        format!("{:.1}KiB/s", bytes_per_sec / KIB)
    } else {
        format!("{bytes_per_sec:.0}B/s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- bar ----

    #[test]
    fn bar_renders_correct_fill() {
        let s = bar(60.0, 10);
        assert_eq!(s.chars().count(), 10);
        let filled = s.chars().filter(|&c| c == '█').count();
        let empty = s.chars().filter(|&c| c == '░').count();
        assert_eq!(filled, 6);
        assert_eq!(empty, 4);
    }

    #[test]
    fn bar_full() {
        assert_eq!(bar(100.0, 5), "█████");
    }

    #[test]
    fn bar_empty() {
        assert_eq!(bar(0.0, 5), "░░░░░");
    }

    #[test]
    fn bar_clamps_out_of_range() {
        assert_eq!(bar(150.0, 3), "███");
        assert_eq!(bar(-10.0, 3), "░░░");
        assert_eq!(bar(f64::NAN, 3), "░░░");
    }

    #[test]
    fn bar_zero_width() {
        assert_eq!(bar(50.0, 0), "");
    }

    #[test]
    fn bar_rounding() {
        // 50% of 3 → 1.5 cells → one full cell + a half-filled boundary cell.
        assert_eq!(bar(50.0, 3), "█▌░");
        // Sub-cell resolution: a small-but-nonzero value shows a sliver, not
        // an empty bar.
        assert_eq!(bar(2.0, 10), "▎░░░░░░░░░"); // 0.2 cells → 2 eighths
    }

    #[test]
    fn labeled_bar_format() {
        let s = labeled_bar("CPU", 45.2, 14);
        assert!(s.starts_with("CPU "));
        assert!(s.contains("████"));
        assert!(s.contains("45.2%"));
    }

    // ---- sparkline ----

    #[test]
    fn sparkline_renders_block_chars() {
        let data = vec![0.0, 50.0, 100.0];
        let s = sparkline(&data, 3);
        assert_eq!(s.chars().count(), 3);
        let chars: Vec<char> = s.chars().collect();
        assert_eq!(chars[0], '▁'); // min → lowest block (index 0)
        assert_eq!(chars[1], '▅'); // mid → round(0.5 * 7) = 4 → '▅'
        assert_eq!(chars[2], '█'); // max → highest block (index 7)
    }

    #[test]
    fn sparkline_empty_data_returns_spaces() {
        let s = sparkline(&[], 5);
        assert_eq!(s, "     ");
        assert_eq!(s.len(), 5);
    }

    #[test]
    fn sparkline_width_zero() {
        assert_eq!(sparkline(&[1.0, 2.0], 0), "");
    }

    #[test]
    fn sparkline_flat_series_uses_middle_block() {
        let s = sparkline(&[42.0, 42.0, 42.0], 3);
        assert_eq!(s, "▅▅▅");
    }

    #[test]
    fn sparkline_pads_short_data() {
        // Short histories right-pad: newest data starts at the left edge next
        // to the column label.
        let data = vec![100.0];
        let s = sparkline(&data, 5);
        assert_eq!(s.chars().count(), 5);
        let chars: Vec<char> = s.chars().collect();
        assert_eq!(chars[0], '▅');
        assert_eq!(chars[4], ' ');
    }

    #[test]
    fn sparkline_downsamples_long_data() {
        let data: Vec<f64> = (0..100).map(|i| i as f64).collect();
        let s = sparkline(&data, 10);
        assert_eq!(s.chars().count(), 10);
        let chars: Vec<char> = s.chars().collect();
        // Max-pooled buckets: the first bucket's max is 9 (→ low block), the
        // last bucket's max is 99 (→ the full block).
        assert!(chars[0] == '▁' || chars[0] == '▂', "got {:?}", chars[0]);
        assert_eq!(chars[9], '█');
    }

    #[test]
    fn sparkline_downsample_preserves_spikes() {
        // A single 100% spike in an otherwise-flat series must survive
        // downsampling (max-pooling), not vanish between sample points.
        let mut data = vec![0.0; 100];
        data[57] = 100.0;
        let s = sparkline_pct(&data, 10);
        assert!(s.contains('█'), "spike lost in downsampling: {s:?}");
    }

    #[test]
    fn sparkline_pct_uses_fixed_domain() {
        // A flat 100% series renders full blocks; a flat 3% renders the
        // lowest block — unlike the auto-scaled variant, absolute level is
        // visible.
        assert_eq!(sparkline_pct(&[100.0, 100.0, 100.0], 3), "███");
        assert_eq!(sparkline_pct(&[3.0, 3.0, 3.0], 3), "▁▁▁");
    }

    #[test]
    fn sparkline_min_span_suppresses_jitter() {
        // A ±1-unit wobble (47↔48°C) with a 10-unit minimum span renders as
        // near-flat mid blocks, not a full-scale ▁█▁█ zigzag.
        let s = sparkline_min_span(&[47.0, 48.0, 47.0, 48.0], 4, 10.0);
        assert!(
            !s.contains('▁') && !s.contains('█'),
            "jitter amplified to full scale: {s:?}"
        );
    }

    // ---- auto_unit / format_bytes ----

    #[test]
    fn auto_unit_zero() {
        assert_eq!(auto_unit(0.0), "0");
    }

    #[test]
    fn auto_unit_below_k_is_raw() {
        assert_eq!(auto_unit(500.0), "500");
    }

    #[test]
    fn auto_unit_k_has_no_decimals() {
        // Glances: 1024/1024 = 1.0, which is NOT > 1, so it stays raw.
        assert_eq!(auto_unit(1024.0), "1024");
        // 1025/1024 = 1.0009... > 1 → "1K"
        assert_eq!(auto_unit(1025.0), "1K");
        // 2048/1024 = 2.0 > 1 → "2K"
        assert_eq!(auto_unit(2048.0), "2K");
    }

    #[test]
    fn auto_unit_small_g_has_two_decimals() {
        // 1.10G → matches glances docstring example
        assert_eq!(auto_unit(1_181_116_006.0), "1.10G");
    }

    #[test]
    fn auto_unit_mid_g_has_one_decimal() {
        // 41.9G
        assert_eq!(auto_unit(44_968_414_685.0), "41.9G");
    }

    #[test]
    fn auto_unit_large_value_no_decimals() {
        // 585M
        assert_eq!(auto_unit(613_421_788.0), "585M");
    }

    #[test]
    fn format_bytes_delegates_to_auto_unit() {
        assert_eq!(format_bytes(0), "0");
        assert_eq!(format_bytes(500), "500");
        // auto_unit(1024) = "1024" (1024/1024 = 1.0, not > 1)
        assert_eq!(format_bytes(1024), "1024");
        // auto_unit(1073741824) = "1024M"
        assert_eq!(format_bytes(1_073_741_824), "1024M");
    }

    // ---- format_percent ----

    #[test]
    fn format_percent_right_aligned_5() {
        // {:5.1}% → 5-char min width for the number, then %
        assert_eq!(format_percent(12.3), " 12.3%");
        assert_eq!(format_percent(0.0), "  0.0%");
        assert_eq!(format_percent(100.0), "100.0%");
        assert_eq!(format_percent(5.2), "  5.2%");
    }

    #[test]
    fn format_percent_clamps() {
        assert_eq!(format_percent(150.0), "100.0%");
        assert_eq!(format_percent(-5.0), "  0.0%");
    }

    // ---- format_uptime ----

    #[test]
    fn uptime_column_never_exceeds_eight_columns() {
        // The bug: a double-digit day count rendered "23d 18:14" (9 chars)
        // into an 8-wide cell and shifted the rest of the row.
        for secs in [
            0,
            45,
            59,
            61,
            3599,
            3600,
            23 * 3600 + 59 * 60,
            86_400,
            5 * 86_400 + 18 * 3600 + 14 * 60,
            9 * 86_400,
            10 * 86_400,
            23 * 86_400 + 18 * 3600,
            99 * 86_400,
            365 * 86_400 + 18 * 3600,
            999 * 86_400,
            4000 * 86_400,
            u64::MAX / 2,
        ] {
            let s = format_uptime_col(secs);
            assert!(
                s.chars().count() <= 8,
                "format_uptime_col({secs}) = {s:?} is {} columns wide",
                s.chars().count()
            );
        }
        // Spot-check the shapes at each tier.
        assert_eq!(format_uptime_col(45), "0:45");
        assert_eq!(format_uptime_col(6 * 3600 + 25 * 60 + 5), "6:25:05");
        assert_eq!(
            format_uptime_col(5 * 86_400 + 18 * 3600 + 14 * 60),
            "5d 18:14"
        );
        assert_eq!(format_uptime_col(23 * 86_400 + 18 * 3600), "23d 18h");
        assert_eq!(format_uptime_col(365 * 86_400 + 18 * 3600), "365d 18h");
    }

    #[test]
    fn duration_column_never_exceeds_five_columns() {
        for secs in [
            0,
            7,
            59,
            90,
            3599,
            3600,
            5400,
            86_400,
            40 * 86_400,
            900 * 86_400,
        ] {
            let s = format_duration_col(secs);
            assert!(
                s.chars().count() <= 5,
                "format_duration_col({secs}) = {s:?} is {} columns wide",
                s.chars().count()
            );
        }
        assert_eq!(format_duration_col(7), "0:07");
        assert_eq!(format_duration_col(5400), "1h30");
        assert_eq!(format_duration_col(40 * 86_400), "40d0h");
        assert_eq!(format_duration_col(900 * 86_400), "900d");
    }

    #[test]
    fn format_uptime_seconds() {
        // < 1 hour → HH:MM:SS
        assert_eq!(format_uptime(0), "0:00");
        assert_eq!(format_uptime(45), "0:45");
    }

    #[test]
    fn format_uptime_minutes() {
        assert_eq!(format_uptime(125), "2:05");
        assert_eq!(format_uptime(942), "15:42");
    }

    #[test]
    fn format_uptime_hours() {
        assert_eq!(format_uptime(3661), "1:01:01");
        assert_eq!(format_uptime(942), "15:42");
    }

    #[test]
    fn format_uptime_days() {
        // 1 day, 1 hour, 1 minute, 1 second.
        assert_eq!(format_uptime(90061), "1d 01:01");
        assert_eq!(format_uptime(86400), "1d 00:00");
        // 2 days pluralizes.
        assert_eq!(format_uptime(2 * 86400), "2d 00:00");
    }

    #[test]
    fn format_uptime_matches_glances_header_example() {
        // The spec's example: "1d 20:32".
        let secs = 86400 + 20 * 3600 + 32 * 60 + 42;
        assert_eq!(format_uptime(secs), "1d 20:32");
    }

    // ---- format_rate ----

    #[test]
    fn format_rate_zero() {
        // The per-second rate is implied by the column header, so the value
        // carries only the magnitude suffix (no "/s"). Uppercase B = bytes.
        assert_eq!(format_rate(0.0), "0B");
        assert_eq!(format_rate(-1.0), "0B");
    }

    #[test]
    fn format_rate_sub_k() {
        assert_eq!(format_rate(500.0), "500B");
    }

    #[test]
    fn format_rate_k_and_above() {
        // 1024 >= 1024, so auto_unit path: auto_unit(1024) = "1024" → "1024B".
        // The "B" suffix is appended at every magnitude (not just sub-K), but
        // no "/s" — the per-second unit is conveyed by the column header.
        assert_eq!(format_rate(1024.0), "1024B");
        // auto_unit(12595.2) = "12K" (12595/1024 ≈ 12.3 > 1) → "12KB".
        assert_eq!(format_rate(12_595.2), "12KB");
    }

    #[test]
    fn format_rate_bits_uses_lowercase_b() {
        // Bits mode (the `b` toggle): lowercase b correctly means bits.
        assert_eq!(format_rate_bits(0.0), "0b");
        assert_eq!(format_rate_bits(500.0), "500b");
        assert_eq!(format_rate_bits(96_000.0), "94Kb"); // 96000/1024 ≈ 93.75 → 1 decimal rounds to 93.8 → "94Kb" at 0dp
    }

    #[test]
    fn format_rate_never_emits_per_second_suffix() {
        // Regression guard: the row VALUE must not contain "/s" — the column
        // header (Rx/Tx/Read/Write) already conveys the per-second rate.
        for &v in &[
            0.0,
            1.0,
            500.0,
            1024.0,
            12_595.2,
            1_048_576.0,
            1_073_741_824.0,
        ] {
            let s = format_rate(v);
            assert!(
                !s.contains("/s"),
                "format_rate({v}) = {s:?} must not contain /s"
            );
        }
    }

    #[test]
    fn format_rate_per_sec_always_emits_per_second_suffix() {
        // The Docker container table is the one place rates carry an explicit
        // "/s" suffix (its Rx/Tx sit next to the cumulative-looking MEM column).
        assert_eq!(format_rate_per_sec(0.0), "0B/s");
        assert_eq!(format_rate_per_sec(-1.0), "0B/s");
        assert_eq!(format_rate_per_sec(500.0), "500B/s");
        assert_eq!(format_rate_per_sec(12_595.2), "12KB/s");
        assert!(
            format_rate_per_sec(1_048_576.0).ends_with("/s"),
            "docker rate must end with /s"
        );
    }

    // ---- legacy compat ----

    #[test]
    fn humanize_bytes_units() {
        assert_eq!(humanize_bytes(500), "500B");
        assert_eq!(humanize_bytes(1024), "1.0KiB");
        assert_eq!(humanize_bytes(1024 * 1024), "1.0MiB");
        assert_eq!(humanize_bytes(1024_u64 * 1024 * 1024), "1.0GiB");
    }

    #[test]
    fn humanize_rate_units() {
        assert_eq!(humanize_rate(0.0), "0B/s");
        assert_eq!(humanize_rate(1024.0), "1.0KiB/s");
        assert_eq!(humanize_rate(1048576.0), "1.0MiB/s");
    }

    // ---- format_temp ----

    #[test]
    fn format_temp_celsius() {
        assert_eq!(format_temp(44.0, "°C"), "44°C");
        assert_eq!(format_temp(29.4, "C"), "29C");
    }
}
