//! Ferrisight entrypoint.
//!
//! Parses the CLI, loads an optional TOML config, initializes tracing, and
//! dispatches to the requested output mode. CLI flags always override config
//! values: `--config` selects a config file (default
//! `~/.config/ferrisight/ferrisight.toml`), and `--time`/`--port`/`--process-*`
//! win over their `[general]`/`[server]`/`[processes]` counterparts.
//!
//! `--stdout-json`, `--stdout`, `--stdout-csv` are one-shot outputs (see
//! [`ferrisight::outputs`]); the default mode launches the interactive TUI
//! dashboard (see [`ferrisight::tui`]); `--server` runs the REST API.

use std::path::PathBuf;
use std::time::Duration;

use ferrisight::cli::Cli;
use ferrisight::config::Config;
use ferrisight::outputs::{format_csv, format_json, format_stdout};
use ferrisight::plugins::{
    AmpsPlugin, BatteryPlugin, CloudPlugin, ConnectionsPlugin, ContainersPlugin, CpuPlugin,
    DiskIoPlugin, FilesystemPlugin, FoldersPlugin, GpuPlugin, IpPlugin, IrqPlugin, LoadPlugin,
    MemoryPlugin, NetworkPlugin, OomPlugin, PerCpuPlugin, PluginRegistry, PortsPlugin,
    ProcessesPlugin, PsiPlugin, QuicklookPlugin, RaidPlugin, SensorsPlugin, SmartPlugin, SortBy,
    SwapPlugin, SystemPlugin, UptimePlugin, UsbPlugin, WifiPlugin,
};
use ferrisight::stats::{Collector, ONESHOT_SETTLE_BUDGET, collect_all_settled};

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse_args();
    init_tracing(&cli);
    // One token for every outbound fetch: `--client`, the fleet grid and a
    // drill-down all talk to the same fleet.
    ferrisight::tui::set_remote_token(cli.token.as_ref().map(|t| t.expose().to_string()));
    ferrisight::redact::set_enabled(cli.redact);
    ferrisight::stats::notify::configure(cli.alert_webhook.as_ref().map(|url| {
        ferrisight::stats::notify::Webhook {
            url: url.clone(),
            min_level: if cli.alert_webhook_level.eq_ignore_ascii_case("critical") {
                3
            } else {
                2
            },
        }
    }));

    // Resolve the config file: explicit `--config` wins; otherwise fall back to
    // the default path if it exists. A missing file is never an error.
    let config_path = config_path(&cli);
    let config = config_path
        .as_ref()
        .map(|p| Config::load_or_default(p))
        .unwrap_or_default();

    // In one-shot stdout modes, emit *only* the payload on stdout — no startup
    // banner, since downstream consumers parse stdout verbatim.
    let quiet_stdout = cli.stdout_json || cli.stdout_csv || cli.stdout.is_some();

    if !quiet_stdout && !cli.is_server_mode(&config) {
        tracing::info!(
            interval_secs = cli.time_with(&config),
            debug = cli.debug,
            "ferrisight starting up"
        );
    }

    let mut registry = build_default_registry(&cli, &config);

    // The field list carried by `--stdout <FIELDS>` is shared by the stdout
    // table and CSV modes (the CSV flag is a bare bool, so its field selection
    // rides on `--stdout`). Precedence when several are set: json > csv > table.
    let stdout_fields: Option<&str> = cli.stdout.as_ref().and_then(|opt| opt.as_deref());

    let interval = if cli.daemon {
        cli.interval_with_daemon(&config)
    } else {
        cli.interval_with(&config)
    };

    // --gpu: just the cards, one line each. A two-plugin registry (GPU for the
    // data, system for the hostname in the header) keeps this genuinely
    // lightweight — the point of the mode is that it costs almost nothing to
    // leave running beside your work, as `gpustat -i` does.
    if let Some(interval_secs) = cli.gpu_mode() {
        use ferrisight::outputs::gpu::{GpuViewOptions, format_gpu_block};
        use ferrisight::plugins::{GpuPlugin, PluginRegistry, SystemPlugin};
        use std::io::IsTerminal;

        let mut reg = PluginRegistry::new()
            .with(GpuPlugin::new())
            .with(SystemPlugin::new());
        let mut system = sysinfo::System::new();
        // Two separate questions that happen to share an answer today: colour
        // is about legibility, in-place redraw is about not scrolling a
        // terminal. Keeping them apart means a future --no-color does not
        // silently turn the redraw off too.
        let is_terminal = std::io::stdout().is_terminal();
        let opts = GpuViewOptions {
            color: is_terminal,
            processes: true,
            verbose: cli.gpu_verbose,
            // Only fit to a width when there is a window to fit to. Piped, the
            // line should carry everything and let the consumer decide.
            width: if is_terminal {
                crossterm::terminal::size().ok().map(|(w, _)| w as usize)
            } else {
                None
            },
        };

        // One shot when no interval was given (`--gpu`), otherwise keep going
        // until interrupted (`--gpu 0.5`). A floor of 100ms: below that NVML
        // is being asked questions faster than it changes its answers.
        if interval_secs <= 0.0 {
            let snap = ferrisight::stats::collect_all_settled(
                &mut reg,
                &mut system,
                ferrisight::stats::ONESHOT_SETTLE_BUDGET,
            );
            return emit(&format_gpu_block(&snap, opts));
        }
        let gap = std::time::Duration::from_secs_f64(interval_secs.max(0.1));
        // The first sample double-refreshes so utilisation is a real delta
        // rather than zero; after that a single refresh per tick is enough.
        let snap = ferrisight::stats::collect_all(&mut reg, &mut system);
        return gpu_watch(&mut reg, &mut system, snap, opts, gap, is_terminal);
    }

    // --brief / --check: fast single-sample health outputs for status bars
    // and monitoring scripts. A minimal registry (no network probes, no
    // subprocess scans) keeps the sample around 0.3s.
    if cli.brief || cli.check {
        use ferrisight::plugins::{
            CpuPlugin, LoadPlugin, MemoryPlugin, NetworkPlugin, PluginRegistry, SwapPlugin,
        };
        let mut reg = PluginRegistry::new()
            .with(CpuPlugin::new())
            .with(MemoryPlugin::new())
            .with(SwapPlugin::new())
            .with(LoadPlugin::new())
            .with(NetworkPlugin::new());
        let mut system = sysinfo::System::new();
        let snap = ferrisight::stats::collect_all(&mut reg, &mut system);
        if cli.check {
            let (verdict, _) = ferrisight::tui::health_verdict(&snap);
            emit(&format!("{verdict}\n"))?;
            std::process::exit(ferrisight::tui::health_exit_code(&snap));
        }
        return emit(&format!("{}\n", ferrisight::outputs::format_brief(&snap)));
    }

    if cli.stdout_json {
        // JSON on stdout. One-shot by default; `--watch` streams one compact
        // NDJSON document per refresh interval until interrupted (or the
        // downstream pipe closes). `--stdout <FIELDS>` projects to specific
        // plugins; `--compact` selects single-line output (implied by watch).
        use std::io::Write;

        let mut system = sysinfo::System::new();
        let mut alerts = ferrisight::stats::AlertTracker::new();
        let mut baseline = ferrisight::stats::BaselineTracker::new();
        let mut snapshot = collect_all_settled(&mut registry, &mut system, ONESHOT_SETTLE_BUDGET);
        snapshot["alerts"] = alerts.update(&snapshot);
        snapshot["anomaly"] = baseline.update(&snapshot);

        if !cli.watch {
            let snapshot = ferrisight::outputs::project_plugins(&snapshot, stdout_fields);
            return emit(&if cli.compact {
                ferrisight::outputs::format_json_compact(&snapshot)
            } else {
                format_json(&snapshot)
            });
        }

        let stdout = std::io::stdout();
        loop {
            let projected = ferrisight::outputs::project_plugins(&snapshot, stdout_fields);
            let line = ferrisight::outputs::format_json_compact(&projected);
            let mut out = stdout.lock();
            // A closed pipe (`… | head -3`) ends the stream cleanly.
            if out.write_all(line.as_bytes()).is_err() || out.flush().is_err() {
                return Ok(());
            }
            drop(out);
            std::thread::sleep(interval);
            snapshot = ferrisight::stats::collect_all_tick(&mut registry, &mut system);
            snapshot["alerts"] = alerts.update(&snapshot);
            snapshot["anomaly"] = baseline.update(&snapshot);
        }
    }

    if cli.stdout_csv {
        // One-shot CSV dump: flatten the snapshot (optionally to a field list).
        let mut system = sysinfo::System::new();
        let snapshot = collect_all_settled(&mut registry, &mut system, ONESHOT_SETTLE_BUDGET);
        return emit(&format_csv(&snapshot, stdout_fields));
    }

    if cli.stdout.is_some() {
        // One-shot formatted stdout table.
        let mut system = sysinfo::System::new();
        let snapshot = collect_all_settled(&mut registry, &mut system, ONESHOT_SETTLE_BUDGET);
        return emit(&format!("{}\n", format_stdout(&snapshot, stdout_fields)));
    }

    // One-shot export mode: `--export <backends>` without `--server`/`--daemon`
    // collects a single snapshot and fans it out to each configured exporter
    // (CSV file, StatsD, InfluxDB), then exits. This mirrors glances' `--export`
    // one-shot behavior and the `--stdout-*` modes above. With `--server` or
    // `--daemon` below, every tick is exported instead.
    if cli.export.is_some() && !cli.daemon && !cli.server && !config.server.enabled {
        let exporters = ferrisight::exports::build_exporters(&cli);
        let mut system = sysinfo::System::new();
        let snapshot = collect_all_settled(&mut registry, &mut system, ONESHOT_SETTLE_BUDGET);
        for exp in &exporters {
            exp.export(&snapshot);
        }
        let names: Vec<&str> = exporters.iter().map(|e| e.name()).collect();
        if !quiet_stdout {
            eprintln!("ferrisight export ({}) done", names.join(", "));
        }
        return Ok(());
    }

    // Daemon mode: lightweight server-only mode with minimal overhead. No TUI
    // initialization, no crossterm, no terminal setup — only the REST API
    // server + collector loop. Uses the daemon refresh interval (5s default)
    // and the lightweight collection path (CPU-only, single refresh, no
    // double-refresh sleep). Can be combined with `--export` for background
    // metrics collection and `--light` for a reduced plugin set.
    if cli.daemon {
        let port = cli.port_with(&config);
        let exporters = ferrisight::exports::build_exporters(&cli);
        let api_server = ferrisight::api::ApiServer::new(registry, interval, port)
            .with_bind(cli.bind.as_deref())
            .with_token(cli.token.as_ref().map(|t| t.expose().to_string()))
            .with_disable_webui(true)
            .with_daemon(true)
            .with_fleet(cli.fleet.as_deref())
            .with_exporters(exporters);
        eprintln!(
            "ferrisight daemon on :{} (refresh={})",
            port,
            humantime_duration(interval)
        );
        let rt = tokio::runtime::Runtime::new()?;
        rt.block_on(api_server.run())?;
        return Ok(());
    }

    if cli.server || config.server.enabled {
        // Server mode: start the axum REST API server on the configured port.
        let port = cli.port_with(&config);
        let api_server = ferrisight::api::ApiServer::new(registry, interval, port)
            .with_bind(cli.bind.as_deref())
            .with_token(cli.token.as_ref().map(|t| t.expose().to_string()))
            .with_disable_webui(cli.disable_webui)
            .with_fleet(cli.fleet.as_deref())
            .with_exporters(ferrisight::exports::build_exporters(&cli));
        let rt = tokio::runtime::Runtime::new()?;
        rt.block_on(api_server.run())?;
        return Ok(());
    }

    // Replay mode: the TUI plays a black-box NDJSON dump; no collection.
    if let Some(path) = &cli.replay {
        use ferrisight::tui::TuiApp;
        let text = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("cannot read replay file {path}: {e}"))?;
        let lines: Vec<String> = text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(String::from)
            .collect();
        if lines.is_empty() {
            anyhow::bail!("replay file {path} contains no snapshots");
        }
        let label = std::path::Path::new(path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.clone());
        let collector = Collector::new(PluginRegistry::new(), interval);
        let app = TuiApp::new(collector, interval)
            .with_replay(lines, &label)
            .with_gpu_view(cli.nvtop)
            .with_config_path(cli.config.as_ref().map(PathBuf::from))
            .with_theme_preset(cli.theme.as_deref());
        let rt = tokio::runtime::Runtime::new()?;
        rt.block_on(app.run())?;
        return Ok(());
    }

    // Fleet mode: a grid of remote hosts; no local collection.
    if let Some(targets) = &cli.fleet {
        use ferrisight::tui::TuiApp;
        let collector = Collector::new(PluginRegistry::new(), interval);
        let app = TuiApp::new(collector, interval)
            .with_fleet(targets)
            .with_gpu_view(cli.nvtop)
            .with_config_path(cli.config.as_ref().map(PathBuf::from))
            .with_theme_preset(cli.theme.as_deref())
            .with_interval_override(cli.time.is_some());
        let rt = tokio::runtime::Runtime::new()?;
        rt.block_on(app.run())?;
        return Ok(());
    }

    // Client mode: the TUI renders snapshots fetched from a remote
    // ferrisight server (`--client HOST:PORT`) instead of collecting locally.
    // No local plugins run — the (empty) collector below is never sampled.
    if let Some(target) = &cli.client {
        use ferrisight::tui::TuiApp;
        let collector = Collector::new(PluginRegistry::new(), interval);
        let app = TuiApp::new(collector, interval)
            .with_remote(target)
            .with_gpu_view(cli.nvtop)
            .with_config_path(cli.config.as_ref().map(PathBuf::from))
            .with_theme_preset(cli.theme.as_deref())
            .with_interval_override(cli.time.is_some());
        let rt = tokio::runtime::Runtime::new()?;
        rt.block_on(app.run())?;
        return Ok(());
    }

    // Default mode: launch the interactive TUI dashboard.
    // The TUI import is local to this branch so daemon/server modes never
    // touch crossterm or terminal setup at runtime.
    use ferrisight::tui::TuiApp;
    let exporters = ferrisight::exports::build_exporters(&cli);
    let collector = Collector::new(registry, interval).with_exporters(exporters);
    let app = TuiApp::new(collector, interval)
        .with_process_focus(cli.process_focus.clone())
        // `--nvtop` starts in the full-screen GPU view; `N` toggles it later.
        .with_gpu_view(cli.nvtop)
        // Honor `--config` (the TUI otherwise watches only the default path).
        .with_config_path(cli.config.as_ref().map(PathBuf::from))
        // Honor `--theme` (a named preset wins over the config `[theme]`).
        .with_theme_preset(cli.theme.as_deref())
        // A `--time` value is an explicit choice; config hot-reloads keep it.
        .with_interval_override(cli.time.is_some());
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(app.run())?;
    Ok(())
}

