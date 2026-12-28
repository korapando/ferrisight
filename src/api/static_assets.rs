//! Embedded static web UI assets.
//!
//! The dashboard HTML is embedded into the binary at compile time via
//! [`include_str!`], so a release binary serves the web UI without needing the
//! source tree on disk. At dev/test time [`static_dir`] also resolves the
//! on-disk `src/api/static` directory so [`tower_http::services::ServeDir`] can
//! serve edits live.
//!
//! [`serve_index`] returns the embedded HTML as an HTTP response with the
//! correct `text/html` content type.

use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};

/// The embedded single-page dashboard HTML.
///
/// Compiled into the binary at build time — no runtime file dependency.
pub const INDEX_HTML: &str = include_str!("static/index.html");

/// The embedded `/fleet` dashboard: one card per host, refreshed from
/// `/api/4/fleet` every 3s. Self-contained (inline CSS/JS) so it serves
/// from the release binary with no static directory.
pub const FLEET_HTML: &str = include_str!("static/fleet.html");

/// The shared chart engine, served at `/chart.js` and used by both pages.
///
/// A separate file rather than inline script: the console and the fleet page
/// draw the same charts, and one copy means one place to fix them.
pub const CHART_JS: &str = include_str!("static/chart.js");

/// Served at `/fleet` by hosts started **without** `--fleet`: explains that
/// this machine is a member rather than the hub, and redirects to a known
/// hub when the visitor came from one.
pub const NO_FLEET_HTML: &str = include_str!("static/no-fleet.html");

/// Resolve the on-disk static directory: `CARGO_MANIFEST_DIR/src/api/static`.
///
/// This path exists during `cargo run` and `cargo test` (the source tree is
/// present), so [`ServeDir`][tower_http::services::ServeDir] can serve files
/// directly from disk. In a release binary deployed elsewhere, the path may
/// not exist; the embedded fallback ([`serve_index`]) handles that case.
pub fn static_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/api/static")
}

