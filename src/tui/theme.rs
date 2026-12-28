//! Color theme — glances v4.5.5 color scheme, overridable at runtime.
//!
//! Maps metric percentages to severity colors using glances' thresholds:
//! - **< 50%** → green (OK)
//! - **50–70%** → blue (CAREFUL)
//! - **70–90%** → magenta + bold (WARNING)
//! - **≥ 90%** → red + bold (CRITICAL)
//!
//! Also provides reusable [`Style`] values for the other glances decorations:
//! TITLE (bold), SEPARATOR (dark gray), DEFAULT (white), INFO (blue).
//!
//! ## Runtime customization
//!
//! The active colors live in a process-global [`ThemeColors`] behind an
//! [`RwLock`]. [`apply_theme`] swaps them (from the config `[theme]` section or
//! the `--theme` CLI flag) and the free `*_style()` / `color_for_level`
//! helpers read the current value on every call — so a config hot-reload or a
//! CLI override recolors the whole dashboard without touching call sites.
//!
//! [`reset_theme`] restores the built-in glances scheme; tests that mutate the
//! theme should capture/restore it via [`ThemeGuard`] to avoid cross-test
//! interference (tests run in parallel and share the global).

use std::sync::{RwLock, RwLockReadGuard};

use ratatui::style::{Color, Modifier, Style};

use crate::config::Theme as ThemeConfig;

// ---------------------------------------------------------------------------
// Runtime theme (global, hot-reloadable)
// ---------------------------------------------------------------------------

/// The five overridable colors that drive every severity + separator style.
///
/// Defaults reproduce glances' exact v4.5.5 scheme. Swapping this struct (via
/// [`apply_theme`]) recolors the whole TUI because the `*_style()` helpers read
/// [`current_theme`] on every call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThemeColors {
    /// Severity color for the OK level (< 50%).
    pub ok: Color,
    /// Severity color for the CAREFUL level (50–70%).
    pub careful: Color,
    /// Severity color for the WARNING level (70–90%).
    pub warning: Color,
    /// Severity color for the CRITICAL level (≥ 90%).
    pub critical: Color,
    /// Separator lines and dim labels.
    pub separator: Color,
}

/// The built-in glances v4.5.5 theme (a `const` so it can seed the global).
pub const DEFAULT_THEME: ThemeColors = ThemeColors {
    ok: Color::Green,
    careful: Color::Blue,
    warning: Color::Magenta,
    critical: Color::Red,
    separator: Color::DarkGray,
};

/// Process-global active theme. Written by [`apply_theme`] (config hot-reload,
/// `--theme` CLI flag) and read by every `*_style()` helper.
static THEME: RwLock<ThemeColors> = RwLock::new(DEFAULT_THEME);

/// Read the active theme (a cheap `RwLock` read lock).
///
/// Held only for the duration of a color lookup, so an `apply_theme` write on
/// the hot-reload thread never blocks rendering for more than one style call.
fn theme_lock() -> RwLockReadGuard<'static, ThemeColors> {
    THEME.read().unwrap_or_else(|e| e.into_inner())
}

/// Snapshot of the active [`ThemeColors`]. Copy out, then drop the borrow.
pub fn current_theme() -> ThemeColors {
    *theme_lock()
}

/// Swap in a new theme (recolors the whole TUI on the next render). Used by the
/// config hot-reload path and the `--theme` CLI override.
pub fn apply_theme(colors: ThemeColors) {
    match THEME.write() {
        Ok(mut g) => *g = colors,
        Err(e) => {
            // Another thread panicked while holding the lock; recover the
            // poisoned value and write through it rather than propagating.
            *e.into_inner() = colors;
        }
    }
}

/// Restore the built-in glances theme.
pub fn reset_theme() {
    apply_theme(DEFAULT_THEME);
}

/// RAII guard that restores the previous theme on drop. Tests that call
/// [`apply_theme`] should hold one so a mutated theme can't leak into
/// parallel tests that assert the default colors.
pub struct ThemeGuard {
    saved: ThemeColors,
}

impl ThemeGuard {
    /// Capture the current theme; restore it when the guard drops.
    pub fn new() -> Self {
        Self {
            saved: current_theme(),
        }
    }
}

impl Default for ThemeGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ThemeGuard {
    fn drop(&mut self) {
        apply_theme(self.saved);
    }
}

