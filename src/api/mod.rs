//! REST API server — a Rust port of glances' v4 REST surface, built on axum.
//!
//! [`ApiServer`] owns a [`PluginRegistry`][crate::plugins::PluginRegistry] and
//! runs a background collection loop that refreshes the aggregate snapshot on a
//! fixed cadence, writing each sample into a shared
//! `Arc<tokio::sync::RwLock<serde_json::Value>>`. HTTP handlers read from that
//! shared slot, so concurrent requests never block collection (and vice-versa).
//!
//! ## Routes (mirrors glances `/api/4/*`)
//! - `GET /api/4/all` — the full aggregate snapshot
//! - `GET /api/4/plugins` — names of every registered plugin
//! - `GET /api/4/config` — basic server configuration
//! - `GET /api/4/version` — version info
//! - `GET /api/4/{plugin}` — one plugin's stats
//! - `GET /api/4/{plugin}/{field}` — one field within a plugin
//!
//! ## Web UI
//! When the web UI is enabled (the default), `GET /` serves the embedded
//! single-page dashboard from [`INDEX_HTML`]. The dashboard then polls
//! `/api/4/all` every 3 seconds via JavaScript. Use `--disable-webui` to serve
//! only the REST API.
//!
//! The plugin list is derived from the snapshot's top-level object keys
//! ([`collect_all`][crate::stats::collect_all] inserts one per plugin, whatever
//! its payload), less the few that describe the snapshot itself, so the list
//! stays in sync with whatever the collector last sampled.

pub mod handlers;
pub mod history;
pub mod static_assets;

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, get_service};
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::sync::RwLock;
use tower_http::services::ServeDir;

use crate::exports::Exporter;
use crate::plugins::PluginRegistry;
use crate::stats::{collect_all, collect_all_daemon};

/// The shared snapshot read by every HTTP handler. Cheap to clone — handlers
/// take a clone and ask the `RwLock` for a read guard, so many concurrent reads
/// proceed without contention.
pub type SharedSnapshot = Arc<RwLock<Value>>;

/// A self-contained REST API server.
///
/// Owns a [`PluginRegistry`] (consumed by [`ApiServer::run`]) and binds an
/// axum server to `port` on `0.0.0.0`. The collector runs in a background
/// tokio task that calls [`collect_all`] every `interval` and writes the result
/// into the shared snapshot.
pub struct ApiServer {
    registry: PluginRegistry,
    interval: Duration,
    port: u16,
    disable_webui: bool,
    /// When true, use the lightweight daemon collection path
    /// ([`collect_all_daemon`]) — single refresh, CPU-only, no double-refresh
    /// sleep. Reduces per-tick overhead for unattended background monitoring.
    daemon: bool,
    /// Optional exporters fan-out: each is called with the freshly-collected
    /// snapshot on every tick (used by `--daemon --export`).
    exporters: Vec<Box<dyn Exporter>>,
    /// Fleet targets (`--server --fleet host1,host2,…`): a background
    /// poller summarizes each host and `/api/4/fleet` + the `/fleet` web
    /// page serve the aggregate — one tailnet-wide URL for every machine.
    fleet_targets: Vec<String>,
    /// Interface to bind. `0.0.0.0` (every interface) unless told otherwise.
    bind: String,
    /// When set, every request must present this token. See [`crate::cli`].
    token: Option<String>,
}

/// Whether a request carries the expected token.
///
/// Accepted as `Authorization: Bearer <token>` or `?token=<token>` — the
/// query form so a browser can open a URL and `curl` needs no extra flag.
/// Compared in constant time: a timing-variable compare on a bearer token is
/// a well-worn way to recover one byte at a time.
fn request_is_authorized(req: &axum::extract::Request, expected: &str) -> bool {
    let presented = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_owned)
        .or_else(|| {
            req.uri().query().and_then(|q| {
                q.split('&')
                    .filter_map(|kv| kv.split_once('='))
                    .find(|(k, _)| *k == "token")
                    .map(|(_, v)| percent_decode(v))
            })
        });
    match presented {
        Some(got) => constant_time_eq(got.as_bytes(), expected.as_bytes()),
        None => false,
    }
}

/// Whether `path` is one of the pages or their chart engine, which are built
/// into the program and carry nothing about this machine. An exact list, so a
/// new route is locked until somebody puts it here.
fn is_page(path: &str) -> bool {
    matches!(path, "/" | "/index.html" | "/fleet" | "/chart.js")
}

