//! Plugin trait + registry.
//!
//! Each stat source (CPU, memory, network, ...) is a [`Plugin`]. A plugin owns a
//! snapshot of its latest reading and exposes it as [`serde_json::Value`]. The
//! [`PluginRegistry`] owns a set of plugins and drives the update/collect cycle.
//!
//! This mirrors glances' `GlancesPluginModel`: every plugin has a `name`, an
//! `update` that refreshes its internal state, and a `stats` accessor that
//! returns the current snapshot. Unlike the Python version we keep the loop
//! synchronous here — async collection is layered on top in [`crate::stats`].

pub mod amps;
pub mod battery;
pub mod cloud;
pub mod connections;
pub mod containers;
pub mod cpu;
pub mod diskio;
pub mod filesystem;
pub mod folders;
pub mod gpu;
pub mod ip;
pub mod irq;
pub mod load;
pub mod memory;
pub mod network;
pub mod oom;
pub mod percpu;
pub mod ports;
pub mod processes;
/// Linux-only fast path for the process table (see the module docs for why).
#[cfg(target_os = "linux")]
pub mod proctable;
pub mod psi;
pub mod quicklook;
pub mod raid;
pub mod sensors;
pub mod smart;
pub mod swap;
pub mod system;
pub mod uptime;
pub mod usb;
pub mod wifi;

pub use amps::AmpsPlugin;
pub use battery::BatteryPlugin;
pub use cloud::CloudPlugin;
pub use connections::ConnectionsPlugin;
pub use containers::ContainersPlugin;
pub use cpu::CpuPlugin;
pub use diskio::DiskIoPlugin;
pub use filesystem::FilesystemPlugin;
pub use folders::FoldersPlugin;
pub use gpu::GpuPlugin;
pub use ip::IpPlugin;
pub use irq::IrqPlugin;
pub use load::LoadPlugin;
pub use memory::MemoryPlugin;
pub use network::NetworkPlugin;
pub use oom::OomPlugin;
pub use percpu::PerCpuPlugin;
pub use ports::PortsPlugin;
pub use processes::{ProcessesPlugin, SortBy};
pub use psi::PsiPlugin;
pub use quicklook::QuicklookPlugin;
pub use raid::RaidPlugin;
pub use sensors::SensorsPlugin;
pub use smart::SmartPlugin;
pub use swap::SwapPlugin;
pub use system::SystemPlugin;
pub use uptime::UptimePlugin;
pub use usb::UsbPlugin;
pub use wifi::WifiPlugin;

use serde_json::Value;

/// A single source of system statistics.
///
/// Clears a background scan's in-flight flag, even if the scan panics.
///
/// Eleven plugins run their expensive work on a detached thread behind an
/// `AtomicBool` so a slow probe cannot stall the tick. Resetting that flag at
/// the end of the closure is correct only while the closure runs to
/// completion: a panic anywhere inside — malformed `/proc` data, a subprocess
/// returning something unexpected, an arithmetic edge — unwinds past the
/// reset and leaves the flag set forever. The plugin then never scans again,
/// and the monitor keeps serving its last snapshot with no indication that it
/// has stopped looking. Silent staleness is the worst failure a monitor has.
///
/// `Drop` runs during unwinding, so the flag clears either way, and a panic is
/// reported rather than swallowed.
pub struct ScanGuard {
    flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    plugin: &'static str,
    /// What the flag must read once the scan is over, however it ended.
    on_drop: bool,
}

impl ScanGuard {
    /// For an "a scan is running" flag: clears it when the scan ends.
    pub fn new(flag: std::sync::Arc<std::sync::atomic::AtomicBool>, plugin: &'static str) -> Self {
        Self {
            flag,
            plugin,
            on_drop: false,
        }
    }

    /// For a "we have tried" flag: sets it whether the attempt succeeded,
    /// failed or panicked. The one-shot path waits on this to distinguish a
    /// probe still running from one that is never going to answer, so a panic
    /// that left it unset would make every one-shot wait out its full deadline
    /// — and the probe would never be retried.
    pub fn marking_done(
        flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
        plugin: &'static str,
    ) -> Self {
        Self {
            flag,
            plugin,
            on_drop: true,
        }
    }
}

impl Drop for ScanGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            tracing::error!(
                "{} background scan panicked; the flag is cleared so it will retry next tick",
                self.plugin
            );
        }
        self.flag
            .store(self.on_drop, std::sync::atomic::Ordering::Release);
    }
}

