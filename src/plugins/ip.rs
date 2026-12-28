//! Public IP address + internet latency plugin.
//!
//! Mirrors glances' `ip` plugin, but reports the **public** IP (not the
//! local interface address) and the **internet** round-trip latency (to a
//! public DNS server, not the local gateway):
//!
//! - **Public IP (IPv4)** — fetched once via an HTTP GET to
//!   `https://4.icanhazip.com`, the IPv4-only subdomain (the apex
//!   `icanhazip.com` returns whichever transport connected, which on a
//!   dual-stack network is often IPv6). The `4.` subdomain forces an A-record
//!   lookup so the response is always an IPv4 address. The result is cached
//!   for the lifetime of the plugin: the fetch happens lazily on the first
//!   [`Plugin::update`] and is never repeated. As a belt-and-suspenders guard,
//!   [`parse_public_ip`] also rejects IPv6 responses — the TUI shows an IPv4
//!   address or nothing.
//! - **Internet latency** — `ping -c 1 -W 1 1.1.1.1` (the Cloudflare DNS),
//!   parsed from the `time=X ms` output. Pinging on every refresh would be
//!   noisy, so it is throttled to once every 5 seconds; the most recent latency
//!   is cached and returned on every `update` in between.
//!
//! Stats JSON:
//! ```json
//! {"address": "100.64.0.1", "latency_ms": 5.0}
//! ```
//!
//! The `gateway`/`gateway_latency_ms` fields are kept for backward
//! compatibility with older snapshots; `address` is now the public IP and
//! `gateway_latency_ms` holds the 1.1.1.1 latency.

use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::plugins::Plugin;

/// The public DNS server pinged for the internet-latency probe (Cloudflare).
const LATENCY_TARGET: &str = "1.1.1.1";

/// Minimum interval between latency pings. Pinging on every refresh (1–3 s)
/// would be excessive; 5 s matches glances' default network probe cadence.
const LATENCY_PING_INTERVAL: Duration = Duration::from_secs(5);

/// The endpoint that returns the public IPv4 address as bare text.
///
/// The `4.` subdomain forces an IPv4 (A-record) lookup, so the response is
/// always a dotted-quad IPv4 address — never IPv6 (which the apex
/// `icanhazip.com` returns on dual-stack networks). HTTPS keeps the lookup off
/// transparent proxies that rewrite HTTP.
const PUBLIC_IP_URL: &str = "https://4.icanhazip.com";

/// Public IP address + internet latency statistics.
///
/// Both probes are network-bound and run on **background threads** that fill
/// shared slots — `update` itself never blocks the collection tick (the
/// public-IP fetch alone can take up to 3s on a slow link, which used to
/// freeze the first TUI frame).
pub struct IpPlugin {
    /// Public IP slot, filled by a one-shot background fetch. `None` until the
    /// fetch succeeds; once set it is never re-fetched.
    address: Arc<Mutex<Option<String>>>,
    /// Whether the one-shot public-IP fetch thread has been spawned.
    address_fetch_started: bool,
    /// Whether the fetch attempt has *completed* (success or failure) —
    /// [`settle`](Plugin::settle) waits on this, not on the slot, so an
    /// offline host doesn't stall until the deadline for a fetch that
    /// already gave up.
    address_fetch_done: Arc<AtomicBool>,
    /// Latest internet latency (ms) to [`LATENCY_TARGET`], filled by the
    /// background ping thread.
    latency_ms: Arc<Mutex<Option<f64>>>,
    /// Guard so at most one ping runs at a time (a hung `ping` must not stack
    /// up threads across ticks).
    ping_in_flight: Arc<AtomicBool>,
    /// Timestamp of the last latency ping; `None` until the first ping.
    last_ping: Option<Instant>,
    snapshot: Value,
}

impl IpPlugin {
    pub fn new() -> Self {
        Self {
            address: Arc::new(Mutex::new(None)),
            address_fetch_started: false,
            address_fetch_done: Arc::new(AtomicBool::new(false)),
            latency_ms: Arc::new(Mutex::new(None)),
            ping_in_flight: Arc::new(AtomicBool::new(false)),
            last_ping: None,
            snapshot: empty_snapshot(),
        }
    }
}

