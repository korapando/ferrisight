//! Turning values into the text a cell holds.
//!
//! Widths, truncation, uptimes, and the typed accessors that dig a field out
//! of the snapshot JSON. Pure functions over borrowed data.

use ratatui::style::Color;
use ratatui::text::{Line, Span};
use serde_json::Value;

use super::theme as t;

/// Map a Docker container `state` to a short display string + color.
///
/// - `running` → green
/// - `paused`  → yellow
/// - `exited`  → red
/// - anything else → dark gray
pub(crate) fn status_display(state: &str) -> (&'static str, Color) {
    if state.eq_ignore_ascii_case("running") {
        ("running", Color::Green)
    } else if state.eq_ignore_ascii_case("paused") {
        ("paused", Color::Yellow)
    } else if state.eq_ignore_ascii_case("exited") {
        ("exited", Color::Red)
    } else {
        ("—", Color::DarkGray)
    }
}

/// Whether a Docker container `state` is `running` (case-insensitive).
pub(crate) fn is_running_state(state: &str) -> bool {
    state.eq_ignore_ascii_case("running")
}

/// Format an uptime in seconds as a compact duration: `57m`, `3h`, `2d4h`.
/// Sub-minute values render as `0m`.
pub(crate) fn format_uptime_short(secs: u64) -> String {
    let days = secs / 86400;
    let hours = (secs % 86400) / 3600;
    let mins = (secs % 3600) / 60;
    if days >= 100 {
        // Three-digit days plus an hour part would overflow the 6-wide
        // container/fleet uptime cells.
        format!("{days}d")
    } else if days > 0 {
        format!("{days}d{hours}h")
    } else if hours > 0 {
        format!("{hours}h")
    } else {
        format!("{mins}m")
    }
}

/// Parse a Docker container `status` string into a compact uptime label.
///
/// Docker's own status string (e.g. `"Up 57 minutes (healthy)"`) reflects the
/// time since the container *started*, which is more accurate than computing
/// uptime from the `created` timestamp (that includes time spent exited). This
/// parses the leading `Up …` form:
///
/// - `"Up X minutes"`        → `"Xm"`
/// - `"Up X hours"`          → `"Xh"`
/// - `"Up X days"`           → `"Xd"`
/// - `"Up About an hour"`    → `"1h"`
/// - `"Up About a minute"`   → `"1m"`
/// - `"Up X weeks"`          → `"{X*7}d"` (weeks rendered as days)
/// - sub-minute / `"Up Less than a second"` → `"0m"`
///
/// Returns an empty string when the status is not an `Up …` form (e.g.
/// `"Exited (0) 2 hours ago"`) so the caller can fall back to the
/// `created`-based uptime via [`format_uptime_short`]. Only the first
/// `<number> <unit>` pair is used, so multi-unit strings like
/// `"Up 2 days, 3 hours"` render as the largest unit (`"2d"`), matching
/// glances' compact display.
pub(crate) fn parse_docker_uptime(status: &str) -> String {
    let s = status.trim();
    // Only Docker "Up ..." statuses carry an uptime; everything else (Exited,
    // Restarting, Created, …) yields empty so the caller falls back.
    let rest = match s
        .strip_prefix("Up")
        .or_else(|| s.strip_prefix("up"))
        .or_else(|| s.strip_prefix("UP"))
    {
        Some(r) => r.trim(),
        None => return String::new(),
    };

    let lower = rest.to_ascii_lowercase();

    // "About a/an <unit>" → 1 of that unit.
    if lower.contains("about a minute") {
        return "1m".to_string();
    }
    if lower.contains("about an hour") {
        return "1h".to_string();
    }
    // Sub-minute / sub-second Docker phrasings → 0m.
    if lower.contains("less than a second") || lower.contains("less than a minute") {
        return "0m".to_string();
    }

    // Scan for the first "<number> <unit>" pair.
    let words: Vec<&str> = lower.split_whitespace().collect();
    for i in 0..words.len() {
        // Trim a trailing comma so "days," (from "Up 2 days, 3 hours") matches.
        let token = words[i].trim_end_matches(',');
        if let Ok(n) = token.parse::<u64>()
            && i + 1 < words.len()
        {
            let unit = words[i + 1].trim_end_matches(',');
            let (suffix, scale): (&'static str, u64) = match unit {
                // Scale 0 is how "under a minute reads as 0m" is expressed;
                // the alternative was a special case further down that had to
                // re-test the unit it had just matched on.
                "second" | "seconds" => ("m", 0),
                "minute" | "minutes" => ("m", 1),
                "hour" | "hours" => ("h", 1),
                "day" | "days" => ("d", 1),
                "week" | "weeks" => ("d", 7),
                _ => continue,
            };
            let value = n.saturating_mul(scale);
            return format!("{value}{suffix}");
        }
    }

    String::new()
}