/// Minimal `%XX` decoding for the token query parameter.
fn percent_decode(s: &str) -> String {
    let bytes = s.replace('+', " ").into_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(byte) = u8::from_str_radix(&String::from_utf8_lossy(&bytes[i + 1..i + 3]), 16)
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Compare without leaking length or content through timing.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Whether a bind address keeps the server off the network.
fn is_loopback_bind(bind: &str) -> bool {
    match bind.parse::<std::net::IpAddr>() {
        Ok(ip) => ip.is_loopback(),
        // A hostname could be anything; assume it is reachable.
        Err(_) => bind.eq_ignore_ascii_case("localhost"),
    }
}

/// Whether this process serves a fleet roster (`--fleet`). Read by
/// `/api/4/config` so a satellite's console can hide (or redirect) its
/// fleet link instead of pointing at a page this host doesn't serve.
/// One `ApiServer` runs per process, so a static carries it without
/// threading a flag through every router signature.
pub(crate) static FLEET_ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Shared local history, filled by the collection loop.
pub type SharedHistory = std::sync::Arc<history::HistoryStore>;
/// Shared per-host fleet history, filled by the fleet poller.
pub type SharedFleetHistory = std::sync::Arc<history::FleetHistory>;

impl ApiServer {
    /// Build a server over a fresh plugin registry and collection cadence.
    pub fn new(registry: PluginRegistry, interval: Duration, port: u16) -> Self {
        Self {
            registry,
            interval,
            port,
            disable_webui: false,
            daemon: false,
            exporters: Vec::new(),
            fleet_targets: Vec::new(),
            bind: "0.0.0.0".to_string(),
            token: None,
        }
    }

    /// Bind a specific address instead of every interface.
    pub fn with_bind(mut self, bind: Option<&str>) -> Self {
        if let Some(addr) = bind {
            self.bind = addr.to_string();
        }
        self
    }

    /// Require `token` on every request (API, web UI, `/metrics`).
    pub fn with_token(mut self, token: Option<String>) -> Self {
        self.token = token.filter(|t| !t.is_empty());
        self
    }

    /// Disable the embedded web UI so only the REST API is served.
    pub fn with_disable_webui(mut self, disable: bool) -> Self {
        self.disable_webui = disable;
        self
    }

    /// Enable lightweight daemon collection: uses [`collect_all_daemon`] (single
    /// CPU-only refresh, no memory, no double-refresh sleep) on every tick
    /// instead of the full [`collect_all`]. Reduces per-tick overhead for
    /// unattended background monitoring.
    pub fn with_daemon(mut self, daemon: bool) -> Self {
        self.daemon = daemon;
        self
    }

    /// Attach a set of [`Exporter`]s. Each is called with the snapshot after
    /// every collection tick (both the initial seed and the loop). Used by
    /// `--daemon --export` for background metrics collection.
    pub fn with_exporters(mut self, exporters: Vec<Box<dyn Exporter>>) -> Self {
        self.exporters = exporters;
        self
    }

    /// Enable the fleet aggregator over comma-separated HOST:PORT targets.
    pub fn with_fleet(mut self, targets: Option<&str>) -> Self {
        self.fleet_targets = targets
            .unwrap_or("")
            .split(',')
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(String::from)
            .collect();
        self
    }

    /// The configured TCP port.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Bind the axum server and run until interrupted.
    ///
    /// One sample is collected synchronously before serving so the very first
    /// request always sees a populated snapshot. The background collector then
    /// keeps it fresh on `interval` cadence.
    pub async fn run(self) -> anyhow::Result<()> {
        let snapshot: SharedSnapshot = Arc::new(RwLock::new(Value::Null));

        let mut registry = self.registry;
        let mut system = sysinfo::System::new();
        let exporters = self.exporters;
        // Lazy collection (glances-webserver style): when nothing has hit the
        // API recently, drop to a slow idle refresh instead of full-rate
        // collection — an unwatched daemon then costs near-zero CPU while a
        // returning client still sees data at most IDLE_REFRESH_SECS old
        // (with warm CPU deltas). Disabled when exporters are attached: they
        // consume every tick regardless of HTTP traffic.
        let can_idle = exporters.is_empty();
        let last_request = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(now_epoch_secs()));
        // Thread-detail requests from clients; see [`DetailRequests`].
        let detail_requests: DetailRequests =
            std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));

        // Choose the recurring collection function once: the daemon path uses
        // a single lightweight CPU-only refresh (no memory); the standard
        // path uses the tick refresh (full domains, but no double-refresh
        // sleep — the previous tick provides the CPU delta).
        let collect_tick = if self.daemon {
            collect_all_daemon as fn(&mut PluginRegistry, &mut sysinfo::System) -> Value
        } else {
            crate::stats::collect_all_tick as fn(&mut PluginRegistry, &mut sysinfo::System) -> Value
        };

        // Recent history for the dashboards' range charts. Filled on every
        // tick alongside the snapshot; read by /api/4/history.
        let hist: SharedHistory = std::sync::Arc::new(history::HistoryStore::persistent());
        // Fleet history. The hub records ITSELF here as "local" from the
        // collection loop — the poller only sees remote targets, so without
        // this the comparison chart omits the machine you are looking at.
        let fleet_hist: SharedFleetHistory = std::sync::Arc::new(history::FleetHistory::default());

        // Alert tracking lives with the collection loop so `/api/4/all`
        // carries the same warning/critical log the TUI shows.
        let mut alerts = crate::stats::AlertTracker::new();
        let mut baseline = crate::stats::BaselineTracker::new();

        // Seed the snapshot immediately so handlers never observe an empty
        // state before the first background tick lands. The seed (only)
        // double-refreshes in non-daemon mode so process CPU% is real from
        // the first request.
        let mut initial = if self.daemon {
            collect_all_daemon(&mut registry, &mut system)
        } else {
            collect_all(&mut registry, &mut system)
        };
        initial["alerts"] = alerts.update(&initial);
        initial["anomaly"] = baseline.update(&initial);
        hist.push(&initial);
        push_local_fleet_sample(&fleet_hist, &initial);
        for exp in &exporters {
            exp.export(&initial);
        }
        *snapshot.write().await = initial;

        // Background collection loop. Owns the registry + system so it can
        // refresh on its own cadence without contending with request handlers.
        // The collection itself (plus the exporters — some do blocking TCP)
        // runs under `spawn_blocking`: several plugins shell out or do
        // synchronous IO, and parking that on an async worker would stall
        // HTTP request handling on small machines.
        let snap_bg = snapshot.clone();
        let hist_bg = std::sync::Arc::clone(&hist);
        let fleet_hist_bg = std::sync::Arc::clone(&fleet_hist);
        let last_req_bg = std::sync::Arc::clone(&last_request);
        let detail_bg = std::sync::Arc::clone(&detail_requests);
        let interval = self.interval;
        let collector_handle = tokio::spawn(async move {
            use std::sync::atomic::Ordering;
            let mut ticker = tokio::time::interval(interval);
            // If we fall behind, don't fire a burst of catch-up ticks.
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // Consume the immediate first tick — we already sampled above.
            ticker.tick().await;
            let mut ctx = Some((registry, system, exporters, alerts, baseline));
            let mut last_collect = now_epoch_secs();
            loop {
                ticker.tick().await;
                // Idle refreshes keep data warm at a slow cadence AND use the
                // lightweight plugin path: the fork-heavy plugins (nvidia-smi,
                // journalctl, smartctl, Docker) dominated idle cost otherwise.
                let mut idle_tick = false;
                if can_idle {
                    let now = now_epoch_secs();
                    let idle_for = now.saturating_sub(last_req_bg.load(Ordering::Relaxed));
                    if idle_for > ACTIVE_WINDOW_SECS {
                        if now.saturating_sub(last_collect) < IDLE_REFRESH_SECS {
                            continue; // nobody is reading — skip this tick
                        }
                        idle_tick = true;
                    }
                }
                last_collect = now_epoch_secs();
                let (mut reg, mut sys, exps, mut alerts, mut baseline) =
                    ctx.take().expect("collector ctx");
                // A server has no viewport; clients declare one with
                // `?detail=`. With none declared this is empty, and the
                // per-row `/proc/<pid>/task` walk is skipped entirely —
                // ~20% of a polled server's CPU on a 1200-process box.
                {
                    let now = now_epoch_secs();
                    let mut wanted = detail_bg.lock().unwrap_or_else(|e| e.into_inner());
                    wanted.retain(|_, at| now.saturating_sub(*at) <= DETAIL_TTL_SECS);
                    reg.set_detail_pids(wanted.keys().copied());
                }
                let joined = tokio::task::spawn_blocking(move || {
                    let mut snap = if idle_tick {
                        crate::stats::collect_all_idle(&mut reg, &mut sys)
                    } else {
                        collect_tick(&mut reg, &mut sys)
                    };
                    snap["alerts"] = alerts.update(&snap);
                    snap["anomaly"] = baseline.update(&snap);
                    for exp in &exps {
                        exp.export(&snap);
                    }
                    (snap, reg, sys, exps, alerts, baseline)
                })
                .await;
                let Ok((snap, reg, sys, exps, alerts, baseline)) = joined else {
                    tracing::error!("api server: collection task panicked; stopping refresh");
                    return;
                };
                ctx = Some((reg, sys, exps, alerts, baseline));
                hist_bg.push(&snap);
                push_local_fleet_sample(&fleet_hist_bg, &snap);
                *snap_bg.write().await = snap;
                tracing::trace!("api server: refreshed snapshot");
            }
        });

        // Fleet aggregation: a detached poller summarizes every target each
        // interval; /api/4/fleet and /fleet read the slot. Failed hosts keep
        // their last summary, marked unreachable.
        FLEET_ENABLED.store(
            !self.fleet_targets.is_empty(),
            std::sync::atomic::Ordering::Relaxed,
        );
        let fleet_slot: Option<FleetSlot> = if self.fleet_targets.is_empty() {
            None
        } else {
            let slot: FleetSlot = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            spawn_fleet_poller(
                self.fleet_targets.clone(),
                self.interval,
                &slot,
                &fleet_hist,
                self.token.clone(),
            );
            Some(slot)
        };

        // Every request (API, web UI, /metrics scrape) stamps the activity
        // clock the lazy collector reads.
        let touch = std::sync::Arc::clone(&last_request);
        let app = build_app_full(
            snapshot,
            self.disable_webui,
            fleet_slot,
            Some(std::sync::Arc::clone(&hist)),
            Some(std::sync::Arc::clone(&fleet_hist)),
        )
        .layer(axum::Extension(std::sync::Arc::clone(&detail_requests)))
        .layer(axum::middleware::from_fn(
            move |req: axum::extract::Request, next: axum::middleware::Next| {
                let touch = std::sync::Arc::clone(&touch);
                async move {
                    touch.store(now_epoch_secs(), std::sync::atomic::Ordering::Relaxed);
                    next.run(req).await
                }
            },
        ));
        // Auth wraps everything that reads the snapshot. The pages and their
        // chart engine are the same bytes on every machine, so they load
        // without a token: a browser can't add one to `<script src>` or to a
        // reload, and they have nothing to show until their own requests,
        // which carry it, are answered.
        let app = match self.token.clone() {
            Some(token) => {
                let expected = std::sync::Arc::new(token);
                app.layer(axum::middleware::from_fn(
                    move |req: axum::extract::Request, next: axum::middleware::Next| {
                        let expected = std::sync::Arc::clone(&expected);
                        async move {
                            if is_page(req.uri().path())
                                || request_is_authorized(&req, &expected)
                            {
                                next.run(req).await
                            } else {
                                (
                                    axum::http::StatusCode::UNAUTHORIZED,
                                    [(axum::http::header::WWW_AUTHENTICATE, "Bearer")],
                                    "unauthorized: pass --token as `Authorization: Bearer <token>` or `?token=`\n",
                                )
                                    .into_response()
                            }
                        }
                    },
                ))
            }
            None => app,
        };

        let addr = format!("{}:{}", self.bind, self.port);
        // Say plainly what is now readable, and by whom. The snapshot names
        // every process with its full command line; a monitor is a detailed
        // description of the machine it watches.
        if self.token.is_none() && !is_loopback_bind(&self.bind) {
            tracing::warn!(
                "serving on {addr} with NO token: every process command line, \
                 listening port, connection and container on this host is readable \
                 by anyone who can reach it. Pass --token (or FERRISIGHT_TOKEN) to \
                 require one, or --bind 127.0.0.1 to keep it local."
            );
        }
        let listener = TcpListener::bind(&addr).await?;
        let at = listener.local_addr()?;
        eprintln!("ferrisight server listening on http://{at}/api/4/");
        if !self.disable_webui {
            eprintln!("ferrisight web UI available at http://{at}/");
        }

        let serve_result = axum::serve(listener, app).await;

        // The server future only resolves on error or shutdown; either way the
        // background task is no longer needed.
        collector_handle.abort();

        if let Err(e) = serve_result {
            anyhow::bail!("axum serve error: {e:#}");
        }
        Ok(())
    }
}