/// The repeating `--gpu N` display: redraw the block until the user quits.
///
/// On a terminal this takes over the alternate screen, as `gpustat -i` does.
/// That means two obligations this function exists to discharge:
///
/// * **The terminal must come back.** A `Drop` guard restores it, and raw mode
///   is what makes the guard reachable — without it Ctrl-C raises SIGINT, whose
///   default action terminates the process outright, running no destructor and
///   leaving the user in a blank alternate screen with a hidden cursor. In raw
///   mode Ctrl-C arrives as an ordinary key event, so quitting is just a
///   `return` and the guard runs on the way out. Panics unwind, so the guard
///   covers those too.
/// * **Waiting must stay interruptible.** The gap between frames is spent in
///   `event::poll`, so `q` and Ctrl-C are answered immediately rather than
///   after up to a full interval of `sleep`.
///
/// Piped, none of this applies: no raw mode, no alternate screen, and the
/// blocks are simply printed one after another for whatever is reading them.
fn gpu_watch(
    reg: &mut ferrisight::plugins::PluginRegistry,
    system: &mut sysinfo::System,
    mut snap: serde_json::Value,
    opts: ferrisight::outputs::gpu::GpuViewOptions,
    gap: Duration,
    is_terminal: bool,
) -> anyhow::Result<()> {
    use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
    use ferrisight::outputs::gpu::{enter_alt_screen, format_gpu_block, home, leave_alt_screen};
    use std::io::Write;

    /// Restores the screen and the cursor on every path that unwinds or
    /// returns — quitting, a write failure, a panic.
    ///
    /// Not on `SIGTERM` or `SIGKILL`, which run no destructor: killing this
    /// from another shell leaves the terminal in the alternate screen, and
    /// `reset` is the way out. `gpustat -i` has exactly the same hole, and
    /// closing the terminal itself is harmless because the pty goes with it.
    /// Ctrl-C — the way anyone actually stops this — is handled, because raw
    /// mode delivers it as a key rather than a signal.
    struct ScreenGuard(bool);
    impl Drop for ScreenGuard {
        fn drop(&mut self) {
            if self.0 {
                let _ = crossterm::terminal::disable_raw_mode();
            }
            let mut out = std::io::stdout();
            let _ = out.write_all(leave_alt_screen(self.0).as_bytes());
            let _ = out.flush();
        }
    }

    let raw = is_terminal && crossterm::terminal::enable_raw_mode().is_ok();
    let _guard = ScreenGuard(raw);

    // A panic writes to stderr from inside the alternate screen, and unwinding
    // then discards that screen — taking the message with it and leaving what
    // looks like a silent exit. Restore first, then let the normal hook report
    // onto the screen the user can actually read. (Same pattern the TUI uses;
    // the guard still covers the ordinary return paths.)
    if raw {
        let original = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = crossterm::terminal::disable_raw_mode();
            let mut out = std::io::stdout();
            let _ = out.write_all(leave_alt_screen(true).as_bytes());
            let _ = out.flush();
            original(info);
        }));
    }

    let mut stdout = std::io::stdout();
    let _ = stdout.write_all(enter_alt_screen(raw).as_bytes());

    // Only the piped path needs to know how tall the last frame was; in the
    // alternate screen every frame starts from the same cell.
    let mut previous_lines = 0usize;
    loop {
        let mut opts = opts;
        // Re-read the width each frame so a resize is picked up live.
        if raw {
            opts.width = crossterm::terminal::size().ok().map(|(w, _)| w as usize);
        }
        let block = format_gpu_block(&snap, opts);
        let frame = if raw {
            format!("{}{}", home(true), block.replace('\n', "\r\n"))
        } else {
            format!(
                "{}{block}",
                ferrisight::outputs::gpu::rewind(previous_lines, is_terminal)
            )
        };
        previous_lines = block.lines().count();
        // Write and flush as one operation: a partially-flushed frame shows as
        // a torn redraw at half a second per tick.
        //
        // A write error means the far end went away — `--gpu 0.5 | head -5`,
        // or a terminal that closed. Rust ignores SIGPIPE, so discarding this
        // error is how the loop used to run forever against a pipe nobody was
        // reading. There is nothing left to report to, so this is a clean exit
        // rather than a failure.
        if stdout.write_all(frame.as_bytes()).is_err() || stdout.flush().is_err() {
            return Ok(());
        }

        if raw {
            // Spend the gap waiting for a key rather than sleeping through it.
            let deadline = std::time::Instant::now() + gap;
            loop {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                if left.is_zero() {
                    break;
                }
                if event::poll(left).unwrap_or(false)
                    && let Ok(Event::Key(k)) = event::read()
                {
                    let quit = matches!(k.code, KeyCode::Char('q') | KeyCode::Esc)
                        || (k.code == KeyCode::Char('c')
                            && k.modifiers.contains(KeyModifiers::CONTROL));
                    if quit && k.kind != KeyEventKind::Release {
                        return Ok(());
                    }
                }
            }
        } else {
            std::thread::sleep(gap);
        }
        snap = ferrisight::stats::collect_all_tick(reg, system);
    }
}

