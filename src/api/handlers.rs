//! Route handlers for the v4 REST API.
//!
//! Every handler reads from the shared snapshot
//! ([`crate::api::SharedSnapshot`]) via axum's [`State`] extractor. Reads take
//! a read lock on the `RwLock`, so concurrent requests don't contend with each
//! other (only with the single background writer, and only briefly).
//!
//! Missing plugins or fields respond `404 Not Found` (matching glances, which
//! returns a 404-ish payload for unknown plugins). The reserved routes
//! (`all`, `plugins`, `config`, `version`) are static segments in the router,
//! so they always win over the `{plugin}` capture.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use serde_json::{Value, json};

use crate::api::SharedSnapshot;
use crate::api::extract_plugin_names;
use crate::api::{FleetSlot, SharedFleetHistory, SharedHistory, summarize_host};

/// The aggregate snapshot for the current sample (`GET /api/4/all`).
///
/// Returns a clone of the latest snapshot. If the snapshot is `null` (no sample
/// has landed yet — only possible if a request beats the very first collect),
/// responds `503 Service Unavailable` instead.
pub async fn get_all(
    State(snapshot): State<SharedSnapshot>,
    axum::extract::Query(query): axum::extract::Query<AllQuery>,
    detail: Option<axum::Extension<crate::api::DetailRequests>>,
) -> Response {
    let guard = snapshot.read().await;
    if guard.is_null() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "no snapshot available yet" })),
        )
            .into_response();
    }
    let mut snap = guard.clone();
    drop(guard);

    // `?detail=<pid>[,<pid>…]` — the rows this client has expanded. Collection
    // skips the per-row `/proc/<pid>/task` walk unless something asks, so the
    // ask both registers for the next tick (which brings per-thread CPU%) and
    // gets a tree spliced in right now, so the row is never empty.
    let wanted = query.detail_pids();
    if !wanted.is_empty()
        && let Some(axum::Extension(requests)) = detail
    {
        let now = crate::api::now_epoch_secs();
        if let Ok(mut map) = requests.lock() {
            for pid in &wanted {
                map.insert(*pid, now);
            }
        }
        // The splice walks `/proc/<pid>/task` for each requested row —
        // synchronous filesystem I/O, on a process that may have thousands of
        // threads, inside an async handler. Doing that on the executor thread
        // stalls every other request sharing it, including the ones that only
        // wanted a cheap snapshot read. `spawn_blocking` moves it to the pool
        // that exists for exactly this.
        //
        // The join fails only if the closure panicked or the runtime is
        // shutting down. Say so, rather than serving `null` — that is this
        // endpoint's "no sample yet" signal, and a client cannot tell a server
        // that has not started from one that just broke.
        match tokio::task::spawn_blocking(move || {
            crate::plugins::processes::splice_thread_detail(&mut snap, &wanted);
            snap
        })
        .await
        {
            Ok(spliced) => return Json(spliced).into_response(),
            Err(e) => {
                tracing::warn!("thread detail splice failed: {e}");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": "thread detail collection failed" })),
                )
                    .into_response();
            }
        }
    }
    Json(snap).into_response()
}

/// Query string of `GET /api/4/all`.
#[derive(Debug, Default, serde::Deserialize)]
pub struct AllQuery {
    /// Comma-separated PIDs to include thread detail for.
    #[serde(default)]
    pub detail: Option<String>,
}

impl AllQuery {
    fn detail_pids(&self) -> Vec<u32> {
        /// Most rows a client can ask for thread detail on in one request.
        ///
        /// Bounded because this is the one place a request makes the server
        /// do open-ended work *and* hold memory: every PID is inserted into
        /// the shared request map and kept for the TTL, and each one is
        /// compared against every row of the process list. Unbounded, a single
        /// request with a large list is a cheap way to make the server
        /// allocate — and server mode may be running without a token. No real
        /// client needs more: a person expands a handful of rows, and the TUI
        /// sends only what it has open.
        const MAX_DETAIL_PIDS: usize = 64;

        self.detail
            .as_deref()
            .unwrap_or("")
            .split(',')
            .filter_map(|s| s.trim().parse::<u32>().ok())
            .take(MAX_DETAIL_PIDS)
            .collect()
    }
}

