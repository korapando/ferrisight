//! TOML configuration file support.
//!
//! Ferrisight reads an optional TOML config at
//! `~/.config/ferrisight/ferrisight.toml` (overridable with `--config`). The
//! file never errors when absent — [`Config::load_or_default`] falls back to
//! [`Config::default`] silently. When present, every section is optional and
//! every field defaults to its struct-level default if omitted.
//!
//! ```toml
//! [general]
//! refresh_interval = 3
//!
//! [processes]
//! max_processes = 20
//! sort_by = "cpu"   # or "memory"
//! filter = "chrome"  # optional regex over process names
//!
//! [folders]
//! paths = ["/var/log", "/tmp"]  # directories to size
//!
//! [amps]
//! patterns = ["nginx", "docker"]  # process groups to aggregate
//!
//! [ports]
//! include_udp = false
//! show_system = false
//! hide_infra = false
//! # max_rows = 10
//!
//! [server]
//! port = 61208
//! enabled = false
//!
//! [theme]
//! ok = "green"          # severity color for < 50% (OK)
//! careful = "blue"      # severity color for 50–70% (CAREFUL)
//! warning = "magenta"   # severity color for 70–90% (WARNING)
//! critical = "red"      # severity color for >= 90% (CRITICAL)
//! separator = "dark_gray"  # separator lines / dim labels
//! ```
//!
//! CLI flags always win over config values (see [`main`][crate::main]):
//! `ferrisight --time 5` ignores a `[general] refresh_interval` in the file.

use std::path::Path;

use serde::{Deserialize, Serialize};

/// Default refresh interval, in seconds.
pub const DEFAULT_REFRESH_INTERVAL: u64 = 3;
/// Default refresh interval in daemon mode, in seconds. Longer than the
/// interactive default because daemon mode runs unattended in the background.
pub const DEFAULT_DAEMON_REFRESH_INTERVAL: u64 = 5;
/// Default maximum number of processes retained in the top list.
pub const DEFAULT_MAX_PROCESSES: usize = 20;
/// Default process sort key.
pub const DEFAULT_SORT_BY: &str = "cpu";
/// Default REST API port.
pub const DEFAULT_PORT: u16 = 61208;
/// Default `[theme] ok` color name.
pub const DEFAULT_THEME_OK: &str = "green";
/// Default `[theme] careful` color name.
pub const DEFAULT_THEME_CAREFUL: &str = "blue";
/// Default `[theme] warning` color name.
pub const DEFAULT_THEME_WARNING: &str = "magenta";
/// Default `[theme] critical` color name.
pub const DEFAULT_THEME_CRITICAL: &str = "red";
/// Default `[theme] separator` color name.
pub const DEFAULT_THEME_SEPARATOR: &str = "dark_gray";

/// Top-level configuration.
///
/// Every section is optional; a file that only sets `[server] port` still
/// yields the default refresh interval and process limits.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Config {
    #[serde(default)]
    pub general: General,
    #[serde(default)]
    pub processes: Processes,
    #[serde(default)]
    pub folders: Folders,
    #[serde(default)]
    pub amps: Amps,
    #[serde(default)]
    pub ports: Ports,
    #[serde(default)]
    pub server: Server,
    #[serde(default)]
    pub theme: Theme,
}

/// `[general]` — global tunables.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct General {
    /// Refresh interval, in seconds.
    #[serde(default = "default_refresh_interval")]
    pub refresh_interval: u64,
}

impl Default for General {
    fn default() -> Self {
        Self {
            refresh_interval: DEFAULT_REFRESH_INTERVAL,
        }
    }
}

/// `[processes]` — process-list shaping.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Processes {
    /// Maximum number of processes retained in the top list.
    /// `None` when the config file doesn't set it — callers pick a
    /// mode-appropriate default (20 for one-shot/API output, deeper for the
    /// interactive TUI where the list is scrollable).
    #[serde(default)]
    pub max_processes: Option<usize>,
    /// Sort key: `"cpu"` or `"memory"`.
    #[serde(default = "default_sort_by")]
    pub sort_by: String,
    /// Optional regex filter applied to process names (`None` if unset).
    #[serde(default)]
    pub filter: Option<String>,
}

impl Default for Processes {
    fn default() -> Self {
        Self {
            max_processes: None,
            sort_by: DEFAULT_SORT_BY.to_string(),
            filter: None,
        }
    }
}

/// `[folders]` — folder-size monitoring (glances `folders` plugin).
///
/// Lists directories whose total size should be tracked in the left sidebar.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Folders {
    /// Directory paths to measure recursively (e.g. `["/var/log", "/tmp"]`).
    #[serde(default)]
    pub paths: Vec<String>,
}

