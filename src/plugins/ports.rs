//! TCP and optional UDP listening-ports plugin.
//!
//! Mirrors glances' `ports` plugin: enumerates the TCP ports the host is
//! listening on and, when configured, unconnected UDP sockets; where possible
//! it resolves each to a service name from `/etc/services`.
//!
//! On Linux the kernel exposes the TCP socket table as the two pseudo-files
//! `/proc/net/tcp` (IPv4) and `/proc/net/tcp6` (IPv6). Each row is a socket;
//! the `st` column holds the state as a hex code (`0A` = `LISTEN`). The
//! `local_address` column is `HEX_IP:HEX_PORT`, with the IP in little-endian
//! byte order. We filter to `LISTEN` rows, extract the port, and resolve its
//! service name.
//!
//! On non-Linux platforms (or when `/proc` is unavailable) the plugin reports
//! an empty list — glances does the same when it can't enumerate a source.
//!
//! Stats JSON:
//! ```json
//! {"ports": [{"port": 22, "protocol": "tcp", "state": "LISTEN", "service": "ssh"}],
//!  "time": 0.0}
//! ```

use std::collections::HashMap;
#[cfg(target_os = "linux")]
use std::collections::HashSet;
use std::fs;

use serde_json::{Value, json};

use crate::plugins::Plugin;

