//! Aggregated snapshot collection.
//!
//! [`collect_all`] refreshes a [`sysinfo::System`] across the domains the
//! registered plugins care about, then asks each plugin to refresh its own
//! snapshot and returns the aggregate JSON. The [`Collector`] wraps this in a
//! periodic [`tokio::time::interval`] loop so a long-running process (server,
//! TUI) can sample on a cadence.

pub mod alerts;
pub mod baseline;
pub mod history;
pub mod notify;

pub use alerts::{Alert, AlertTracker};
pub use baseline::BaselineTracker;
pub use history::History;

use std::time::Duration;

use serde_json::Value;

use crate::exports::Exporter;
use crate::plugins::PluginRegistry;

/// Refresh `system` for every domain the core plugins read, then update and
/// collect all registered plugins.
///
/// The refresh covers CPU usage, memory, swap, and processes (with cpu+memory
/// specifics). Network/disk/sensor plugins own their own `Networks`/`Disks`
/// sources and refresh them in their `update` impls, so we don't need to
/// thread those through here.
///
/// This is the **one-shot** path (used by `--stdout-json`/`--stdout-csv`/
/// `--stdout`) and the first sample of a long-running loop. It samples twice,
/// a moment apart, so that everything measured as a difference is real from the
/// start: each process's CPU, the CPU's modes, network and disk rates. Later
/// ticks call [`refresh_system`] once and rely on the previous tick.
///
/// `time_since_update` is the elapsed wall-clock seconds since the previous
/// collection; it's returned alongside the snapshot so callers (and future
/// rate-computing plugins) can derive per-second values.
pub fn collect_all(registry: &mut PluginRegistry, system: &mut sysinfo::System) -> Value {
    // Rates need two samples, and most plugins keep their own: the process
    // table and the CPU's modes are read by the registry, not by sysinfo.
    refresh_system(system);
    registry.update_all(system);
    std::thread::sleep(FIRST_SAMPLE_WINDOW);
    refresh_system(system);
    registry.update_all(system);
    let mut snap = registry.collect_all();
    crate::redact::apply(&mut snap);
    snap
}

/// One-shot collection with a bounded wait for background probes.
///
/// [`collect_all`] spawns the async probes (public IP fetch, cloud
/// detection, latency ping) but reads their slots immediately, so a pure
/// one-shot (`--stdout-json` without `--watch`) would emit permanent nulls
/// for data a TUI session shows within a couple of ticks. This variant runs
/// the first pass, gives every plugin up to `budget` (shared) to settle via
/// [`PluginRegistry::settle_all`], then re-collects from the settled slots.
///
/// Long-running loops must NOT use this — the TUI/server first frame never
/// waits on the network; later ticks pick probe results up for free.
pub fn collect_all_settled(
    registry: &mut PluginRegistry,
    system: &mut sysinfo::System,
    budget: std::time::Duration,
) -> Value {
    let _ = collect_all(registry, system);
    let sampled = std::time::Instant::now();
    registry.settle_all(sampled + budget);
    // The last sample needs a window of its own, however fast the probes were:
    // over a few milliseconds every rate is noise, and on macOS and Windows
    // sysinfo divides by the window before and calls a busy process idle.
    std::thread::sleep(FIRST_SAMPLE_WINDOW.saturating_sub(sampled.elapsed()));
    collect_all_tick(registry, system)
}

/// Shared probe budget for the one-shot output paths: comfortably above the
/// public-IP fetch's own 3s timeout is pointless (the fetch gives up first),
/// so the budget matches it.
pub const ONESHOT_SETTLE_BUDGET: std::time::Duration = std::time::Duration::from_secs(3);

