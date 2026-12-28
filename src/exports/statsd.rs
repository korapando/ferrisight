//! StatsD export backend — send metrics to a StatsD server over UDP.
//!
//! The backend for `--export statsd --export-statsd-host HOST
//! --export-statsd-port PORT`. Each snapshot is flattened into metrics; every
//! numeric leaf becomes a StatsD line of the form `name:value|type`, where the
//! type is `g` (gauge) for instantaneous values and `c` (counter) for
//! cumulative totals (see [`crate::exports::classify`]).
//!
//! StatsD metric names may not contain `|`, `:`, or newline characters; the
//! dotted path is sanitized by replacing those with `_`. Lines are batched into
//! a single newline-separated datagram per tick (StatsD's multi-metric packet
//! format), chunked to stay under the safe 1432-byte MTU.
//!
//! Transport is plain `std::net::UdpSocket` — no external crate. Send failures
//! are logged but never propagate, so a flaky StatsD server can't stall the
//! collection loop.

use std::net::{SocketAddr, UdpSocket};
use std::sync::Mutex;

use serde_json::Value;

use crate::exports::{Exporter, MetricKind, flatten_metrics};

/// StatsD's recommended max datagram payload (the safe internet MTU minus
/// IP/UDP headers). We chunk multi-metric packets to stay under this.
const MAX_PACKET: usize = 1432;

/// StatsD exporter: sends metrics to `host:port` over UDP.
pub struct StatsdExporter {
    socket: UdpSocket,
    addr: SocketAddr,
    /// Buffer reused across ticks (guarded so `export` can stay `&self`).
    buf: Mutex<String>,
}

impl StatsdExporter {
    /// Build a UDP socket bound to `0.0.0.0:0` and connect to `host:port`.
    ///
    /// `host` may be a hostname or an IP literal; resolution happens here, so a
    /// failure to resolve returns an error (rather than failing silently per
    /// tick).
    pub fn new(host: &str, port: u16) -> std::io::Result<Self> {
        let socket = UdpSocket::bind("0.0.0.0:0")?;
        let addr = format!("{host}:{port}");
        // Resolve eagerly so DNS failures surface at startup, not on the first
        // tick. `to_socket_addrs` covers both hostnames and IP literals.
        let resolved: SocketAddr = std::net::ToSocketAddrs::to_socket_addrs(&addr)?
            .next()
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("could not resolve statsd address {addr}"),
                )
            })?;
        Ok(Self {
            socket,
            addr: resolved,
            buf: Mutex::new(String::new()),
        })
    }

    /// Build from CLI flags. Returns an error when `--export-statsd-host` /
    /// `--export-statsd-port` are missing or unresolvable.
    pub fn from_cli(cli: &crate::cli::Cli) -> std::io::Result<Self> {
        let host = cli.export_statsd_host.as_deref().ok_or_else(|| {
            std::io::Error::other("statsd host is required (--export-statsd-host)")
        })?;
        let port = cli.export_statsd_port.unwrap_or(8125);
        Self::new(host, port)
    }
}

impl Exporter for StatsdExporter {
    fn name(&self) -> &'static str {
        "statsd"
    }

    fn export(&self, snapshot: &Value) {
        let metrics = flatten_metrics(snapshot);
        let mut buf = self.buf.lock().unwrap_or_else(|e| e.into_inner());
        buf.clear();

        for m in &metrics {
            let Some(line) = format_statsd_line(&m.path, &m.value, m.kind) else {
                continue;
            };
            // Flush the buffer before appending if this line would overflow the
            // MTU (plus a newline separator).
            if !buf.is_empty() && buf.len() + 1 + line.len() > MAX_PACKET {
                self.send(&buf);
                buf.clear();
            }
            if !buf.is_empty() {
                buf.push('\n');
            }
            buf.push_str(&line);
        }
        if !buf.is_empty() {
            self.send(&buf);
        }
    }
}

impl StatsdExporter {
    /// Send one datagram, reporting a failure exactly once.
    ///
    /// StatsD is fire-and-forget by design and a dropped packet is not worth a
    /// line of log. What *is* worth reporting is the case that looks identical
    /// from here and is not fire-and-forget at all: a wrong address, an
    /// unreachable host, a socket that never works. Left silent, `--export
    /// statsd` appears to run for hours while sending nothing anywhere.
    fn send(&self, buf: &str) {
        if let Err(e) = self.socket.send_to(buf.as_bytes(), self.addr) {
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| {
                tracing::warn!("statsd send to {} failed: {e}", self.addr);
            });
        }
    }
}