/// Everything a plugin may read during one collection tick.
///
/// Carries the `sysinfo::System` plus, on Linux, the process table read once
/// per tick by the registry's own `/proc` reader — so plugins needing process
/// data share a single scan instead of each paying for one. See
/// [`proctable`] for why that reader exists.
pub struct CollectionCtx<'a> {
    pub system: &'a sysinfo::System,
    #[cfg(target_os = "linux")]
    pub procs: &'a [proctable::ProcInfo],
    /// Processes a client is actually looking at in detail this tick, or
    /// `None` when nothing said otherwise (every consumer gets the full
    /// treatment, which is what an API client expects).
    ///
    /// Set by an interactive front end that knows its own viewport: walking
    /// `/proc/<pid>/task` for every displayed row cost ~4ms per tick on a
    /// 1200-process box — a third of the whole tick — to fill in thread
    /// trees that only render once a row is expanded.
    pub detail_pids: Option<&'a std::collections::HashSet<u32>>,
}

/// Plugins are stateful: [`Plugin::update`] reads from a (refreshed)
/// [`sysinfo::System`] (and friends) and stores the result internally;
/// [`Plugin::stats`] returns the most recent snapshot as JSON. The snapshot
/// should be cheap to clone, since the collector and output layers read it on
/// every render.
pub trait Plugin: Send {
    /// Short, stable identifier (e.g. `"cpu"`, `"mem"`). Matches glances'
    /// plugin directory names and is used as the JSON key in the aggregate.
    fn name(&self) -> &'static str;

    /// Refresh this plugin's snapshot from `system`.
    ///
    /// `system` is expected to already have been refreshed by the caller for
    /// the relevant domains (cpu/memory/processes). Plugins that read from
    /// `Networks`/`Disks`/`Components` refresh their own sources as needed.
    fn update(&mut self, system: &sysinfo::System);

    /// The most recently collected snapshot, as a JSON object.
    fn stats(&self) -> Value;

    /// Refresh with the full tick context. Plugins that can use the shared
    /// `/proc` scan override this; everything else inherits the
    /// `sysinfo`-only path.
    fn update_with(&mut self, ctx: &CollectionCtx<'_>) {
        self.update(ctx.system);
    }

    /// Refresh for an **idle** tick — nobody is watching this host.
    ///
    /// The server keeps collecting at a slow cadence when no client has
    /// polled recently, purely to keep data warm. Plugins whose refresh
    /// forks a subprocess (`nvidia-smi`, `journalctl`, `smartctl`) or hits a
    /// daemon over a socket dominate that cost — measured at ~1.8% of a core
    /// on an idle 2-GPU box, against ~0.2% for the collection itself — so
    /// they skip idle ticks and keep serving their cached snapshot. A
    /// returning client stamps the activity clock, and the very next tick is
    /// a full refresh again.
    ///
    /// Default: identical to [`update`](Plugin::update).
    fn update_idle(&mut self, ctx: &CollectionCtx<'_>) {
        self.update_with(ctx);
    }

    /// Bounded wait for background probes spawned by [`update`](Plugin::update)
    /// to finish, leaving [`stats`](Plugin::stats) fresh. Called ONLY by
    /// one-shot consumers (`--stdout-json` and friends) after the first
    /// update pass — recurring ticks (TUI, server) never wait; they pick
    /// results up on a later tick. Implementations must return once
    /// `deadline` passes even if the probe is still running. Default: no-op.
    fn settle(&mut self, _deadline: std::time::Instant) {}
}