/// Names of every registered plugin, sorted (`GET /api/4/plugins`).
pub async fn get_plugins(State(snapshot): State<SharedSnapshot>) -> Json<Value> {
    let guard = snapshot.read().await;
    let names = extract_plugin_names(&guard);
    Json(json!({ "plugins": names }))
}

/// Basic server configuration (`GET /api/4/config`).
pub async fn get_config(State(snapshot): State<SharedSnapshot>) -> Json<Value> {
    let guard = snapshot.read().await;
    let plugins = extract_plugin_names(&guard);
    Json(json!({
        "server": "ferrisight",
        "version": env!("CARGO_PKG_VERSION"),
        "plugins": plugins,
        "plugins_count": plugins.len(),
        // Capability flags the web console reads at startup.
        "fleet": crate::api::FLEET_ENABLED.load(std::sync::atomic::Ordering::Relaxed),
    }))
}

/// Version info (`GET /api/4/version`).
pub async fn get_version() -> Json<Value> {
    Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "name": "ferrisight",
        "server": "ferrisight",
    }))
}

/// Stats for a single plugin (`GET /api/4/{plugin}`).
///
/// `404 Not Found` when the plugin name isn't in the current snapshot.
pub async fn get_plugin(
    State(snapshot): State<SharedSnapshot>,
    Path(plugin): Path<String>,
) -> Response {
    let guard = snapshot.read().await;
    // glances serves the process list at `/api/4/processlist` as a bare
    // array; our processes plugin registers as `processcount` with the list
    // nested under `processes`. Alias it for glances-API compatibility.
    if plugin == "processlist" {
        let list = guard
            .get("processcount")
            .and_then(|p| p.get("processes"))
            .cloned()
            .unwrap_or_else(|| json!([]));
        return Json(list).into_response();
    }
    match guard.get(&plugin) {
        Some(value) => Json(value.clone()).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("unknown plugin: {plugin}") })),
        )
            .into_response(),
    }
}