/// Serializes tests that mutate OR assert on the process-global theme.
/// `ThemeGuard` restores the palette on drop but can't stop a parallel test
/// from *observing* the mutated global mid-test; both kinds of test must hold
/// this lock. Poisoning is recovered (a failed test must not cascade).
#[cfg(test)]
pub(crate) fn test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Parse a color name into a ratatui [`Color`].
///
/// Recognizes the 16 ANSI colors plus a few common aliases (`"dark_gray"` ↔
/// `DarkGray`, `"gray"`/`"grey"` ↔ `Gray`, `"light_red"` ↔ `LightRed`, …),
/// and **`#RRGGBB` hex codes** (truecolor terminals) — so a config `[theme]`
/// can use any palette, e.g. `ok = "#a3be8c"`.
/// Unknown names fall back to [`Color::Reset`] — callers should treat that as
/// "unrecognized" and keep the role's default rather than rendering reset text.
pub fn parse_color(name: &str) -> Color {
    let trimmed = name.trim();
    // Hex form: #RGB is not supported (ambiguous), #RRGGBB is.
    if let Some(hex) = trimmed.strip_prefix('#')
        && hex.len() == 6
        && let Ok(v) = u32::from_str_radix(hex, 16)
    {
        return Color::Rgb((v >> 16) as u8, (v >> 8) as u8, v as u8);
    }
    match trimmed.to_lowercase().as_str() {
        "black" => Color::Black,
        "red" => Color::Red,
        "green" => Color::Green,
        "yellow" => Color::Yellow,
        "blue" => Color::Blue,
        "magenta" => Color::Magenta,
        "cyan" => Color::Cyan,
        "white" => Color::White,
        // Dark gray — the canonical glances separator color.
        "dark_gray" | "dark_grey" | "darkgray" | "darkgrey" => Color::DarkGray,
        // Bright variants.
        "light_red" | "lightred" => Color::LightRed,
        "light_green" | "lightgreen" => Color::LightGreen,
        "light_yellow" | "lightyellow" => Color::LightYellow,
        "light_blue" | "lightblue" => Color::LightBlue,
        "light_magenta" | "lightmagenta" => Color::LightMagenta,
        "light_cyan" | "lightcyan" => Color::LightCyan,
        // Gray alias (ratatui's `Gray` is the dim "silver" white).
        "gray" | "grey" => Color::Gray,
        "reset" => Color::Reset,
        _ => Color::Reset,
    }
}

/// Resolve a config `[theme]` section into concrete [`ThemeColors`], falling
/// back to the glances default for each role whose color name is unrecognized
/// (parses to [`Color::Reset`]). This means a typo in the config never renders
/// invisible "reset" text — the role keeps its built-in color.
pub fn theme_from_config(cfg: &ThemeConfig) -> ThemeColors {
    fn role(name: &str, default: Color) -> Color {
        let c = parse_color(name);
        if c == Color::Reset { default } else { c }
    }
    ThemeColors {
        ok: role(&cfg.ok, DEFAULT_THEME.ok),
        careful: role(&cfg.careful, DEFAULT_THEME.careful),
        warning: role(&cfg.warning, DEFAULT_THEME.warning),
        critical: role(&cfg.critical, DEFAULT_THEME.critical),
        separator: role(&cfg.separator, DEFAULT_THEME.separator),
    }
}

/// Apply a config `[theme]` section to the global theme (convenience).
pub fn apply_config_theme(cfg: &ThemeConfig) {
    apply_theme(theme_from_config(cfg));
}