/// Truncate a string to `max` characters, appending `…` if truncated.
pub(crate) fn truncate_str(s: &str, max: usize) -> String {
    use unicode_width::UnicodeWidthChar;
    use unicode_width::UnicodeWidthStr;

    if max == 0 {
        return String::new();
    }
    // Fast path: already fits by DISPLAY width (CJK/emoji count 2 cells; a
    // char-count check would let wide names overflow their column and skew
    // everything to the right).
    if s.width() <= max {
        return s.to_string();
    }
    // Take chars while their cumulative display width stays within max-1
    // (reserving one cell for the ellipsis).
    let mut out = String::new();
    let mut used = 0usize;
    for ch in s.chars() {
        let w = ch.width().unwrap_or(0);
        if used + w > max - 1 {
            break;
        }
        used += w;
        out.push(ch);
    }
    out.push('…');
    out
}

/// Left-align `s` into a cell of exactly `width` DISPLAY cells (truncating
/// with an ellipsis when too wide, space-padding when narrow). The
/// display-width-aware replacement for `format!("{s:<width$}")`, which pads
/// by char count and lets CJK/emoji names shove every column after them.
pub(crate) fn pad_display(s: &str, width: usize) -> String {
    use unicode_width::UnicodeWidthStr;
    let t = truncate_str(s, width);
    let w = t.width();
    format!("{t}{}", " ".repeat(width.saturating_sub(w)))
}

/// Fixed 7-character PID cell (6 right-aligned chars + 1 trailing space).
///
/// PIDs of 1–6 digits right-align on the column's right edge; a 7-digit PID
/// (Linux caps PIDs below 2^22, so 7 digits is the realistic maximum) extends
/// one character into the cell's left side, still ending on the same right
/// edge. Anything wider is truncated to 7 characters so the cell width — and
/// therefore the USER column's position — can never drift, no matter the
/// input. The header ("PID") uses the same helper so header and rows can't
/// drift apart.
pub(crate) fn format_pid_cell(pid: &str) -> String {
    let pid: String = pid.chars().take(7).collect();
    format!("{pid:>7} ")
}

/// Number of container rows in the current snapshot.
///
/// The containers plugin emits running rows only. Missing/malformed sections
/// therefore have the same zero-row behavior as a stopped Docker daemon.
pub(crate) fn container_row_count(snapshot: &Value) -> usize {
    snapshot
        .get("containers")
        .and_then(|c| c.get("containers"))
        .and_then(|c| c.as_array())
        .map_or(0, Vec::len)
}

/// Whether the containers snapshot reports at least one running container.
///
/// The plugin only ever emits running containers (exited ones are filtered
/// upstream), so a non-empty list means "show the DOCKER block". A missing
/// plugin section, an absent/malformed `containers` array, or a daemon error
/// (which yields an empty list plus an `error` sentinel) all mean "hide".
pub(crate) fn has_running_containers(snapshot: &Value) -> bool {
    container_row_count(snapshot) > 0
}

/// Pad a `Vec<Line>` with blank lines until it has exactly `target_len` rows,
/// so a subsequently-appended line (e.g. a sparkline) lands at a fixed row.
///
/// Used by the top-bar blocks (cpu/gpu/mem) to place their history sparklines
/// on [`SPARKLINE_ROW`] — the same screen line across all three columns — for
/// symmetric sparklines. If `lines` already has `>= target_len` rows it is
/// returned unchanged (the caller's sparkline will simply render below).
pub(crate) fn pad_lines_to(lines: &mut Vec<Line<'static>>, target_len: usize) {
    while lines.len() < target_len {
        lines.push(Line::raw(""));
    }
}