/// Owns a set of plugins and drives the update/collect cycle.
///
/// Plugins are stored as trait objects in registration order; that order is
/// preserved in [`PluginRegistry::collect_all`] output so the aggregate JSON
/// is deterministic.
pub struct PluginRegistry {
    plugins: Vec<Box<dyn Plugin>>,
    /// Per-plugin `update` wall time from the most recent
    /// [`update_all`](PluginRegistry::update_all), in microseconds — the
    /// monitor profiles its own collection cost (`_timings` in the
    /// snapshot). A plugin whose backend degrades (slow Docker daemon,
    /// spun-down disk) shows up here before it shows up as missing data.
    last_timings: Vec<(&'static str, u64)>,
    /// The shared per-tick `/proc` process table (Linux fast path).
    #[cfg(target_os = "linux")]
    proc_table: proctable::ProcTable,
    /// Viewport hint from an interactive front end; see
    /// [`CollectionCtx::detail_pids`].
    detail_pids: Option<std::collections::HashSet<u32>>,
    /// Wall time of the `sysinfo` refresh that precedes `update_all`, in
    /// microseconds. It is not a plugin, but it is the single largest item
    /// on most ticks — leaving it out of `_timings` hid it from exactly the
    /// self-profiling meant to catch it.
    last_refresh_us: u64,
}

impl PluginRegistry {
    /// Create an empty registry.
    pub fn new() -> Self {
        Self {
            plugins: Vec::new(),
            last_timings: Vec::new(),
            #[cfg(target_os = "linux")]
            proc_table: proctable::ProcTable::new(),
            detail_pids: None,
            last_refresh_us: 0,
        }
    }

    /// Declare which processes a client has open in detail (expanded thread
    /// rows, detail pane). Front ends that know their viewport should call
    /// this every tick; leaving it unset keeps the "everything displayed gets
    /// everything" behaviour API consumers rely on.
    pub fn set_detail_pids(&mut self, pids: impl IntoIterator<Item = u32>) {
        self.detail_pids = Some(pids.into_iter().collect());
    }

    /// Register a plugin. Returns `&mut self` for chaining.
    pub fn register(&mut self, plugin: Box<dyn Plugin>) -> &mut Self {
        self.plugins.push(plugin);
        self
    }

    /// Register a plugin, inferring the box.
    pub fn with<P: Plugin + 'static>(mut self, plugin: P) -> Self {
        self.plugins.push(Box::new(plugin));
        self
    }

    /// Number of registered plugins.
    pub fn len(&self) -> usize {
        self.plugins.len()
    }

    /// Whether the registry is empty.
    pub fn is_empty(&self) -> bool {
        self.plugins.is_empty()
    }

    /// Iterate over registered plugin names, in order.
    pub fn names(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.plugins.iter().map(|p| p.name())
    }

    /// Get a plugin by name.
    pub fn get(&self, name: &str) -> Option<&dyn Plugin> {
        self.plugins.iter().find(|p| p.name() == name).map(|p| &**p)
    }

    /// Get a plugin by name, mutably.
    pub fn get_mut(&mut self, name: &str) -> Option<&mut (dyn Plugin + 'static)> {
        self.plugins
            .iter_mut()
            .find(|p| p.name() == name)
            .map(|p| &mut **p)
    }

    /// Update every plugin from `system`, in registration order.
    /// Record the cost of the caller's `sysinfo` refresh so it appears in
    /// `_timings` alongside the plugins.
    pub fn set_refresh_time(&mut self, elapsed: std::time::Duration) {
        self.last_refresh_us = elapsed.as_micros() as u64;
    }

    /// Refresh every registered plugin from an already-refreshed `System`.
    ///
    /// The plain path, used where there is no viewport to be clever about —
    /// see [`update_all_with`](Self::update_all_with) for the version that
    /// passes a [`CollectionCtx`] and lets plugins skip work nobody is looking
    /// at.
    pub fn update_all(&mut self, system: &sysinfo::System) {
        // One /proc scan per tick, shared by every plugin that needs it.
        #[cfg(target_os = "linux")]
        let (procs, scan_us) = {
            let started = std::time::Instant::now();
            let procs = self.proc_table.refresh();
            (procs, started.elapsed().as_micros() as u64)
        };
        let ctx = CollectionCtx {
            system,
            #[cfg(target_os = "linux")]
            procs: &procs,
            detail_pids: self.detail_pids.as_ref(),
        };
        let mut timings = Vec::with_capacity(self.plugins.len() + 1);
        #[cfg(target_os = "linux")]
        timings.push(("_proc_scan", scan_us));
        for plugin in &mut self.plugins {
            let started = std::time::Instant::now();
            plugin.update_with(&ctx);
            timings.push((plugin.name(), started.elapsed().as_micros() as u64));
        }
        self.last_timings = timings;
    }