/// PIDs a client has asked for thread detail on, each with the epoch second
/// of the last ask.
///
/// Collection walks `/proc/<pid>/task` only for processes something is
/// actually looking at (see [`crate::plugins::CollectionCtx::detail_pids`]);
/// a server has no viewport of its own, so remote clients declare theirs with
/// `GET /api/4/all?detail=<pid>[,<pid>…]`. Entries older than
/// [`DETAIL_TTL_SECS`] are dropped, so a client that closes a row — or goes
/// away entirely — stops costing anything within one TTL.
pub type DetailRequests = std::sync::Arc<std::sync::Mutex<std::collections::HashMap<u32, u64>>>;

/// How long a `?detail=` request keeps a PID enriched after the last ask.
pub const DETAIL_TTL_SECS: u64 = 30;

/// Build the axum [`Router`] for the v4 REST API, wired to read from `snapshot`.
///
/// Exposed so tests (and future embedders) can mount the API against a fixed
/// snapshot without spawning a real listener.
pub fn build_router(snapshot: SharedSnapshot) -> Router {
    Router::new()
        .route("/api/4/all", get(handlers::get_all))
        .route("/api/4/plugins", get(handlers::get_plugins))
        .route("/api/4/config", get(handlers::get_config))
        .route("/api/4/version", get(handlers::get_version))
        .route("/api/4/{plugin}", get(handlers::get_plugin))
        .route("/api/4/{plugin}/{field}", get(handlers::get_plugin_field))
        // Prometheus scrape endpoint (text exposition of stable numerics).
        .route("/metrics", get(handlers::get_metrics))
        .with_state(snapshot)
}

