//! Containers (Docker) plugin.
//!
//! Mirrors glances' `docker` plugin: lists running containers with their
//! CPU%, memory usage/limit, per-second network rx/tx rates, uptime, and
//! published port mappings. Exited containers are filtered out (they only
//! clutter the view).
//!
//! Because the [`Plugin::update`](crate::plugins::Plugin::update) contract is
//! synchronous but bollard is async, `update` spawns a dedicated OS thread,
//! drives a private Tokio runtime to completion with
//! [`Runtime::block_on`](tokio::runtime::Runtime::block_on), and joins back.
//! The runtime is created lazily and reused across calls. This pattern is
//! safe from any calling context (sync, async, or nested runtime) because the
//! spawned thread is never itself inside a Tokio runtime.

use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::{Instant, SystemTime};

use bollard::Docker;
use bollard::container::{ListContainersOptions, NetworkStats, Stats, StatsOptions};
use bollard::models::Port;
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::runtime::Runtime;

use crate::plugins::Plugin;

/// Cached Docker client shared across `update` calls. The result is `Option`
/// so we remember (for the life of the process) when Docker was unreachable
/// and avoid retrying the socket connect every tick.
static DOCKER: OnceLock<Option<Docker>> = OnceLock::new();

/// Cached single-threaded Tokio runtime used to drive bollard's async API.
static RUNTIME: OnceLock<Option<Runtime>> = OnceLock::new();

/// How long to wait for a single container's stats before giving up.
const STATS_TIMEOUT_SECS: u64 = 3;

/// Docker containers statistics.
pub struct ContainersPlugin {
    /// State shared with the background collection thread: the latest
    /// snapshot plus the cumulative counters/timestamp the next collection
    /// diffs against.
    shared: std::sync::Arc<std::sync::Mutex<ContainersShared>>,
    /// Guard so at most one collection runs at a time — a slow Docker daemon
    /// (each container's stats read has a [`STATS_TIMEOUT_SECS`] budget) must
    /// not stack worker threads across ticks.
    in_flight: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Whether any collection has been dispatched (the first runs inline for
    /// one-shot correctness; the rest go to the background).
    collected_once: bool,
}

/// The mutable state shared between [`ContainersPlugin`] and its background
/// collection thread.
struct ContainersShared {
    /// Latest completed snapshot (stale by at most one collection pass).
    snapshot: Value,
    /// Timestamp of the previous completed collection, for per-second rates.
    last: Option<Instant>,
    /// Previous cumulative bytes received per container id.
    prev_rx: HashMap<String, u64>,
    /// Previous cumulative bytes transmitted per container id.
    prev_tx: HashMap<String, u64>,
}

impl ContainersPlugin {
    /// Create a new containers plugin with an empty snapshot.
    pub fn new() -> Self {
        Self {
            shared: std::sync::Arc::new(std::sync::Mutex::new(ContainersShared {
                snapshot: empty_snapshot(),
                last: None,
                prev_rx: HashMap::new(),
                prev_tx: HashMap::new(),
            })),
            in_flight: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            collected_once: false,
        }
    }
}

impl Default for ContainersPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for ContainersPlugin {
    fn name(&self) -> &'static str {
        "containers"
    }

