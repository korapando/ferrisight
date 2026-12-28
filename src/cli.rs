//! Command-line interface (clap derive).
//!
//! Mirrors the glances `argparse` surface. CLI flags always override config
//! file values (see [`main`][crate::main]); to make that precedence
//! expressible, the refresh interval and port are `Option<T>` here — `None`
//! when the flag isn't passed — and resolved against a [`Config`][crate::config::Config]
//! in `main`.

use clap::Parser;

use crate::config::Config;

/// A value that must never appear in a log line.
///
/// `Cli` derives `Debug`, holds the API token, and is one `{:?}` — in a
/// tracing field, an error message, a panic — away from writing that token to
/// wherever logs go. Rather than hand-writing `Debug` for a forty-field struct
/// and hoping the next field is added carefully, the secrecy lives in the
/// type: this redacts itself, so anything containing it is safe by
/// construction. `expose()` is deliberately conspicuous at the call sites that
/// genuinely need the value.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    /// The underlying value. Named to stand out in review.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Length is safe to show and helps diagnose "wrong token" without
        // revealing which token.
        write!(f, "<redacted {} chars>", self.0.len())
    }
}

impl std::str::FromStr for Secret {
    type Err = std::convert::Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self(s.to_string()))
    }
}

#[derive(Debug, Clone, Parser)]
#[command(name = "ferrisight", version, about, long_about = None)]
/// Every command-line flag.
///
/// Config-file values fill in whatever is not passed here; flags always win.
/// See `contrib/ferrisight.toml` for the file form and `contrib/ferrisight.1`
/// for the rendered documentation, both generated from this definition.
pub struct Cli {
    /// Refresh interval, in seconds.
    ///
    /// When omitted, the value comes from the config file or the builtin
    /// default (3s).
    #[arg(short = 't', long = "time", value_name = "SECONDS", num_args = 1)]
    pub time: Option<u64>,

    /// Enable debug/trace logging.
    #[arg(short = 'd', long = "debug", default_value_t = false)]
    pub debug: bool,

    /// Path to a TOML config file. When omitted the default path
    /// `~/.config/ferrisight/ferrisight.toml` is used if it exists.
    #[arg(long = "config", value_name = "PATH")]
    pub config: Option<String>,

    /// Regex filter for process names (only matching processes are shown).
    #[arg(long = "process-filter", value_name = "REGEX")]
    pub process_filter: Option<String>,

    /// Regex for process focus highlighting (matches are shown in cyan bold;
    /// non-matches are dimmed but still visible). Unlike `--process-filter`,
    /// which hides non-matching processes, focus only restyles them.
    #[arg(long = "process-focus", value_name = "REGEX")]
    pub process_focus: Option<String>,

    /// Sort key for the process list: `cpu` or `memory` (default: cpu).
    #[arg(long = "process-sort", value_name = "cpu|memory")]
    pub process_sort: Option<String>,

    /// Comma-separated list of folder paths to monitor sizes for
    /// (e.g. `/var/log,/tmp`). Populates the `folders` plugin.
    #[arg(long = "folders", value_name = "PATHS")]
    pub folders: Option<String>,

    /// Comma-separated list of process-name patterns to aggregate as AMPS
    /// (e.g. `nginx,docker`). Populates the `amps` plugin.
    #[arg(long = "amps", value_name = "PATTERNS")]
    pub amps: Option<String>,

    /// Override the color theme. Accepts a built-in preset name: `glances`,
    /// `nord`, `dracula`, `gruvbox`, `solarized`, `tokyo-night`,
    /// `catppuccin`, `light`, or `high-contrast`. When omitted, the config
    /// `[theme]` section (or the built-in glances scheme) is used; config
    /// colors also accept `#RRGGBB` hex. CLI wins over config; an unknown
    /// name is ignored. The `C` key cycles presets at runtime.
    #[arg(long = "theme", value_name = "NAME")]
    pub theme: Option<String>,

    /// Comma-separated list of stats fields to display on stdout
    /// (e.g. `cpu,mem,load`).
    #[arg(long = "stdout", value_name = "FIELDS", num_args = 0..=1)]
    pub stdout: Option<Option<String>>,