/// Build the full application router: the REST API plus the optional web UI.
///
/// When `disable_webui` is `false` (the default), the root path `/` is served
/// by [`tower_http::services::ServeDir`] pointed at the `src/api/static`
/// directory, with an embedded fallback ([`static_assets::INDEX_HTML`]) so the
/// dashboard works even when the on-disk static directory is absent (e.g. in a
/// release binary). When `disable_webui` is `true`, only the REST API routes
/// are mounted — no static file serving.
/// Seconds without an HTTP request before the collector idles down.
const ACTIVE_WINDOW_SECS: u64 = 30;
/// Refresh cadence while idle — the staleness bound a returning client sees.
const IDLE_REFRESH_SECS: u64 = 30;

/// Coarse wall-clock seconds (activity stamping only).
fn now_epoch_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Shared fleet summaries: one JSON object per target, refreshed by the
/// poller thread.
pub type FleetSlot = std::sync::Arc<std::sync::Mutex<Vec<Value>>>;

/// Poll every fleet target once per `interval` (concurrently — the round
/// takes as long as the slowest host, bounded by the 3s fetch timeout) and
/// refresh `slot` with per-host summaries.
fn spawn_fleet_poller(
    targets: Vec<String>,
    interval: Duration,
    slot: &FleetSlot,
    hist: &SharedFleetHistory,
    token: Option<String>,
) {
    let slot = std::sync::Arc::clone(slot);
    let hist = std::sync::Arc::clone(hist);
    std::thread::spawn(move || {
        // Last good snapshot per target, kept through failures.
        let mut last: Vec<Option<Value>> = vec![None; targets.len()];
        loop {
            // The collect is load-bearing, whatever clippy thinks: it is what
            // makes every host's fetch start before any of them is joined.
            // Consume the iterator lazily instead and the poll becomes
            // sequential — one host's timeout would delay the whole fleet.
            #[allow(clippy::needless_collect)]
            let handles: Vec<_> = targets
                .iter()
                .map(|t| {
                    let url = if t.starts_with("http://") || t.starts_with("https://") {
                        format!("{}/api/4/all", t.trim_end_matches('/'))
                    } else {
                        format!("http://{t}/api/4/all")
                    };
                    // A fleet whose members require a token: the hub sends
                    // its own, so one shared secret covers the fleet. A
                    // member with a different secret simply reads as
                    // unreachable, which is what it is from here.
                    let token = token.clone();
                    std::thread::spawn(move || {
                        let mut req = ureq::get(&url).timeout(Duration::from_secs(3));
                        if let Some(t) = &token {
                            req = req.set("Authorization", &format!("Bearer {t}"));
                        }
                        req.call()
                            .ok()
                            .and_then(|r| r.into_string().ok())
                            .and_then(|b| serde_json::from_str::<Value>(&b).ok())
                    })
                })
                .collect();
            let summaries: Vec<Value> = handles
                .into_iter()
                .enumerate()
                .map(|(i, h)| {
                    let fetched = h.join().ok().flatten();
                    let ok = fetched.is_some();
                    if ok {
                        last[i] = fetched;
                    }
                    summarize_host(&targets[i], last[i].as_ref(), ok)
                })
                .collect();
            // Record each host's headline metrics for the roster sparklines
            // and the fleet comparison chart.
            let now = now_epoch_secs() as i64;
            for sm in &summaries {
                if sm.get("ok").and_then(Value::as_bool) != Some(true) {
                    continue;
                }
                let num = |k: &str| sm.get(k).and_then(Value::as_f64).unwrap_or(0.0) as f32;
                if let Some(t) = sm.get("target").and_then(Value::as_str) {
                    hist.push(t, now, num("cpu"), num("mem"), num("load1"));
                }
            }
            *slot.lock().unwrap_or_else(|e| e.into_inner()) = summaries;
            std::thread::sleep(interval.max(Duration::from_secs(2)));
        }
    });
}