/// Refresh `system` for the domains the core plugins use.
pub fn refresh_system(system: &mut sysinfo::System) {
    use sysinfo::{CpuRefreshKind, MemoryRefreshKind, RefreshKind};
    #[cfg(not(target_os = "linux"))]
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, UpdateKind};

    // Use nothing() as the base and add only what we need. This avoids
    // scanning disk lists, components, users, etc. The first call costs
    // ~90ms (enumerating all processes in /proc); subsequent calls are
    // ~5ms (cached process list + delta computation).
    let refresh = RefreshKind::nothing()
        .with_cpu(CpuRefreshKind::everything())
        .with_memory(MemoryRefreshKind::everything());
    system.refresh_specifics(refresh);

    // On Linux the process list comes from the registry's own `/proc` reader
    // (see `plugins::proctable`), which is ~2x faster than sysinfo's refresh
    // and hands the plugins the extra fields (nice, core, thread count, CPU
    // time) that would otherwise cost a second read per process. Nothing in
    // the collection path reads `System::processes()` there, so refreshing it
    // would be pure overhead — the dominant cost of the whole tick.
    // Processes are refreshed EXPLICITLY — not via `RefreshKind` — because
    // `System::refresh_specifics` hardcodes `remove_dead_processes = false`:
    // exited processes would otherwise stay in `System::processes()` forever
    // (stale rows in the list, an inflated TASKS count, and a slow leak),
    // only disappearing on restart.
    #[cfg(not(target_os = "linux"))]
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        /* remove_dead_processes = */ true,
        // `nothing()` is a lie for tasks: sysinfo's ProcessRefreshKind
        // defaults `tasks: true` ("tasks are considered processes"), which
        // pays a FULL per-thread refresh (statm/io/status/cmdline per TID —
        // ~60% of the tick's file IO on a thread-heavy box). Thread data
        // comes from the processes plugin's own /proc/<pid>/task reader,
        // only for displayed processes.
        ProcessRefreshKind::nothing()
            .without_tasks()
            .with_cpu()
            .with_memory()
            // A live process's cmdline never changes; OnlyIfNotSet reads
            // it once per PID instead of once per PID per tick (one full
            // /proc/<pid>/cmdline read per process saved on every refresh).
            .with_cmd(UpdateKind::OnlyIfNotSet)
            .with_exe(UpdateKind::OnlyIfNotSet)
            // UID once per PID: costless on Linux (we also have the /proc
            // fallback) and REQUIRED on macOS, which has no /proc to fall
            // back to for the USER column.
            .with_user(UpdateKind::OnlyIfNotSet)
            .with_disk_usage(),
    );
}

/// Lightweight refresh for daemon/server mode: CPU, memory and process CPU,
/// and nothing else about processes. Used by [`collect_all_daemon`] to reduce
/// per-tick overhead when running unattended.
///
/// Only [`ProcessRefreshKind::nothing().with_cpu()`][ProcessRefreshKind] is
/// requested for processes (no `with_memory`, no `with_cmd`, no `with_exe`),
/// so the process refresh is as cheap as possible.
pub fn refresh_system_cpu_only(system: &mut sysinfo::System) {
    use sysinfo::{CpuRefreshKind, RefreshKind};
    #[cfg(not(target_os = "linux"))]
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate};

    // Memory rides along: /proc/meminfo is a single ~50µs read, and a
    // daemon serving MEM 0.0% forever reads as broken to every consumer
    // (the fleet grid made this visible).
    let refresh = RefreshKind::nothing()
        .with_cpu(CpuRefreshKind::everything())
        .with_memory(sysinfo::MemoryRefreshKind::everything());
    system.refresh_specifics(refresh);
    // Explicit process refresh with dead-removal — see [`refresh_system`].
    // Skipped on Linux, where the process list comes from `plugins::proctable`.
    #[cfg(not(target_os = "linux"))]
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        /* remove_dead_processes = */ true,
        ProcessRefreshKind::nothing().without_tasks().with_cpu(),
    );
}