    /// Output all stats as a single JSON document on stdout and exit.
    /// Combine with `--stdout <FIELDS>` to select specific plugins
    /// (e.g. `--stdout-json --stdout cpu,mem`) and `--compact` for
    /// single-line output.
    #[arg(long = "stdout-json", default_value_t = false)]
    pub stdout_json: bool,

    /// Emit single-line (compact) JSON instead of pretty-printed, for
    /// programmatic consumers. Applies to `--stdout-json`.
    #[arg(long = "compact", default_value_t = false)]
    pub compact: bool,

    /// With `--stdout-json`: stream one snapshot per refresh interval as
    /// NDJSON (one compact JSON document per line) until interrupted, instead
    /// of exiting after a single snapshot. The natural primitive for agents
    /// and pipelines (`ferrisight --stdout-json --watch | jq …`). The interval
    /// follows `--time` / the config `refresh_interval`.
    #[arg(long = "watch", default_value_t = false)]
    pub watch: bool,

    /// One-line plain-text health summary and exit — made for tmux status
    /// bars and shell prompts:
    ///
    ///   set -g status-right '#(ferrisight --brief)'
    ///
    /// Example output: `cpu 12% mem 48% load 1.2 net ↓2.3MB ↑450KB ● healthy`.
    /// Uses a minimal plugin set and a single fast sample (~0.3s).
    #[arg(long = "brief", default_value_t = false)]
    pub brief: bool,

    /// Health check: print the verdict line and exit with a monitoring-
    /// friendly code — 0 healthy/busy, 1 strained (warning), 2 critical.
    /// Drop-in for Nagios/Icinga-style checks and shell scripting
    /// (`ferrisight --check || page-me`).
    #[arg(long = "check", default_value_t = false)]
    pub check: bool,

    /// Output stats as CSV on stdout.
    #[arg(long = "stdout-csv", default_value_t = false)]
    pub stdout_csv: bool,

    /// Run in server mode: the REST API, the web console and `/metrics`.
    #[arg(long = "server", default_value_t = false)]
    pub server: bool,

    /// TCP port for the REST API server.
    ///
    /// When omitted, the value comes from the config file or the builtin
    /// default (61208).
    #[arg(long = "port", value_name = "PORT", num_args = 1)]
    pub port: Option<u16>,

    /// Show just the GPUs, one line each, and exit — the question `gpustat`
    /// answers.
    ///
    /// Pass an interval in seconds to keep printing instead: `--gpu 0.5`
    /// behaves like `gpustat -FP -i 0.5`. Fractional values are allowed here
    /// (unlike `--time`, which is whole seconds) because half a second is a
    /// reasonable cadence when a card is the only thing you are watching.
    /// Colour appears only on a terminal, so piping gives clean text.
    #[arg(long = "gpu", value_name = "SECONDS", num_args = 0..=1, default_missing_value = "0")]
    pub gpu: Option<f64>,

    /// Show more per card in `--gpu`: clock speeds, and one row per process
    /// with its PID, full command and SM share instead of names inline.
    ///
    /// The default is two lines whose height never changes, which is what you
    /// want from something left running in a corner. This is for when you are
    /// actually investigating: it grows with the number of processes, and
    /// trims itself to the terminal width — dropping the clocks first, then
    /// shortening the device name — rather than wrapping.
    #[arg(long = "gpu-verbose", default_value_t = false)]
    pub gpu_verbose: bool,

    /// Launch straight into the full-screen GPU view (an nvtop-shaped
    /// dashboard: per-device history charts and the processes holding VRAM).
    ///
    /// The same view is reachable from the normal TUI with `N`, this just
    /// starts there.
    #[arg(long = "nvtop", default_value_t = false)]
    pub nvtop: bool,

    /// POST a JSON document to this URL when an alert episode opens or
    /// closes.
    ///
    /// The payload carries `text` (what Slack renders), `content` (what
    /// Discord renders) and structured fields (metric, severity, peak,
    /// culprit, hostname, duration), so a Slack or Discord incoming-webhook
    /// URL works directly and anything else can parse it. Delivery runs off
    /// the collection thread with a timeout: an endpoint that hangs never
    /// slows collection down. With `--redact`, what is sent is redacted too.
    #[arg(long = "alert-webhook", value_name = "URL")]
    pub alert_webhook: Option<String>,