/// A single field within a plugin's stats (`GET /api/4/{plugin}/{field}`).
///
/// The `field` path segment indexes into the plugin's JSON object by key.
/// `404 Not Found` when either the plugin or the field is absent.
pub async fn get_plugin_field(
    State(snapshot): State<SharedSnapshot>,
    Path((plugin, field)): Path<(String, String)>,
) -> Response {
    let guard = snapshot.read().await;
    match guard.get(&plugin).and_then(|p| p.get(&field)) {
        Some(value) => Json(value.clone()).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({
                "error": format!("unknown plugin/field: {plugin}/{field}")
            })),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Pure helper check: extracting a plugin's field from a sample snapshot
    /// returns the right value, and a missing field yields `None` (which the
    /// handler maps to 404).
    #[test]
    fn plugin_field_extraction() {
        let snap = json!({
            "cpu": { "total": 5.2, "user": 0.1 },
            "mem": { "used": 1024 }
        });

        assert_eq!(
            snap.get("cpu").and_then(|c| c.get("total")),
            Some(&json!(5.2))
        );
        assert_eq!(
            snap.get("mem").and_then(|m| m.get("used")),
            Some(&json!(1024))
        );
        assert!(snap.get("cpu").and_then(|c| c.get("missing")).is_none());
        assert!(snap.get("gpu").is_none());
    }

    /// `get_version` is stateless; its payload should carry the crate version
    /// compiled into the binary.
    #[tokio::test]
    async fn get_version_carries_pkg_version() {
        let resp = get_version().await.into_response();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body");
        let value: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(value["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(value["server"], "ferrisight");
    }

    /// A client cannot make the server hold arbitrary memory by asking about
    /// arbitrarily many processes.
    #[test]
    fn the_detail_list_is_bounded() {
        let many: Vec<String> = (1..=5000).map(|n| n.to_string()).collect();
        let q = AllQuery {
            detail: Some(many.join(",")),
        };
        let pids = q.detail_pids();
        assert!(
            pids.len() <= 64,
            "a request asked for {} pids; the server must cap it",
            pids.len()
        );
        // An ordinary request is untouched.
        let normal = AllQuery {
            detail: Some("42,1337".to_string()),
        };
        assert_eq!(normal.detail_pids(), vec![42, 1337]);
        // Garbage in the list is skipped rather than fatal.
        let messy = AllQuery {
            detail: Some("42,,notapid,-1, 7 ".to_string()),
        };
        assert_eq!(messy.detail_pids(), vec![42, 7]);
    }

    /// `?detail=<pid>` fills that row's thread tree and nothing else's — the
    /// server has no viewport of its own, so an unasked-for row must stay
    /// empty (that is what makes a polled server cheap).
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn detail_query_fills_only_the_requested_row() {
        use std::sync::Arc;

        use axum::body::Body;
        use http::Request;
        use http_body_util::BodyExt;
        use tokio::sync::RwLock;
        use tower::ServiceExt;

        let me = std::process::id();
        let snapshot: SharedSnapshot = Arc::new(RwLock::new(json!({
            "processcount": { "processes": [
                { "pid": me.to_string(), "memory": 4096, "threads": [] },
                { "pid": "1", "memory": 4096, "threads": [] },
            ] }
        })));
        let requests: crate::api::DetailRequests =
            Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let app = crate::api::build_router(snapshot).layer(axum::Extension(Arc::clone(&requests)));

        let get = |app: axum::Router, uri: String| async move {
            let resp = app
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            serde_json::from_slice::<Value>(&bytes).unwrap()
        };

        let plain = get(app.clone(), "/api/4/all".to_string()).await;
        let rows = plain["processcount"]["processes"].as_array().unwrap();
        assert!(
            rows.iter()
                .all(|r| r["threads"].as_array().unwrap().is_empty()),
            "no client asked, so no row should carry a thread tree"
        );

        let asked = get(app, format!("/api/4/all?detail={me}")).await;
        let rows = asked["processcount"]["processes"].as_array().unwrap();
        let mine = &rows[0];
        assert!(
            !mine["threads"].as_array().unwrap().is_empty(),
            "the requested row must come back with its threads"
        );
        assert!(
            rows[1]["threads"].as_array().unwrap().is_empty(),
            "a row nobody asked about must stay empty"
        );
        // …and the ask is registered, so the next collection tick fills the
        // row in properly (with real per-thread CPU%).
        assert!(
            requests.lock().unwrap().contains_key(&me),
            "the request should be recorded for the collector"
        );
    }

    /// The router against a fixed snapshot: status codes and bodies of `/all`, a
    /// plugin, a missing plugin, `/plugins` and `/version`.
    #[tokio::test]
    async fn router_serves_all_and_plugin_routes() {
        use std::sync::Arc;

        use axum::Router;
        use axum::body::Body;
        use http::Request;
        use http_body_util::BodyExt;
        use tokio::sync::RwLock;
        use tower::ServiceExt;

        let snapshot: SharedSnapshot = Arc::new(RwLock::new(json!({
            "cpu": { "total": 5.2, "user": 0.1 },
            "mem": { "used": 1024 }
        })));
        let app = crate::api::build_router(snapshot);

        async fn req_json(app: Router, target: &str) -> (StatusCode, Value) {
            let resp = app
                .oneshot(Request::builder().uri(target).body(Body::empty()).unwrap())
                .await
                .unwrap();
            let status = resp.status();
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            let value: Value = serde_json::from_slice(&bytes).unwrap();
            (status, value)
        }

        let app1 = app.clone();
        let (status, body) = req_json(app1, "/api/4/all").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["cpu"]["total"], 5.2);
        assert_eq!(body["mem"]["used"], 1024);

        let app2 = app.clone();
        let (status, body) = req_json(app2, "/api/4/cpu").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["total"], 5.2);

        let app3 = app.clone();
        let (status, _body) = req_json(app3, "/api/4/gpu").await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let app4 = app.clone();
        let (status, body) = req_json(app4, "/api/4/plugins").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["plugins"], json!(["cpu", "mem"]));

        let app5 = app.clone();
        let (status, body) = req_json(app5, "/api/4/cpu/total").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, 5.2);

        let app6 = app;
        let (status, body) = req_json(app6, "/api/4/version").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
    }
}