/// Protocol-aware `/etc/services` lookup. TCP and UDP can assign different
/// names to the same port number, so the protocol is part of the key.
type Services = HashMap<(u16, &'static str), String>;

/// The IPv4 TCP socket table (Linux).
#[cfg(target_os = "linux")]
const PROC_NET_TCP: &str = "/proc/net/tcp";
/// The IPv6 TCP socket table (Linux).
#[cfg(target_os = "linux")]
const PROC_NET_TCP6: &str = "/proc/net/tcp6";
/// The IPv4 UDP socket table (Linux).
#[cfg(target_os = "linux")]
const PROC_NET_UDP: &str = "/proc/net/udp";
/// The IPv6 UDP socket table (Linux).
#[cfg(target_os = "linux")]
const PROC_NET_UDP6: &str = "/proc/net/udp6";
/// IANA service-name → port/proto map, at the path this platform keeps it.
///
/// Windows ships the same IANA file, just somewhere else — under
/// `%SystemRoot%\System32\drivers\etc`. Reading the host's own copy rather
/// than vendoring a table means the names match whatever the machine believes,
/// including anything a local admin added.
fn services_path() -> std::path::PathBuf {
    #[cfg(windows)]
    {
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
        std::path::PathBuf::from(root).join("System32/drivers/etc/services")
    }
    #[cfg(not(windows))]
    {
        std::path::PathBuf::from("/etc/services")
    }
}

/// Linux TCP socket state codes (the `st` column in `/proc/net/tcp`).
///
/// Only `LISTEN` (`0A`) is used by this plugin to filter listening sockets, but
/// the full table is shared with the connections plugin, which counts every
/// state. See `include/uapi/linux/net.h` / `net/tcp_states.h`.
#[cfg(target_os = "linux")]
pub(crate) const TCP_STATE_LISTEN: &str = "0A";
/// Linux UDP state for an unconnected socket, the listen-equivalent shown by
/// `/proc/net/udp{,6}`.
#[cfg(target_os = "linux")]
const UDP_STATE_UNCONNECTED: &str = "07";

/// A parsed row from `/proc/net/tcp` or `/proc/net/tcp6`.
///
/// Exposed (and tested) so the parsing logic can be verified without a live
/// `/proc`. `state_hex` is the raw two-hex-digit state code (`"0A"`, `"01"`, …);
/// callers translate it via [`state_name`].
#[cfg(any(target_os = "linux", test))]
pub(crate) struct TcpEntry {
    /// Raw hex state code, upper-cased (e.g. `"0A"`, `"01"`).
    pub state_hex: String,
    /// Local TCP port (host order).
    pub port: u16,
    /// Socket inode (column 9) — joins the socket to its owning process via
    /// the `/proc/<pid>/fd/* → socket:[inode]` links. Only the Linux
    /// collection path reads it; cross-platform parser tests just fill it.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub inode: u64,
}

/// Minimum seconds between full port scans. The set of listening ports is
/// slow-changing (a service has to start or stop), while the scan parses
/// `/proc/net/tcp{,6}` and — on the owner pass — walks every process's fd
/// directory. Measured at 6ms of every tick inline on a 256-process box and
/// 16ms on a busier one, for data that is usually identical to last time.
const SCAN_INTERVAL_SECS: u64 = 5;

/// TCP listening-ports statistics.
///
/// The scan runs on a **background thread** at [`SCAN_INTERVAL_SECS`]: it
/// parses `/proc/net/tcp{,6}` and walks every readable process's fd table to
/// attribute sockets to owners, which measured 6–16ms of every tick when it
/// ran inline. Listening ports change only when a service starts or stops,
/// so the cached snapshot is replayed between scans. The first scan is
/// inline so one-shot consumers see real data.
pub struct PortsPlugin {
    /// When true, collect unconnected UDP sockets too.
    include_udp: bool,
    /// Latest completed scan, shared with the background thread.
    snapshot: std::sync::Arc<std::sync::Mutex<Value>>,
    /// Guard so at most one scan runs at a time.
    scan_in_flight: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// When the last scan was dispatched.
    last_scan: Option<std::time::Instant>,
}

impl PortsPlugin {
    pub fn new() -> Self {
        Self {
            include_udp: false,
            snapshot: std::sync::Arc::new(std::sync::Mutex::new(empty_snapshot())),
            scan_in_flight: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            last_scan: None,
        }
    }

    /// Create a ports plugin that optionally includes unconnected UDP sockets.
    pub fn with_include_udp(include_udp: bool) -> Self {
        Self {
            include_udp,
            ..Self::new()
        }
    }
}

impl Default for PortsPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for PortsPlugin {
    fn name(&self) -> &'static str {
        "ports"
    }

    fn update(&mut self, _system: &sysinfo::System) {
        use std::sync::atomic::Ordering;

        let first = self.last_scan.is_none();
        let due = self
            .last_scan
            .is_none_or(|t| t.elapsed().as_secs() >= SCAN_INTERVAL_SECS);
        if due && !self.scan_in_flight.swap(true, Ordering::AcqRel) {
            self.last_scan = Some(std::time::Instant::now());
            let slot = std::sync::Arc::clone(&self.snapshot);
            let in_flight = std::sync::Arc::clone(&self.scan_in_flight);
            let include_udp = self.include_udp;
            let scan = move || {
                // Clears the in-flight flag even if this scan panics; without it a
                // panic here would stop this plugin scanning for the process's life.
                let _guard = crate::plugins::ScanGuard::new(in_flight, "ports");
                // `/etc/services` is read once per scan thread; it is a small
                // file and the OS page cache makes it effectively free.
                let services = load_services();
                let owners = scan_socket_owners();
                let snap = collect(&services, &owners, include_udp);
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = snap;
            };
            if first {
                scan();
            } else {
                std::thread::spawn(scan);
            }
        }
    }

    fn stats(&self) -> Value {
        self.snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// Build the empty/placeholder snapshot used before the first read and on
/// platforms without `/proc` support.
fn empty_snapshot() -> Value {
    json!({ "ports": [], "time": 0.0 })
}

/// Collect the current listening-port snapshot.
///
/// On Linux this walks `/proc/net/tcp{,6}` for TCP `LISTEN` rows and, when
/// enabled, `/proc/net/udp{,6}` for unconnected UDP rows. Elsewhere it returns
/// the empty placeholder. Failures (missing files, unreadable rows) degrade to
/// an empty list rather than propagating — a `/proc` outage should never crash
/// the monitor.
fn collect(services: &Services, owners: &HashMap<u64, (u32, String)>, include_udp: bool) -> Value {
    #[cfg(target_os = "linux")]
    {
        let tcp_tables: Vec<String> = [PROC_NET_TCP, PROC_NET_TCP6]
            .into_iter()
            .filter_map(|path| fs::read_to_string(path).ok())
            .collect();
        let udp_tables: Vec<String> = if include_udp {
            [PROC_NET_UDP, PROC_NET_UDP6]
                .into_iter()
                .filter_map(|path| fs::read_to_string(path).ok())
                .collect()
        } else {
            Vec::new()
        };
        let tcp_refs: Vec<&str> = tcp_tables.iter().map(String::as_str).collect();
        let udp_refs: Vec<&str> = udp_tables.iter().map(String::as_str).collect();
        let mut ports = collect_tables(&tcp_refs, &udp_refs, include_udp, services, owners);
        sort_public_ports(&mut ports);
        json!({ "ports": ports, "time": 0.0 })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (services, owners, include_udp);
        empty_snapshot()
    }
}

/// Sort machine-readable port rows by number, then protocol.
///
/// The public collector promises deterministic ascending output. Protocol is
/// part of the key because TCP and UDP listeners on the same port are distinct
/// rows; the TUI applies its separate relevance ordering only at draw time.
#[cfg(target_os = "linux")]
fn sort_public_ports(ports: &mut [Value]) {
    ports.sort_by(|a, b| {
        a["port"]
            .as_u64()
            .unwrap_or(0)
            .cmp(&b["port"].as_u64().unwrap_or(0))
            .then_with(|| {
                a["protocol"]
                    .as_str()
                    .unwrap_or("")
                    .cmp(b["protocol"].as_str().unwrap_or(""))
            })
    });
}

/// Collect socket-table fixtures, conditionally adding UDP rows.
///
/// Kept separate from filesystem reads so the include-UDP contract can be
/// tested without depending on the host's live `/proc` contents.
#[cfg(target_os = "linux")]
fn collect_tables(
    tcp_tables: &[&str],
    udp_tables: &[&str],
    include_udp: bool,
    services: &Services,
    owners: &HashMap<u64, (u32, String)>,
) -> Vec<Value> {
    let mut ports = Vec::new();
    for contents in tcp_tables {
        collect_socket_rows(
            contents,
            "tcp",
            TCP_STATE_LISTEN,
            services,
            owners,
            &mut ports,
        );
    }
    if include_udp {
        for contents in udp_tables {
            collect_socket_rows(
                contents,
                "udp",
                UDP_STATE_UNCONNECTED,
                services,
                owners,
                &mut ports,
            );
        }
    }
    ports
}

/// Append a JSON entry for each `LISTEN` row in `tcp_contents` to `out`.
///
/// The same port may be bound on several local addresses (e.g. `127.0.0.1:22`
/// and `0.0.0.0:22`); we de-duplicate by protocol and port number so each
/// listener appears once, keeping the first binding seen. TCP and UDP may both
/// legitimately use the same number. Ports are capped to avoid an unbounded
/// list on pathological hosts.
#[cfg(all(target_os = "linux", test))]
fn collect_listening(
    tcp_contents: &str,
    services: &Services,
    owners: &HashMap<u64, (u32, String)>,
    out: &mut Vec<Value>,
) {
    collect_socket_rows(tcp_contents, "tcp", TCP_STATE_LISTEN, services, owners, out);
}

/// Append matching rows from one Linux socket table, de-duplicating each
/// protocol/port pair while retaining the collector's 256-row safety cap.
#[cfg(target_os = "linux")]
fn collect_socket_rows(
    contents: &str,
    protocol: &'static str,
    selected_state: &str,
    services: &Services,
    owners: &HashMap<u64, (u32, String)>,
    out: &mut Vec<Value>,
) {
    let mut seen: HashSet<(String, u16)> = out
        .iter()
        .filter_map(|p| {
            let protocol = p["protocol"].as_str()?.to_string();
            let port = p["port"].as_u64().and_then(|n| u16::try_from(n).ok())?;
            Some((protocol, port))
        })
        .collect();

    for entry in parse_tcp_table(contents) {
        if out.len() >= 256 {
            break;
        }
        if entry.state_hex != selected_state {
            continue;
        }
        if !seen.insert((protocol.to_string(), entry.port)) {
            continue;
        }
        let service = services
            .get(&(entry.port, protocol))
            .cloned()
            .unwrap_or_default();
        // Owning process, when the socket inode maps to a readable process.
        let (pid, process) = owners
            .get(&entry.inode)
            .map(|(pid, name)| (json!(pid.to_string()), json!(name)))
            .unwrap_or((Value::Null, Value::Null));
        out.push(json!({
            "port": entry.port,
            "protocol": protocol,
            "state": if protocol == "udp" { "UNCONN" } else { state_name(&entry.state_hex) },
            "service": service,
            "pid": pid,
            "process": process,
        }));
    }
}

/// Parse `/proc/net/tcp` (or `/proc/net/tcp6`) into socket entries.
///
/// The first line is a column header (`sl  local_address …`) and is skipped.
/// Each subsequent line is whitespace-split; column 1 is `HEX_IP:HEX_PORT` and
/// column 3 is the two-hex-digit state code. Malformed rows are silently
/// dropped. The IP is little-endian and irrelevant to this plugin, so only the
/// port (the hex after the `:`) is parsed.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_tcp_table(contents: &str) -> Vec<TcpEntry> {
    contents
        .lines()
        .skip(1) // header
        .filter_map(parse_tcp_line)
        .collect()
}

/// Parse a single `/proc/net/tcp` data row into a [`TcpEntry`].
///
/// Returns `None` for the header, blank lines, or any row whose columns can't
/// be read. Public so the unit tests can exercise the parsing edge cases
/// without a live `/proc`.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_tcp_line(line: &str) -> Option<TcpEntry> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    let mut fields = line.split_whitespace();
    // Column 0: "sl:" (e.g. "0:"). Present but unused.
    fields.next()?;
    // Column 1: local_address as "HEX_IP:HEX_PORT".
    let local = fields.next()?;
    // Column 2: remote_address — skipped.
    fields.next()?;
    // Column 3: state as two hex digits (e.g. "0A").
    let state = fields.next()?;
    // Column 9 (after skipping tx/rx queues, timer, retransmits, uid,
    // timeout): the socket inode. Real /proc rows always carry it; a
    // truncated row parses with inode 0 (no owner attribution).
    let inode = fields
        .nth(5)
        .and_then(|f| f.parse::<u64>().ok())
        .unwrap_or(0);

    let port = local.rsplit(':').next()?;
    let port = u16::from_str_radix(port, 16).ok()?;

    Some(TcpEntry {
        state_hex: state.to_ascii_uppercase(),
        port,
        inode,
    })
}