    /// Least severity worth delivering to `--alert-webhook`: `warning`
    /// (default) or `critical`.
    #[arg(
        long = "alert-webhook-level",
        value_name = "LEVEL",
        default_value = "warning"
    )]
    pub alert_webhook_level: String,

    /// Redact identifying and secret values from every snapshot.
    ///
    /// Replaces the hostname, public IP, wifi SSID, login names, home
    /// directory paths, disk serial numbers and cloud instance identifiers,
    /// and masks secret-looking command-line arguments (`--token`,
    /// `--password`, `KEY=…`, credentials inside a URL). Applied where the
    /// snapshot is produced, so the TUI, web console, REST API, `/metrics`,
    /// the exporters and a `--stdout-json` dump all see the same redacted
    /// document.
    ///
    /// For screenshots, bug reports and recordings you intend to share — and
    /// for a server on a network where argv secrets matter more than
    /// hostnames.
    #[arg(long = "redact", default_value_t = false)]
    pub redact: bool,

    /// Address to bind the server to. Defaults to `0.0.0.0` (every
    /// interface), which is what makes a monitor reachable from another
    /// machine — set `127.0.0.1` to keep it on the loopback, or a specific
    /// interface address to keep it on one network (a tailnet, say).
    #[arg(long = "bind", value_name = "ADDR")]
    pub bind: Option<String>,

    /// Require this token on every API and web-UI request.
    ///
    /// Server mode exposes a detailed picture of the machine — every
    /// process's full command line, listening ports with owning PIDs, open
    /// connections, container names, the public IP — to anyone who can reach
    /// the port, and it has no authentication otherwise. Accepted as
    /// `Authorization: Bearer <TOKEN>`, or as `?token=<TOKEN>` so a browser
    /// and `curl` can use it directly. Also read from `FERRISIGHT_TOKEN`, so
    /// the secret need not appear in the process list.
    #[arg(long = "token", value_name = "TOKEN", env = "FERRISIGHT_TOKEN")]
    pub token: Option<Secret>,

    /// Disable a plugin by name (may be repeated).
    #[arg(long = "disable-plugin", value_name = "NAME")]
    pub disable_plugin: Vec<String>,

    /// Enable only the given plugin (may be repeated; overrides defaults).
    #[arg(long = "enable-plugin", value_name = "NAME")]
    pub enable_plugin: Vec<String>,

    /// Disable the web console in server mode. The REST API, `/metrics` and,
    /// with `--fleet`, the fleet page are still served.
    #[arg(long = "disable-webui", default_value_t = false)]
    pub disable_webui: bool,

    /// Run the TUI as a client of a remote ferrisight server: snapshots are
    /// fetched from `http://HOST:PORT/api/4/all` every refresh interval, and
    /// the full dashboard (graphs, alerts, flight recorder, detail pane)
    /// renders the remote machine. Process actions (kill/renice) are
    /// disabled. Start the remote side with `ferrisight --server` or
    /// `--daemon`.
    #[arg(short = 'c', long = "client", value_name = "HOST:PORT")]
    pub client: Option<String>,

    /// Fleet view: monitor several ferrisight servers as a grid of host
    /// cards (verdict, CPU/MEM bars, load, alerts, anomaly badge).
    ///
    /// Comma-separated HOST:PORT list; each side runs `--server` or
    /// `--daemon`. Arrows select a card, Enter opens that host's FULL
    /// dashboard (graphs, alerts, flight recorder — everything the single
    /// --client mode has), Esc returns to the grid.
    ///
    /// Combined with `--server` (or `--daemon`) this instead serves the
    /// fleet over HTTP: `GET /fleet` is a live web dashboard of every host
    /// and `GET /api/4/fleet` the machine-readable summary — one
    /// tailnet-wide URL for the whole fleet.
    #[arg(long = "fleet", value_name = "HOST:PORT,…", conflicts_with_all = ["client", "replay"])]
    pub fleet: Option<String>,

    /// Replay a black-box dump through the full TUI.
    ///
    /// Takes an NDJSON file written by the `W` key (or any file of one
    /// snapshot per line) and opens the dashboard pinned to its newest
    /// moment; ←/→ scrub through the recording, `B` graphs the recorded
    /// series. No live collection happens — this is offline incident
    /// analysis: replay a dump from another machine, or from last night.
    #[arg(long = "replay", value_name = "FILE", conflicts_with_all = ["client", "server", "daemon"])]
    pub replay: Option<String>,

    /// Export stats to one or more backends on each collection tick.
    ///
    /// Comma-separated list of: `csv`, `statsd`, `influxdb`. Each backend reads
    /// its own `--export-<backend>-*` flags for configuration.
    #[arg(long = "export", value_name = "csv|statsd|influxdb", num_args = 1)]
    pub export: Option<String>,

    /// CSV export target file. Required when `--export csv` is selected.
    #[arg(long = "export-csv-file", value_name = "PATH")]
    pub export_csv_file: Option<std::path::PathBuf>,

    /// StatsD server hostname. Required when `--export statsd` is selected.
    #[arg(long = "export-statsd-host", value_name = "HOST")]
    pub export_statsd_host: Option<String>,

    /// StatsD server UDP port (default: 8125).
    #[arg(long = "export-statsd-port", value_name = "PORT")]
    pub export_statsd_port: Option<u16>,

    /// InfluxDB v2 write URL (e.g. `http://localhost:8086`). When omitted, the
    /// influxdb exporter writes line protocol to stdout.
    #[arg(long = "export-influxdb-url", value_name = "URL")]
    pub export_influxdb_url: Option<String>,

    /// InfluxDB v2 API token (sent as `Authorization: Token …`). Optional.
    #[arg(long = "export-influxdb-token", value_name = "TOKEN")]
    pub export_influxdb_token: Option<String>,

    /// Start in lightweight daemon mode (server-only, no TUI).
    ///
    /// Only the REST API server + collector loop are started — no crossterm
    /// setup, no terminal initialization, no TUI rendering. The default refresh
    /// interval is raised to 5s (override with `--time`). Can be combined with
    /// `--export` for background metrics collection.
    #[arg(long = "daemon", default_value_t = false)]
    pub daemon: bool,

    /// Collect only what a classic system monitor shows, skipping the
    /// extras.
    ///
    /// Registers cpu, percpu, mem, memswap, load, network, diskio, fs,
    /// sensors, system, uptime, quicklook and processcount — the set htop and
    /// bottom cover. Left out: GPU (NVML alone costs ~20MB of RSS),
    /// containers, SMART, OOM forensics, ports↔process, connections, PSI,
    /// IRQ, cloud, wifi, usb, battery, raid, folders, amps and ip. Roughly
    /// halves both CPU and memory; `--light` goes further still.
    #[arg(long = "lean", default_value_t = false)]
    pub lean: bool,

    /// Reduce the plugin set to cpu+mem+load only (for embedded/low-power use).
    ///
    /// When set, only the `cpu`, `mem`, and `load` plugins are registered,
    /// minimizing per-tick work. Can be combined with `--daemon` for the
    /// lightest possible background monitor.
    #[arg(long = "light", default_value_t = false)]
    pub light: bool,
}