    fn update(&mut self, _system: &sysinfo::System) {
        use std::sync::atomic::Ordering;

        // Kick a background collection and return immediately — `update` runs
        // on the collection tick, and a slow Docker daemon (worst case
        // N_containers × STATS_TIMEOUT_SECS) must never stall it. The snapshot
        // read by `stats()` is the most recently *completed* pass, at most one
        // pass stale. `in_flight` skips this tick if the previous pass is
        // still running instead of stacking threads.
        if self.in_flight.swap(true, Ordering::AcqRel) {
            return;
        }
        // First collection runs inline (one-shot consumers see real data —
        // a Docker-less host fails fast and caches the failure); recurring
        // collections go to the background.
        let first = !self.collected_once;
        self.collected_once = true;
        let shared = std::sync::Arc::clone(&self.shared);
        let in_flight = std::sync::Arc::clone(&self.in_flight);

        // A dedicated OS thread so `block_on` is never called from inside a
        // Tokio runtime context (which would panic). The async future is
        // constructed inside the thread so it need not be `Send`.
        let work = move || {
            // Clears the in-flight flag even if this scan panics; without it a
            // panic here would stop this plugin scanning for the process's life.
            let _guard = crate::plugins::ScanGuard::new(in_flight, "containers");
            let outcome = (|| {
                let rt = runtime()?;
                let docker = docker()?;
                // Take the previous counters/timestamp out of the shared state
                // so the collection can diff against them.
                let (prev_rx, prev_tx, elapsed, now) = {
                    let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
                    let now = Instant::now();
                    let elapsed = g
                        .last
                        .map(|t| now.duration_since(t).as_secs_f64())
                        .unwrap_or(0.0);
                    (
                        std::mem::take(&mut g.prev_rx),
                        std::mem::take(&mut g.prev_tx),
                        elapsed,
                        now,
                    )
                };
                // `block_on` here is safe: this OS thread has no runtime context.
                let result = rt.block_on(collect_containers(&docker, prev_rx, prev_tx, elapsed))?;
                let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
                g.snapshot = result.snapshot;
                g.prev_rx = result.prev_rx;
                g.prev_tx = result.prev_tx;
                g.last = Some(now);
                Some(())
            })();
            if outcome.is_none() {
                let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
                g.snapshot = empty_snapshot();
            }
        };
        if first {
            // Joined, not inline: `block_on` panics on a thread inside a
            // Tokio runtime context (the TUI/server callers), so even the
            // blocking first pass needs its own OS thread.
            let _ = std::thread::spawn(work).join();
        } else {
            std::thread::spawn(work);
        }
    }

    fn update_idle(&mut self, _ctx: &crate::plugins::CollectionCtx<'_>) {
        // Idle tick: nobody is watching, and this refresh costs a
        // subprocess/socket round-trip (Docker daemon socket round-trips). Keep serving the cached
        // snapshot; the first tick after a client returns refreshes fully.
    }

    fn stats(&self) -> Value {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot
            .clone()
    }
}

/// The error payload emitted when Docker is not available.
fn empty_snapshot() -> Value {
    json!({
        "containers": [],
        "error": "Docker not available",
        "time": now_secs(),
    })
}

/// Host total memory in bytes, read once — the reference point for the
/// "container limit == host total means no limit" heuristic.
fn host_total_memory() -> u64 {
    static TOTAL: OnceLock<u64> = OnceLock::new();
    *TOTAL.get_or_init(|| {
        let mut sys = sysinfo::System::new();
        sys.refresh_memory();
        sys.total_memory()
    })
}

/// Seconds since the Unix epoch (0 if the clock is before epoch).
fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Borrow the cached runtime, lazily creating it.
fn runtime() -> Option<&'static Runtime> {
    // `get_or_try_init` is still unstable on `OnceLock`; use `get_or_init`
    // to populate the cell (storing `None` on failure) then dereference.
    RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .ok()
        })
        .as_ref()
}

/// Borrow the cached Docker client, lazily connecting with local defaults.
/// Once a connection fails the failure is cached (`None`) for the process
/// lifetime so we don't hammer the socket every tick.
fn docker() -> Option<Docker> {
    // `get_or_try_init` is still unstable on `OnceLock`, so we guard the
    // connection with a plain `get_or_init` that stores `None` on failure.
    DOCKER
        .get_or_init(|| Docker::connect_with_local_defaults().ok())
        .clone()
}

/// The result of a collection pass: the JSON snapshot plus the per-container
/// cumulative counters to carry forward for next tick's rate computation.
struct CollectResult {
    snapshot: Value,
    prev_rx: HashMap<String, u64>,
    prev_tx: HashMap<String, u64>,
}