/// Look up a named preset. Returns `None` for an unknown name so the caller
/// can fall back to the config theme.
///
/// - `"glances"` / `"default"` — the built-in scheme (green/blue/magenta/red),
///   pure ANSI so it adopts the terminal's own palette.
/// - `"light"` — tuned for light terminal backgrounds (darker separator).
/// - `"high-contrast"` — brighter, higher-saturation severity colors.
/// - `"nord"`, `"dracula"`, `"gruvbox"`, `"solarized"`, `"tokyo-night"`,
///   `"catppuccin"` — truecolor palettes matching the popular terminal
///   themes (need a truecolor-capable terminal; virtually all modern ones).
pub fn preset_theme(name: &str) -> Option<ThemeColors> {
    let rgb = |v: u32| Color::Rgb((v >> 16) as u8, (v >> 8) as u8, v as u8);
    match name.trim().to_lowercase().as_str() {
        "glances" | "default" => Some(DEFAULT_THEME),
        "light" => Some(ThemeColors {
            ok: Color::Green,
            careful: Color::Blue,
            warning: Color::Yellow,
            critical: Color::Red,
            separator: Color::Black,
        }),
        "high-contrast" | "high_contrast" => Some(ThemeColors {
            ok: Color::LightGreen,
            careful: Color::Cyan,
            warning: Color::Yellow,
            critical: Color::LightRed,
            separator: Color::White,
        }),
        "nord" => Some(ThemeColors {
            ok: rgb(0xA3BE8C),
            careful: rgb(0x88C0D0),
            warning: rgb(0xEBCB8B),
            critical: rgb(0xBF616A),
            separator: rgb(0x4C566A),
        }),
        "dracula" => Some(ThemeColors {
            ok: rgb(0x50FA7B),
            careful: rgb(0x8BE9FD),
            warning: rgb(0xFFB86C),
            critical: rgb(0xFF5555),
            separator: rgb(0x6272A4),
        }),
        "gruvbox" => Some(ThemeColors {
            ok: rgb(0xB8BB26),
            careful: rgb(0x83A598),
            warning: rgb(0xFABD2F),
            critical: rgb(0xFB4934),
            separator: rgb(0x928374),
        }),
        "solarized" => Some(ThemeColors {
            ok: rgb(0x859900),
            careful: rgb(0x268BD2),
            warning: rgb(0xB58900),
            critical: rgb(0xDC322F),
            separator: rgb(0x586E75),
        }),
        "tokyo-night" | "tokyo_night" | "tokyonight" => Some(ThemeColors {
            ok: rgb(0x9ECE6A),
            careful: rgb(0x7AA2F7),
            warning: rgb(0xE0AF68),
            critical: rgb(0xF7768E),
            separator: rgb(0x565F89),
        }),
        "catppuccin" | "catppuccin-mocha" => Some(ThemeColors {
            ok: rgb(0xA6E3A1),
            careful: rgb(0x89B4FA),
            warning: rgb(0xF9E2AF),
            critical: rgb(0xF38BA8),
            separator: rgb(0x6C7086),
        }),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Severity levels
// ---------------------------------------------------------------------------

/// Severity level for threshold-based coloring.
///
/// Mirrors glances' alert decorations: `OK`, `CAREFUL`, `WARNING`, `CRITICAL`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    /// < 50% — nominal (glances `OK`).
    Ok,
    /// 50–70% — elevated (glances `CAREFUL`).
    Careful,
    /// 70–90% — high (glances `WARNING`).
    Warning,
    /// ≥ 90% — critical (glances `CRITICAL`).
    Critical,
    /// Informational (no threshold, glances `INFO`).
    Info,
    /// No decoration (glances `DEFAULT`).
    Default,
}

/// Classify a percentage into a [`Level`] using glances-style thresholds.
///
/// `NaN` and negatives are treated as `Ok` (glances guards against these too).
pub fn level_for_percent(percent: f64) -> Level {
    if percent.is_nan() || percent < 0.0 {
        return Level::Ok;
    }
    match percent {
        p if p < 50.0 => Level::Ok,
        p if p < 70.0 => Level::Careful,
        p if p < 90.0 => Level::Warning,
        _ => Level::Critical,
    }
}

/// Map a [`Level`] to the ratatui [`Color`] for the active theme.
///
/// Reads the process-global theme (set by [`apply_theme`]), so a config
/// hot-reload or `--theme` override recolors severity levels live.
pub fn color_for_level(level: Level) -> Color {
    let theme = current_theme();
    match level {
        Level::Ok => theme.ok,
        Level::Careful => theme.careful,
        Level::Warning => theme.warning,
        Level::Critical => theme.critical,
        Level::Info => theme.careful,
        Level::Default => Color::Reset,
    }
}

/// Whether a level should render bold (glances bolds WARNING and CRITICAL).
pub fn is_bold(level: Level) -> bool {
    matches!(level, Level::Warning | Level::Critical)
}

/// Build the [`Style`] for a [`Level`]: foreground color + bold if needed.
pub fn style_for_level(level: Level) -> Style {
    let mut style = Style::default().fg(color_for_level(level));
    if is_bold(level) {
        style = style.add_modifier(Modifier::BOLD);
    }
    style
}

/// Threshold color for a percentage value (convenience).
pub fn color_for_percent(percent: f64) -> Color {
    color_for_level(level_for_percent(percent))
}

/// Threshold [`Style`] (foreground-colored + bold) for a percentage value.
pub fn style_for_percent(percent: f64) -> Style {
    style_for_level(level_for_percent(percent))
}

// ---------------------------------------------------------------------------
// Named glances decorations
// ---------------------------------------------------------------------------

/// `TITLE` — bold, in the terminal's default foreground. Used for plugin
/// titles (CPU, MEM, …). `Color::Reset` (not a hardcoded white) so titles
/// stay readable on light terminal backgrounds too.
pub fn title_style() -> Style {
    Style::default()
        .fg(Color::Reset)
        .add_modifier(Modifier::BOLD)
}

/// `DEFAULT` — the terminal's default foreground. Normal text. Previously a
/// hardcoded white, which rendered white-on-white on light backgrounds.
pub fn default_style() -> Style {
    Style::default().fg(Color::Reset)
}

/// `OK` — the OK severity color from the active theme.
pub fn ok_style() -> Style {
    Style::default().fg(color_for_level(Level::Ok))
}

/// `CAREFUL` — the CAREFUL severity color from the active theme.
pub fn careful_style() -> Style {
    Style::default().fg(color_for_level(Level::Careful))
}

/// `WARNING` — the WARNING severity color + bold.
pub fn warning_style() -> Style {
    Style::default()
        .fg(color_for_level(Level::Warning))
        .add_modifier(Modifier::BOLD)
}

/// `CRITICAL` — the CRITICAL severity color + bold.
pub fn critical_style() -> Style {
    Style::default()
        .fg(color_for_level(Level::Critical))
        .add_modifier(Modifier::BOLD)
}

/// `INFO` — the CAREFUL color (glances uses blue for INFO; the active theme's
/// careful color mirrors that).
pub fn info_style() -> Style {
    Style::default().fg(color_for_level(Level::Careful))
}

/// `SEPARATOR` — the separator color from the active theme. Used for the `─`
/// separator lines.
pub fn separator_style() -> Style {
    Style::default().fg(current_theme().separator)
}

/// Label / key text (the separator color) — used for inline labels like "idle".
pub fn label_style() -> Style {
    Style::default().fg(current_theme().separator)
}

/// Header row in the process table (bold, default foreground).
pub fn header_style() -> Style {
    Style::default()
        .fg(Color::Reset)
        .add_modifier(Modifier::BOLD)
}

/// `FILTER` — cyan + bold. Filter indicator.
pub fn filter_style() -> Style {
    Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD)
}