impl Cli {
    /// Parse from `std::env::args`, exiting on error (clap's default).
    pub fn parse_args() -> Self {
        Parser::parse()
    }

    /// Parse from an explicit iterator of arguments (for tests).
    pub fn parse_from<I, T>(iter: I) -> Self
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        <Self as Parser>::parse_from(iter)
    }

    /// Whether any stdout output mode was requested.
    pub fn wants_stdout(&self) -> bool {
        self.stdout.is_some() || self.stdout_json || self.stdout_csv
    }

    /// Refresh interval as [`std::time::Duration`], using the builtin default
    /// when the flag wasn't passed. (Config-file precedence is applied in
    /// `main`, which folds a [`Config`] into the runtime values.)
    pub fn interval(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.time.unwrap_or(crate::config::DEFAULT_REFRESH_INTERVAL))
    }

    /// Resolve the effective refresh interval: CLI flag > config > builtin.
    pub fn time_with(&self, cfg: &Config) -> u64 {
        self.time.unwrap_or(cfg.general.refresh_interval)
    }

    /// Resolve the effective interval [`Duration`]: CLI flag > config > builtin.
    pub fn interval_with(&self, cfg: &Config) -> std::time::Duration {
        std::time::Duration::from_secs(self.time_with(cfg))
    }

    /// Resolve the effective server port: CLI flag > config > builtin.
    pub fn port_with(&self, cfg: &Config) -> u16 {
        self.port.unwrap_or(cfg.server.port)
    }

    /// Resolve the effective theme colors: `--theme` CLI preset > config
    /// `[theme]` section > built-in glances scheme.
    ///
    /// Returns concrete [`ThemeColors`] ready to apply. An unknown `--theme`
    /// name falls back to the config theme (so a typo never breaks colors).
    pub fn theme_with(&self, cfg: &Config) -> crate::tui::theme::ThemeColors {
        if let Some(name) = &self.theme
            && let Some(preset) = crate::tui::theme::preset_theme(name)
        {
            return preset;
        }
        crate::tui::theme::theme_from_config(&cfg.theme)
    }

    /// Resolve the effective refresh interval for daemon mode: CLI flag, then
    /// config, then daemon builtin default (5 seconds). In daemon mode, when no
    /// `--time` is passed and the config file doesn't set one, we use 5 seconds
    /// instead of the 3 second interactive default — the daemon runs unattended
    /// and doesn't need the tighter cadence.
    pub fn time_with_daemon(&self, cfg: &Config) -> u64 {
        if let Some(t) = self.time {
            return t;
        }
        if cfg.general.refresh_interval != crate::config::DEFAULT_REFRESH_INTERVAL {
            // Config explicitly set a non-default interval — honor it.
            cfg.general.refresh_interval
        } else {
            crate::config::DEFAULT_DAEMON_REFRESH_INTERVAL
        }
    }

    /// Resolve the effective daemon interval as a [`Duration`].
    pub fn interval_with_daemon(&self, cfg: &Config) -> std::time::Duration {
        std::time::Duration::from_secs(self.time_with_daemon(cfg))
    }

    /// Whether any server-like mode was requested: `--server`, `--daemon`, or
    /// the config file's `[server] enabled = true`. Daemon mode implies server
    /// mode (it starts the REST API), so this returns true for both.
    pub fn is_server_mode(&self, cfg: &Config) -> bool {
        self.server || self.daemon || cfg.server.enabled
    }

    /// The refresh interval for the `--gpu` display, when that is the mode
    /// being asked for. `Some(0.0)` means print once and exit.
    ///
    /// `--gpu-verbose` implies `--gpu`. Verbosity describes *how* the mode
    /// renders, not *whether* it runs, so a flag that only modifies it should
    /// never be the difference between the GPU view and the full dashboard —
    /// on its own it used to fall through to the TUI, which is a baffling way
    /// to discover that a flag needs a companion.
    pub fn gpu_mode(&self) -> Option<f64> {
        self.gpu.or(if self.gpu_verbose { Some(0.0) } else { None })
    }
}