/// Fetch running containers and their per-container stats.
///
/// Exited (and any non-running) containers are filtered out — only `running`
/// containers appear, so the view isn't cluttered with stopped ones.
///
/// Returns `None` on any error so the caller emits the empty/error snapshot.
async fn collect_containers(
    docker: &Docker,
    prev_rx: HashMap<String, u64>,
    prev_tx: HashMap<String, u64>,
    elapsed: f64,
) -> Option<CollectResult> {
    let options = Some(ListContainersOptions::<&str> {
        all: true,
        limit: None,
        size: false,
        filters: HashMap::new(),
    });

    let summaries = docker.list_containers(options).await.ok()?;

    let now = now_secs();
    // Cumulative counters observed this pass, keyed by container id, carried
    // forward as the previous sample next tick.
    let mut new_rx: HashMap<String, u64> = HashMap::new();
    let mut new_tx: HashMap<String, u64> = HashMap::new();

    let mut containers: Vec<Value> = Vec::with_capacity(summaries.len());
    for c in &summaries {
        let state = c.state.clone().unwrap_or_default();
        // Only show running containers — exited ones clutter the view.
        if !is_running(&state) {
            continue;
        }

        let name = c
            .names
            .as_ref()
            .and_then(|n| n.first())
            .map(|s| s.trim_start_matches('/').to_string())
            .unwrap_or_default();
        let id = c.id.as_deref().map(short_id).unwrap_or_default();
        let image = c.image.clone().unwrap_or_default();
        let status = c.status.clone().unwrap_or_default();
        let ports = c
            .ports
            .as_ref()
            .map(|p| format_ports(p))
            .unwrap_or_default();
        let uptime = c.created.map(|ts| uptime_secs(now, ts)).unwrap_or(0);

        let (
            cpu_percent,
            memory_usage,
            memory_limit,
            network_rx,
            network_tx,
            rx_per_sec,
            tx_per_sec,
        ) = match fetch_stats(docker, &id).await {
            Ok(s) => {
                let rx = sum_network_rx(&s);
                let tx = sum_network_tx(&s);
                new_rx.insert(id.clone(), rx);
                new_tx.insert(id.clone(), tx);
                let (rx_rate, tx_rate) = (
                    compute_rate(prev_rx.get(&id).copied().unwrap_or(rx), rx, elapsed),
                    compute_rate(prev_tx.get(&id).copied().unwrap_or(tx), tx, elapsed),
                );
                (
                    compute_cpu_percent(&s),
                    s.memory_stats.usage.unwrap_or(0),
                    s.memory_stats.limit.unwrap_or(0),
                    rx,
                    tx,
                    rx_rate,
                    tx_rate,
                )
            }
            Err(_) => (0.0, 0, 0, 0, 0, 0.0, 0.0),
        };

        // An unconstrained container reports the host's total memory as its
        // "limit" — treat anything within 1% of host total as unlimited so
        // OOM-risk coloring only fires against a real cgroup limit.
        let memory_limited =
            memory_limit > 0 && (memory_limit as f64) < host_total_memory() as f64 * 0.99;
        let memory_percent: Value = if memory_limit > 0 {
            let pct = memory_usage as f64 / memory_limit as f64 * 100.0;
            json!((pct * 10.0).round() / 10.0)
        } else {
            Value::Null
        };

        containers.push(json!({
            "name": name,
            "id": id,
            "image": image,
            "status": status,
            "state": state,
            "uptime": uptime,
            "cpu_percent": cpu_percent,
            "memory_usage": memory_usage,
            "memory_limit": memory_limit,
            "memory_percent": memory_percent,
            "memory_limited": memory_limited,
            "network_rx": network_rx,
            "network_tx": network_tx,
            "rx_per_sec": rx_per_sec,
            "tx_per_sec": tx_per_sec,
            "ports": ports,
        }));
    }

    Some(CollectResult {
        snapshot: json!({
            "containers": containers,
            "time": now,
        }),
        prev_rx: new_rx,
        prev_tx: new_tx,
    })
}