    /// Collect a snapshot from every plugin into a single JSON object keyed by
    /// plugin name. Does not refresh `system` or call [`Plugin::update`];
    /// callers should invoke [`PluginRegistry::update_all`] first (or use
    /// [`crate::stats::collect_all`]).
    ///
    /// Every snapshot also carries a root `now` object with the collection
    /// timestamp (`iso` local RFC3339 + `epoch_ms` UTC milliseconds) — an
    /// agent diffing two snapshots (or reading `/api/4/all`) can't compute
    /// rates or staleness without knowing when each was taken.
    pub fn collect_all(&self) -> Value {
        let started = std::time::Instant::now();
        let mut map = serde_json::Map::new();
        for plugin in &self.plugins {
            map.insert(plugin.name().to_string(), plugin.stats());
        }
        // Assembling the snapshot is not free — every plugin hands over a
        // fresh `Value`, and the process tree alone is ~900 nodes. Timed
        // alongside the plugins so "why is a tick expensive" has one answer.
        let build_us = started.elapsed().as_micros() as u64;
        // Self-profiling: how long each plugin's update took this tick.
        // Stable dotted paths (`_timings.cpu`) — exporters can chart them,
        // and a user reporting "ferrisight feels slow" can name the plugin.
        let mut timings = serde_json::Map::new();
        for (name, micros) in &self.last_timings {
            timings.insert(name.to_string(), serde_json::json!(micros));
        }
        if self.last_refresh_us > 0 {
            timings.insert(
                "_sysinfo_refresh".to_string(),
                serde_json::json!(self.last_refresh_us),
            );
        }
        timings.insert("_snapshot".to_string(), serde_json::json!(build_us));
        map.insert("_timings".to_string(), Value::Object(timings));
        let now = chrono::Local::now();
        map.insert(
            "now".to_string(),
            serde_json::json!({
                "iso": now.to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
                "epoch_ms": now.timestamp_millis(),
            }),
        );
        Value::Object(map)
    }

    /// Refresh every plugin for an idle tick — see
    /// [`Plugin::update_idle`]. Timings are recorded exactly as in
    /// [`update_all`](PluginRegistry::update_all), so `_timings` still shows
    /// what an idle tick cost.
    pub fn update_all_idle(&mut self, system: &sysinfo::System) {
        // Idle ticks still refresh the process table: it is the cheap part,
        // and the process list is what a returning client looks at first.
        #[cfg(target_os = "linux")]
        let procs = self.proc_table.refresh();
        let ctx = CollectionCtx {
            system,
            #[cfg(target_os = "linux")]
            procs: &procs,
            detail_pids: self.detail_pids.as_ref(),
        };
        let mut timings = Vec::with_capacity(self.plugins.len());
        for plugin in &mut self.plugins {
            let started = std::time::Instant::now();
            plugin.update_idle(&ctx);
            timings.push((plugin.name(), started.elapsed().as_micros() as u64));
        }
        self.last_timings = timings;
    }

    /// Give every plugin a bounded chance to finish its background probes
    /// (public IP fetch, cloud detection, latency ping). One-shot consumers
    /// call this between the first update pass and the final collect. The
    /// deadline is shared: a slow probe eats into the budget of the plugins
    /// after it, so the total wait never exceeds the caller's budget.
    pub fn settle_all(&mut self, deadline: std::time::Instant) {
        for plugin in &mut self.plugins {
            plugin.settle(deadline);
        }
    }

    /// Borrow the underlying plugin vector.
    pub fn plugins(&self) -> &[Box<dyn Plugin>] {
        &self.plugins
    }
}

impl Default for PluginRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {

    /// A panicking scan must still clear its flag.
    ///
    /// This is the bug the guard exists for: eleven plugins gate their
    /// background work on an `AtomicBool`, and a panic that skipped the reset
    /// left the plugin never scanning again — the monitor serving a stale
    /// snapshot with no sign anything had stopped.
    #[test]
    fn a_panicking_scan_still_clears_its_flag() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let flag = Arc::new(AtomicBool::new(true));
        let moved = Arc::clone(&flag);
        let result = std::thread::spawn(move || {
            let _guard = ScanGuard::new(moved, "test");
            panic!("a scan blew up");
        })
        .join();