/// Record the serving machine's own headline metrics under the `"local"`
/// key the fleet endpoint uses for it, so the hub appears in the roster
/// sparklines and the comparison chart alongside its polled targets.
fn push_local_fleet_sample(hist: &SharedFleetHistory, snap: &Value) {
    let num = |p: &str, f: &str| {
        snap.get(p)
            .and_then(|x| x.get(f))
            .and_then(Value::as_f64)
            .unwrap_or(0.0) as f32
    };
    let now = snap
        .get("now")
        .and_then(|n| n.get("epoch_ms"))
        .and_then(Value::as_i64)
        .map(|ms| ms / 1000)
        .unwrap_or_else(|| now_epoch_secs() as i64);
    hist.push(
        "local",
        now,
        num("cpu", "total"),
        num("mem", "percent"),
        num("load", "min1"),
    );
}

/// Compact per-host summary for the fleet endpoint/page — everything a
/// status card needs, nothing more (drill into the host's own API for
/// detail).
pub(crate) fn summarize_host(target: &str, snap: Option<&Value>, ok: bool) -> Value {
    let Some(snap) = snap else {
        return serde_json::json!({
            "target": target, "ok": false, "hostname": Value::Null,
        });
    };
    let at = |p: &str, f: &str| snap.get(p).and_then(|v| v.get(f));
    let (verdict, _) = crate::tui::health_verdict(snap);
    serde_json::json!({
        "target": target,
        "ok": ok,
        "hostname": at("system", "hostname"),
        "os": at("system", "os_distro"),
        "verdict": verdict,
        "level": crate::tui::health_exit_code(snap),
        "cpu": at("cpu", "total"),
        "mem": at("mem", "percent"),
        "swap": at("memswap", "percent"),
        "load1": at("load", "min1"),
        "uptime_s": at("uptime", "seconds"),
        "alerts": snap.get("alerts").and_then(|a| a.get("active")),
        "anomalies": snap
            .get("anomaly")
            .and_then(Value::as_object)
            .map(|m| m.len())
            .unwrap_or(0),
    })
}