/// Resolve the config file path: `--config` if given, else the default
/// `~/.config/ferrisight/ferrisight.toml` only when it exists. Returns `None`
/// when no config is available.
fn config_path(cli: &Cli) -> Option<PathBuf> {
    if let Some(p) = &cli.config {
        return Some(PathBuf::from(p));
    }
    let default = Config::default_path()?;
    default.exists().then_some(default)
}

/// A plugin constructor: boxed so we can store heterogeneous builders in a
/// table.
type PluginCtor = fn(&Cli, &Config) -> Box<dyn ferrisight::Plugin>;

/// Build the default plugin registry, honoring `--enable-plugin` /
/// `--disable-plugin`. When `--enable-plugin` is given, only those plugins are
/// registered; otherwise all default plugins are registered, minus any named in
/// `--disable-plugin`. Process-list shaping (filter/sort/max) is folded in
/// from CLI flags and config.
///
/// When `--light` is set, only `cpu`, `mem`, and `load` are registered
/// (for embedded/low-power use), ignoring the full default set.
fn build_default_registry(cli: &Cli, config: &Config) -> PluginRegistry {
    // --light: only cpu + mem + load (for embedded/low-power use).
    if cli.light {
        let mut reg = PluginRegistry::new();
        reg.register(Box::new(CpuPlugin::new()));
        reg.register(Box::new(MemoryPlugin::new()));
        reg.register(Box::new(LoadPlugin::new()));
        return reg;
    }

    // The set a classic monitor covers; see `Cli::lean`.
    const LEAN_SET: [&str; 13] = [
        "cpu",
        "percpu",
        "mem",
        "memswap",
        "load",
        "network",
        "diskio",
        "fs",
        "sensors",
        "system",
        "uptime",
        "quicklook",
        "processcount",
    ];

    let all: Vec<(&'static str, PluginCtor)> = vec![
        ("cpu", |_, _| Box::new(CpuPlugin::new())),
        ("percpu", |_, _| Box::new(PerCpuPlugin::new())),
        ("gpu", |_, _| Box::new(GpuPlugin::new())),
        ("mem", |_, _| Box::new(MemoryPlugin::new())),
        ("memswap", |_, _| Box::new(SwapPlugin::new())),
        ("load", |_, _| Box::new(LoadPlugin::new())),
        ("psi", |_, _| Box::new(PsiPlugin::new())),
        ("oom", |_, _| Box::new(OomPlugin::new())),
        ("system", |_, _| Box::new(SystemPlugin::new())),
        ("uptime", |_, _| Box::new(UptimePlugin::new())),
        ("ip", |_, _| Box::new(IpPlugin::new())),
        ("network", |_, _| Box::new(NetworkPlugin::new())),
        ("ports", |_, cfg| {
            Box::new(PortsPlugin::with_include_udp(cfg.ports.include_udp))
        }),
        ("connections", |_, _| Box::new(ConnectionsPlugin::new())),
        ("diskio", |_, _| Box::new(DiskIoPlugin::new())),
        ("fs", |_, _| Box::new(FilesystemPlugin::new())),
        ("processcount", |cli, cfg| {
            Box::new(build_processes_plugin(cli, cfg))
        }),
        ("sensors", |_, _| Box::new(SensorsPlugin::new())),
        ("usb", |_, _| Box::new(UsbPlugin::new())),
        ("wifi", |_, _| Box::new(WifiPlugin::new())),
        ("irq", |_, _| Box::new(IrqPlugin::new())),
        ("battery", |_, _| Box::new(BatteryPlugin::new())),
        ("containers", |_, _| Box::new(ContainersPlugin::new())),
        ("quicklook", |_, _| Box::new(QuicklookPlugin::new())),
        ("cloud", |_, _| Box::new(CloudPlugin::new())),
        ("folders", |cli, cfg| {
            Box::new(build_folders_plugin(cli, cfg))
        }),
        ("amps", |cli, cfg| Box::new(build_amps_plugin(cli, cfg))),
        ("smart", |_, _| Box::new(SmartPlugin::new())),
        ("raid", |_, _| Box::new(RaidPlugin::new())),
    ];

    // A misspelled plugin name used to produce an EMPTY registry in silence
    // (`--enable-plugin processes` matches nothing — the plugin is called
    // `processcount`), which looks like a monitor that collects nothing.
    let known: Vec<&str> = all.iter().map(|(n, _)| *n).collect();
    for name in cli.enable_plugin.iter().chain(cli.disable_plugin.iter()) {
        if !known.contains(&name.as_str()) {
            eprintln!("ferrisight: unknown plugin `{name}`");
            eprintln!("available plugins: {}", known.join(", "));
            std::process::exit(2);
        }
    }

    let mut reg = PluginRegistry::new();
    for (name, ctor) in all {
        let enabled = if !cli.enable_plugin.is_empty() {
            cli.enable_plugin.iter().any(|n| n == name)
        } else if cli.lean {
            LEAN_SET.contains(&name) && !cli.disable_plugin.iter().any(|n| n == name)
        } else {
            !cli.disable_plugin.iter().any(|n| n == name)
        };
        if enabled {
            reg.register(ctor(cli, config));
        }
    }
    reg
}