        assert!(result.is_err(), "the scan really did panic");
        assert!(
            !flag.load(Ordering::Acquire),
            "the flag must be clear after a panic, or this plugin never scans again"
        );
    }

    /// The "we tried" flag has the opposite polarity and the same hazard.
    #[test]
    fn a_panicking_probe_still_marks_itself_done() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let flag = Arc::new(AtomicBool::new(false));
        let moved = Arc::clone(&flag);
        let _ = std::thread::spawn(move || {
            let _guard = ScanGuard::marking_done(moved, "test");
            panic!("a probe blew up");
        })
        .join();

        assert!(
            flag.load(Ordering::Acquire),
            "a failed attempt is still an attempt; one-shots wait on this"
        );
    }
    /// A plugin that counts full vs idle refreshes, standing in for the
    /// fork-heavy ones (gpu/smart/oom/containers).
    #[derive(Default)]
    struct CountingPlugin {
        full: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        idle: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        skip_idle: bool,
    }

    impl Plugin for CountingPlugin {
        fn name(&self) -> &'static str {
            "counter"
        }
        fn update(&mut self, _system: &sysinfo::System) {
            self.full.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        fn update_idle(&mut self, ctx: &CollectionCtx<'_>) {
            self.idle.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if !self.skip_idle {
                self.update(ctx.system);
            }
        }
        fn stats(&self) -> Value {
            serde_json::json!({})
        }
    }

    /// The idle contract: by default `update_idle` still does the work, but
    /// a plugin that opts out is never asked to refresh on an idle tick —
    /// which is what keeps an unwatched server from forking nvidia-smi,
    /// journalctl and smartctl every 30 seconds.
    #[test]
    fn idle_ticks_skip_opted_out_plugins_only() {
        let full_a = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let idle_a = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let full_b = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let idle_b = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let mut reg = PluginRegistry::new()
            .with(CountingPlugin {
                full: std::sync::Arc::clone(&full_a),
                idle: std::sync::Arc::clone(&idle_a),
                skip_idle: true, // the fork-heavy kind
            })
            .with(CountingPlugin {
                full: std::sync::Arc::clone(&full_b),
                idle: std::sync::Arc::clone(&idle_b),
                skip_idle: false, // cheap, keeps refreshing
            });

        let sys = sysinfo::System::new();
        reg.update_all(&sys);
        reg.update_all_idle(&sys);

        use std::sync::atomic::Ordering::Relaxed;
        assert_eq!(full_a.load(Relaxed), 1, "full tick refreshes everything");
        assert_eq!(idle_a.load(Relaxed), 1, "idle tick still calls update_idle");
        assert_eq!(
            full_a.load(Relaxed),
            1,
            "opted-out plugin must NOT do its expensive work on an idle tick"
        );
        assert_eq!(full_b.load(Relaxed), 2, "cheap plugin refreshes on both");
        // Timings are still recorded for idle ticks.
        assert!(!reg.last_timings.is_empty(), "idle ticks record _timings");
    }

    use super::*;
    use serde_json::json;

    /// A trivial plugin that records how many times it was updated and echoes
    /// a fixed payload — used to exercise the registry without depending on a
    /// live `System`.
    struct CounterPlugin {
        name: &'static str,
        updates: usize,
    }

    impl Plugin for CounterPlugin {
        fn name(&self) -> &'static str {
            self.name
        }
        fn update(&mut self, _system: &sysinfo::System) {
            self.updates += 1;
        }
        fn stats(&self) -> Value {
            json!({ "updates": self.updates })
        }
    }

    #[test]
    fn registry_register_and_collect() {
        let mut reg = PluginRegistry::new();
        reg.register(Box::new(CounterPlugin {
            name: "a",
            updates: 0,
        }))
        .register(Box::new(CounterPlugin {
            name: "b",
            updates: 0,
        }));

        assert_eq!(reg.len(), 2);
        assert!(!reg.is_empty());
        assert!(reg.get("a").is_some());
        assert!(reg.get("missing").is_none());

        let sys = sysinfo::System::new();
        reg.update_all(&sys);
        reg.update_all(&sys);

        let snapshot = reg.collect_all();
        assert_eq!(snapshot["a"]["updates"], 2);
        assert_eq!(snapshot["b"]["updates"], 2);
    }

    #[test]
    fn registry_with_builder_preserves_order() {
        let reg = PluginRegistry::new()
            .with(CounterPlugin {
                name: "first",
                updates: 0,
            })
            .with(CounterPlugin {
                name: "second",
                updates: 0,
            });

        let names: Vec<_> = reg.names().collect();
        assert_eq!(names, vec!["first", "second"]);
    }
}