#[cfg(test)]
mod tests {

    /// `--gpu-verbose` on its own must be the GPU view, not the dashboard.
    ///
    /// A flag that only says *how* to render must never decide *whether* the
    /// mode runs. Asking for a more detailed GPU readout and being handed the
    /// full TUI instead gives no clue that a second flag was wanted.
    #[test]
    fn gpu_verbose_alone_selects_the_gpu_view() {
        let cli = Cli::parse_from(["ferrisight", "--gpu-verbose"]);
        assert_eq!(cli.gpu_mode(), Some(0.0), "one shot, like a bare --gpu");
        assert!(cli.gpu_verbose);
    }

    /// …and it composes with an interval rather than overriding it.
    #[test]
    fn gpu_verbose_keeps_whatever_interval_was_asked_for() {
        let cli = Cli::parse_from(["ferrisight", "--gpu", "0.5", "--gpu-verbose"]);
        assert_eq!(cli.gpu_mode(), Some(0.5));
        // Order must not matter.
        let cli = Cli::parse_from(["ferrisight", "--gpu-verbose", "--gpu", "0.5"]);
        assert_eq!(cli.gpu_mode(), Some(0.5));
    }

    /// Neither flag means neither mode: everything else still reaches the TUI.
    #[test]
    fn without_either_gpu_flag_there_is_no_gpu_mode() {
        assert_eq!(Cli::parse_from(["ferrisight"]).gpu_mode(), None);
        // `--nvtop` starts the dashboard *on* the GPU view; it is not this mode.
        assert_eq!(Cli::parse_from(["ferrisight", "--nvtop"]).gpu_mode(), None);
    }