/// `GET /metrics` — Prometheus text exposition (version 0.0.4) of the
/// snapshot's stable numeric metrics.
///
/// Metric names are `ferrisight_<dotted path with separators mapped to _>`.
/// Paths containing purely-numeric segments (array indices — per-process
/// rows, per-interface rows, the alert log) are excluded: their indices shift
/// between scrapes and would spray unstable series at the TSDB. The stable
/// alert gauges (`ferrisight_alerts_active`, `ferrisight_alerts_ongoing_cpu`)
/// flow, as do all plugin scalars (cpu/mem/load/psi/uptime/…).
pub async fn get_metrics(State(snapshot): State<SharedSnapshot>) -> Response {
    let snap = snapshot.read().await;
    let body = render_prometheus(&snap);
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4",
        )],
        body,
    )
        .into_response()
}

/// Render the snapshot as Prometheus text format (pure; unit-tested).
pub(crate) fn render_prometheus(snapshot: &serde_json::Value) -> String {
    let mut out = String::new();
    for (path, value) in crate::outputs::flatten(snapshot) {
        // Only numeric leaves, only stable (non-array-indexed) paths.
        let Some(num) = value.as_f64() else { continue };
        if path
            .split('.')
            .any(|seg| seg.chars().all(|c| c.is_ascii_digit()))
        {
            continue;
        }
        let name: String = path
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '_'
                }
            })
            .collect();
        out.push_str(&format!("# TYPE ferrisight_{name} gauge\n"));
        out.push_str(&format!("ferrisight_{name} {num}\n"));
    }
    out
}

#[cfg(test)]
mod prometheus_tests {
    use super::*;

    #[test]
    fn render_prometheus_emits_stable_numeric_gauges_only() {
        let snap = json!({
            "cpu": { "total": 3.4, "cpucore": 32 },
            "mem": { "percent": 12.5 },
            "system": { "hostname": "box" },              // string → skipped
            "alerts": {
                "active": 1,
                "ongoing": { "io stall": 22.0 },
                "log": [ { "peak": 96.0 } ],               // indexed → skipped
            },
            "processcount": { "processes": [ { "cpu_percent": 50.0 } ] },
        });
        let text = render_prometheus(&snap);
        assert!(text.contains("ferrisight_cpu_total 3.4"), "{text}");
        assert!(text.contains("ferrisight_cpu_cpucore 32"), "{text}");
        assert!(text.contains("ferrisight_mem_percent 12.5"));
        assert!(text.contains("ferrisight_alerts_active 1"));
        // Spaces in metric names sanitize to underscores.
        assert!(text.contains("ferrisight_alerts_ongoing_io_stall 22"));
        // Unstable, array-indexed paths never become series.
        assert!(!text.contains("log"), "indexed alert log excluded: {text}");
        assert!(!text.contains("processes"), "indexed process rows excluded");
        // Strings are not gauges.
        assert!(!text.contains("hostname"));
        // Every series carries a TYPE line.
        assert!(text.contains("# TYPE ferrisight_cpu_total gauge"));
    }
}

