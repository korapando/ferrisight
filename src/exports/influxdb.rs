//! InfluxDB line-protocol export backend.
//!
//! The backend for `--export influxdb [--export-influxdb-url URL
//! --export-influxdb-token TOKEN]`. Each snapshot is flattened into metrics;
//! every numeric leaf becomes a line-protocol point:
//!
//! ```text
//! ferrisight,metric=cpu.total value=5.2 1785123720000000000
//! ```
//!
//! - **measurement**: `ferrisight` (a single series; the metric path is a tag so
//!   queries can `WHERE metric = 'cpu.total'`).
//! - **tag**: `metric=<dotted path>` — tag values are escaped per line
//!   protocol (commas, spaces, equals → backslash-prefixed).
//! - **field**: `value=<number>` — only numeric leaves are emitted (InfluxDB
//!   fields must be typed; we coerce JSON numbers to their f64 form).
//! - **timestamp**: nanosecond-precision Unix epoch from the wall clock.
//!
//! With `--export-influxdb-url`, lines are POSTed to the InfluxDB v2 write API
//! (`/api/v2/write`) with an `Authorization: Token …` header. Without a URL,
//! lines are written to stdout — handy for piping into `influx` or telegraf.
//!
//! Transport uses `std::net::TcpStream` with a hand-rolled HTTP/1.1 request so
//! no external HTTP crate is required. The body (line protocol) is built by a
//! pure, unit-tested helper ([`format_line_protocol`]).

use std::io::Write;
use std::net::TcpStream;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::Value;

use crate::exports::flatten_metrics;

/// The single measurement name every point is written under.
const MEASUREMENT: &str = "ferrisight";

/// InfluxDB line-protocol exporter.
pub struct InfluxdbExporter {
    /// When `None`, lines go to stdout; when `Some`, they're POSTed to this URL.
    url: Option<Url>,
    token: Option<String>,
    /// Stdout writes are guarded so concurrent exporters don't interleave.
    stdout_lock: Mutex<()>,
}

/// A parsed InfluxDB v2 write URL: `http(s)://host:port[/bucket]`.
struct Url {
    host: String,
    port: u16,
    /// The path component, defaulting to `/api/v2/write` when the URL has no
    /// explicit path (the caller passes a base like
    /// `http://localhost:8086`).
    path: String,
}

impl InfluxdbExporter {
    /// Build an exporter that writes line protocol to stdout.
    pub fn new_stdout() -> Self {
        Self {
            url: None,
            token: None,
            stdout_lock: Mutex::new(()),
        }
    }

    /// Build an exporter that POSTs to an InfluxDB v2 `write` URL with an
    /// optional bearer token.
    pub fn new_http(url: String, token: Option<String>) -> Result<Self, String> {
        let parsed = Url::parse(&url).ok_or_else(|| format!("invalid influxdb url: {url}"))?;
        Ok(Self {
            url: Some(parsed),
            token,
            stdout_lock: Mutex::new(()),
        })
    }

    /// Build from CLI flags. `--export-influxdb-url` selects HTTP mode; without
    /// it, the exporter writes to stdout.
    pub fn from_cli(cli: &crate::cli::Cli) -> Self {
        match &cli.export_influxdb_url {
            Some(url) => match Self::new_http(url.clone(), cli.export_influxdb_token.clone()) {
                Ok(exp) => exp,
                Err(e) => {
                    tracing::warn!("influxdb: {e}; falling back to stdout");
                    Self::new_stdout()
                }
            },
            None => Self::new_stdout(),
        }
    }
}

impl crate::exports::Exporter for InfluxdbExporter {
    fn name(&self) -> &'static str {
        "influxdb"
    }

    fn export(&self, snapshot: &Value) {
        let ts = now_nanos();
        let body = format_line_protocol(snapshot, ts);
        if let Err(e) = self.send(&body) {
            tracing::warn!("influxdb export failed: {e}");
        }
    }
}