    /// The token must not survive a Debug of the whole CLI.
    #[test]
    fn a_debug_of_the_cli_does_not_leak_the_token() {
        let cli = Cli::parse_from(["ferrisight", "--token", "hunter2-super-secret"]);
        let shown = format!("{cli:?}");
        assert!(
            !shown.contains("hunter2-super-secret"),
            "the token survived Debug: {shown}"
        );
        assert!(
            shown.contains("redacted"),
            "and it should say something: {shown}"
        );
        // The value is still usable where it is actually needed.
        assert_eq!(cli.token.unwrap().expose(), "hunter2-super-secret");
    }

    /// The committed man page must still describe the current flags.
    ///
    /// It is generated (`just man`), so the failure mode is forgetting to
    /// regenerate after adding a flag — which leaves a page that documents a
    /// program nobody is running. This compares the two lists rather than the
    /// whole file, so prose edits don't trip it.
    #[test]
    fn the_committed_man_page_covers_every_flag() {
        use clap::CommandFactory;

        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("contrib/ferrisight.1");
        let raw = std::fs::read_to_string(&path).expect("contrib/ferrisight.1 must exist");
        // roff escapes every hyphen as `\-`, including the ones inside a flag
        // name, so `--process-filter` is stored as `\-\-process\-filter`.
        // Un-escape before comparing rather than trying to match both forms.
        let page = raw.replace("\\-", "-");
        let mut missing = Vec::new();
        for arg in Cli::command().get_arguments() {
            let Some(long) = arg.get_long() else { continue };
            if !page.contains(&format!("--{long}")) {
                missing.push(long.to_string());
            }
        }
        assert!(
            missing.is_empty(),
            "man page is stale — run `just man` and commit: missing {missing:?}"
        );
    }
    use super::*;

    #[test]
    fn defaults() {
        let cli = Cli::parse_from(["ferrisight"]);
        assert_eq!(cli.time, None);
        assert!(!cli.debug);
        assert!(!cli.stdout_json);
        assert!(!cli.server);
        assert_eq!(cli.port, None);
        assert!(cli.disable_plugin.is_empty());
        assert!(cli.enable_plugin.is_empty());
        assert!(cli.config.is_none());
        assert!(cli.process_filter.is_none());
        assert!(cli.process_focus.is_none());
        assert!(cli.process_sort.is_none());
        assert!(cli.folders.is_none());
        assert!(cli.amps.is_none());
        assert!(cli.theme.is_none());
        assert!(!cli.wants_stdout());
        assert!(!cli.disable_webui, "webui should be enabled by default");
        // interval() uses the builtin default when no flag is passed.
        assert_eq!(cli.interval(), std::time::Duration::from_secs(3));
    }

    #[test]
    fn short_time_flag() {
        let cli = Cli::parse_from(["ferrisight", "-t", "5"]);
        assert_eq!(cli.time, Some(5));
    }

    #[test]
    fn plugin_lists_repeatable() {
        let cli = Cli::parse_from([
            "ferrisight",
            "--disable-plugin",
            "gpu",
            "--disable-plugin",
            "wifi",
            "--enable-plugin",
            "cpu",
        ]);
        assert_eq!(cli.disable_plugin, vec!["gpu", "wifi"]);
        assert_eq!(cli.enable_plugin, vec!["cpu"]);
    }

    #[test]
    fn stdout_json_flag() {
        let cli = Cli::parse_from(["ferrisight", "--stdout-json"]);
        assert!(cli.stdout_json);
        assert!(cli.wants_stdout());
    }

    #[test]
    fn process_and_plugin_flags_parse() {
        let cli = Cli::parse_from([
            "ferrisight",
            "--config",
            "/tmp/f.toml",
            "--process-filter",
            "chrome",
            "--process-sort",
            "memory",
            "--port",
            "7000",
        ]);
        assert_eq!(cli.config.as_deref(), Some("/tmp/f.toml"));
        assert_eq!(cli.process_filter.as_deref(), Some("chrome"));
        assert_eq!(cli.process_sort.as_deref(), Some("memory"));
        assert_eq!(cli.port, Some(7000));
    }