/// `GET /api/4/fleet` — per-host summaries: the serving machine first
/// (summarized live from its own snapshot), then every polled target.
pub async fn get_fleet(
    axum::Extension(snapshot): axum::Extension<SharedSnapshot>,
    axum::Extension(slot): axum::Extension<FleetSlot>,
) -> Response {
    let local = {
        let snap = snapshot.read().await;
        summarize_host("local", Some(&snap), true)
    };
    let mut hosts = vec![local];
    hosts.extend(
        slot.lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned(),
    );
    // This response is composed here rather than collected, so it does not
    // pass through the snapshot's redaction and has to ask for its own.
    crate::redact::apply_fleet(&mut hosts);
    Json(json!({ "hosts": hosts })).into_response()
}

/// `GET /fleet` — the embedded fleet dashboard page (polls `/api/4/fleet`).
/// The shared chart engine (`GET /chart.js`).
///
/// An explicit route, not a `ServeDir` hit: without one, a release binary
/// deployed away from the source tree would fall through to the web-UI
/// fallback and answer with `index.html`, so every page would silently load
/// HTML where it expected JavaScript.
pub async fn get_chart_js() -> Response {
    (
        [
            (
                axum::http::header::CONTENT_TYPE,
                "application/javascript; charset=utf-8",
            ),
            (axum::http::header::CACHE_CONTROL, "no-cache"),
        ],
        crate::api::static_assets::CHART_JS,
    )
        .into_response()
}

/// The fleet comparison page (`GET /fleet`).
pub async fn get_fleet_page() -> Response {
    (
        [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
        crate::api::static_assets::FLEET_HTML,
    )
        .into_response()
}

/// Query for the history endpoints: `?range=3600&points=400&cores=1`.
#[derive(serde::Deserialize)]
pub struct HistoryQuery {
    /// Window in seconds, counting back from the newest sample. Omitted or
    /// `0` returns everything retained.
    #[serde(default)]
    pub range: Option<i64>,
    /// Maximum points returned per series (bucketed by peak). Default 600 —
    /// more than any chart needs at typical widths.
    #[serde(default)]
    pub points: Option<usize>,
    /// Include the per-core matrix for the heatmap view.
    #[serde(default)]
    pub cores: Option<u8>,
}

/// `GET /api/4/history` — recent local history, columnar.
///
/// This is what lets the built-in dashboards chart hours instead of "since
/// you opened the tab", with no external time-series database.
pub async fn get_history(
    axum::Extension(hist): axum::Extension<SharedHistory>,
    axum::extract::Query(q): axum::extract::Query<HistoryQuery>,
) -> Response {
    let points = q.points.unwrap_or(600).clamp(10, 5000);
    Json(hist.to_json(q.range, points, q.cores.unwrap_or(0) == 1)).into_response()
}

/// `GET /api/4/fleet/history` — per-host cpu/mem/load history.
pub async fn get_fleet_history(
    axum::Extension(hist): axum::Extension<SharedFleetHistory>,
    axum::extract::Query(q): axum::extract::Query<HistoryQuery>,
) -> Response {
    let points = q.points.unwrap_or(400).clamp(10, 5000);
    let mut out = hist.to_json(q.range, points);
    // Keyed by target address, which names a machine. The keys are rewritten
    // through the same aliases `/api/4/fleet` uses, so the comparison chart
    // can still join history to hosts.
    crate::redact::apply_fleet_history_keys(&mut out);
    Json(out).into_response()
}

/// `GET /fleet` on a host that is **not** a fleet hub.
///
/// Serving the console here (the web-UI fallback's behavior) read as "the
/// page just refreshed". This says what happened, bounces to the hub the
/// visitor came from when one is known, and shows how to enable a roster.
pub async fn get_no_fleet_page() -> Response {
    (
        [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
        crate::api::static_assets::NO_FLEET_HTML,
    )
        .into_response()
}