/// `SELECTED` — yellow + bold. Cursor-selected process row.
pub fn selected_style() -> Style {
    Style::default()
        .fg(Color::Yellow)
        .add_modifier(Modifier::BOLD)
}

// ---- Legacy compat (used by older callers; delegates to the new scheme) ----

/// Focused panel border (kept for any border-based widgets). Uses the active
/// theme's separator color so a custom `[theme] separator` recolors it too.
pub fn border_style() -> Style {
    Style::default().fg(current_theme().separator)
}

/// Focused panel border (kept for any border-based widgets).
pub fn focus_border_style() -> Style {
    Style::default().fg(Color::Cyan)
}

/// Normal value text (white).
pub fn value_style() -> Style {
    default_style()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn threshold_levels() {
        assert_eq!(level_for_percent(0.0), Level::Ok);
        assert_eq!(level_for_percent(49.9), Level::Ok);
        assert_eq!(level_for_percent(50.0), Level::Careful);
        assert_eq!(level_for_percent(69.9), Level::Careful);
        assert_eq!(level_for_percent(70.0), Level::Warning);
        assert_eq!(level_for_percent(89.9), Level::Warning);
        assert_eq!(level_for_percent(90.0), Level::Critical);
        assert_eq!(level_for_percent(99.9), Level::Critical);
        assert_eq!(level_for_percent(100.0), Level::Critical);
    }

    #[test]
    fn threshold_nan_and_negative_are_ok() {
        let _lock = test_lock();
        assert_eq!(level_for_percent(f64::NAN), Level::Ok);
        assert_eq!(level_for_percent(-5.0), Level::Ok);
        assert_eq!(color_for_percent(f64::NAN), Color::Green);
        assert_eq!(color_for_percent(-5.0), Color::Green);
    }

    #[test]
    fn exact_glances_colors() {
        let _lock = test_lock();
        // OK → green
        assert_eq!(color_for_percent(10.0), Color::Green);
        assert_eq!(color_for_percent(49.9), Color::Green);
        // CAREFUL → blue (not yellow!)
        assert_eq!(color_for_percent(50.0), Color::Blue);
        assert_eq!(color_for_percent(69.9), Color::Blue);
        // WARNING → magenta
        assert_eq!(color_for_percent(70.0), Color::Magenta);
        assert_eq!(color_for_percent(89.9), Color::Magenta);
        // CRITICAL → red
        assert_eq!(color_for_percent(90.0), Color::Red);
        assert_eq!(color_for_percent(100.0), Color::Red);
    }

    #[test]
    fn warning_and_critical_are_bold() {
        assert!(!is_bold(Level::Ok));
        assert!(!is_bold(Level::Careful));
        assert!(is_bold(Level::Warning));
        assert!(is_bold(Level::Critical));
    }

    #[test]
    fn style_for_percent_sets_fg_and_bold() {
        let _lock = test_lock();
        let ok = style_for_percent(10.0);
        assert_eq!(ok.fg, Some(Color::Green));
        assert!(ok.add_modifier.is_empty());

        let warn = style_for_percent(75.0);
        assert_eq!(warn.fg, Some(Color::Magenta));
        assert!(!warn.add_modifier.is_empty());

        let crit = style_for_percent(95.0);
        assert_eq!(crit.fg, Some(Color::Red));
        assert!(!crit.add_modifier.is_empty());
    }

    #[test]
    fn named_decorations_match_glances() {
        let _lock = test_lock();
        // Text roles use the terminal default foreground (Reset), not a
        // hardcoded white — hardcoded white is invisible on light themes.
        assert_eq!(title_style().fg, Some(Color::Reset));
        assert_eq!(ok_style().fg, Some(Color::Green));
        assert_eq!(careful_style().fg, Some(Color::Blue));
        assert_eq!(warning_style().fg, Some(Color::Magenta));
        assert_eq!(critical_style().fg, Some(Color::Red));
        assert_eq!(info_style().fg, Some(Color::Blue));
        assert_eq!(separator_style().fg, Some(Color::DarkGray));
        assert_eq!(filter_style().fg, Some(Color::Cyan));
        assert_eq!(selected_style().fg, Some(Color::Yellow));
    }

    // ---- runtime theme customization ----

    #[test]
    fn parse_color_maps_named_ansi_colors() {
        assert_eq!(parse_color("green"), Color::Green);
        assert_eq!(parse_color("blue"), Color::Blue);
        assert_eq!(parse_color("yellow"), Color::Yellow);
        assert_eq!(parse_color("red"), Color::Red);
        assert_eq!(parse_color("cyan"), Color::Cyan);
        assert_eq!(parse_color("magenta"), Color::Magenta);
        assert_eq!(parse_color("white"), Color::White);
        assert_eq!(parse_color("black"), Color::Black);
        assert_eq!(parse_color("dark_gray"), Color::DarkGray);
        // Case + whitespace insensitive.
        assert_eq!(parse_color("  GREEN "), Color::Green);
        assert_eq!(parse_color("DarkGray"), Color::DarkGray);
        // Bright variants.
        assert_eq!(parse_color("light_red"), Color::LightRed);
        assert_eq!(parse_color("light_cyan"), Color::LightCyan);
        // Unknown → Reset (apply-time callers fall back to the role default).
        assert_eq!(parse_color("chartreuse"), Color::Reset);
        assert_eq!(parse_color(""), Color::Reset);
    }

    #[test]
    fn apply_theme_recolors_severity_levels() {
        let _lock = test_lock();
        let _guard = ThemeGuard::new();
        apply_theme(ThemeColors {
            ok: Color::Cyan,
            careful: Color::Yellow,
            warning: Color::Red,
            critical: Color::Magenta,
            separator: Color::White,
        });
        // The free helpers now reflect the custom theme.
        assert_eq!(color_for_percent(10.0), Color::Cyan);
        assert_eq!(color_for_percent(55.0), Color::Yellow);
        assert_eq!(color_for_percent(75.0), Color::Red);
        assert_eq!(color_for_percent(95.0), Color::Magenta);
        assert_eq!(separator_style().fg, Some(Color::White));
        assert_eq!(label_style().fg, Some(Color::White));
        // Bold modifier is preserved regardless of color: OK is not bold,
        // CRITICAL is bold.
        assert!(style_for_percent(10.0).add_modifier.is_empty());
        assert!(!style_for_percent(95.0).add_modifier.is_empty());
    }

    #[test]
    fn reset_theme_restores_glances_defaults() {
        let _lock = test_lock();
        let _guard = ThemeGuard::new();
        apply_theme(ThemeColors {
            ok: Color::Cyan,
            careful: Color::Cyan,
            warning: Color::Cyan,
            critical: Color::Cyan,
            separator: Color::Cyan,
        });
        assert_eq!(color_for_percent(10.0), Color::Cyan);
        reset_theme();
        assert_eq!(current_theme(), DEFAULT_THEME);
        assert_eq!(color_for_percent(10.0), Color::Green);
        assert_eq!(color_for_percent(75.0), Color::Magenta);
    }

    #[test]
    fn theme_from_config_falls_back_on_unknown_color() {
        // A typo / unrecognized name keeps the role's built-in color rather
        // than rendering invisible "reset" text.
        let cfg = ThemeConfig {
            ok: "green".to_string(),
            careful: "blue".to_string(),
            warning: "not_a_color".to_string(),
            critical: "yellow".to_string(),
            separator: "dark_gray".to_string(),
        };
        let colors = theme_from_config(&cfg);
        assert_eq!(colors.ok, Color::Green);
        assert_eq!(colors.careful, Color::Blue);
        assert_eq!(colors.warning, Color::Magenta, "unknown → glances default");
        assert_eq!(colors.critical, Color::Yellow);
        assert_eq!(colors.separator, Color::DarkGray);
    }

    #[test]
    fn apply_config_theme_round_trips_through_global() {
        let _lock = test_lock();
        let _guard = ThemeGuard::new();
        let cfg = ThemeConfig {
            ok: "cyan".to_string(),
            careful: "yellow".to_string(),
            warning: "red".to_string(),
            critical: "magenta".to_string(),
            separator: "white".to_string(),
        };
        apply_config_theme(&cfg);
        assert_eq!(current_theme().ok, Color::Cyan);
        assert_eq!(current_theme().careful, Color::Yellow);
        assert_eq!(current_theme().warning, Color::Red);
        assert_eq!(current_theme().critical, Color::Magenta);
        assert_eq!(current_theme().separator, Color::White);
        assert_eq!(ok_style().fg, Some(Color::Cyan));
        assert_eq!(critical_style().fg, Some(Color::Magenta));
    }

    #[test]
    fn preset_theme_known_names() {
        assert_eq!(preset_theme("glances"), Some(DEFAULT_THEME));
        assert_eq!(preset_theme("default"), Some(DEFAULT_THEME));
        let light = preset_theme("light").expect("light preset");
        assert_eq!(light.warning, Color::Yellow);
        assert_eq!(light.separator, Color::Black);
        let hc = preset_theme("high-contrast").expect("high-contrast preset");
        assert_eq!(hc.ok, Color::LightGreen);
        assert_eq!(hc.critical, Color::LightRed);
        assert_eq!(preset_theme("nope"), None);
    }

    #[test]
    fn theme_guard_restores_previous_theme_on_drop() {
        let _lock = test_lock();
        // Mutate, then drop the guard; the original glances theme is back.
        assert_eq!(current_theme(), DEFAULT_THEME);
        {
            let _guard = ThemeGuard::new();
            apply_theme(ThemeColors {
                ok: Color::Red,
                careful: Color::Red,
                warning: Color::Red,
                critical: Color::Red,
                separator: Color::Red,
            });
            assert_eq!(current_theme().ok, Color::Red);
        }
        assert_eq!(current_theme(), DEFAULT_THEME);
    }
}