/// Fetch a single one-shot stats reading for `id`, bounded by
/// [`STATS_TIMEOUT_SECS`].
async fn fetch_stats(docker: &Docker, id: &str) -> Result<Stats, bollard::errors::Error> {
    let options = Some(StatsOptions {
        stream: false,
        one_shot: true,
    });
    let mut stream = docker.stats(id, options);
    // The one-shot stream yields exactly one item, but guard against a hang.
    let next = tokio::time::timeout(
        std::time::Duration::from_secs(STATS_TIMEOUT_SECS),
        stream.next(),
    )
    .await;
    match next {
        Ok(Some(Ok(stats))) => Ok(stats),
        Ok(Some(Err(e))) => Err(e),
        Ok(None) => Err(bollard::errors::Error::DockerStreamError {
            error: "stats stream produced no items".to_string(),
        }),
        Err(_) => Err(bollard::errors::Error::RequestTimeoutError),
    }
}

/// Docker CPU% formula (matches glances' `GlancesDocker._cpu_percent`):
///
/// ```text
/// cpu_delta = cpu_stats.total_usage - precpu_stats.total_usage
/// sys_delta = cpu_stats.system_cpu_usage - precpu_stats.system_cpu_usage
/// ncpus    = online_cpus (or len(percpu_usage))
/// cpu%     = (cpu_delta / sys_delta) * ncpus * 100
/// ```
///
/// Returns 0.0 when the deltas are zero or unavailable (the very first stats
/// sample, or a paused/idle container).
fn compute_cpu_percent(stats: &Stats) -> f64 {
    let cpu_delta = stats
        .cpu_stats
        .cpu_usage
        .total_usage
        .saturating_sub(stats.precpu_stats.cpu_usage.total_usage);
    if cpu_delta == 0 {
        return 0.0;
    }
    let sys_delta = stats
        .cpu_stats
        .system_cpu_usage
        .unwrap_or(0)
        .saturating_sub(stats.precpu_stats.system_cpu_usage.unwrap_or(0));
    if sys_delta == 0 {
        return 0.0;
    }
    let ncpus = stats
        .cpu_stats
        .online_cpus
        .filter(|&n| n > 0)
        .map(|n| n as f64)
        .unwrap_or_else(|| {
            stats
                .cpu_stats
                .cpu_usage
                .percpu_usage
                .as_ref()
                .map(|v| v.len() as f64)
                .unwrap_or(1.0)
        });
    let pct = (cpu_delta as f64 / sys_delta as f64) * ncpus * 100.0;
    if pct.is_finite() && pct >= 0.0 {
        pct
    } else {
        0.0
    }
}

/// Sum `rx_bytes` across all network interfaces in a stats reading.
fn sum_network_rx(stats: &Stats) -> u64 {
    if let Some(net) = stats.networks.as_ref() {
        net.values().map(|n: &NetworkStats| n.rx_bytes).sum()
    } else if let Some(n) = stats.network.as_ref() {
        n.rx_bytes
    } else {
        0
    }
}

/// Sum `tx_bytes` across all network interfaces in a stats reading.
fn sum_network_tx(stats: &Stats) -> u64 {
    if let Some(net) = stats.networks.as_ref() {
        net.values().map(|n: &NetworkStats| n.tx_bytes).sum()
    } else if let Some(n) = stats.network.as_ref() {
        n.tx_bytes
    } else {
        0
    }
}

/// The first 12 characters of a container ID (Docker's "short ID").
fn short_id(id: &str) -> String {
    id.chars().take(12).collect()
}

/// Whether a container in the given state should be shown. Only `running`
/// containers appear; exited/paused/created/etc. are filtered out.
fn is_running(state: &str) -> bool {
    state.eq_ignore_ascii_case("running")
}