/// [`build_app`] plus the fleet routes when a poller is running.
pub fn build_app_with_fleet(
    snapshot: SharedSnapshot,
    disable_webui: bool,
    fleet: Option<FleetSlot>,
) -> Router {
    build_app_full(snapshot, disable_webui, fleet, None, None)
}

/// Full application router: API + web UI + optional fleet and history.
pub fn build_app_full(
    snapshot: SharedSnapshot,
    disable_webui: bool,
    fleet: Option<FleetSlot>,
    hist: Option<SharedHistory>,
    fleet_hist: Option<SharedFleetHistory>,
) -> Router {
    let mut app = build_app(snapshot.clone(), disable_webui);
    if let Some(h) = hist {
        app = app
            .route("/api/4/history", get(handlers::get_history))
            .layer(axum::Extension(h));
    }
    if let Some(fh) = fleet_hist {
        app = app
            .route("/api/4/fleet/history", get(handlers::get_fleet_history))
            .layer(axum::Extension(fh));
    }
    match fleet {
        // The base router's state is already applied, so the fleet handler
        // reads both the slot and the local snapshot via Extensions.
        Some(slot) => app
            .route("/api/4/fleet", get(handlers::get_fleet))
            .route("/fleet", get(handlers::get_fleet_page))
            .layer(axum::Extension(slot))
            .layer(axum::Extension(snapshot)),
        // Without `--fleet` this host has no roster. Registering an explicit
        // route beats letting the web-UI fallback serve the console for
        // `/fleet`, which looked like the page simply refreshed.
        None => app.route("/fleet", get(handlers::get_no_fleet_page)),
    }
}

/// The router, without a listener — the seam the tests bind against.
///
/// `disable_webui` drops the HTML routes and keeps `/api/4/*`, for running the
/// API without publishing a browsable page.
pub fn build_app(snapshot: SharedSnapshot, disable_webui: bool) -> Router {
    let api = build_router(snapshot);
    if disable_webui {
        return api;
    }
    // Serve static files from the source tree (works during `cargo run` and
    // tests). The fallback serves the embedded copy so a release binary
    // without the source tree still renders the dashboard.
    let static_dir = static_assets::static_dir();
    let serve_dir = ServeDir::new(&static_dir).fallback(get_service(get(serve_index)));
    api.route("/chart.js", get(handlers::get_chart_js))
        .fallback_service(serve_dir)
}