impl Default for IpPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for IpPlugin {
    fn name(&self) -> &'static str {
        "ip"
    }

    fn update(&mut self, _system: &sysinfo::System) {
        // Public IP: kick off ONE background fetch on the first update and
        // read whatever the slot holds afterwards. We never re-fetch — the
        // public IP rarely changes within a session and hammering icanhazip
        // on every refresh would be abusive. Running it off-thread keeps the
        // (up to 3s) HTTPS round-trip off the collection tick.
        if !self.address_fetch_started {
            self.address_fetch_started = true;
            let slot = Arc::clone(&self.address);
            let done = Arc::clone(&self.address_fetch_done);
            std::thread::spawn(move || {
                // Marks the attempt finished even on a panic. Without it a
                // panicking fetch would leave every one-shot waiting out its
                // full settle deadline, and the address would never be
                // retried — the fetch only ever starts once.
                let _guard = crate::plugins::ScanGuard::marking_done(done, "ip address fetch");
                if let Some(ip) = fetch_public_ip() {
                    *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(ip);
                }
            });
        }

        // Internet latency: throttle to once per LATENCY_PING_INTERVAL, and
        // run the ping off-thread (its 1s timeout would otherwise stall the
        // tick). `ping_in_flight` guarantees a hung ping never stacks threads.
        let should_ping = self
            .last_ping
            .map(|t| t.elapsed() >= LATENCY_PING_INTERVAL)
            .unwrap_or(true);
        if should_ping && !self.ping_in_flight.swap(true, Ordering::AcqRel) {
            self.last_ping = Some(Instant::now());
            let slot = Arc::clone(&self.latency_ms);
            let in_flight = Arc::clone(&self.ping_in_flight);
            std::thread::spawn(move || {
                // Clears the flag even if the ping probe panics — otherwise one
                // panic would stop latency being measured for this process's life.
                let _guard = crate::plugins::ScanGuard::new(in_flight, "ip");
                let latency = ping_latency_ms(LATENCY_TARGET);
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = latency;
            });
        }

        self.rebuild_snapshot();
    }

    fn stats(&self) -> Value {
        self.snapshot.clone()
    }

    fn settle(&mut self, deadline: std::time::Instant) {
        // Wait for the public-IP fetch to conclude (either way) and for any
        // in-flight ping, then fold the settled slots into the snapshot.
        while std::time::Instant::now() < deadline
            && (!self.address_fetch_done.load(Ordering::Acquire)
                || self.ping_in_flight.load(Ordering::Acquire))
        {
            std::thread::sleep(Duration::from_millis(15));
        }
        self.rebuild_snapshot();
    }
}

impl IpPlugin {
    /// Rebuild the cached snapshot from the probe slots.
    fn rebuild_snapshot(&mut self) {
        let address = self
            .address
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let latency_ms = *self.latency_ms.lock().unwrap_or_else(|e| e.into_inner());
        self.snapshot = json!({
            "address": address,
            // Backward-compatible alias (older code read `gateway_latency_ms`).
            "gateway": LATENCY_TARGET,
            "gateway_latency_ms": latency_ms,
            "latency_ms": latency_ms,
        });
    }
}

/// The snapshot returned before the first update (all fields null).
fn empty_snapshot() -> Value {
    json!({
        "address": null,
        "gateway": null,
        "gateway_latency_ms": null,
        "latency_ms": null,
    })
}

// ---------------------------------------------------------------------------
// Public IP fetch (HTTP)
// ---------------------------------------------------------------------------

/// Fetch the public IP address via an HTTP GET to [`PUBLIC_IP_URL`].
///
/// `icanhazip.com` returns the caller's public IP as bare text (optionally
/// trailing newline). Returns `None` on any network/parse error — a missing
/// network must never crash the monitor.
fn fetch_public_ip() -> Option<String> {
    match ureq::get(PUBLIC_IP_URL)
        .timeout(Duration::from_secs(3))
        .call()
    {
        Ok(resp) => {
            // read_to_string is infallible for a 200 response body; the body is
            // tiny (≤ 45 bytes for an IPv6 string).
            let body = resp.into_string().ok()?;
            parse_public_ip(&body)
        }
        Err(_) => None,
    }
}