    #[test]
    fn config_precedence_overrides_default() {
        let cli = Cli::parse_from(["ferrisight"]);
        let mut cfg = Config::default();
        cfg.general.refresh_interval = 7;
        cfg.server.port = 8000;
        // CLI flag is None → config wins over the builtin default.
        assert_eq!(cli.time_with(&cfg), 7);
        assert_eq!(cli.port_with(&cfg), 8000);
        assert_eq!(cli.interval_with(&cfg), std::time::Duration::from_secs(7));

        // Explicit CLI flag beats config.
        let cli2 = Cli::parse_from(["ferrisight", "-t", "2", "--port", "9"]);
        assert_eq!(cli2.time_with(&cfg), 2);
        assert_eq!(cli2.port_with(&cfg), 9);
    }

    #[test]
    fn export_flags_parse() {
        let cli = Cli::parse_from([
            "ferrisight",
            "--export",
            "csv,statsd,influxdb",
            "--export-csv-file",
            "/tmp/ferrisight.csv",
            "--export-statsd-host",
            "statsd.local",
            "--export-statsd-port",
            "8125",
            "--export-influxdb-url",
            "http://localhost:8086",
            "--export-influxdb-token",
            "secret",
        ]);
        assert_eq!(cli.export.as_deref(), Some("csv,statsd,influxdb"));
        assert_eq!(
            cli.export_csv_file.as_deref(),
            Some(std::path::Path::new("/tmp/ferrisight.csv"))
        );
        assert_eq!(cli.export_statsd_host.as_deref(), Some("statsd.local"));
        assert_eq!(cli.export_statsd_port, Some(8125));
        assert_eq!(
            cli.export_influxdb_url.as_deref(),
            Some("http://localhost:8086")
        );
        assert_eq!(cli.export_influxdb_token.as_deref(), Some("secret"));
    }

    #[test]
    fn export_flags_default_to_none() {
        let cli = Cli::parse_from(["ferrisight"]);
        assert!(cli.export.is_none());
        assert!(cli.export_csv_file.is_none());
        assert!(cli.export_statsd_host.is_none());
        assert!(cli.export_statsd_port.is_none());
        assert!(cli.export_influxdb_url.is_none());
        assert!(cli.export_influxdb_token.is_none());
    }

    #[test]
    fn process_focus_flag_parses() {
        // --process-focus takes a regex and is independent of --process-filter
        // (focus highlights; filter hides).
        let cli = Cli::parse_from(["ferrisight", "--process-focus", "chrome.*"]);
        assert_eq!(cli.process_focus.as_deref(), Some("chrome.*"));
        assert!(cli.process_filter.is_none(), "focus must not set filter");
        // Both can be combined.
        let cli = Cli::parse_from([
            "ferrisight",
            "--process-filter",
            "python",
            "--process-focus",
            "main",
        ]);
        assert_eq!(cli.process_filter.as_deref(), Some("python"));
        assert_eq!(cli.process_focus.as_deref(), Some("main"));
    }

    #[test]
    fn folders_and_amps_flags_parse() {
        let cli = Cli::parse_from([
            "ferrisight",
            "--folders",
            "/var/log,/tmp",
            "--amps",
            "nginx,docker",
        ]);
        assert_eq!(cli.folders.as_deref(), Some("/var/log,/tmp"));
        assert_eq!(cli.amps.as_deref(), Some("nginx,docker"));
    }

    #[test]
    fn folders_and_amps_default_to_none() {
        let cli = Cli::parse_from(["ferrisight"]);
        assert!(cli.folders.is_none());
        assert!(cli.amps.is_none());
    }

    #[test]
    fn disable_webui_flag_defaults_false() {
        let cli = Cli::parse_from(["ferrisight"]);
        assert!(!cli.disable_webui, "webui should be enabled by default");
    }

    #[test]
    fn disable_webui_flag_parses() {
        let cli = Cli::parse_from(["ferrisight", "--disable-webui"]);
        assert!(cli.disable_webui, "--disable-webui should set the flag");
    }

    #[test]
    fn theme_flag_parses() {
        let cli = Cli::parse_from(["ferrisight", "--theme", "light"]);
        assert_eq!(cli.theme.as_deref(), Some("light"));
        // Defaults to None.
        let cli = Cli::parse_from(["ferrisight"]);
        assert!(cli.theme.is_none());
    }