/// `[amps]` — Application Monitors (glances `amps` plugin).
///
/// Lists process-name patterns whose aggregate usage (count, CPU%, memory)
/// is tracked in the right sidebar.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Amps {
    /// Process-name patterns to aggregate (case-insensitive substring match).
    #[serde(default)]
    pub patterns: Vec<String>,
}

/// `[ports]` — listening-port collection and TUI display.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Ports {
    /// Include unconnected UDP sockets in addition to TCP listeners.
    #[serde(default)]
    pub include_udp: bool,
    /// Use plain ascending port order instead of prioritizing app/dev servers.
    #[serde(default)]
    pub show_system: bool,
    /// Hide static infrastructure rows from the TUI (they still count as omitted).
    #[serde(default)]
    pub hide_infra: bool,
    /// Maximum rows below the PORTS title (`None` uses the built-in cap).
    /// A clipped list uses the last of these rows for its overflow footer.
    #[serde(default)]
    pub max_rows: Option<usize>,
}

/// `[server]` — REST API server.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Server {
    /// TCP port the API server binds to.
    #[serde(default = "default_port")]
    pub port: u16,
    /// Whether the server should start on launch.
    #[serde(default)]
    pub enabled: bool,
}

impl Default for Server {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            enabled: false,
        }
    }
}

/// `[theme]` — color theme customization.
///
/// Every field is a lowercase color name (`"green"`, `"blue"`, `"yellow"`,
/// `"red"`, `"cyan"`, `"magenta"`, `"white"`, `"black"`, `"dark_gray"`, …).
/// Unrecognized names fall back to the glances default for that role at apply
/// time (see [`crate::tui::theme`]). The defaults reproduce glances' exact
/// v4.5.5 color scheme so a config without a `[theme]` section is visually
/// identical to the built-in theme.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Theme {
    /// Severity color for the OK level (< 50%).
    #[serde(default = "default_theme_ok")]
    pub ok: String,
    /// Severity color for the CAREFUL level (50–70%).
    #[serde(default = "default_theme_careful")]
    pub careful: String,
    /// Severity color for the WARNING level (70–90%).
    #[serde(default = "default_theme_warning")]
    pub warning: String,
    /// Severity color for the CRITICAL level (>= 90%).
    #[serde(default = "default_theme_critical")]
    pub critical: String,
    /// Color for separator lines and dim labels.
    #[serde(default = "default_theme_separator")]
    pub separator: String,
}

impl Default for Theme {
    fn default() -> Self {
        Self {
            ok: DEFAULT_THEME_OK.to_string(),
            careful: DEFAULT_THEME_CAREFUL.to_string(),
            warning: DEFAULT_THEME_WARNING.to_string(),
            critical: DEFAULT_THEME_CRITICAL.to_string(),
            separator: DEFAULT_THEME_SEPARATOR.to_string(),
        }
    }
}

fn default_refresh_interval() -> u64 {
    DEFAULT_REFRESH_INTERVAL
}
#[allow(dead_code)]
fn default_max_processes() -> usize {
    DEFAULT_MAX_PROCESSES
}
fn default_sort_by() -> String {
    DEFAULT_SORT_BY.to_string()
}
fn default_port() -> u16 {
    DEFAULT_PORT
}
fn default_theme_ok() -> String {
    DEFAULT_THEME_OK.to_string()
}
fn default_theme_careful() -> String {
    DEFAULT_THEME_CAREFUL.to_string()
}
fn default_theme_warning() -> String {
    DEFAULT_THEME_WARNING.to_string()
}
fn default_theme_critical() -> String {
    DEFAULT_THEME_CRITICAL.to_string()
}
fn default_theme_separator() -> String {
    DEFAULT_THEME_SEPARATOR.to_string()
}

impl Config {
    /// Parse a config from a TOML string. Returns [`Config::default`] on an
    /// empty input so callers can treat "no config text" uniformly.
    pub fn parse_str(text: &str) -> Result<Self, toml::de::Error> {
        if text.trim().is_empty() {
            return Ok(Self::default());
        }
        toml::from_str(text)
    }