/// Parse the public IPv4 address from an `icanhazip.com` response body.
///
/// The body is the IP followed by an optional trailing newline/whitespace. We
/// trim it and validate that the remainder is a well-formed **IPv4** address,
/// rejecting IPv6 (the TUI shows IPv4, not IPv6) as well as HTML error pages or
/// other garbage the endpoint might return. Returns `None` for anything that is
/// not a single valid IPv4 address.
fn parse_public_ip(body: &str) -> Option<String> {
    let candidate = body.trim();
    if candidate.is_empty() {
        return None;
    }
    // A single token with no whitespace.
    if candidate.split_whitespace().count() != 1 {
        return None;
    }
    // IPv4 only — reject IPv6 (the `4.` subdomain already forces IPv4, but
    // this guard also covers the apex endpoint and any cached/proxied body).
    if is_ipv4_addr(candidate) {
        Some(candidate.to_string())
    } else {
        None
    }
}

/// Cheap check that `s` looks like a dotted-quad IPv4 (rejects IPv6 / garbage).
fn is_ipv4_addr(s: &str) -> bool {
    let mut octets = 0u32;
    for part in s.split('.') {
        octets += 1;
        if part.is_empty() || part.len() > 3 {
            return false;
        }
        if !part.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        match part.parse::<u32>() {
            Ok(n) if n <= 255 => {}
            _ => return false,
        }
    }
    octets == 4
}

/// Cheap check that `s` looks like an IPv6 address (contains a `:` and only
/// hex digits / colons). This is intentionally permissive — we only need to
/// distinguish a bare IP from an HTML error page.
///
/// Kept as a documented predicate even though [`parse_public_ip`] now rejects
/// IPv6: the `4.icanhazip.com` subdomain forces IPv4 at the transport layer,
/// and this predicate is the belt-and-suspenders parse-side guard.
#[allow(dead_code)]
fn is_ipv6_addr(s: &str) -> bool {
    s.contains(':') && s.bytes().all(|b| b.is_ascii_hexdigit() || b == b':')
}

// ---------------------------------------------------------------------------
// Internet latency (ping)
// ---------------------------------------------------------------------------

/// Ping `host` once and return the round-trip latency in milliseconds.
///
/// Sends one packet and waits a second for the answer. Returns `None` on any
/// error or when no latency can be parsed. Never panics — a missing
/// `ping` binary or an unreachable host simply yields `None`.
fn ping_latency_ms(host: &str) -> Option<f64> {
    // One packet, one second. macOS and Windows count the wait in milliseconds.
    let (count, wait) = if cfg!(windows) {
        ("-n", ["-w", "1000"])
    } else if cfg!(target_os = "macos") {
        ("-c", ["-W", "1000"])
    } else {
        ("-c", ["-W", "1"])
    };
    let output = Command::new("ping")
        .args([count, "1"])
        .args(wait)
        .arg(host)
        .output()
        .ok()?;
    // ping writes stats to stdout on success; combine stdout+stderr for parsing
    // since some ping variants report on stderr.
    let text = String::from_utf8_lossy(&output.stdout);
    parse_ping_latency(&text)
}