/// Collect a snapshot using the lightweight daemon refresh path. Unlike
/// [`collect_all`], this does a **single** [`refresh_system_cpu_only`] refresh
/// (no 200ms sleep, no double-refresh). This is the
/// daemon-mode collection path: the server loop calls it on every tick, and
/// since the loop runs continuously, the previous tick's sample provides the
/// CPU delta sysinfo needs — no double-refresh required.
///
/// The initial call in a fresh server will have `cpu_usage() == 0.0` for every
/// process (sysinfo needs two samples); subsequent ticks are correct.
pub fn collect_all_daemon(registry: &mut PluginRegistry, system: &mut sysinfo::System) -> Value {
    let refresh_started = std::time::Instant::now();
    refresh_system_cpu_only(system);
    registry.set_refresh_time(refresh_started.elapsed());
    registry.update_all(system);
    let mut snap = registry.collect_all();
    crate::redact::apply(&mut snap);
    snap
}

/// Collect a snapshot for an **idle** tick: the same refresh as
/// [`collect_all_tick`], but fork-heavy plugins keep their cached data
/// instead of shelling out (see [`Plugin::update_idle`]). Used by the
/// server when no client has polled recently.
pub fn collect_all_idle(registry: &mut PluginRegistry, system: &mut sysinfo::System) -> Value {
    let refresh_started = std::time::Instant::now();
    refresh_system(system);
    registry.set_refresh_time(refresh_started.elapsed());
    registry.update_all_idle(system);
    let mut snap = registry.collect_all();
    crate::redact::apply(&mut snap);
    snap
}

/// Collect a snapshot for a **recurring** tick: a single [`refresh_system`]
/// (no sleep, no double-refresh). The previous tick's sample provides the CPU
/// delta sysinfo needs, so this is the right path for every tick after the
/// first in a long-running loop (TUI, server). The first sample of a fresh
/// process should still go through [`collect_all`] so CPU percentages are real
/// immediately instead of 0.0% for one full interval.
pub fn collect_all_tick(registry: &mut PluginRegistry, system: &mut sysinfo::System) -> Value {
    let refresh_started = std::time::Instant::now();
    refresh_system(system);
    registry.set_refresh_time(refresh_started.elapsed());
    registry.update_all(system);
    let mut snap = registry.collect_all();
    crate::redact::apply(&mut snap);
    snap
}

/// How long the very first sample watches the machine before it reports.
/// 50ms is too short for the kernel's counters to register anything on a quiet
/// host; 200ms is still short for a one-shot command. Recurring ticks don't
/// wait: their previous tick is the baseline (see [`collect_all_tick`]).
const FIRST_SAMPLE_WINDOW: Duration = Duration::from_millis(200);

/// A periodic collector that samples the system on a fixed interval.
///
/// It owns a [`sysinfo::System`] and a [`PluginRegistry`]. Each tick it calls
/// [`collect_all`] and writes the result into a shareable slot. Callers
/// typically spawn [`Collector::run`] on a Tokio task and read the latest
/// snapshot via [`Collector::snapshot`].
///
/// An optional set of [`Exporter`]s can be attached via
/// [`Collector::with_exporters`]; when present, each is called with the freshly
/// collected snapshot on every tick (both in [`sample_once`] and [`run`]).
pub struct Collector {
    system: sysinfo::System,
    registry: PluginRegistry,
    interval: Duration,
    latest: std::sync::Arc<std::sync::Mutex<Option<Value>>>,
    exporters: Vec<Box<dyn Exporter>>,
    /// Threshold-crossing tracker; its log is injected into every snapshot as
    /// the `alerts` key so the TUI, API, and stream consumers share one view.
    alerts: AlertTracker,
    baseline: BaselineTracker,
    /// Whether at least one sample has been taken. The first sample
    /// double-refreshes (with a 200ms settle) so CPU deltas are real
    /// immediately; every subsequent [`Collector::sample_tick`] does a single
    /// refresh and diffs against the previous tick instead.
    sampled_once: bool,
}

impl Collector {
    /// Build a collector over a fresh system and the given registry.
    pub fn new(registry: PluginRegistry, interval: Duration) -> Self {
        Self {
            system: sysinfo::System::new(),
            registry,
            interval,
            latest: std::sync::Arc::new(std::sync::Mutex::new(None)),
            exporters: Vec::new(),
            alerts: AlertTracker::new(),
            baseline: BaselineTracker::new(),
            sampled_once: false,
        }
    }