impl InfluxdbExporter {
    /// Emit `body` (line protocol) to the configured sink.
    fn send(&self, body: &str) -> std::io::Result<()> {
        match &self.url {
            None => {
                // stdout mode: write under a guard so the line(s) stay whole.
                let _guard = self.stdout_lock.lock().unwrap_or_else(|e| e.into_inner());
                let mut out = std::io::stdout().lock();
                out.write_all(body.as_bytes())?;
                if !body.ends_with('\n') {
                    out.write_all(b"\n")?;
                }
                Ok(())
            }
            Some(url) => send_http(url, self.token.as_deref(), body),
        }
    }
}

/// Format a snapshot as InfluxDB line protocol, one point per numeric leaf.
///
/// Exposed (and unit-tested) as a free function so the line format is
/// verifiable without a network round-trip.
pub fn format_line_protocol(snapshot: &Value, timestamp_nanos: i64) -> String {
    let metrics = flatten_metrics(snapshot);
    let mut out = String::new();
    for m in metrics {
        // Only numeric leaves have a typed field value InfluxDB accepts.
        let Some(n) = m.value.as_f64() else {
            continue;
        };
        // measurement,metric=<escaped path> value=<num> <ts>
        out.push_str(MEASUREMENT);
        out.push_str(",metric=");
        out.push_str(&escape_tag_value(&m.path));
        out.push_str(" value=");
        out.push_str(&fmt_field_value(n));
        out.push(' ');
        out.push_str(&timestamp_nanos.to_string());
        out.push('\n');
    }
    out
}

/// Escape a line-protocol tag value: backslash-escape commas, spaces, and
/// equals signs.
fn escape_tag_value(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            ',' | ' ' | '=' => {
                let mut esc = String::from('\\');
                esc.push(c);
                esc
            }
            other => other.to_string(),
        })
        .collect()
}