/// Build a [`ProcessesPlugin`] folding together CLI flags and config values.
/// CLI flags win; otherwise the config file's `[processes]` section is used.
///
/// In daemon mode (`--daemon`), the process list is capped at 5 (sorted by
/// CPU) to reduce per-tick work — the daemon is for background monitoring, not
/// interactive process inspection.
fn build_processes_plugin(cli: &Cli, config: &Config) -> ProcessesPlugin {
    let sort_by = cli
        .process_sort
        .as_deref()
        .map(SortBy::parse)
        .unwrap_or(SortBy::parse(&config.processes.sort_by));
    let filter = cli
        .process_filter
        .as_deref()
        .or(config.processes.filter.as_deref());
    // Mode-appropriate list depth when the config doesn't set one:
    // - daemon: top-5 by CPU (background monitoring, minimal per-tick work)
    // - one-shot output: glances' classic top-20
    // - server: 150 — the web console sorts and filters the list client-side,
    //   so a top-20 payload would silently make "sort by memory" mean "sort
    //   the top 20 CPU consumers by memory"
    // - interactive TUI: 100, so the scrollable list (j/k/PgDn/End) reaches
    //   well past the first screenful
    let interactive_tui = !cli.daemon && !cli.server && !cli.wants_stdout();
    let max = match (cli.daemon, config.processes.max_processes) {
        (true, Some(m)) => m.clamp(1, 5),
        (true, None) => 5,
        (false, Some(m)) => m,
        (false, None) if interactive_tui => 100,
        (false, None) if cli.server => 150,
        (false, None) => ferrisight::config::DEFAULT_MAX_PROCESSES,
    };
    ProcessesPlugin::with_options(max, sort_by, filter)
}