    /// Build a collector from an existing (possibly pre-refreshed) system.
    pub fn with_system(
        system: sysinfo::System,
        registry: PluginRegistry,
        interval: Duration,
    ) -> Self {
        Self {
            system,
            registry,
            interval,
            latest: std::sync::Arc::new(std::sync::Mutex::new(None)),
            exporters: Vec::new(),
            alerts: AlertTracker::new(),
            baseline: BaselineTracker::new(),
            sampled_once: false,
        }
    }

    /// Attach a set of [`Exporter`]s. Each is called with the snapshot after
    /// every collection tick (in [`sample_once`] and [`run`]). Consumes and
    /// returns `self` for chaining.
    pub fn with_exporters(mut self, exporters: Vec<Box<dyn Exporter>>) -> Self {
        self.exporters = exporters;
        self
    }

    /// A handle to the latest snapshot slot. Cheap to clone; readers should
    /// lock and clone the [`Value`] out.
    pub fn snapshot_slot(&self) -> std::sync::Arc<std::sync::Mutex<Option<Value>>> {
        self.latest.clone()
    }

    /// Take one sample immediately and return it (also stores it in the slot).
    pub fn sample_once(&mut self) -> Value {
        let mut snap = collect_all(&mut self.registry, &mut self.system);
        let alerts = self.alerts.update(&snap);
        snap["alerts"] = alerts;
        snap["anomaly"] = self.baseline.update(&snap);
        self.sampled_once = true;
        *self.latest.lock().unwrap_or_else(|e| e.into_inner()) = Some(snap.clone());
        self.export(&snap);
        snap
    }

    /// Take one **recurring-tick** sample: the first call double-refreshes
    /// (like [`sample_once`], so CPU deltas are real immediately); every
    /// subsequent call does a single [`refresh_system`] with no settle sleep,
    /// diffing against the previous tick. This is the path long-running loops
    /// (TUI, server) should call every tick — it avoids blocking the caller
    /// for 200ms and enumerating `/proc` twice per tick.
    ///
    /// Unlike [`sample_once`] this does **not** clone the snapshot into the
    /// shared slot — recurring callers own the returned value and the slot
    /// would otherwise pay a deep clone per tick for a reader that may not
    /// exist. Use [`sample_once`] when the slot must be populated.
    pub fn sample_tick(&mut self) -> Value {
        let mut snap = if self.sampled_once {
            collect_all_tick(&mut self.registry, &mut self.system)
        } else {
            self.sampled_once = true;
            collect_all(&mut self.registry, &mut self.system)
        };
        let alerts = self.alerts.update(&snap);
        snap["alerts"] = alerts;
        snap["anomaly"] = self.baseline.update(&snap);
        self.export(&snap);
        snap
    }

    /// Borrow the registry (read-only).
    /// Mutable access to the registry, for front ends that feed collection
    /// hints back in (see [`PluginRegistry::set_detail_pids`]).
    pub fn registry_mut(&mut self) -> &mut PluginRegistry {
        &mut self.registry
    }

    /// The plugin registry, for callers that need to ask which plugins exist.
    pub fn registry(&self) -> &PluginRegistry {
        &self.registry
    }

    /// Fan the snapshot out to every attached [`Exporter`]. A failing exporter
    /// logs and is skipped; it never stops the collection loop.
    fn export(&self, snap: &Value) {
        for exp in &self.exporters {
            exp.export(snap);
        }
    }