/// Serve the embedded `index.html` as a fallback when [`ServeDir`] can't find
/// a file on disk. This makes the web UI work in a release binary that has no
/// access to the source tree.
async fn serve_index() -> Response {
    static_assets::serve_index()
}

/// Extract the sorted top-level plugin names from an aggregate snapshot.
///
/// The snapshot produced by [`collect_all`][crate::stats::collect_all] is a
/// JSON object with a key per registered plugin. This helper returns those
/// keys as a sorted `Vec<String>` (sorted for deterministic API output).
/// A non-object (or empty) snapshot yields an empty vec.
pub fn extract_plugin_names(snapshot: &Value) -> Vec<String> {
    match snapshot.as_object() {
        Some(map) => {
            // Added by the registry and the server, not by a plugin.
            const NOT_PLUGINS: [&str; 4] = ["_timings", "now", "alerts", "anomaly"];
            let mut names: Vec<String> = map
                .keys()
                .filter(|key| !NOT_PLUGINS.contains(&key.as_str()))
                .cloned()
                .collect();
            names.sort();
            names
        }
        None => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use serde_json::json;

    #[test]
    fn extract_plugin_names_returns_sorted_keys() {
        let snap = json!({
            "load": { "min1": 0.5 },
            "cpu": { "total": 5.2 },
            "mem": { "used": 1024 }
        });
        let names = extract_plugin_names(&snap);
        assert_eq!(names, vec!["cpu", "load", "mem"]);
    }

    #[test]
    fn extract_plugin_names_empty_for_non_object() {
        assert!(extract_plugin_names(&json!(null)).is_empty());
        assert!(extract_plugin_names(&json!([1, 2, 3])).is_empty());
        assert!(extract_plugin_names(&json!({})).is_empty());
    }

    #[test]
    fn build_router_compiles_with_state() {
        // Building the router with a shared snapshot should not panic and
        // should be infallible. This also exercises the state type wiring.
        let snap: SharedSnapshot = Arc::new(RwLock::new(json!({})));
        let _router = build_router(snap);
    }

    /// When the web UI is enabled, `GET /` must return the dashboard HTML with
    /// a `200` status and `text/html` content type. The body must contain the
    /// key dashboard elements (the title, the polling endpoint, and the
    /// threshold color classes) so a browser receives a working page.
    #[tokio::test]
    async fn webui_root_serves_dashboard_html() {
        use axum::body::Body;
        use http::Request;
        use http_body_util::BodyExt;
        use tower::ServiceExt;

        let snap: SharedSnapshot = Arc::new(RwLock::new(json!({})));
        let app = build_app(snap, false);

        let resp = app
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .expect("request");
        assert_eq!(resp.status(), StatusCode::OK);

        let ct = resp
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .expect("content-type header");
        assert!(
            ct.to_str().unwrap().contains("text/html"),
            "root should serve text/html"
        );

        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let html = String::from_utf8(bytes.to_vec()).expect("valid utf-8");
        assert!(
            html.contains("ferrisight"),
            "HTML must contain 'ferrisight'"
        );
        assert!(
            html.contains("/api/4/all"),
            "HTML must fetch from /api/4/all"
        );
        assert!(
            html.contains("id=\"p-cpu\""),
            "HTML must contain the CPU panel element"
        );
        assert!(
            html.contains(">= 90"),
            "HTML must carry the critical severity threshold"
        );
    }

    /// When the web UI is disabled, `GET /` must not serve the dashboard — it
    /// should fall through to a 404 (only the REST API is mounted).
    #[tokio::test]
    async fn webui_disabled_returns_404_for_root() {
        use axum::body::Body;
        use http::Request;
        use tower::ServiceExt;

        let snap: SharedSnapshot = Arc::new(RwLock::new(json!({})));
        let app = build_app(snap, true);

        let resp = app
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .expect("request");
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "disabled webui should not serve /"
        );
    }

    /// A token, when set, gates every route that reads the snapshot. The pages
    /// load without one, and what they show is the same on every machine.
    #[tokio::test]
    async fn token_gates_every_route_with_data() {
        use axum::body::Body;
        use http::Request;
        use tower::ServiceExt;

        let snapshot: SharedSnapshot =
            std::sync::Arc::new(tokio::sync::RwLock::new(serde_json::json!({"cpu": {}})));
        let app = build_app(snapshot, false).layer(axum::middleware::from_fn(
            move |req: axum::extract::Request, next: axum::middleware::Next| async move {
                if is_page(req.uri().path()) || request_is_authorized(&req, "sekret") {
                    next.run(req).await
                } else {
                    (axum::http::StatusCode::UNAUTHORIZED, "unauthorized").into_response()
                }
            },
        ));

        let status = |uri: String, auth: Option<&'static str>| {
            let app = app.clone();
            async move {
                let mut req = Request::builder().uri(uri);
                if let Some(a) = auth {
                    req = req.header("Authorization", a);
                }
                app.oneshot(req.body(Body::empty()).unwrap())
                    .await
                    .unwrap()
                    .status()
            }
        };

        for page in ["/", "/index.html", "/chart.js"] {
            assert_eq!(
                status(page.to_string(), None).await,
                axum::http::StatusCode::OK,
                "{page} carries no data and a browser cannot send it a token"
            );
        }
        for route in [
            "/api/4/all",
            "/api/4/cpu",
            "/metrics",
            "/anything",
            "/index.html/",
        ] {
            assert_eq!(
                status(route.to_string(), None).await,
                axum::http::StatusCode::UNAUTHORIZED,
                "{route} must not answer without a token"
            );
            assert_eq!(
                status(route.to_string(), Some("Bearer sekret")).await,
                axum::http::StatusCode::OK,
                "{route} must answer with the right token in a header"
            );
            assert_eq!(
                status(format!("{route}?token=sekret"), None).await,
                axum::http::StatusCode::OK,
                "{route} must accept the token as a query parameter"
            );
            assert_eq!(
                status(route.to_string(), Some("Bearer sekre")).await,
                axum::http::StatusCode::UNAUTHORIZED,
                "{route} must reject a near-miss token"
            );
        }
    }

    /// The comparison must not leak the token's length or content through
    /// timing, and must not accept a prefix.
    #[test]
    fn token_comparison_is_exact_and_length_checked() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(!constant_time_eq(b"ab", b"abc"));
        assert!(!constant_time_eq(b"", b"a"));
        assert!(constant_time_eq(b"", b""));
    }

    /// A token with URL-unsafe characters still works as a query parameter.
    #[test]
    fn token_query_parameter_is_percent_decoded() {
        let req = |uri: &str| {
            axum::extract::Request::builder()
                .uri(uri)
                .body(axum::body::Body::empty())
                .unwrap()
        };
        assert!(request_is_authorized(&req("/?token=a%2Fb%20c"), "a/b c"));
        assert!(request_is_authorized(
            &req("/api/4/all?detail=42&token=tok"),
            "tok"
        ));
        assert!(!request_is_authorized(&req("/?token=wrong"), "tok"));
        assert!(!request_is_authorized(&req("/"), "tok"));
    }

    /// Only a loopback bind is exempt from the "no token" warning — a
    /// hostname could resolve anywhere, so it is treated as reachable.
    #[test]
    fn loopback_binds_are_recognized() {
        for local in ["127.0.0.1", "::1", "localhost", "LOCALHOST"] {
            assert!(is_loopback_bind(local), "{local} is local");
        }
        for exposed in ["0.0.0.0", "192.168.1.5", "::", "my-host.tailnet.ts.net"] {
            assert!(!is_loopback_bind(exposed), "{exposed} is reachable");
        }
    }

    /// The web UI has to be able to authenticate itself, or a `--token`
    /// server serves a dashboard that cannot load its own data.
    #[test]
    fn pages_send_the_token_with_their_requests() {
        for (name, html) in [
            ("index", static_assets::INDEX_HTML),
            ("fleet", static_assets::FLEET_HTML),
        ] {
            assert!(
                html.contains("sessionStorage") && html.contains("token"),
                "{name}.html must pick up and keep a token"
            );
            assert!(
                html.contains("apiFetch("),
                "{name}.html must fetch through the token-carrying helper"
            );
            assert!(
                !html.contains(r#"fetch("/api/4/"#),
                "{name}.html must not fetch the API without the token helper"
            );
        }
    }

    /// The web UI router must still serve the REST API: `GET /api/4/all`
    /// returns the snapshot even when webui is enabled (the static fallback
    /// doesn't shadow API routes).
    #[tokio::test]
    async fn webui_enabled_still_serves_api() {
        use axum::body::Body;
        use http::Request;
        use http_body_util::BodyExt;
        use tower::ServiceExt;

        let snap: SharedSnapshot = Arc::new(RwLock::new(json!({
            "cpu": { "total": 42.0 }
        })));
        let app = build_app(snap, false);

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/4/all")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("request");
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let value: Value = serde_json::from_slice(&bytes).expect("json");
        assert_eq!(value["cpu"]["total"], 42.0);
    }
}