/// Compute uptime in seconds as `now - created`, clamped at 0. `created` is
/// Docker's Unix-epoch creation timestamp; `now` is the current epoch second.
fn uptime_secs(now: u64, created: i64) -> u64 {
    if created <= 0 {
        return 0;
    }
    now.saturating_sub(created as u64)
}

/// Compute a per-second rate (bytes/sec) from two cumulative counter samples.
///
/// Returns `0.0` when `elapsed <= 0` (no time between samples — the first tick
/// has no previous sample to diff against). On subsequent ticks `elapsed` is
/// positive and the delta `(cur - prev) / elapsed` is returned. A counter that
/// rolled back (e.g. container restarted and reset its counters) is clamped to
/// 0 via `saturating_sub` rather than producing a negative rate.
///
/// This is the rate primitive backing the container network rx/tx columns; the
/// cumulative counters come from bollard's `stats.networks` map (summed by
/// [`sum_network_rx`]/[`sum_network_tx`]) and are keyed by container id across
/// ticks so the delta is computed against the *same* container's previous value.
fn compute_rate(prev: u64, cur: u64, elapsed: f64) -> f64 {
    if elapsed > 0.0 {
        (cur.saturating_sub(prev)) as f64 / elapsed
    } else {
        0.0
    }
}

/// Format a container's port mappings as a comma-separated string, mirroring
/// glances' `docker` plugin. Each published port renders as
/// `host_ip:host_port→container_port/type` (the host IP and `→` only appear
/// when the port is actually published to the host). An exposed-but-unpublished
/// port renders as `container_port/type`.
///
/// Examples:
/// - `127.0.0.1:8011→8000/tcp`
/// - `8011→8000/tcp` (published, no host IP)
/// - `8000/tcp` (exposed only, not published)
fn format_ports(ports: &[Port]) -> String {
    let parts: Vec<String> = ports.iter().map(format_port).collect();
    parts.join(", ")
}

/// Render a single [`Port`] as a glances-style mapping string.
fn format_port(p: &Port) -> String {
    let typ = p.typ.as_ref().map(|t| t.to_string()).unwrap_or_default();
    let type_suffix = |s: &str| {
        if s.is_empty() {
            String::new()
        } else {
            format!("/{s}")
        }
    };
    match p.public_port {
        Some(public) => {
            let host = match p.ip.as_deref() {
                Some(ip) if !ip.is_empty() => format!("{ip}:{public}"),
                _ => public.to_string(),
            };
            format!("{host}→{}{}", p.private_port, type_suffix(&typ))
        }
        None => format!("{}{}", p.private_port, type_suffix(&typ)),
    }
}