/// Build the socket-inode → (pid, process name) map by walking every
/// readable `/proc/<pid>/fd` directory for `socket:[inode]` links — the same
/// technique `ss -p` and `lsof -i` use. Unreadable fd tables (other users'
/// processes, without root) are silently skipped; their ports simply show no
/// owner. Names come from `/proc/<pid>/comm`.
#[cfg(target_os = "linux")]
fn scan_socket_owners() -> HashMap<u64, (u32, String)> {
    let mut map = HashMap::new();
    let Ok(proc_entries) = fs::read_dir("/proc") else {
        return map;
    };
    for entry in proc_entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let fd_dir = entry.path().join("fd");
        let Ok(fds) = fs::read_dir(&fd_dir) else {
            continue; // not ours to read
        };
        let mut comm: Option<String> = None;
        for fd in fds.flatten() {
            let Ok(target) = fs::read_link(fd.path()) else {
                continue;
            };
            let Some(target) = target.to_str() else {
                continue;
            };
            let Some(inode) = target
                .strip_prefix("socket:[")
                .and_then(|rest| rest.strip_suffix(']'))
                .and_then(|n| n.parse::<u64>().ok())
            else {
                continue;
            };
            let name = comm
                .get_or_insert_with(|| {
                    fs::read_to_string(format!("/proc/{pid}/comm"))
                        .map(|c| c.trim().to_string())
                        .unwrap_or_default()
                })
                .clone();
            map.entry(inode).or_insert((pid, name));
        }
    }
    map
}