/// Build a [`FoldersPlugin`] from the CLI `--folders` flag or the config
/// `[folders]` section. CLI wins; otherwise the config list is used.
fn build_folders_plugin(cli: &Cli, config: &Config) -> FoldersPlugin {
    let paths = cli
        .folders
        .as_deref()
        .map(|s| s.split(',').map(|p| p.trim().to_string()).collect())
        .unwrap_or_else(|| config.folders.paths.clone());
    FoldersPlugin::with_folders(paths)
}

/// Build an [`AmpsPlugin`] from the CLI `--amps` flag or the config
/// `[amps]` section. CLI wins; otherwise the config list is used.
fn build_amps_plugin(cli: &Cli, config: &Config) -> AmpsPlugin {
    let patterns = cli
        .amps
        .as_deref()
        .map(|s| s.split(',').map(|p| p.trim().to_string()).collect())
        .unwrap_or_else(|| config.amps.patterns.clone());
    AmpsPlugin::with_patterns(patterns)
}

/// Write a one-shot result to stdout. A reader that has seen enough (`… | head`)
/// closes the pipe, and that ends the program quietly, where `print!` would
/// panic. Anything else, like a full disk, is an error.
fn emit(text: &str) -> anyhow::Result<()> {
    use std::io::{ErrorKind, Write};
    let mut out = std::io::stdout().lock();
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        Err(e) if e.kind() != ErrorKind::BrokenPipe => Err(e.into()),
        _ => Ok(()),
    }
}