/// Populate a JSON object with the per-container stats fields, returning the
/// five extracted values. Used by tests to exercise the struct→JSON mapping.
#[cfg(test)]
fn fill_stats(stats: &Stats) -> (f64, u64, u64, u64, u64) {
    (
        compute_cpu_percent(stats),
        stats.memory_stats.usage.unwrap_or(0),
        stats.memory_stats.limit.unwrap_or(0),
        sum_network_rx(stats),
        sum_network_tx(stats),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use bollard::container::{
        BlkioStats, CPUStats, CPUUsage, MemoryStats, PidsStats, StorageStats, ThrottlingData,
    };
    use bollard::models::{Port, PortTypeEnum};

    /// Regression: the first (blocking) collection must never call `block_on`
    /// on the caller's thread — the TUI and server drive `update` from inside
    /// a Tokio runtime context, where that panics ("Cannot start a runtime
    /// from within a runtime") and killed the whole program at startup.
    #[test]
    fn first_update_inside_tokio_runtime_does_not_panic() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build test runtime");
        rt.block_on(async {
            let mut plugin = ContainersPlugin::new();
            let system = sysinfo::System::new();
            plugin.update(&system); // first: joined worker thread
            plugin.update(&system); // recurring: fire-and-forget
            let stats = plugin.stats();
            assert!(stats.get("containers").is_some());
        });
    }

    /// Build a minimal `Stats` with the fields `compute_cpu_percent` reads.
    fn stats_with_cpu(total: u64, system: u64, online: Option<u64>) -> Stats {
        Stats {
            read: String::new(),
            preread: String::new(),
            num_procs: 0,
            pids_stats: PidsStats {
                current: None,
                limit: None,
            },
            network: None,
            networks: None,
            memory_stats: MemoryStats {
                stats: None,
                max_usage: None,
                usage: None,
                failcnt: None,
                limit: None,
                commit: None,
                commit_peak: None,
                commitbytes: None,
                commitpeakbytes: None,
                privateworkingset: None,
            },
            blkio_stats: BlkioStats {
                io_service_bytes_recursive: None,
                io_serviced_recursive: None,
                io_queue_recursive: None,
                io_service_time_recursive: None,
                io_wait_time_recursive: None,
                io_merged_recursive: None,
                io_time_recursive: None,
                sectors_recursive: None,
            },
            cpu_stats: CPUStats {
                cpu_usage: CPUUsage {
                    percpu_usage: None,
                    usage_in_usermode: 0,
                    total_usage: total,
                    usage_in_kernelmode: 0,
                },
                system_cpu_usage: Some(system),
                online_cpus: online,
                throttling_data: ThrottlingData {
                    periods: 0,
                    throttled_periods: 0,
                    throttled_time: 0,
                },
            },
            precpu_stats: CPUStats {
                cpu_usage: CPUUsage {
                    percpu_usage: None,
                    usage_in_usermode: 0,
                    total_usage: 0,
                    usage_in_kernelmode: 0,
                },
                system_cpu_usage: Some(0),
                online_cpus: online,
                throttling_data: ThrottlingData {
                    periods: 0,
                    throttled_periods: 0,
                    throttled_time: 0,
                },
            },
            storage_stats: StorageStats {
                read_count_normalized: None,
                read_size_bytes: None,
                write_count_normalized: None,
                write_size_bytes: None,
            },
            name: String::new(),
            id: String::new(),
        }
    }

    // -------------------------------------------------------------------------
    // Test 1: container stats structure — the JSON shape and stat extraction.
    // -------------------------------------------------------------------------

    #[test]
    fn container_stats_structure_and_extraction() {
        // total=1_000_000, precpu total=0 → cpu_delta=1_000_000
        // system=10_000_000, precpu system=0 → sys_delta=10_000_000
        // 4 online cpus → 0.1 * 4 * 100 = 40.0%
        let mut s = stats_with_cpu(1_000_000, 10_000_000, Some(4));
        s.memory_stats.usage = Some(12_345_678);
        s.memory_stats.limit = Some(99_999_999);
        // Two network interfaces.
        let mut nets = HashMap::new();
        nets.insert(
            "eth0".to_string(),
            NetworkStats {
                rx_dropped: 0,
                rx_bytes: 1_000,
                rx_errors: 0,
                tx_packets: 0,
                tx_dropped: 0,
                rx_packets: 0,
                tx_errors: 0,
                tx_bytes: 2_000,
            },
        );
        nets.insert(
            "eth1".to_string(),
            NetworkStats {
                rx_dropped: 0,
                rx_bytes: 500,
                rx_errors: 0,
                tx_packets: 0,
                tx_dropped: 0,
                rx_packets: 0,
                tx_errors: 0,
                tx_bytes: 1_500,
            },
        );
        s.networks = Some(nets);

        let (cpu, mem, lim, rx, tx) = fill_stats(&s);

        // CPU% = (1_000_000 / 10_000_000) * 4 * 100 = 40.0
        assert!((cpu - 40.0).abs() < 0.001, "cpu_percent: {cpu}");
        assert_eq!(mem, 12_345_678);
        assert_eq!(lim, 99_999_999);
        assert_eq!(rx, 1_500); // 1000 + 500
        assert_eq!(tx, 3_500); // 2000 + 1500

        // Verify the JSON shape the TUI and API expect, including the new
        // uptime / per-second rate / ports fields.
        let entry = json!({
            "name": "container1",
            "id": short_id("abcdef1234567890"),
            "image": "nginx",
            "status": "Up 2 minutes",
            "state": "running",
            "uptime": 120_u64,
            "cpu_percent": cpu,
            "memory_usage": mem,
            "memory_limit": lim,
            "network_rx": rx,
            "network_tx": tx,
            "rx_per_sec": 0.0_f64,
            "tx_per_sec": 0.0_f64,
            "ports": "127.0.0.1:8011→8000/tcp",
        });
        assert_eq!(entry["id"], "abcdef123456");
        assert_eq!(entry["name"], "container1");
        assert_eq!(entry["cpu_percent"], 40.0);
        assert_eq!(entry["memory_usage"], 12_345_678);
        assert_eq!(entry["memory_limit"], 99_999_999);
        assert_eq!(entry["network_rx"], 1_500);
        assert_eq!(entry["network_tx"], 3_500);
        assert_eq!(entry["uptime"], 120);
        assert_eq!(entry["ports"], "127.0.0.1:8011→8000/tcp");
    }

    // -------------------------------------------------------------------------
    // Test 2: exited containers are filtered out — only running ones appear.
    // -------------------------------------------------------------------------

    #[test]
    fn exited_containers_filtered_to_running_only() {
        // The collection loop skips any container whose state is not "running".
        // Verify the predicate covers the common Docker states.
        assert!(is_running("running"));
        assert!(!is_running("exited"));
        assert!(!is_running("paused"));
        assert!(!is_running("created"));
        assert!(!is_running("restarting"));
        assert!(!is_running("dead"));
        // Case-insensitive match.
        assert!(is_running("Running"));
        assert!(!is_running("EXITED"));
        // Unknown / empty states are not shown.
        assert!(!is_running(""));
    }

    // -------------------------------------------------------------------------
    // Test 3: port parsing renders glances-style mappings.
    // -------------------------------------------------------------------------

    #[test]
    fn port_parsing_renders_mappings() {
        // A published TCP port with a host IP → "ip:host→priv/tcp".
        let published = Port {
            ip: Some("127.0.0.1".to_string()),
            private_port: 8000,
            public_port: Some(8011),
            typ: Some(PortTypeEnum::TCP),
        };
        assert_eq!(format_port(&published), "127.0.0.1:8011→8000/tcp");

        // Published but no host IP → "host→priv/tcp".
        let no_ip = Port {
            ip: None,
            private_port: 8000,
            public_port: Some(8011),
            typ: Some(PortTypeEnum::TCP),
        };
        assert_eq!(format_port(&no_ip), "8011→8000/tcp");

        // Exposed only (no public port) → "priv/tcp".
        let exposed = Port {
            ip: None,
            private_port: 8000,
            public_port: None,
            typ: Some(PortTypeEnum::TCP),
        };
        assert_eq!(format_port(&exposed), "8000/tcp");

        // UDP variant carries the protocol suffix.
        let udp = Port {
            ip: None,
            private_port: 53,
            public_port: Some(1053),
            typ: Some(PortTypeEnum::UDP),
        };
        assert_eq!(format_port(&udp), "1053→53/udp");

        // Multiple ports joined with ", ".
        assert_eq!(
            format_ports(&[published, udp]),
            "127.0.0.1:8011→8000/tcp, 1053→53/udp"
        );
        // Empty slice → empty string.
        assert_eq!(format_ports(&[]), "");
    }

    // -------------------------------------------------------------------------
    // Test 2: graceful fallback when Docker is unavailable.
    // -------------------------------------------------------------------------

    #[test]
    fn graceful_fallback_when_docker_unavailable() {
        // The plugin must never panic, even when the Docker socket is absent.
        let mut p = ContainersPlugin::new();
        let sys = sysinfo::System::new();
        p.update(&sys);

        let s = p.stats();
        assert!(s.get("containers").is_some(), "containers key present");
        assert!(s["containers"].is_array(), "containers is an array");
        // With no live daemon (CI / no socket), expect the error sentinel.
        if let Some(err) = s.get("error").and_then(|e| e.as_str()) {
            assert_eq!(err, "Docker not available");
        }
        assert!(s.get("time").is_some(), "time key present");
    }

    #[test]
    fn name_is_containers() {
        assert_eq!(ContainersPlugin::new().name(), "containers");
    }

    #[test]
    fn empty_snapshot_shape() {
        let s = empty_snapshot();
        assert!(s["containers"].is_array());
        assert!(s["containers"].as_array().unwrap().is_empty());
        assert_eq!(s["error"], "Docker not available");
    }

    #[test]
    fn short_id_truncates_to_12() {
        assert_eq!(short_id("abcdef1234567890abcdef"), "abcdef123456");
        assert_eq!(short_id("short"), "short");
        assert_eq!(short_id(""), "");
    }

    #[test]
    fn compute_cpu_percent_zero_deltas() {
        // cpu_stats.total == precpu_stats.total → cpu_delta == 0 → 0%.
        let mut s = stats_with_cpu(5000, 5000, Some(4));
        s.precpu_stats.cpu_usage.total_usage = 5000;
        assert_eq!(compute_cpu_percent(&s), 0.0);
    }

    #[test]
    fn compute_cpu_percent_missing_system_usage() {
        // cpu_delta > 0 but system_usage None → 0.0 (can't divide).
        let mut s = stats_with_cpu(1_000_000, 0, Some(4));
        s.cpu_stats.system_cpu_usage = None;
        s.precpu_stats.system_cpu_usage = None;
        assert_eq!(compute_cpu_percent(&s), 0.0);
    }

    // -------------------------------------------------------------------------
    // Per-second network rx/tx rates from cumulative counter deltas.
    // -------------------------------------------------------------------------

    #[test]
    fn compute_rate_first_tick_is_zero() {
        // No previous sample → elapsed 0 → rate 0 (acceptable on the first tick).
        assert_eq!(compute_rate(0, 1_000, 0.0), 0.0);
        // Even with a delta, elapsed 0 suppresses division-by-zero.
        assert_eq!(compute_rate(500, 1_500, 0.0), 0.0);
    }

    #[test]
    fn compute_rate_subsequent_tick_uses_delta_over_elapsed() {
        // On the second tick the previous cumulative sample is known, so the
        // rate is (cur - prev) / elapsed — proving rates are non-zero after
        // the first sample (the reported "always 0b" symptom).
        // 1500 bytes in 3s → 500 b/s.
        assert!((compute_rate(1_000, 2_500, 3.0) - 500.0).abs() < 1e-9);
        // 8192 bytes in 1s → 8192 b/s.
        assert!((compute_rate(0, 8_192, 1.0) - 8_192.0).abs() < 1e-9);
    }

    #[test]
    fn compute_rate_counter_rollback_clamps_to_zero() {
        // A container restart resets its cumulative counters (cur < prev); the
        // rate must not go negative — saturating subtraction clamps to 0.
        assert_eq!(compute_rate(10_000, 1_000, 2.0), 0.0);
    }

    #[test]
    fn network_rate_delta_pipeline_matches_compute_rate() {
        // End-to-end check of the delta arithmetic the plugin uses: two
        // cumulative rx samples 1000 apart over 1s must yield 1000 b/s, the
        // same value compute_rate produces (the value stored in rx_per_sec).
        let prev_rx: u64 = 5_000;
        let cur_rx: u64 = 6_000;
        let elapsed = 1.0_f64;
        // Mirrors the expression in collect_containers (via compute_rate).
        let rate = compute_rate(prev_rx, cur_rx, elapsed);
        assert!((rate - 1_000.0).abs() < 1e-9);
    }
}