    #[test]
    fn theme_with_resolves_cli_preset_over_config() {
        use crate::tui::theme::{ThemeColors, preset_theme};
        let cli = Cli::parse_from(["ferrisight", "--theme", "light"]);
        let cfg = Config::default();
        // CLI preset wins over config.
        assert_eq!(cli.theme_with(&cfg), preset_theme("light").unwrap());

        // No CLI flag → config theme (defaults to glances).
        let cli = Cli::parse_from(["ferrisight"]);
        assert_eq!(
            cli.theme_with(&cfg),
            ThemeColors {
                ok: ratatui::style::Color::Green,
                careful: ratatui::style::Color::Blue,
                warning: ratatui::style::Color::Magenta,
                critical: ratatui::style::Color::Red,
                separator: ratatui::style::Color::DarkGray,
            }
        );

        // No CLI flag → custom config theme is honored.
        let mut cfg2 = Config::default();
        cfg2.theme.ok = "cyan".to_string();
        let cli = Cli::parse_from(["ferrisight"]);
        assert_eq!(cli.theme_with(&cfg2).ok, ratatui::style::Color::Cyan);

        // Unknown CLI preset name falls back to config theme (no broken colors).
        let cli = Cli::parse_from(["ferrisight", "--theme", "bogus"]);
        assert_eq!(cli.theme_with(&cfg2).ok, ratatui::style::Color::Cyan);
    }

    #[test]
    fn daemon_flag_defaults_false() {
        let cli = Cli::parse_from(["ferrisight"]);
        assert!(!cli.daemon, "daemon should be false by default");
        assert!(!cli.light, "light should be false by default");
    }

    #[test]
    fn daemon_flag_parses() {
        let cli = Cli::parse_from(["ferrisight", "--daemon"]);
        assert!(cli.daemon, "--daemon should set the flag");
        // --daemon implies server mode.
        let cfg = Config::default();
        assert!(cli.is_server_mode(&cfg), "--daemon should be server mode");
    }

    #[test]
    fn daemon_flag_combines_with_export() {
        // --daemon can be combined with --export for background metrics.
        let cli = Cli::parse_from(["ferrisight", "--daemon", "--export", "csv"]);
        assert!(cli.daemon);
        assert_eq!(cli.export.as_deref(), Some("csv"));
    }

    #[test]
    fn daemon_interval_defaults_to_5s() {
        // In daemon mode with no --time and a default config, the interval is 5s.
        let cli = Cli::parse_from(["ferrisight", "--daemon"]);
        let cfg = Config::default();
        assert_eq!(cli.time_with_daemon(&cfg), 5);
        assert_eq!(
            cli.interval_with_daemon(&cfg),
            std::time::Duration::from_secs(5)
        );
    }

    #[test]
    fn daemon_interval_respects_explicit_time() {
        // An explicit --time overrides the daemon default.
        let cli = Cli::parse_from(["ferrisight", "--daemon", "-t", "10"]);
        let cfg = Config::default();
        assert_eq!(cli.time_with_daemon(&cfg), 10);
    }

    #[test]
    fn daemon_interval_respects_config() {
        // A config with a non-default refresh_interval is honored in daemon mode.
        let cli = Cli::parse_from(["ferrisight", "--daemon"]);
        let mut cfg = Config::default();
        cfg.general.refresh_interval = 7;
        assert_eq!(cli.time_with_daemon(&cfg), 7);
    }

    #[test]
    fn light_flag_parses() {
        let cli = Cli::parse_from(["ferrisight", "--light"]);
        assert!(cli.light, "--light should set the flag");
        // --light can be combined with --daemon.
        let cli = Cli::parse_from(["ferrisight", "--daemon", "--light"]);
        assert!(cli.daemon);
        assert!(cli.light);
    }

    #[test]
    fn is_server_mode_for_server_flag() {
        let cli = Cli::parse_from(["ferrisight", "--server"]);
        let cfg = Config::default();
        assert!(cli.is_server_mode(&cfg));
    }

    #[test]
    fn is_server_mode_for_config_enabled() {
        let cli = Cli::parse_from(["ferrisight"]);
        let mut cfg = Config::default();
        cfg.server.enabled = true;
        assert!(cli.is_server_mode(&cfg));
    }

    #[test]
    fn is_not_server_mode_by_default() {
        let cli = Cli::parse_from(["ferrisight"]);
        let cfg = Config::default();
        assert!(!cli.is_server_mode(&cfg));
    }
}