/// Non-Linux stub: no `/proc`, no attribution.
#[cfg(not(target_os = "linux"))]
fn scan_socket_owners() -> HashMap<u64, (u32, String)> {
    HashMap::new()
}

/// Translate a `/proc/net/tcp` hex state code into its symbolic name.
///
/// Codes follow the kernel's `tcp_states.h` (`01`=`ESTABLISHED`, …
/// `0A`=`LISTEN`). Unknown codes fall back to `"UNKNOWN"`.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn state_name(state_hex: &str) -> &'static str {
    match state_hex.to_ascii_uppercase().as_str() {
        "01" => "ESTABLISHED",
        "02" => "SYN_SENT",
        "03" => "SYN_RECV",
        "04" => "FIN_WAIT1",
        "05" => "FIN_WAIT2",
        "06" => "TIME_WAIT",
        "07" => "CLOSE",
        "08" => "CLOSE_WAIT",
        "09" => "LAST_ACK",
        "0A" => "LISTEN",
        "0B" => "CLOSING",
        "0C" => "NEW_SYN_RECV",
        _ => "UNKNOWN",
    }
}

/// Load the `(port, protocol) → service-name` map from `/etc/services`.
///
/// The file format is `name  port/proto  [aliases…]  [# comment]`. TCP and
/// UDP entries are both retained because the same number may have distinct
/// names. A missing or unreadable file yields an empty map (service names
/// simply won't resolve).
pub(crate) fn load_services() -> Services {
    match fs::read_to_string(services_path()) {
        Ok(contents) => parse_services(&contents),
        // No services file (a container with a trimmed base image, say):
        // ports still enumerate, they just show no name.
        Err(_) => HashMap::new(),
    }
}