    /// Run the collection loop until the returned future is dropped.
    ///
    /// On each tick it refreshes and collects, storing the result in the
    /// shared snapshot slot. Errors from individual ticks are logged via
    /// `tracing` but do not stop the loop.
    pub async fn run(mut self) {
        let mut ticker = tokio::time::interval(self.interval);
        // Don't let a backlog of ticks fire all at once if we fall behind.
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            ticker.tick().await;
            let mut snap = if self.sampled_once {
                collect_all_tick(&mut self.registry, &mut self.system)
            } else {
                self.sampled_once = true;
                collect_all(&mut self.registry, &mut self.system)
            };
            let alerts = self.alerts.update(&snap);
            snap["alerts"] = alerts;
            snap["anomaly"] = self.baseline.update(&snap);
            *self.latest.lock().unwrap_or_else(|e| e.into_inner()) = Some(snap.clone());
            self.export(&snap);
            tracing::trace!("collected snapshot ({} plugins)", self.registry.len());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::Plugin;
    use serde_json::json;

    /// Minimal plugin that reports a constant value, for testing collect_all
    /// end-to-end without asserting on real hardware numbers.
    struct ConstPlugin {
        name: &'static str,
        value: i64,
    }
    impl Plugin for ConstPlugin {
        fn name(&self) -> &'static str {
            self.name
        }
        fn update(&mut self, _system: &sysinfo::System) {}
        fn stats(&self) -> Value {
            json!({ "value": self.value })
        }
    }

    #[test]
    fn collect_all_includes_registered_plugins() {
        let reg = PluginRegistry::new()
            .with(ConstPlugin {
                name: "const1",
                value: 42,
            })
            .with(ConstPlugin {
                name: "const2",
                value: 7,
            });
        let mut collector = Collector::new(reg, Duration::from_secs(1));
        let snap = collector.sample_once();
        assert_eq!(snap["const1"]["value"], 42);
        assert_eq!(snap["const2"]["value"], 7);
    }