/// Render an `f64` field value in InfluxDB's notation. Whole numbers emit as
/// integers (InfluxDB infers the field type from the first write); fractions
/// emit with a decimal point and an explicit `i` is avoided so floats stay
/// floats.
fn fmt_field_value(n: f64) -> String {
    if n.fract() == 0.0 && n.is_finite() {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

/// Current wall-clock time in nanoseconds since the Unix epoch.
fn now_nanos() -> i64 {
    chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
}

/// POST `body` (line protocol) to an InfluxDB v2 write endpoint.
fn send_http(url: &Url, token: Option<&str>, body: &str) -> std::io::Result<()> {
    let mut stream = TcpStream::connect_timeout(
        &format!("{}:{}", url.host, url.port)
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| std::io::Error::other(format!("unresolvable host {}", url.host)))?,
        Duration::from_secs(5),
    )?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;

    let auth = token.map(|t| format!("Token {t}")).unwrap_or_default();
    let request = format!(
        "POST {path} HTTP/1.1\r\n\
         Host: {host}\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {len}\r\n\
         {auth_header}\
         Connection: close\r\n\
         \r\n\
         {body}",
        path = url.path,
        host = url.host,
        len = body.len(),
        auth_header = if auth.is_empty() {
            String::new()
        } else {
            format!("Authorization: {auth}\r\n")
        },
    );
    stream.write_all(request.as_bytes())?;
    // Drain the response so the server flushes and closes cleanly. We don't
    // parse the status line — a fire-and-forget export only needs the write to
    // land; failures are rare and logged at the call site.
    let mut sink = std::io::sink();
    std::io::copy(&mut stream, &mut sink)?;
    Ok(())
}

use std::net::ToSocketAddrs;

impl Url {
    /// Parse `http(s)://host[:port][/path]`. Defaults port to 80 (http) / 443
    /// (https) and path to `/api/v2/write`. `https://` is accepted but the
    /// transport is plain TCP (no TLS) — callers using TLS should run a local
    /// proxy. We surface this as a logged warning rather than failing.
    fn parse(raw: &str) -> Option<Self> {
        let (scheme, rest) = raw.split_once("://")?;
        let scheme = scheme.to_lowercase();
        if scheme != "http" && scheme != "https" {
            return None;
        }
        // Split host[:port] from the path at the first `/`.
        let (authority, path) = match rest.split_once('/') {
            Some((auth, path)) => (auth, format!("/{path}")),
            None => (rest, String::from("/api/v2/write")),
        };
        let (host, port) = match authority.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.parse::<u16>().ok()?),
            None => (
                authority.to_string(),
                if scheme == "https" { 443 } else { 80 },
            ),
        };
        let path = if path == "/" {
            String::from("/api/v2/write")
        } else {
            path
        };
        if scheme == "https" {
            tracing::warn!(
                "influxdb: https URL {raw} will be sent over plain TCP (no TLS support); use http or a local TLS proxy"
            );
        }
        Some(Self { host, port, path })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_snapshot() -> Value {
        json!({
            "cpu": { "total": 5.2, "cpucore": 32 },
            "mem": { "used": 8_000_000_000_u64, "percent": 46.6 },
            "network": { "interfaces": [{ "cumulative_rx": 1000_u64, "rx_per_sec": 12.5 }] },
            "note": "ignored"
        })
    }

    #[test]
    fn line_protocol_format() {
        let body = format_line_protocol(&sample_snapshot(), 1_785_123_720_000_000_000_i64);
        // Each numeric leaf is one line.
        let lines: Vec<&str> = body.lines().collect();
        assert!(
            lines
                .iter()
                .any(|l| l.contains("metric=cpu.total") && l.contains("value=5.2"))
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("metric=mem.used") && l.contains("value=8000000000"))
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("metric=cpu.cpucore") && l.contains("value=32"))
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("metric=network.interfaces.0.cumulative_rx")
                    && l.contains("value=1000"))
        );
        // Every line uses the single measurement and ends with the timestamp.
        for l in &lines {
            assert!(l.starts_with("ferrisight,metric="), "bad line: {l}");
            assert!(l.ends_with(" 1785123720000000000"), "bad timestamp: {l}");
        }
        // Non-numeric leaves are dropped.
        assert!(!body.contains("metric=note"));
    }

    #[test]
    fn line_protocol_escapes_tag_values() {
        // A metric path with a space or comma must be escaped in the tag value.
        let snap = json!({ "weird name": 1.0, "a,b": 2.0 });
        let body = format_line_protocol(&snap, 0);
        assert!(body.contains("metric=weird\\ name"));
        assert!(body.contains("metric=a\\,b"));
    }

    #[test]
    fn line_protocol_whole_numbers_emit_as_integers() {
        let body = format_line_protocol(&json!({ "cpu": { "cpucore": 32 } }), 0);
        assert!(body.contains("value=32"));
        assert!(!body.contains("value=32.0"));
    }

    #[test]
    fn url_parses_host_port_and_path() {
        let u = Url::parse("http://localhost:8086/api/v2/write?org=foo").unwrap();
        assert_eq!(u.host, "localhost");
        assert_eq!(u.port, 8086);
        assert_eq!(u.path, "/api/v2/write?org=foo");
    }

    #[test]
    fn url_defaults_port_and_path() {
        let u = Url::parse("http://influx.example.com").unwrap();
        assert_eq!(u.port, 80);
        assert_eq!(u.path, "/api/v2/write");
    }

    #[test]
    fn stdout_exporter_writes_to_stdout() {
        // We can't easily capture stdout in a unit test without redirecting it,
        // so just verify the send path doesn't error on a small body.
        let exp = InfluxdbExporter::new_stdout();
        // send() writes to stdout; we just assert it returns Ok.
        assert!(
            exp.send("ferrisight,metric=cpu.total value=5.2 0\n")
                .is_ok()
        );
    }
}