/// Parse an IANA services file into protocol-aware service names.
///
/// Separate from reading it so parsing can be tested against a fixture rather
/// than whatever the host happens to have. Only TCP and UDP are relevant to
/// this plugin; other protocol definitions are ignored.
fn parse_services(contents: &str) -> Services {
    let mut map = HashMap::new();
    for line in contents.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // The port/proto token is always the second whitespace-delimited field
        // (the first is the service name). Aliases and comments follow.
        let mut fields = line.split_whitespace();
        let name = match fields.next() {
            Some(n) => n.to_string(),
            None => continue,
        };
        let Some(port_proto) = fields.next() else {
            continue;
        };
        let Some((port_str, proto)) = port_proto.split_once('/') else {
            continue;
        };
        let protocol = if proto.eq_ignore_ascii_case("tcp") {
            "tcp"
        } else if proto.eq_ignore_ascii_case("udp") {
            "udp"
        } else {
            continue;
        };
        if let Ok(port) = port_str.parse::<u16>() {
            // First definition per protocol wins, matching `/etc/services` convention.
            map.entry((port, protocol)).or_insert(name);
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_is_ports() {
        assert_eq!(PortsPlugin::new().name(), "ports");
    }

    #[test]
    fn stats_has_ports_and_time() {
        let mut p = PortsPlugin::new();
        p.update(&sysinfo::System::new());
        let s = p.stats();
        assert!(s.get("ports").is_some());
        assert!(s.get("time").is_some());
        assert!(s["ports"].is_array());
    }

    #[test]
    fn empty_snapshot_is_well_formed() {
        let s = empty_snapshot();
        assert!(s["ports"].is_array());
        assert!(s["ports"].as_array().unwrap().is_empty());
        assert_eq!(s["time"], 0.0);
    }

    // ----- /proc/net/tcp line parsing -----

    #[test]
    fn parse_tcp_line_extracts_port_and_state() {
        // A real LISTEN row from /proc/net/tcp: 127.0.0.1:43925, state 0A.
        let line = "   0: 0100007F:AB95 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 5165888 1 0000000000000000 100 0 0 10 0";
        let entry = parse_tcp_line(line).expect("parses");
        assert_eq!(entry.port, 0xAB95); // 43925
        assert_eq!(entry.state_hex, "0A");
    }

    #[test]
    fn parse_tcp_line_lowercases_port_and_uppercases_state() {
        // Port hex may be lowercase; state may be lowercase. Both should normalize.
        let line = "   1: 00000000:0016 00000000:0000 0a 00:00000000 00000000 0 0 12345 1 0 0 10 0";
        let entry = parse_tcp_line(line).expect("parses");
        assert_eq!(entry.port, 22);
        assert_eq!(entry.state_hex, "0A");
    }

    #[test]
    fn parse_tcp_line_skips_header_and_blank() {
        assert!(parse_tcp_line("  sl  local_address rem_address   st tx_queue:rx_queue").is_none());
        assert!(parse_tcp_line("").is_none());
        assert!(parse_tcp_line("    ").is_none());
    }

    #[test]
    fn parse_tcp_line_rejects_truncated_rows() {
        // Missing state column.
        assert!(parse_tcp_line("   0: 0100007F:AB95 00000000:0000").is_none());
        // Bad port hex.
        assert!(parse_tcp_line("   0: 0100007F:ZZZZ 00000000:0000 0A 0 0").is_none());
    }

    #[test]
    fn parse_tcp_table_skips_header_and_collects_entries() {
        let contents = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:AB95 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 5165888 1 0000000000000000 100 0 0 10 0
   1: 0100007F:0016 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 5165889 1 0000000000000000 100 0 0 10 0
   2: 0100007F:9CC7 0A0B0C0D:0050 01 00000000:00000000 00:00000000 00000000  1000        0 10500710 1 0000000000000000 100 0 0 10 0
";
        let entries = parse_tcp_table(contents);
        assert_eq!(entries.len(), 3, "header should be skipped");
        assert_eq!(entries[0].port, 0xAB95);
        assert_eq!(entries[0].state_hex, "0A");
        assert_eq!(entries[1].port, 22);
        assert_eq!(entries[2].state_hex, "01"); // ESTABLISHED
    }

    // ----- state-name lookup -----

    #[test]
    fn state_name_maps_all_known_codes() {
        assert_eq!(state_name("01"), "ESTABLISHED");
        assert_eq!(state_name("06"), "TIME_WAIT");
        assert_eq!(state_name("08"), "CLOSE_WAIT");
        assert_eq!(state_name("0A"), "LISTEN");
        assert_eq!(state_name("0a"), "LISTEN"); // case-insensitive
        assert_eq!(state_name("FF"), "UNKNOWN");
        assert_eq!(state_name(""), "UNKNOWN");
    }

    // ----- /etc/services lookup -----

    #[test]
    fn load_services_resolves_tcp_ports() {
        // A fixture in the real file's shape: comments, aliases, both protos,
        // and duplicate ports.
        let fixture = "\
# Network services, Internet style
echo            7/tcp
echo            7/udp
ftp             21/tcp
ssh             22/tcp    # SSH Remote Login Protocol
http            80/tcp    www www-http
https           443/tcp
  \n\
domain          53/udp
malformed-line
noslash         99
";
        let services = parse_services(fixture);
        assert_eq!(services.get(&(22, "tcp")).map(String::as_str), Some("ssh"));
        assert_eq!(services.get(&(80, "tcp")).map(String::as_str), Some("http"));
        assert_eq!(
            services.get(&(443, "tcp")).map(String::as_str),
            Some("https")
        );
        assert_eq!(
            services.get(&(53, "udp")).map(String::as_str),
            Some("domain")
        );
        assert_eq!(services.get(&(53, "tcp")), None);
        // Neither malformed line may derail the rest of the file.
        assert_eq!(services.get(&(99, "tcp")), None);
        assert_eq!(services.get(&(21, "tcp")).map(String::as_str), Some("ftp"));
    }

    /// The host's own file, whatever it contains. Loose on purpose: the
    /// contents differ per platform, so all that can be asserted is that a
    /// present file parses to something and an absent one is survivable.
    #[test]
    fn load_services_reads_the_host_file_when_present() {
        let map = load_services();
        if services_path().exists() {
            assert!(
                !map.is_empty(),
                "{} exists but produced no entries",
                services_path().display()
            );
        }
        // No assertion otherwise: a machine without the file is valid, and
        // ports simply show without names.
    }

    #[test]
    fn load_services_keeps_protocol_specific_names() {
        let services = parse_services("exec 512/tcp\nbiff 512/udp\nntp 123/udp\n");
        assert_eq!(
            services.get(&(512, "tcp")).map(String::as_str),
            Some("exec")
        );
        assert_eq!(
            services.get(&(512, "udp")).map(String::as_str),
            Some("biff")
        );
        assert_eq!(services.get(&(123, "udp")).map(String::as_str), Some("ntp"));
        assert_eq!(services.get(&(123, "tcp")), None);
    }

    // ----- end-to-end collection (Linux only) -----

    #[cfg(target_os = "linux")]
    #[test]
    fn udp_rows_are_parsed_and_gated_by_include_udp() {
        let tcp = "  sl  local_address rem_address   st\n   0: 00000000:0016 00000000:0000 0A\n";
        let udp = "  sl  local_address rem_address   st\n   0: 00000000:1F40 00000000:0000 07\n";
        let mut services = HashMap::new();
        services.insert((8000, "udp"), "dev-udp".to_string());
        let owners = HashMap::new();

        let tcp_only = collect_tables(&[tcp], &[udp], false, &services, &owners);
        assert_eq!(tcp_only.len(), 1);
        assert_eq!(tcp_only[0]["protocol"], "tcp");

        let with_udp = collect_tables(&[tcp], &[udp], true, &services, &owners);
        assert_eq!(with_udp.len(), 2);
        assert_eq!(with_udp[1]["port"], 8000);
        assert_eq!(with_udp[1]["protocol"], "udp");
        assert_eq!(with_udp[1]["state"], "UNCONN");
        assert_eq!(with_udp[1]["service"], "dev-udp");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn tcp_and_udp_may_share_a_port_number() {
        let tcp = "  sl  local_address rem_address   st\n   0: 00000000:0035 00000000:0000 0A\n";
        let udp = "  sl  local_address rem_address   st\n   0: 00000000:0035 00000000:0000 07\n";
        let out = collect_tables(&[tcp], &[udp], true, &HashMap::new(), &HashMap::new());
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["protocol"], "tcp");
        assert_eq!(out[1]["protocol"], "udp");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn collect_listening_dedupes_and_resolves() {
        // Two LISTEN sockets on port 22 (different local addrs) + one
        // ESTABLISHED socket that must be ignored.
        let contents = "\
  sl  local_address rem_address   st
   0: 00000000:0016 00000000:0000 0A
   1: 0100007F:0016 00000000:0000 0A
   2: 0100007F:9CC7 0A0B0C0D:0050 01
";
        let mut services = HashMap::new();
        services.insert((22, "tcp"), "ssh".to_string());
        let mut out = Vec::new();
        collect_listening(contents, &services, &HashMap::new(), &mut out);
        // De-duplicated to a single port-22 entry; ESTABLISHED excluded.
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["port"], 22);
        assert_eq!(out[0]["protocol"], "tcp");
        assert_eq!(out[0]["state"], "LISTEN");
        assert_eq!(out[0]["service"], "ssh");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn collect_listening_service_blank_when_unknown() {
        // A listening port with no /etc/services entry → empty service string.
        let contents =
            "  sl  local_address rem_address   st\n   0: 00000000:ABCD 00000000:0000 0A\n";
        let services = HashMap::new();
        let mut out = Vec::new();
        collect_listening(contents, &services, &HashMap::new(), &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["port"], 0xABCD);
        assert_eq!(out[0]["service"], "");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn public_port_sort_orders_by_number_then_protocol_without_deduping() {
        let mut out = vec![
            json!({"port": 80, "protocol": "udp"}),
            json!({"port": 80, "protocol": "tcp"}),
            json!({"port": 22, "protocol": "tcp"}),
        ];

        sort_public_ports(&mut out);

        let keys: Vec<(u64, &str)> = out
            .iter()
            .map(|p| {
                (
                    p["port"].as_u64().expect("numeric port"),
                    p["protocol"].as_str().expect("protocol"),
                )
            })
            .collect();
        assert_eq!(keys, vec![(22, "tcp"), (80, "tcp"), (80, "udp")]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn parse_tcp_line_reads_socket_inode_from_full_row() {
        // A realistic /proc/net/tcp row (all columns). Inode is column 9.
        let line = "   0: 00000000:0016 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 123456 1 0000000000000000 100 0 0 10 0";
        let e = parse_tcp_line(line).expect("parses");
        assert_eq!(e.port, 22);
        assert_eq!(e.inode, 123_456);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn collect_listening_joins_owner_by_inode() {
        let contents = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   0: 00000000:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 777 1\n";
        let services = HashMap::new();
        let mut owners = HashMap::new();
        owners.insert(777u64, (4242u32, "llama-server".to_string()));
        let mut out = Vec::new();
        collect_listening(contents, &services, &owners, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["port"], 8080);
        assert_eq!(out[0]["pid"], "4242");
        assert_eq!(out[0]["process"], "llama-server");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn scan_socket_owners_attributes_our_own_listener() {
        // Bind a real socket, then confirm the /proc scan maps one of OUR
        // fd inodes back to this process — the exact join `ss -p` performs.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let owners = scan_socket_owners();
        let me = std::process::id();
        assert!(
            owners.values().any(|(pid, _)| *pid == me),
            "own listening socket must be attributed to this process"
        );
        drop(listener);
    }
}