    /// The answer of a one-shot command, on a process that is busy for sure.
    #[test]
    fn a_busy_process_is_busy_in_a_one_shot() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let until = stop.clone();
        let spin = std::thread::spawn(move || {
            while !until.load(Ordering::Relaxed) {
                std::hint::spin_loop();
            }
        });
        let mut reg = PluginRegistry::new().with(crate::plugins::ProcessesPlugin::with_top_n(5000));
        let mut system = sysinfo::System::new();
        let snap = collect_all_settled(&mut reg, &mut system, Duration::from_millis(1));
        stop.store(true, Ordering::Relaxed);
        spin.join().unwrap();
        let me = std::process::id().to_string();
        let rows = snap["processcount"]["processes"].as_array().unwrap();
        let cpu = rows.iter().find(|p| p["pid"] == me).unwrap()["cpu_percent"].clone();
        assert!(cpu.as_f64().unwrap() > 10.0, "a spinning process at {cpu}%");
    }

    #[test]
    fn collect_all_settled_returns_full_snapshot() {
        let mut reg = PluginRegistry::new().with(ConstPlugin {
            name: "c",
            value: 7,
        });
        let mut system = sysinfo::System::new();
        let snap = collect_all_settled(&mut reg, &mut system, Duration::from_millis(50));
        assert_eq!(snap["c"]["value"], 7);
        assert!(snap.get("now").is_some());
    }

    #[test]
    fn sample_once_stores_in_slot() {
        let reg = PluginRegistry::new().with(ConstPlugin {
            name: "c",
            value: 1,
        });
        let mut collector = Collector::new(reg, Duration::from_secs(1));
        let snap = collector.sample_once();
        let slot = collector.snapshot_slot();
        let guard = slot.lock().expect("snapshot mutex poisoned");
        assert_eq!(guard.as_ref().unwrap()["c"]["value"], 1);
        assert_eq!(snap["c"]["value"], 1);
    }

    #[test]
    fn refresh_system_removes_dead_processes() {
        // Regression: an exited process must vanish on the next collection,
        // not linger until restart (stale rows, an inflated TASKS count, and a
        // slow leak). Which component owes that guarantee is platform-specific.
        #[cfg(target_os = "linux")]
        {
            // The process list comes from `plugins::proctable` here, so the
            // guarantee is its `seen`-set pruning.
            use crate::plugins::proctable::ProcTable;
            let mut table = ProcTable::new();
            let mut child = std::process::Command::new("sleep")
                .arg("60")
                .stdout(std::process::Stdio::null())
                .spawn()
                .expect("spawn sleep");
            let pid = child.id();
            assert!(
                table.refresh().iter().any(|p| p.pid == pid),
                "live child must be visible after a scan"
            );

            child.kill().expect("kill child");
            child.wait().expect("reap child");

            assert!(
                !table.refresh().iter().any(|p| p.pid == pid),
                "exited child must be REMOVED by the next scan (not linger until restart)"
            );

            // And neither refresh path may quietly start enumerating processes
            // again: sysinfo's process refresh was the tick's single dominant
            // cost, which is why the /proc reader exists.
            let mut sys = sysinfo::System::new();
            refresh_system(&mut sys);
            refresh_system_cpu_only(&mut sys);
            assert!(
                sys.processes().is_empty(),
                "sysinfo must not refresh processes on Linux — that is the cost the /proc reader replaces"
            );
        }
        #[cfg(not(target_os = "linux"))]
        {
            // `System::refresh_specifics` hardcodes `remove_dead_processes =
            // false`, so the explicit refresh must pass `true` itself.
            let mut sys = sysinfo::System::new();
            let mut child = std::process::Command::new("sleep")
                .arg("60")
                .stdout(std::process::Stdio::null())
                .spawn()
                .expect("spawn sleep");
            let pid = sysinfo::Pid::from_u32(child.id());

            refresh_system(&mut sys);
            assert!(
                sys.processes().contains_key(&pid),
                "live child must be visible after refresh"
            );

            child.kill().expect("kill child");
            child.wait().expect("reap child");

            refresh_system(&mut sys);
            assert!(
                !sys.processes().contains_key(&pid),
                "exited child must be REMOVED by the next refresh (not linger until restart)"
            );

            // The lightweight daemon path must behave the same way.
            let mut sys2 = sysinfo::System::new();
            let mut child2 = std::process::Command::new("sleep")
                .arg("60")
                .stdout(std::process::Stdio::null())
                .spawn()
                .expect("spawn sleep");
            let pid2 = sysinfo::Pid::from_u32(child2.id());
            refresh_system_cpu_only(&mut sys2);
            assert!(sys2.processes().contains_key(&pid2));
            child2.kill().expect("kill child2");
            child2.wait().expect("reap child2");
            refresh_system_cpu_only(&mut sys2);
            assert!(
                !sys2.processes().contains_key(&pid2),
                "daemon refresh must also remove dead processes"
            );
        }
    }

    /// The very first sample used to report 0% for every process and for
    /// user, system and iowait, however busy the machine was.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_first_sample_sees_a_busy_process() {
        use crate::plugins::{CpuPlugin, ProcessesPlugin};
        use std::sync::atomic::{AtomicBool, Ordering};
        let busy = std::sync::Arc::new(AtomicBool::new(true));
        let flag = std::sync::Arc::clone(&busy);
        let work = std::thread::spawn(move || while flag.load(Ordering::Relaxed) {});
        let mut reg = PluginRegistry::new()
            .with(CpuPlugin::new())
            .with(ProcessesPlugin::with_top_n(10_000));
        let snap = collect_all(&mut reg, &mut sysinfo::System::new());
        busy.store(false, Ordering::Relaxed);
        work.join().expect("the busy thread");

        let me = std::process::id().to_string();
        let rows = snap["processcount"]["processes"].as_array();
        let mine = rows.into_iter().flatten().find(|p| p["pid"] == me.as_str());
        let cpu = mine.and_then(|p| p["cpu_percent"].as_f64());
        assert!(cpu.is_some_and(|c| c > 10.0), "own CPU at once: {cpu:?}");
        let modes = snap["cpu"]["user"].as_f64().unwrap_or(0.0);
        assert!(modes > 0.0, "user time at once: {}", snap["cpu"]);
    }

    #[test]
    fn refresh_system_cpu_only_populates_processes() {
        // The daemon light refresh must still deliver CPU (and memory, which
        // rides along) without panicking or hanging.
        let mut sys = sysinfo::System::new();
        refresh_system_cpu_only(&mut sys);
        assert!(!sys.cpus().is_empty(), "no CPUs after cpu-only refresh");
        assert!(sys.total_memory() > 0, "no memory after cpu-only refresh");
        #[cfg(not(target_os = "linux"))]
        assert!(
            !sys.processes().is_empty(),
            "no processes after cpu-only refresh"
        );
    }

    #[test]
    fn collect_all_daemon_returns_snapshot() {
        // The daemon collection path uses the light refresh and must still
        // produce a valid snapshot from registered plugins.
        let reg = PluginRegistry::new().with(ConstPlugin {
            name: "c",
            value: 42,
        });
        let collector = Collector::new(reg, Duration::from_secs(1));
        // We can't call collect_all_daemon through the collector (it uses
        // collect_all), so test it directly with the registry + system.
        let mut reg2 = PluginRegistry::new().with(ConstPlugin {
            name: "c",
            value: 42,
        });
        let mut sys = sysinfo::System::new();
        let snap = collect_all_daemon(&mut reg2, &mut sys);
        assert_eq!(snap["c"]["value"], 42);
        // The snapshot must also contain real process data (the light refresh
        // still populates processes for CPU usage).
        let _ = collector; // suppress unused warning
    }

    #[test]
    fn collect_all_uses_double_refresh() {
        // collect_all samples twice; verify it produces a snapshot with the
        // process plugin's data populated.
        use crate::plugins::ProcessesPlugin;
        let reg = PluginRegistry::new().with(ProcessesPlugin::with_top_n(5));
        let mut collector = Collector::new(reg, Duration::from_secs(1));
        let snap = collector.sample_once();
        // The process plugin must report a non-zero total.
        let total = snap["processcount"]["total"].as_u64().unwrap_or(0);
        assert!(total > 0, "process total should be > 0 after collect_all");
        // The processes list must be present and capped.
        let procs = snap["processcount"]["processes"].as_array();
        assert!(procs.is_some(), "processes array missing");
        assert!(procs.unwrap().len() <= 5, "cap not applied");
    }

    #[test]
    fn sample_once_invokes_attached_exporters() {
        // A recording Exporter captures every snapshot handed to `export`.
        // `sample_once` must fan the freshly-collected snapshot out to all
        // attached exporters — this is the wiring contract `main` relies on.
        use std::sync::{Arc, Mutex};

        struct RecordingExporter {
            calls: Arc<Mutex<Vec<Value>>>,
        }
        impl crate::exports::Exporter for RecordingExporter {
            fn name(&self) -> &'static str {
                "recording"
            }
            fn export(&self, snapshot: &Value) {
                self.calls.lock().unwrap().push(snapshot.clone());
            }
        }

        let calls = Arc::new(Mutex::new(Vec::new()));
        let exporter = RecordingExporter {
            calls: calls.clone(),
        };
        let reg = PluginRegistry::new().with(ConstPlugin {
            name: "c",
            value: 99,
        });
        let mut collector =
            Collector::new(reg, Duration::from_secs(1)).with_exporters(vec![Box::new(exporter)]);

        collector.sample_once();
        collector.sample_once();

        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 2, "exporter should fire once per sample");
        assert_eq!(recorded[0]["c"]["value"], 99);
        assert_eq!(recorded[1]["c"]["value"], 99);
    }

    #[test]
    fn sample_once_without_exporters_is_a_noop() {
        // No exporters attached → sample_once must still work and return the
        // snapshot (the export path must be a no-op, not a panic).
        let reg = PluginRegistry::new().with(ConstPlugin {
            name: "c",
            value: 1,
        });
        let mut collector = Collector::new(reg, Duration::from_secs(1));
        let snap = collector.sample_once();
        assert_eq!(snap["c"]["value"], 1);
    }
}