/// Format one StatsD line: `name:value|type`, or `None` if the value isn't
/// numeric (non-numeric leaves are skipped — StatsD has no string type).
///
/// Exposed as a free function so the packet format is unit-testable without a
/// live socket.
pub fn format_statsd_line(path: &str, value: &Value, kind: MetricKind) -> Option<String> {
    let n = value.as_f64()?;
    let type_tag = match kind {
        MetricKind::Gauge => "g",
        MetricKind::Counter => "c",
    };
    Some(format!(
        "{}:{}|{}",
        sanitize_name(path),
        fmt_number(n),
        type_tag
    ))
}

/// StatsD metric names may not contain `|`, `:`, or newline. Replace any with
/// `_` so a dotted path like `network.interfaces.0.rx` stays a single token.
fn sanitize_name(path: &str) -> String {
    path.chars()
        .map(|c| match c {
            '|' | ':' | '\n' | '\r' => '_',
            other => other,
        })
        .collect()
}

/// Render an `f64` without a trailing `.0` when it's a whole number, so a
/// percentage of `5.0` emits `5` and `46.6` emits `46.6`.
fn fmt_number(n: f64) -> String {
    if n.fract() == 0.0 && n.is_finite() {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn gauge_line_format() {
        let line = format_statsd_line("cpu.total", &json!(5.2), MetricKind::Gauge);
        assert_eq!(line.as_deref(), Some("cpu.total:5.2|g"));
    }

    #[test]
    fn counter_line_format_for_cumulative() {
        let line = format_statsd_line(
            "network.interfaces.0.cumulative_rx",
            &json!(1840204928_u64),
            MetricKind::Counter,
        );
        assert_eq!(
            line.as_deref(),
            Some("network.interfaces.0.cumulative_rx:1840204928|c")
        );
    }

    #[test]
    fn whole_numbers_emit_without_trailing_dot_zero() {
        let line = format_statsd_line("cpu.cpucore", &json!(32), MetricKind::Gauge);
        // 32 (an integer) emits as "32", not "32.0".
        assert_eq!(line.as_deref(), Some("cpu.cpucore:32|g"));
    }

    #[test]
    fn non_numeric_values_are_skipped() {
        assert!(format_statsd_line("note", &json!("hello"), MetricKind::Gauge).is_none());
        assert!(format_statsd_line("flag", &json!(true), MetricKind::Gauge).is_none());
        assert!(format_statsd_line("arr", &json!([1, 2]), MetricKind::Gauge).is_none());
    }

    #[test]
    fn sanitize_replaces_statsd_delimiters() {
        assert_eq!(sanitize_name("a:b|c\nd"), "a_b_c_d");
        // A normal dotted path is unchanged.
        assert_eq!(
            sanitize_name("network.interfaces.0.rx"),
            "network.interfaces.0.rx"
        );
    }

    #[test]
    fn export_sends_packets_without_panicking() {
        // Bind a local UDP socket to act as the "StatsD server" and verify the
        // exporter sends at least one datagram without error. We don't assert
        // on the exact payload (timing/buffering is transport-level), only that
        // the path is exercised and doesn't panic.
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = receiver.local_addr().unwrap();
        let host = addr.ip().to_string();
        let exp = StatsdExporter::new(&host, addr.port()).unwrap();

        let snap = json!({
            "cpu": { "total": 5.2, "cpucore": 32 },
            "network": { "interfaces": [{ "cumulative_rx": 1000_u64, "rx_per_sec": 12.5 }] }
        });
        exp.export(&snap);

        receiver
            .set_read_timeout(Some(std::time::Duration::from_millis(500)))
            .unwrap();
        let mut buf = [0u8; 4096];
        let (n, _) = receiver
            .recv_from(&mut buf)
            .expect("should receive a packet");
        let payload = std::str::from_utf8(&buf[..n]).unwrap();
        assert!(payload.contains("cpu.total:5.2|g"));
        assert!(payload.contains("cpu.cpucore:32|g"));
        assert!(payload.contains("network.interfaces.0.cumulative_rx:1000|c"));
        assert!(payload.contains("network.interfaces.0.rx_per_sec:12.5|g"));
    }
}