    /// Load a config from `path`, or return [`Config::default`] if the file is
    /// missing or unreadable. **Never errors on a missing config** — that is the
    /// contract callers (and `main`) rely on.
    pub fn load_or_default(path: &Path) -> Config {
        match std::fs::read_to_string(path) {
            Ok(text) => match Self::parse_str(&text) {
                Ok(cfg) => cfg,
                Err(e) => {
                    tracing::warn!("ignoring malformed config at {}: {e}", path.display());
                    Self::default()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => {
                tracing::warn!("could not read config at {}: {e}", path.display());
                Self::default()
            }
        }
    }

    /// The default config path: `~/.config/ferrisight/ferrisight.toml`.
    ///
    /// Returns `None` when the home directory can't be resolved.
    pub fn default_path() -> Option<std::path::PathBuf> {
        let home = std::env::var_os("HOME")?;
        Some(Path::new(&home).join(".config/ferrisight/ferrisight.toml"))
    }

    /// Reload the config from `path`, returning the fresh [`Config`] (or
    /// [`Config::default`] on a missing/unreadable file). This is the hot-reload
    /// entrypoint: the TUI watcher calls it whenever the config file changes on
    /// disk so new settings apply without a restart.
    ///
    /// Like [`Config::load_or_default`], this never errors on a missing file.
    pub fn reload(path: &Path) -> Config {
        Config::load_or_default(path)
    }
}

#[cfg(test)]
mod tests {

    /// The example config we ship must parse, and must describe the defaults
    /// it claims to. A file that documents an option the struct no longer has
    /// — or states a default that has since changed — is worse than shipping
    /// nothing, because people copy it and believe it.
    #[test]
    fn the_shipped_example_config_is_accurate() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("contrib/ferrisight.toml");
        let text = std::fs::read_to_string(&path).expect("contrib/ferrisight.toml must exist");
        let cfg: Config = toml::from_str(&text).expect("the example must parse");

        // Every value it states uncommented is the real default.
        let default = Config::default();
        assert_eq!(
            cfg.general.refresh_interval,
            default.general.refresh_interval
        );
        assert_eq!(cfg.processes.sort_by, default.processes.sort_by);
        assert_eq!(cfg.ports.include_udp, default.ports.include_udp);
        assert_eq!(cfg.ports.show_system, default.ports.show_system);
        assert_eq!(cfg.ports.hide_infra, default.ports.hide_infra);
        assert_eq!(cfg.ports.max_rows, default.ports.max_rows);
        assert_eq!(cfg.server.port, default.server.port);
        assert_eq!(cfg.server.enabled, default.server.enabled);
        assert_eq!(cfg.theme.ok, default.theme.ok);
        assert_eq!(cfg.theme.careful, default.theme.careful);
        assert_eq!(cfg.theme.warning, default.theme.warning);
        assert_eq!(cfg.theme.critical, default.theme.critical);
        assert_eq!(cfg.theme.separator, default.theme.separator);

        // And every section of the config actually appears in it, so a new
        // option cannot be added without being documented here.
        for section in [
            "[general]",
            "[processes]",
            "[folders]",
            "[amps]",
            "[ports]",
            "[server]",
            "[theme]",
        ] {
            assert!(
                text.contains(section),
                "the example must document {section}"
            );
        }
        for key in [
            "refresh_interval",
            "max_processes",
            "sort_by",
            "filter",
            "paths",
            "patterns",
            "include_udp",
            "show_system",
            "hide_infra",
            "max_rows",
            "port",
            "enabled",
            "ok",
            "careful",
            "warning",
            "critical",
            "separator",
        ] {
            assert!(text.contains(key), "the example must mention `{key}`");
        }
    }
    use super::*;

    #[test]
    fn defaults_match_glances_conventions() {
        let cfg = Config::default();
        assert_eq!(cfg.general.refresh_interval, 3);
        assert_eq!(cfg.processes.max_processes, None);
        assert_eq!(cfg.processes.sort_by, "cpu");
        assert!(cfg.processes.filter.is_none());
        assert!(!cfg.ports.include_udp);
        assert!(!cfg.ports.show_system);
        assert!(!cfg.ports.hide_infra);
        assert_eq!(cfg.ports.max_rows, None);
        assert_eq!(cfg.server.port, 61208);
        assert!(!cfg.server.enabled);
        // The default theme reproduces glances' exact color scheme.
        assert_eq!(cfg.theme.ok, "green");
        assert_eq!(cfg.theme.careful, "blue");
        assert_eq!(cfg.theme.warning, "magenta");
        assert_eq!(cfg.theme.critical, "red");
        assert_eq!(cfg.theme.separator, "dark_gray");
    }

    #[test]
    fn loads_full_config_from_string() {
        let text = r#"
[general]
refresh_interval = 5

[processes]
max_processes = 42
sort_by = "memory"
filter = "chrome"

[folders]
paths = ["/var/log", "/tmp"]

[amps]
patterns = ["nginx", "docker"]

[ports]
include_udp = true
show_system = true
hide_infra = true
max_rows = 12

[server]
port = 61209
enabled = true

[theme]
ok = "cyan"
careful = "yellow"
warning = "red"
critical = "magenta"
separator = "white"
"#;
        let cfg = Config::parse_str(text).expect("parse");
        assert_eq!(cfg.general.refresh_interval, 5);
        assert_eq!(cfg.processes.max_processes, Some(42));
        assert_eq!(cfg.processes.sort_by, "memory");
        assert_eq!(cfg.processes.filter.as_deref(), Some("chrome"));
        assert_eq!(cfg.folders.paths, vec!["/var/log", "/tmp"]);
        assert_eq!(cfg.amps.patterns, vec!["nginx", "docker"]);
        assert!(cfg.ports.include_udp);
        assert!(cfg.ports.show_system);
        assert!(cfg.ports.hide_infra);
        assert_eq!(cfg.ports.max_rows, Some(12));
        assert_eq!(cfg.server.port, 61209);
        assert!(cfg.server.enabled);
        // Custom theme is parsed verbatim; color-name resolution happens at
        // apply time in the TUI theme layer.
        assert_eq!(cfg.theme.ok, "cyan");
        assert_eq!(cfg.theme.careful, "yellow");
        assert_eq!(cfg.theme.warning, "red");
        assert_eq!(cfg.theme.critical, "magenta");
        assert_eq!(cfg.theme.separator, "white");
    }

    #[test]
    fn partial_sections_use_defaults() {
        // Only [server] given — other sections fall back to defaults.
        let cfg = Config::parse_str("[server]\nport = 7000\n").expect("parse");
        assert_eq!(cfg.general.refresh_interval, 3);
        assert_eq!(cfg.processes.max_processes, None);
        assert_eq!(cfg.processes.sort_by, "cpu");
        assert!(cfg.folders.paths.is_empty());
        assert!(cfg.amps.patterns.is_empty());
        assert_eq!(cfg.ports, Ports::default());
        assert_eq!(cfg.server.port, 7000);
        assert!(!cfg.server.enabled);
    }

    #[test]
    fn empty_string_yields_defaults() {
        let cfg = Config::parse_str("").expect("parse");
        assert_eq!(cfg, Config::default());
        let cfg = Config::parse_str("   \n  ").expect("parse");
        assert_eq!(cfg, Config::default());
    }

    #[test]
    fn missing_path_yields_defaults_without_error() {
        let cfg = Config::load_or_default(Path::new("/nonexistent/ferrisight.toml"));
        assert_eq!(cfg, Config::default());
    }

    #[test]
    fn round_trip_serialize_deserialize() {
        let mut cfg = Config::default();
        cfg.general.refresh_interval = 7;
        cfg.processes.filter = Some("nginx".to_string());
        let text = toml::to_string(&cfg).expect("serialize");
        let back = Config::parse_str(&text).expect("parse");
        assert_eq!(back, cfg);
    }

    #[test]
    fn theme_section_is_optional_and_defaults_to_glances() {
        // A config with no [theme] section yields the glances-default theme.
        let cfg = Config::parse_str("[server]\nport = 1\n").expect("parse");
        assert_eq!(cfg.theme, Theme::default());
    }

    #[test]
    fn theme_partial_fields_use_role_defaults() {
        // Only `critical` is set; the other roles fall back to their defaults.
        let cfg = Config::parse_str("[theme]\ncritical = \"yellow\"\n").expect("parse");
        assert_eq!(cfg.theme.ok, "green");
        assert_eq!(cfg.theme.careful, "blue");
        assert_eq!(cfg.theme.warning, "magenta");
        assert_eq!(cfg.theme.critical, "yellow");
        assert_eq!(cfg.theme.separator, "dark_gray");
    }

    #[test]
    fn theme_round_trips_through_toml() {
        let mut cfg = Config::default();
        cfg.theme.ok = "cyan".to_string();
        cfg.theme.warning = "yellow".to_string();
        cfg.theme.separator = "white".to_string();
        let text = toml::to_string(&cfg).expect("serialize");
        let back = Config::parse_str(&text).expect("parse");
        assert_eq!(back.theme, cfg.theme);
    }

    #[test]
    fn reload_picks_up_changes_live() {
        // Hot-reload contract: writing a new config to disk and calling
        // `Config::reload` returns the updated values — no restart needed.
        let dir = std::env::temp_dir();
        let path = dir.join("ferrisight_reload_test.toml");

        std::fs::write(&path, "[general]\nrefresh_interval = 3\n").expect("write v1");
        let v1 = Config::reload(&path);
        assert_eq!(v1.general.refresh_interval, 3);

        // Edit the file in place (the hot-reload trigger).
        std::fs::write(&path, "[general]\nrefresh_interval = 9\n").expect("write v2");
        let v2 = Config::reload(&path);
        assert_eq!(
            v2.general.refresh_interval, 9,
            "reload should reflect the edit"
        );

        // A theme edit is also visible after reload.
        std::fs::write(&path, "[theme]\ncritical = \"cyan\"\n").expect("write v3");
        let v3 = Config::reload(&path);
        assert_eq!(v3.theme.critical, "cyan");

        let _ = std::fs::remove_file(&path);
    }
}