/// Build the styled spans for the process COMMAND column.
///
/// - When `short_name` is `true`, only the bare process `name` is shown (a
///   single default-styled span, truncated to `width`).
/// - When `short_name` is `false` (the `/` toggle), the command basename is
///   shown followed by its arguments: the command in the default color and
///   the args in a dimmer color, matching glances' decoration. If `cmdline`
///   is empty, `name` is used as a fallback.
/// - The basename is extracted from the FULL cmdline BEFORE any truncation,
///   so a path truncated mid-word can never leak garbage into the display
///   (the historical "single letter" bug — `Path::file_name(".../debug/d")`
///   yields `"d"`).
/// - The combined display is truncated (with `…`) to `width` characters so
///   the column never overflows into the next. A `width` of 0 produces no
///   spans.
pub(crate) fn command_spans(
    cmdline: &str,
    name: &str,
    cmd_basename: &str,
    short_name: bool,
    width: usize,
) -> Vec<Span<'static>> {
    if width == 0 {
        return Vec::new();
    }

    // Short mode: bare process name only.
    if short_name {
        let display = truncate_str(name, width);
        return vec![Span::styled(display, t::default_style())];
    }

    // Full mode: basename + arguments. Fall back to the bare name when the
    // command line is empty (some processes expose no cmdline).
    let source = if cmdline.is_empty() { name } else { cmdline };

    // Split the command token from its arguments at the first run of
    // whitespace. Splitting on the whitespace (rather than at it) also
    // tolerates leading whitespace and multiple-space separators, which would
    // otherwise leave an empty command token or leading-space args.
    let mut parts = source.splitn(2, char::is_whitespace);
    let cmd_token = parts.next().unwrap_or("");
    let args = parts.next().map(|rest| format!(" {}", rest.trim_start()));

    // Program name: prefer the plugin-computed `cmd_basename`, which was
    // extracted from the FULL command line before the storage cap — deriving
    // it here from the stored (possibly truncated) cmdline used to display
    // Cursor's hash directory ("55434bd…") instead of "node". Fall back to
    // deriving from the token for callers without one.
    let basename = if !cmd_basename.is_empty() {
        cmd_basename.to_string()
    } else {
        std::path::Path::new(cmd_token)
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .filter(|f| !f.is_empty())
            .unwrap_or_else(|| cmd_token.to_string())
    };

    let (cmd_span, args_span) = match args {
        Some(args) => {
            let combined = format!("{basename}{args}");
            let display = truncate_str(&combined, width);
            // Color the command and args separately. The basename can itself
            // be truncated away to an ellipsis when the column is very narrow,
            // so split the DISPLAYED string at its first space rather than
            // assuming the full basename survived.
            match display.find(char::is_whitespace) {
                Some(split_idx) => {
                    let (cmd, args_part) = display.split_at(split_idx);
                    (
                        Span::styled(cmd.to_string(), t::default_style()),
                        Span::styled(args_part.to_string(), t::label_style()),
                    )
                }
                None => (Span::styled(display, t::default_style()), Span::raw("")),
            }
        }
        None => (
            Span::styled(truncate_str(&basename, width), t::default_style()),
            Span::raw(""),
        ),
    };
    vec![cmd_span, args_span]
}

/// Extract an `f64` from `snapshot[plugin][field]`.
pub(crate) fn f64_at(snapshot: &Value, plugin: &str, field: &str) -> Option<f64> {
    snapshot.get(plugin)?.get(field)?.as_f64()
}

/// Extract a `u64` from `snapshot[plugin][field]`.
pub(crate) fn u64_at(snapshot: &Value, plugin: &str, field: &str) -> Option<u64> {
    snapshot.get(plugin)?.get(field)?.as_u64()
}

/// Extract a `&str` from `snapshot[plugin][field]`.
pub(crate) fn str_at<'a>(snapshot: &'a Value, plugin: &str, field: &str) -> Option<&'a str> {
    snapshot.get(plugin)?.get(field)?.as_str()
}

/// Strip the marketing from a CPU brand string, leaving the part that
/// identifies the chip.
///
/// `/proc/cpuinfo` hands over names padded with text that says nothing here:
///
/// ```text
/// AMD Ryzen 9 9950X3D 16-Core Processor      → AMD Ryzen 9 9950X3D
/// Intel(R) Core(TM) i9-13900K CPU @ 3.00GHz  → Intel Core i9-13900K
/// ```
///
/// Every removed piece is either meaningless ("Processor", the trademark
/// marks) or already on screen: the core count has its own field in the CPU
/// block, and Intel's `@ 3.00GHz` is a nameplate base clock sitting right
/// beside the live current/max frequency it contradicts.
///
/// This is width policy, not cosmetics. The quicklook column caps at 48 cells,
/// and the untrimmed AMD string plus its frequency suffix comes to 50 — so the
/// chip was being elided to `…5.37/5.76…` on a screen with room to spare,
/// having spent 17 of those cells on the word "Processor" and a core count
/// displayed two columns away. Trimming first means truncation only ever
/// happens once the *informative* part has genuinely run out of room.
pub(crate) fn normalize_cpu_brand(brand: &str) -> String {
    let mut s = brand.to_string();
    for mark in ["(R)", "(r)", "(TM)", "(tm)", "(C)", "(c)"] {
        s = s.replace(mark, "");
    }
    // Intel's " CPU @ 3.00GHz" tail, and anything after it.
    if let Some(at) = s.find(" @ ") {
        s.truncate(at);
    }
    // Whatever is left of the AMD "16-Core Processor" tail, in either order.
    for tail in ["Processor", "CPU"] {
        if let Some(rest) = s.trim_end().strip_suffix(tail) {
            s = rest.to_string();
        }
    }
    let words: Vec<&str> = s
        .split_whitespace()
        .filter(|w| !w.ends_with("-Core") && !w.ends_with("-core"))
        .collect();
    words.join(" ")
}

/// Map a sysinfo CPU arch string to the glances width label.
///
/// `x86_64`/`aarch64` → "64bit"; `i686`/`armv7l`/`x86` → "32bit"; anything
/// else is returned as-is so exotic architectures still display sensibly.
pub(crate) fn arch_bits_label(arch: &str) -> String {
    if arch.contains("64") {
        "64bit".to_string()
    } else if arch.contains("86") || arch.contains("32") || arch.contains("armv7") {
        "32bit".to_string()
    } else {
        arch.to_string()
    }
}