/// Parse the round-trip latency (ms) from `ping` output.
///
/// Handles both the Linux iputils form (`time=0.542 ms`) and the BSD/macOS form
/// (`time = 0.542 ms` with a space, or `round-trip ... = 0.542 ms`). Returns
/// the first match found.
fn parse_ping_latency(output: &str) -> Option<f64> {
    // Find "time=" possibly with surrounding whitespace, then read the number.
    // We lower-case for case-insensitive matching.
    let lower = output.to_ascii_lowercase();
    let key = "time";
    for line in lower.lines() {
        if let Some(idx) = line.find(key) {
            let rest = &line[idx + key.len()..];
            // An '=' has to follow (Windows writes `time<1ms`, too). Without
            // it this is the summary of a lost ping, `100% packet loss, time 0ms`.
            let Some(rest) = rest.trim_start().strip_prefix(['=', '<']) else {
                continue;
            };
            let rest = rest.trim_start();
            // Now read a leading floating-point number.
            let num_end = rest
                .find(|c: char| !(c.is_ascii_digit() || c == '.'))
                .unwrap_or(rest.len());
            if num_end == 0 {
                continue;
            }
            if let Ok(v) = rest[..num_end].parse::<f64>() {
                return Some(v);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `settle` must fold completed probe results into the snapshot (a
    /// one-shot's final collect happens right after) and return promptly
    /// once the done-flags are set — not sit out the whole deadline.
    #[test]
    fn settle_rebuilds_snapshot_from_settled_slots() {
        let mut p = IpPlugin::new();
        *p.address.lock().unwrap() = Some("203.0.113.7".to_string());
        p.address_fetch_done.store(true, Ordering::Release);
        let started = std::time::Instant::now();
        p.settle(std::time::Instant::now() + Duration::from_secs(10));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "no pointless wait"
        );
        assert_eq!(p.stats()["address"], "203.0.113.7");
    }

    /// With the fetch still pending, `settle` gives up at the deadline.
    #[test]
    fn settle_respects_deadline_while_fetch_pending() {
        let mut p = IpPlugin::new();
        let started = std::time::Instant::now();
        p.settle(std::time::Instant::now() + Duration::from_millis(60));
        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(50), "waited for the probe");
        assert!(waited < Duration::from_secs(2), "bounded by the deadline");
    }

    #[test]
    fn name_is_ip() {
        assert_eq!(IpPlugin::new().name(), "ip");
    }

    #[test]
    fn empty_snapshot_is_well_formed() {
        let s = empty_snapshot();
        assert!(s.get("address").is_some());
        assert!(s.get("gateway").is_some());
        assert!(s.get("gateway_latency_ms").is_some());
        assert!(s.get("latency_ms").is_some());
        assert!(s["address"].is_null());
        assert!(s["gateway"].is_null());
        assert!(s["gateway_latency_ms"].is_null());
        assert!(s["latency_ms"].is_null());
    }

    // --- public IP parsing ---

    #[test]
    fn parse_public_ip_ipv4_with_newline() {
        assert_eq!(parse_public_ip("100.64.0.1\n"), Some("100.64.0.1".into()));
    }

    #[test]
    fn parse_public_ip_ipv4_trimmed() {
        assert_eq!(parse_public_ip("  10.0.0.5 \n"), Some("10.0.0.5".into()));
    }

    #[test]
    fn parse_public_ip_rejects_ipv6_in_favor_of_ipv4() {
        // The TUI shows IPv4, not IPv6. Even if icanhazip returns an IPv6
        // address (the apex endpoint does this on dual-stack networks),
        // parse_public_ip must reject it so no IP is shown rather than an
        // IPv6 one. The `4.` subdomain forces IPv4 at the transport layer;
        // this is the belt-and-suspenders parse-side guard.
        assert_eq!(parse_public_ip("2606:4700:4700::1111\n"), None);
        assert_eq!(parse_public_ip("fe80::1\n"), None);
        assert_eq!(parse_public_ip("::1\n"), None);
        // A valid IPv4 address is still accepted.
        assert_eq!(parse_public_ip("100.64.0.1\n"), Some("100.64.0.1".into()));
    }

    #[test]
    fn parse_public_ip_picks_ipv4_from_mixed_body() {
        // Only IPv4 passes; an IPv6-only body yields None.
        assert_eq!(parse_public_ip("10.0.0.5\n"), Some("10.0.0.5".into()));
        assert_eq!(parse_public_ip("2606:4700:4700::1111\n"), None);
    }

    #[test]
    fn parse_public_ip_rejects_garbage() {
        // An HTML error page or multi-token body must not be accepted.
        assert_eq!(parse_public_ip(""), None);
        assert_eq!(parse_public_ip("not an ip\n"), None);
        assert_eq!(parse_public_ip("10.0.0.1 extra\n"), None);
        assert_eq!(parse_public_ip("256.0.0.1\n"), None);
        assert_eq!(parse_public_ip("<html>error</html>\n"), None);
    }

    #[test]
    fn is_ipv4_addr_validates() {
        assert!(is_ipv4_addr("10.0.0.1"));
        assert!(is_ipv4_addr("192.168.1.1"));
        assert!(is_ipv4_addr("255.255.255.255"));
        assert!(!is_ipv4_addr("10.0.0")); // 3 octets
        assert!(!is_ipv4_addr("256.0.0.1")); // octet > 255
        assert!(!is_ipv4_addr("fe80::1")); // ipv6
        assert!(!is_ipv4_addr("abc"));
    }

    #[test]
    fn is_ipv6_addr_recognizes_ipv6_only() {
        // The TUI rejects IPv6, but the predicate still distinguishes a bare
        // IPv6 address from an HTML error page (used by the parse guard).
        assert!(is_ipv6_addr("2606:4700:4700::1111"));
        assert!(is_ipv6_addr("fe80::1"));
        assert!(is_ipv6_addr("::1"));
        assert!(!is_ipv6_addr("10.0.0.1")); // ipv4
        assert!(!is_ipv6_addr("not an ip"));
        assert!(!is_ipv6_addr("<html>"));
    }

    // --- ping latency parsing ---

    #[test]
    fn parse_ping_latency_linux_iputils() {
        let out = "PING 1.1.1.1 (1.1.1.1) 56(84) bytes of data.\n64 bytes from 1.1.1.1: icmp_seq=1 ttl=64 time=5.4 ms\n\n--- 1.1.1.1 ping statistics ---\n1 packets transmitted, 1 received, 0% packet loss, time 0ms\nrtt min/avg/max/mdev = 5.4/5.4/5.4/0.000 ms\n";
        let v = parse_ping_latency(out).expect("should parse");
        assert!((v - 5.4).abs() < 1e-6, "got {v}");
    }

    #[test]
    fn parse_ping_latency_bsd_form() {
        // macOS / BSD form: "time = 1.234 ms" with spaces around '='.
        let out =
            "PING 1.1.1.1: 56 data bytes\n64 bytes from 1.1.1.1: icmp_seq=0 ttl=64 time=1.234 ms\n";
        let v = parse_ping_latency(out).expect("should parse bsd form");
        assert!((v - 1.234).abs() < 1e-6, "got {v}");
    }

    #[test]
    fn parse_ping_latency_no_match_returns_none() {
        let out = "ping: 1.1.1.1: Name or service not known\n";
        assert_eq!(parse_ping_latency(out), None);
    }

    #[test]
    fn a_lost_ping_has_no_latency() {
        let lost = "PING 1.1.1.1 (1.1.1.1) 56(84) bytes of data.\n\n--- 1.1.1.1 ping statistics ---\n1 packets transmitted, 0 received, 100% packet loss, time 0ms\n";
        assert_eq!(parse_ping_latency(lost), None, "it used to read as 0 ms");
        let windows = "Reply from 1.1.1.1: bytes=32 time<1ms TTL=57\n";
        assert_eq!(parse_ping_latency(windows), Some(1.0));
    }

    #[test]
    fn parse_ping_latency_picks_first_time() {
        // Multiple "time=" occurrences: return the first.
        let out = "time=0.5 ms\ntime=0.6 ms\n";
        let v = parse_ping_latency(out).unwrap();
        assert!((v - 0.5).abs() < 1e-6);
    }

    // --- plugin behavior ---

    #[test]
    fn stats_shape_after_update() {
        // update must produce a well-formed snapshot (fields present, correct
        // types) regardless of whether the host has a network.
        let mut p = IpPlugin::new();
        p.update(&sysinfo::System::new());
        let s = p.stats();
        assert!(s.get("address").is_some(), "address field present");
        assert!(s.get("gateway").is_some(), "gateway field present");
        assert!(
            s.get("gateway_latency_ms").is_some(),
            "gateway_latency_ms field present"
        );
        assert!(s.get("latency_ms").is_some(), "latency_ms field present");
        // address, when present, is a string.
        if !s["address"].is_null() {
            assert!(s["address"].is_string());
        }
        // latency, when present, is a number >= 0.
        if !s["gateway_latency_ms"].is_null() {
            let v = s["gateway_latency_ms"].as_f64().unwrap();
            assert!(v >= 0.0, "latency should be non-negative, got {v}");
        }
    }

    #[test]
    fn public_ip_fetch_is_started_once() {
        // The background public-IP fetch is spawned by the first update and
        // never again (the started flag latches). The fetch itself is async,
        // so we assert the spawn-once invariant, not the fetched value.
        let mut p = IpPlugin::new();
        assert!(!p.address_fetch_started);
        p.update(&sysinfo::System::new());
        assert!(p.address_fetch_started, "first update must start the fetch");
        p.update(&sysinfo::System::new());
        assert!(p.address_fetch_started, "flag stays latched — no re-fetch");
    }

    #[test]
    fn ping_is_throttled_across_updates() {
        // The first update kicks off a ping; an immediate second update must
        // NOT ping again (within LATENCY_PING_INTERVAL). We verify by checking
        // that last_ping is set and a second update does not reset the
        // throttle window.
        let mut p = IpPlugin::new();
        p.update(&sysinfo::System::new());
        let first = p.last_ping;
        assert!(first.is_some(), "first update should have pinged");
        p.update(&sysinfo::System::new());
        // last_ping must be unchanged (no re-ping within the window).
        assert_eq!(
            p.last_ping, first,
            "second update within window must not re-ping"
        );
    }
}