/// Serve the embedded `index.html` as an HTTP response.
///
/// Used both as a direct handler (for the root route fallback) and as the
/// `ServeDir` fallback service. Always returns `200 OK` with
/// `Content-Type: text/html; charset=utf-8`.
pub fn serve_index() -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        INDEX_HTML,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The chart engine has to reach the browser, and both pages have to
    /// ask for it. A page that loads no engine renders empty boxes where
    /// every chart should be — and the fallback would answer `/chart.js`
    /// with `index.html`, so the failure is silent HTML-in-a-script-tag.
    /// Strings that came from somewhere else must be escaped before they
    /// reach `innerHTML`.
    ///
    /// A monitoring UI displays text it does not control: process names and
    /// command lines from any local user, hostnames and verdicts from remote
    /// fleet members. A process named `<img src=x onerror=…>` rendering
    /// unescaped in an operator's browser is stored XSS with an unusually easy
    /// delivery mechanism — you just start a process.
    #[test]
    fn untrusted_strings_are_escaped_before_they_reach_the_dom() {
        let untrusted = [
            ("index", INDEX_HTML, "p.cmdline"),
            ("index", INDEX_HTML, "p.cmd_basename"),
            ("index", INDEX_HTML, "c.name"),
            ("index", INDEX_HTML, "s.label"),
            ("index", INDEX_HTML, "f.mount_point"),
            ("index", INDEX_HTML, "a.culprit"),
            ("index", INDEX_HTML, "a.metric"),
            ("index", INDEX_HTML, "i.interface_name"),
            ("fleet", FLEET_HTML, "h.hostname"),
            ("fleet", FLEET_HTML, "h.target"),
            ("fleet", FLEET_HTML, "h.verdict"),
        ];
        for (page, html, field) in untrusted {
            let bare = format!("${{{field}");
            // A heuristic, and worth naming as one: it flags a line that
            // builds markup from the field without escaping it anywhere on
            // that line. It will not catch a line that escapes one occurrence
            // and leaks another — but it does catch the realistic mistake,
            // which is reaching for a new field and forgetting esc() exists.
            // Non-markup uses (a search haystack passed to `.includes()`, a
            // conditional that guards an escaped body) are correctly ignored.
            let escaped = format!("esc({field}");
            for (n, line) in html.lines().enumerate() {
                if line.contains(&bare) && line.contains('<') && !line.contains(&escaped) {
                    panic!(
                        "{page}.html:{} interpolates {field} into markup without esc():\n  {}",
                        n + 1,
                        line.trim()
                    );
                }
            }
        }
    }

    /// Attribute context needs escaping too, and it is easy to forget because
    /// the value looks like a URL rather than like markup.
    #[test]
    fn attributes_built_from_host_data_are_escaped() {
        assert!(
            FLEET_HTML.contains("data-href=\"${esc(hostHref(h))}\""),
            "the drill-down URL must be escaped where it lands in an attribute"
        );
        assert!(
            !FLEET_HTML.contains("data-href=\"${h.target"),
            "a raw target in an attribute can break out of the quotes"
        );
    }

    #[test]
    fn both_pages_load_the_chart_engine() {
        for (name, html) in [("index", INDEX_HTML), ("fleet", FLEET_HTML)] {
            assert!(
                html.contains(r#"<script src="/chart.js">"#),
                "{name}.html must load the chart engine"
            );
            assert!(
                !html.contains(r#"src="/chart.js" defer"#),
                "{name}.html must not defer it — the page registers hooks on \
                 FSChart while parsing, and defer runs the engine after that"
            );
        }
        assert!(
            CHART_JS.contains("window.FSChart"),
            "the engine must publish its entry point"
        );
        for api in ["create:", "zoom:", "resetZoom:", "onZoom:", "format:"] {
            assert!(CHART_JS.contains(api), "the engine must expose `{api}`");
        }
    }

    /// Charts are hosted in slots that survive a re-render; if a page went
    /// back to emitting `<svg class="chart">` inline, every hover would die
    /// on the next poll.
    #[test]
    fn console_charts_use_persistent_slots() {
        assert!(
            INDEX_HTML.contains("chartSlot(") && INDEX_HTML.contains("mountCharts()"),
            "charts must be reserved as slots and adopted after render"
        );
        assert!(
            !INDEX_HTML.contains(r#"<svg class="chart "#),
            "no inline chart SVGs — they are rebuilt (and so destroyed) every poll"
        );
    }

    #[test]
    fn index_html_contains_key_dashboard_elements() {
        // The embedded HTML must carry the structural hooks the dashboard JS
        // depends on. Guards against truncation or renames in
        // static/index.html — assert on contracts, not on styling.
        assert!(
            INDEX_HTML.contains("ferrisight"),
            "dashboard must reference 'ferrisight'"
        );
        assert!(
            INDEX_HTML.contains("/api/4/all"),
            "dashboard must fetch from /api/4/all"
        );
        // Every panel the renderer targets by id must exist in the markup.
        for id in [
            "p-cpu", "p-mem", "p-swap", "p-load", "p-cores", "p-gpu", "p-net", "p-disk", "p-fs",
            "p-sens", "p-alerts", "p-proc",
        ] {
            assert!(
                INDEX_HTML.contains(&format!("id=\"{id}\"")),
                "dashboard missing panel element: {id}"
            );
        }
        // Severity ladder must mirror theme.rs (careful 50 / warning 70 /
        // critical 90) and the TUI's cool ladder for allocation metrics.
        assert!(
            INDEX_HTML.contains(">= 90"),
            "missing the >=90 (critical) branch"
        );
        assert!(
            INDEX_HTML.contains(">= 70"),
            "missing the >=70 (warning) branch"
        );
        assert!(
            INDEX_HTML.contains("coolSev"),
            "missing the cool (allocation) ladder"
        );
        // Keyboard parity with the TUI is a documented feature: view
        // switching plus the TUI's process sort keys.
        assert!(INDEX_HTML.contains("VIEW_ORDER"), "missing the view keymap");
        assert!(INDEX_HTML.contains("SORTK"), "missing the TUI sort keys");
        // The dashboards chart server-side history, not merely what the tab
        // has observed — that is what makes an external TSDB optional.
        assert!(
            INDEX_HTML.contains("/api/4/history"),
            "console must chart server-side history"
        );
    }

    #[test]
    fn serve_index_returns_html_content_type() {
        let resp = serve_index();
        assert_eq!(resp.status(), StatusCode::OK);
        let ct = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .expect("content-type header");
        assert!(
            ct.to_str().unwrap().contains("text/html"),
            "content-type should be text/html"
        );
    }

    #[test]
    fn static_dir_points_to_src_api_static() {
        let dir = static_dir();
        assert!(
            dir.ends_with("src/api/static"),
            "static_dir should end with src/api/static, got: {}",
            dir.display()
        );
    }
}