/// Initialize the `tracing` subscriber. Debug mode enables `trace`; otherwise
/// we default to `info`. Logs always go to stderr so stdout stays clean for
/// machine-readable output (JSON/CSV).
fn init_tracing(cli: &Cli) {
    // Status-bar/monitoring one-liners must emit only their payload — a
    // startup INFO line on stderr still leaks into interactive shells and
    // some status-bar runners.
    let filter = if cli.brief || cli.check || cli.gpu_mode().is_some() {
        "error"
    } else if cli.debug {
        "trace"
    } else {
        "info"
    };
    // Ignore errors from a second initialization (e.g. in tests).
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_writer(std::io::stderr)
        .try_init();
}

// Keep this referenced so dead-code warnings stay quiet on the async Collector
// while only the synchronous path is wired up.
const _: fn(Duration) -> Collector = |interval| Collector::new(PluginRegistry::new(), interval);

/// Format a [`Duration`] as a human-readable short string (e.g. `"5s"`, `"1m"`,
/// `"1m 30s"`). Used for the daemon startup message so the refresh interval is
/// readable at a glance.
fn humantime_duration(d: Duration) -> String {
    let secs = d.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else {
        let m = secs / 60;
        let s = secs % 60;
        if s == 0 {
            format!("{m}m")
        } else {
            format!("{m}m {s}s")
        }
    }
}
