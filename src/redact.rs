//! Redaction of identifying and secret values in a snapshot (`--redact`).
//!
//! Two problems, one answer.
//!
//! A monitor's snapshot names the machine it watches: hostname, public IP,
//! login names, home-directory paths, wifi SSID, disk serial numbers, cloud
//! instance identifiers. That is exactly right when you are watching your own
//! box and exactly wrong in a screenshot, a bug report, or a recording handed
//! to somebody else.
//!
//! Separately, **process command lines carry secrets**. `--token`,
//! `--password`, `AWS_SECRET_ACCESS_KEY=…`, a database URL with credentials
//! in it — all of it sits in `/proc/<pid>/cmdline`, readable by anything that
//! can read this API. Server mode's token protects the port; it does nothing
//! about the argv itself.
//!
//! Redaction is applied to the snapshot **at the point of production**, so
//! every consumer sees the same redacted document: the TUI, the web console,
//! the REST API, `/metrics`, the exporters, the flight recorder and a
//! `--stdout-json` dump. There is no path that sees the unredacted version
//! while the flag is on.
//!
//! What it does NOT do: the values are replaced, not encrypted or hashed into
//! something recoverable. Redacted output cannot be un-redacted, and two
//! machines' redacted snapshots may look alike. That is the point.

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use serde_json::Value;

/// Whether redaction is on for this process. Set once from `main`.
static ENABLED: AtomicBool = AtomicBool::new(false);

/// Turn redaction on or off for the whole process.
///
/// A process-wide switch rather than a parameter threaded through every
/// collection path: the point is that no consumer can accidentally get the
/// unredacted snapshot, and an argument that can be omitted is an argument
/// that will be.
pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

/// Whether redaction is on.
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Placeholder for a redacted secret. Deliberately visible: a screenshot
/// should show that something was removed, not pretend nothing was there.
pub const MASK: &str = "***";

/// Flag and environment-variable names whose *value* is a secret.
const SECRET_KEYS: [&str; 16] = [
    "token",
    "pass",
    "passphrase",
    "pwd",
    "bearer",
    "password",
    "passwd",
    "secret",
    "apikey",
    "api-key",
    "api_key",
    "credential",
    "credentials",
    "auth",
    "access-key",
    "access_key",
];

/// The identifiers this machine is known by, read from the snapshot before
/// anything is masked.
struct Identity {
    /// The real hostname, if the snapshot carries one.
    host: Option<String>,
    /// Real login name → alias, for every user seen in the process list.
    users: Vec<(String, String)>,
}

impl Identity {
    fn from_snapshot(snap: &Value) -> Self {
        let host = snap
            .get("system")
            .and_then(|s| s.get("hostname"))
            .and_then(|v| v.as_str())
            .filter(|h| h.len() >= 3) // too short to replace safely
            .map(str::to_owned)
            .or_else(|| sysinfo::System::host_name().filter(|h| h.len() >= 3));

        // Every user the process list mentions, plus whoever is running this
        // process — the login name shows up in places no plugin owns
        // (`sshd-session: marie@pts/3`).
        let mut names: Vec<String> = Vec::new();
        for list in ["processes", "top_cpu", "top_mem"] {
            if let Some(rows) = snap
                .get("processcount")
                .and_then(|pc| pc.get(list))
                .and_then(|v| v.as_array())
            {
                for row in rows {
                    if let Some(u) = row.get("user").and_then(|v| v.as_str())
                        && !u.is_empty()
                        && !names.iter().any(|n| n == u)
                    {
                        names.push(u.to_string());
                    }
                }
            }
        }
        for u in human_login_names() {
            if !names.iter().any(|n| n == &u) {
                names.push(u);
            }
        }
        // Longest first: replacing `marie` before `mariesantos` would leave
        // `santos` behind.
        names.sort_by_key(|n| std::cmp::Reverse(n.len()));
        let users = names
            .into_iter()
            .filter(|n| n.len() >= 3)
            .map(|n| {
                let alias = alias_user(&n);
                (n, alias)
            })
            .filter(|(n, alias)| n != alias) // a kept role is not renamed
            .collect();
        Identity { host, users }
    }

    /// Replace every identifier in one string.
    fn scrub(&self, text: &str) -> String {
        let mut out = mask_ips(&mask_sids(&mask_home(text)));
        if let Some(host) = &self.host {
            // Substring, not whole word: a hostname turns up inside derived
            // names like `basalt-2.local`.
            if out.contains(host.as_str()) {
                out = out.replace(host.as_str(), "host");
            }
        }
        for (name, alias) in &self.users {
            if out.contains(name.as_str()) {
                out = replace_word(&out, name, alias);
            }
        }
        out
    }
}

/// Replace `needle` with `with`, but only where it stands alone rather than
/// inside a longer word — a three-letter login name would otherwise rewrite
/// half the command lines on the box.
fn replace_word(text: &str, needle: &str, with: &str) -> String {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find(needle) {
        let before_ok = rest[..pos].chars().next_back().is_none_or(|c| !is_word(c));
        let after = &rest[pos + needle.len()..];
        let after_ok = after.chars().next().is_none_or(|c| !is_word(c));
        out.push_str(&rest[..pos]);
        if before_ok && after_ok {
            out.push_str(with);
        } else {
            out.push_str(needle);
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Redact a whole snapshot in place. A no-op unless [`set_enabled`] was
/// called with `true`.
pub fn apply(snap: &mut Value) {
    if !enabled() {
        return;
    }
    // Read the identifiers before masking overwrites them.
    let identity = Identity::from_snapshot(snap);
    redact_host(snap);
    redact_network(snap);
    redact_processes(snap);
    redact_hardware(snap);
    redact_fleet(snap);
    // Then sweep every remaining string. The structural passes above cover
    // the fields we know about; this covers the ones we don't — the hostname
    // inside `avahi-daemon: running [host-2.local]`, the login name inside
    // `sshd-session: user@pts/3`. Enumerating plugins would be whack-a-mole,
    // and the guarantee is meant to be "these strings do not appear".
    sweep(snap, &identity);
}

/// Redact a snapshot that was not collected here: a recording being replayed,
/// or one fetched from another machine.
///
/// Which of its users are people is that machine's knowledge, not ours, so
/// every name that isn't one of our own service accounts counts as a person.
pub fn apply_foreign(snap: &mut Value) {
    if !enabled() {
        return;
    }
    let mut names = foreign_logins().lock().unwrap_or_else(|e| e.into_inner());
    for list in ["processes", "top_cpu", "top_mem", "process_tree"] {
        let rows = snap["processcount"][list].as_array();
        for user in rows
            .into_iter()
            .flatten()
            .filter_map(|r| r["user"].as_str())
        {
            if !user.is_empty() && !is_service_account(user) {
                names.insert(user.to_string());
            }
        }
    }
    drop(names);
    apply(snap);
}

/// Apply [`Identity::scrub`] to every string value in the document.
fn sweep(node: &mut Value, identity: &Identity) {
    match node {
        Value::String(text) => {
            let scrubbed = identity.scrub(text);
            if &scrubbed != text {
                *text = scrubbed;
            }
        }
        Value::Array(items) => {
            for item in items {
                sweep(item, identity);
            }
        }
        Value::Object(map) => {
            for (_, v) in map.iter_mut() {
                sweep(v, identity);
            }
        }
        _ => {}
    }
}

/// Hostname and the paths that embed a login name.
fn redact_host(snap: &mut Value) {
    // Distribution and kernel stay: they are what makes a screenshot
    // informative, and they do not identify a machine.
    if let Some(sys) = snap.get_mut("system").and_then(|v| v.as_object_mut())
        && let Some(h) = sys.get_mut("hostname")
    {
        *h = Value::String("host".into());
    }
    if let Some(folders) = snap
        .get_mut("folders")
        .and_then(|v| v.get_mut("folders"))
        .and_then(|v| v.as_array_mut())
    {
        for entry in folders {
            if let Some(path) = entry
                .get_mut("path")
                .and_then(|v| v.as_str().map(mask_home))
            {
                entry["path"] = Value::String(path);
            }
        }
    }
}

/// Addresses, and the wifi network the machine is sitting on.
fn redact_network(snap: &mut Value) {
    if let Some(ip) = snap.get_mut("ip").and_then(|v| v.as_object_mut()) {
        for key in ["public_ip", "address", "private_ip", "gateway"] {
            if let Some(v) = ip.get_mut(key)
                && let Some(text) = v.as_str()
            {
                *v = Value::String(mask_ip(text));
            }
        }
    }
    // One entry per interface, each with its own SSID — a network name says
    // where the machine physically is.
    if let Some(nets) = snap
        .get_mut("wifi")
        .and_then(|v| v.get_mut("wifi"))
        .and_then(|v| v.as_array_mut())
    {
        for net in nets {
            if let Some(ssid) = net.get_mut("ssid")
                && ssid.is_string()
            {
                *ssid = Value::String("wifi-network".into());
            }
        }
    }
    // Listening ports and connections carry remote addresses.
    for (plugin, list, fields) in [
        (
            "connections",
            "connections",
            ["local_address", "remote_address"],
        ),
        ("ports", "ports", ["address", "process"]),
    ] {
        if let Some(rows) = snap
            .get_mut(plugin)
            .and_then(|v| v.get_mut(list))
            .and_then(|v| v.as_array_mut())
        {
            for row in rows {
                for field in fields {
                    if let Some(v) = row.get_mut(field)
                        && let Some(text) = v.as_str()
                    {
                        // `process` is a command name, not an address; only
                        // its home-path form needs masking.
                        *v = Value::String(if field == "process" {
                            mask_home(text)
                        } else {
                            mask_address(text)
                        });
                    }
                }
            }
        }
    }
}

/// The big one: command lines, users, and everything derived from them.
fn redact_processes(snap: &mut Value) {
    let Some(pc) = snap.get_mut("processcount").and_then(|v| v.as_object_mut()) else {
        return;
    };
    for list in ["processes", "top_cpu", "top_mem"] {
        if let Some(rows) = pc.get_mut(list).and_then(|v| v.as_array_mut()) {
            for row in rows {
                redact_process_row(row);
            }
        }
    }
    if let Some(tree) = pc.get_mut("process_tree").and_then(|v| v.as_array_mut()) {
        for node in tree {
            redact_tree_node(node, 0);
        }
    }
}

fn redact_process_row(row: &mut Value) {
    if let Some(v) = row.get_mut("cmdline")
        && let Some(text) = v.as_str()
    {
        *v = Value::String(mask_fqdns(&mask_secrets(&mask_home(text))));
    }
    if let Some(v) = row.get_mut("cmd_basename")
        && let Some(text) = v.as_str()
    {
        *v = Value::String(mask_home(text));
    }
    if let Some(v) = row.get_mut("user")
        && let Some(name) = v.as_str()
    {
        *v = Value::String(alias_user(name));
    }
}

/// Redact one tree node and its children.
///
/// Depth-bounded rather than trusting the input: this walks a JSON document
/// that came from somewhere else — a remote host over `--client`, a replayed
/// black-box dump, a hand-edited file — and a deeply nested or self-referential
/// `children` array would otherwise overflow the stack. The tree builders keep
/// their own output acyclic, but redaction is not always looking at their
/// output.
fn redact_tree_node(node: &mut Value, depth: u32) {
    const MAX_DEPTH: u32 = 256;
    redact_process_row(node);
    if depth >= MAX_DEPTH {
        return;
    }
    if let Some(children) = node.get_mut("children").and_then(|v| v.as_array_mut()) {
        for child in children {
            redact_tree_node(child, depth + 1);
        }
    }
}

/// Serial numbers and cloud instance identifiers name one specific machine.
fn redact_hardware(snap: &mut Value) {
    if let Some(disks) = snap
        .get_mut("smart")
        .and_then(|v| v.get_mut("smart"))
        .and_then(|v| v.as_array_mut())
    {
        for disk in disks {
            for field in ["serial", "serial_number", "wwn"] {
                if let Some(v) = disk.get_mut(field)
                    && v.is_string()
                {
                    *v = Value::String(MASK.into());
                }
            }
        }
    }
    if let Some(cloud) = snap.get_mut("cloud").and_then(|v| v.as_object_mut()) {
        for field in [
            "instance_id",
            "instance-id",
            "account_id",
            "hostname",
            "name",
        ] {
            if let Some(v) = cloud.get_mut(field)
                && v.is_string()
            {
                *v = Value::String(MASK.into());
            }
        }
    }
}

/// Fleet members are named by hostname and by the address used to reach them.
fn redact_fleet(snap: &mut Value) {
    if let Some(hosts) = snap.get_mut("fleet").and_then(|v| v.as_array_mut()) {
        apply_fleet(hosts);
    }
}

/// Redact a list of fleet host summaries in place.
///
/// Public because `/api/4/fleet` is composed in the handler from the poller's
/// slot rather than collected as part of a snapshot, so it never passes
/// through [`apply`] — the fleet page went on showing real host names and
/// tailnet addresses after everything else was redacted.
pub fn apply_fleet(hosts: &mut [Value]) {
    if !enabled() {
        return;
    }
    for host in hosts {
        // The alias comes from the target, so a host keeps the same name in
        // `/api/4/fleet` and in `/api/4/fleet/history` — the comparison chart
        // joins the two by name.
        let target = host
            .get("target")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let alias = alias_host(&target);
        if let Some(v) = host.get_mut("hostname") {
            *v = Value::String(alias.clone());
        }
        if let Some(v) = host.get_mut("target") {
            let port = target
                .rsplit_once(':')
                .map(|(_, p)| p.to_string())
                .filter(|p| p.chars().all(|c| c.is_ascii_digit()) && !p.is_empty())
                .unwrap_or_else(|| "61208".to_string());
            *v = Value::String(if target.is_empty() || target == "local" {
                target
            } else {
                format!("{alias}:{port}")
            });
        }
    }
}

/// A stable alias for one fleet member, keyed by the address used to reach it.
///
/// The local host has no target and is simply `host`; the rest are numbered in
/// the order they are first seen, and keep that number for the process's
/// lifetime so a chart's lines don't rename themselves between polls.
pub fn alias_host(target: &str) -> String {
    // The hub summarises itself with the literal target "local".
    if target.is_empty() || target == "local" {
        return "host".to_string();
    }
    static ALIASES: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    let map = ALIASES.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = map.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(alias) = map.get(target) {
        return alias.clone();
    }
    let alias = format!("host-{}", map.len() + 1);
    map.insert(target.to_string(), alias.clone());
    alias
}

/// Rewrite the keys of a per-target map (`/api/4/fleet/history`) through the
/// same aliases, so the fleet chart can still join history to hosts.
pub fn apply_fleet_history_keys(hist: &mut Value) {
    if !enabled() {
        return;
    }
    let Some(map) = hist.as_object() else {
        return;
    };
    let remapped: serde_json::Map<String, Value> = map
        .iter()
        .map(|(target, series)| {
            let key = if target == "local" {
                target.clone()
            } else {
                format!("{}:{}", alias_host(target), port_of(target))
            };
            (key, series.clone())
        })
        .collect();
    *hist = Value::Object(remapped);
}

fn port_of(target: &str) -> String {
    target
        .rsplit_once(':')
        .map(|(_, p)| p.to_string())
        .filter(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
        .unwrap_or_else(|| "61208".to_string())
}

/// Replace a home directory with a generic one, wherever it appears in a
/// string: `/home/jane/src/x` → `/home/user/src/x`, and the forms of macOS
/// (`/Users`) and Windows (`C:\\Users`). Paths are most of what makes a
/// command line identifying.
pub fn mask_home(text: &str) -> String {
    const ROOTS: [&str; 3] = ["/home/", "/Users/", "\\Users\\"];
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let next = |rest: &str| {
        let found = ROOTS.iter().filter_map(|r| Some((rest.find(r)?, r.len())));
        found.min()
    };
    while let Some((pos, len)) = next(rest) {
        out.push_str(&rest[..pos + len]);
        out.push_str("user");
        // Skip the real login name: up to the next separator.
        let name = &rest[pos + len..];
        let end = name
            .find(|c: char| matches!(c, '/' | '\\' | ':' | '"') || c.is_whitespace())
            .unwrap_or(name.len());
        rest = &name[end..];
    }
    out.push_str(rest);
    out
}

/// Replace the part of a Windows account ID that names one machine or domain:
/// `S-1-5-21-111-222-333-1001` → `S-1-5-21-0-0-0-1001`.
fn mask_sids(text: &str) -> String {
    const PREFIX: &str = "S-1-5-21-";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find(PREFIX) {
        let (before, tail) = rest.split_at(pos + PREFIX.len());
        out.push_str(before);
        let end = tail.find(|c: char| c != '-' && !c.is_ascii_digit());
        let (numbers, after) = tail.split_at(end.unwrap_or(tail.len()));
        for (i, number) in numbers.split('-').enumerate() {
            out.push_str(if i > 0 { "-" } else { "" });
            out.push_str(if i < 3 { "0" } else { number });
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Replace other machines' host names with a documentation name, keeping any
/// port.
///
/// The local hostname is handled by the identity sweep; *other* machines
/// arrive inside command lines, where `--fleet box.tailnet.ts.net:61208`
/// names a whole fleet.
///
/// Deciding what is a host name from text alone is where this gets
/// interesting: `app.test.js` has the same shape as `a.b.net`. Dots are not
/// enough, so a token is masked only when it looks like a host AND the
/// context agrees — it carries a numeric port, follows a flag that takes a
/// host, or ends in a suffix that is a private network by definition
/// (`.ts.net`, `.local`, `.internal`, `.lan`). A filename with dots keeps its
/// name; a tailnet address does not.
pub fn mask_fqdns(text: &str) -> String {
    /// Suffixes that are always a machine on somebody's private network.
    const PRIVATE_SUFFIXES: [&str; 6] = [
        ".ts.net",
        ".local",
        ".internal",
        ".lan",
        ".home.arpa",
        ".localdomain",
    ];
    /// Flags whose value is a host.
    const HOST_FLAGS: [&str; 10] = [
        "host", "hosts", "fleet", "server", "target", "targets", "client", "peer", "node", "addr",
    ];

    /// What separates one host from the next inside a single argument: a
    /// list, a `flag=value` pair, a URL, `user@host`.
    const BETWEEN: [char; 9] = [',', '=', '/', '@', '"', '\'', '[', ']', ';'];

    let mut out: Vec<String> = Vec::new();
    let mut prev_is_host_flag = false;
    for token in text.split(' ') {
        let flag_context = prev_is_host_flag
            || token
                .split_once('=')
                .is_some_and(|(flag, _)| is_host_flag(flag, &HOST_FLAGS));
        let masked: String = token
            .split_inclusive(BETWEEN)
            .map(|piece| {
                let body = piece.trim_end_matches(BETWEEN);
                let end = &piece[body.len()..];
                let (host, port) = match body.rsplit_once(':') {
                    Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => {
                        (h, Some(p))
                    }
                    _ => (body, None),
                };
                let lower = host.to_ascii_lowercase();
                let private = PRIVATE_SUFFIXES.iter().any(|s| lower.ends_with(s));
                let labels = if private { 2 } else { 3 };
                if !(looks_like_host(host, labels) && (private || port.is_some() || flag_context)) {
                    return piece.to_string();
                }
                match port {
                    Some(p) => format!("host.example:{p}{end}"),
                    None => format!("host.example{end}"),
                }
            })
            .collect();
        prev_is_host_flag = is_host_flag(token, &HOST_FLAGS);
        out.push(masked);
    }
    out.join(" ")
}

fn is_host_flag(token: &str, flags: &[&str]) -> bool {
    let bare = token.trim_start_matches('-').to_ascii_lowercase();
    token.starts_with('-') && flags.contains(&bare.as_str())
}

/// Whether `token` has the shape of a host name with at least `min_labels` parts.
fn looks_like_host(token: &str, min_labels: usize) -> bool {
    let labels: Vec<&str> = token.split('.').collect();
    if token.len() < 5 || labels.len() < min_labels {
        return false;
    }
    // A final label that is alphabetic is a TLD; all-numeric means an IP.
    let tld = labels[labels.len() - 1];
    if tld.len() < 2 || !tld.chars().all(|c| c.is_ascii_alphabetic()) {
        return false;
    }
    labels
        .iter()
        .all(|l| !l.is_empty() && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
}

/// Join a process's arguments into one command line, with secrets masked first
/// when redaction is on.
///
/// This is the last place that knows where each argument ends. Once they are
/// joined with spaces, `--password "correct horse"` and `--password correct
/// horse` are the same text, and half of the password would stay behind.
pub fn join_args(args: &[String]) -> String {
    let line = if enabled() {
        mask_args(args).join(" ")
    } else {
        args.join(" ")
    };
    // One line for one process: a script passed as an argument brings its own
    // line breaks, and a terminal drops them and runs the words together.
    line.replace(|c: char| c.is_control(), " ")
}

/// Mask the secrets in a list of arguments: `--token VALUE`, `--token=VALUE`,
/// `KEY=VALUE`, credentials inside a URL, and all of these inside an argument
/// that is itself a command (`sh -c "…"`).
fn mask_args(args: &[String]) -> Vec<String> {
    let mut mask_next = false;
    let mut short = ShortFlag::default();
    args.iter()
        .map(|arg| {
            if std::mem::take(&mut mask_next) && !is_flag(arg) {
                return MASK.to_string();
            }
            if let Some(masked) = short.mask(arg) {
                return masked;
            }
            match arg.split_once('=') {
                Some((key, _)) if is_secret_key(key) => return format!("{key}={MASK}"),
                None if is_secret_key(arg) => mask_next = true,
                _ => {}
            }
            if arg.contains(char::is_whitespace) {
                mask_secrets(arg)
            } else {
                mask_url(arg).unwrap_or_else(|| arg.clone())
            }
        })
        .collect()
}

/// Programs that take a password behind a one-letter flag, which names it for
/// nobody but them: the program, its flags, whether a user name comes first
/// (`me:secret`), and whether the value may be a word of its own.
type ShortFlags = (&'static str, &'static [&'static str], bool, bool);
const SHORT_FLAGS: [ShortFlags; 5] = [
    ("mysql", &["-p"], false, false),
    ("mariadb", &["-p"], false, false),
    ("sshpass", &["-p"], false, true),
    ("redis-cli", &["-a"], false, true),
    ("curl", &["-u", "--user", "-U", "--proxy-user"], true, true),
];

/// Reads a command line word by word and knows which program it has passed.
#[derive(Default)]
struct ShortFlag {
    program: Option<ShortFlags>,
    value_next: bool,
}

impl ShortFlag {
    /// The masked form of `word`, if it holds such a password.
    fn mask(&mut self, word: &str) -> Option<String> {
        let name = word.rsplit(['/', '\\']).next().unwrap_or(word);
        let known = |(program, ..): &&ShortFlags| {
            // `mysqldump` and `mysqladmin` read it the same way.
            name == *program || (program.starts_with('m') && name.starts_with(program))
        };
        if let Some(found) = SHORT_FLAGS.iter().find(known) {
            self.program = Some(*found);
            return None;
        }
        let (_, flags, after_user, own_word) = self.program?;
        let hide = |value: &str| match value.split_once(':') {
            Some((user, _)) if after_user => Some(format!("{user}:{MASK}")),
            _ if after_user => None,
            _ => Some(MASK.to_string()),
        };
        if std::mem::take(&mut self.value_next) {
            return hide(word);
        }
        if flags.contains(&word) {
            self.value_next = own_word;
            return None;
        }
        let short = flags.iter().filter(|flag| flag.len() == 2);
        let (flag, value) = short
            .filter_map(|flag| Some((flag, word.strip_prefix(flag)?)))
            .next()?;
        hide(value).map(|value| format!("{flag}{value}"))
    }
}

/// Whether an argument is another flag rather than the value of the one before
/// it. A password may start with a dash, so `-x9kq` counts as a value.
fn is_flag(arg: &str) -> bool {
    arg.starts_with("--") || (arg.starts_with('-') && arg.chars().count() == 2)
}

/// Mask secret-looking values in a command line whose arguments are already
/// joined: a recording, another machine's snapshot, or a script in `sh -c`.
///
/// Where a value ends is no longer known, so everything after a secret's name
/// goes, up to the next flag. That can remove too much and never too little. A
/// value that [`mask_args`] has already masked ends where it ends.
pub fn mask_secrets(cmdline: &str) -> String {
    let mut masking = false;
    let mut short = ShortFlag::default();
    let mut out: Vec<String> = Vec::new();
    for part in cmdline.split(' ') {
        let pair = part.split_once('=');
        if masking {
            if part == MASK && out.last().is_some_and(|last| last != MASK) {
                masking = false;
                out.push(MASK.to_string());
                continue;
            }
            if !is_flag(part) && !pair.is_some_and(|(key, _)| is_secret_key(key)) {
                if out.last().is_some_and(|last| !last.ends_with(MASK)) {
                    out.push(MASK.to_string());
                }
                continue;
            }
            masking = false;
        }
        if let Some(masked) = short.mask(part) {
            masking = masked != part;
            out.push(masked);
            continue;
        }
        match pair {
            Some((key, value)) if is_secret_key(key) => {
                out.push(format!("{key}={MASK}"));
                masking = value != MASK;
            }
            None if is_secret_key(part) => {
                out.push(part.to_string());
                masking = true;
            }
            _ => out.push(mask_url(part).unwrap_or_else(|| part.to_string())),
        }
    }
    out.join(" ")
}

/// Whether a flag or variable name introduces a secret value.
fn is_secret_key(key: &str) -> bool {
    // `-H "X-Api-Key: …"` ends in a colon.
    let bare = key
        .trim_start_matches('-')
        .trim_end_matches(':')
        .to_ascii_lowercase();
    if bare.is_empty() {
        return false;
    }
    // `KEY=…`, `--ssh-key`, `API_KEY`; but not `--key-bindings`.
    if bare == "key" || bare.ends_with("_key") || bare.ends_with("-key") {
        return true;
    }
    SECRET_KEYS.iter().any(|k| {
        // Match whole words and common compounds (`aws_secret_access_key`),
        // not any substring: `--authors` is not a secret.
        bare == *k
            || bare.ends_with(&format!("_{k}"))
            || bare.ends_with(&format!("-{k}"))
            || bare.starts_with(&format!("{k}_"))
            || bare.starts_with(&format!("{k}-"))
    })
}

/// Mask what a URL can carry: the password before the host, and secrets among
/// the parameters after it. `None` when there is nothing to mask.
fn mask_url(part: &str) -> Option<String> {
    let mut out = part.to_string();
    if let Some((scheme, rest)) = part.split_once("://") {
        let (authority, tail) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        // The last `@`: an unescaped one belongs to the password.
        if let Some((userinfo, host)) = authority.rsplit_once('@')
            && let Some((user, _)) = userinfo.split_once(':')
        {
            out = format!("{scheme}://{user}:{MASK}@{host}{tail}");
        }
    }
    if let Some((before, query)) = out.split_once('?') {
        let pairs: Vec<String> = query
            .split('&')
            .map(|pair| match pair.split_once('=') {
                Some((key, _)) if is_secret_key(key) => format!("{key}={MASK}"),
                _ => pair.to_string(),
            })
            .collect();
        out = format!("{before}?{}", pairs.join("&"));
    }
    (out != part).then_some(out)
}

/// Folders among the homes that belong to nobody in particular.
const SHARED_HOMES: [&str; 6] = [
    "Shared",
    "Public",
    "Default",
    "Default User",
    "All Users",
    "desktop.ini",
];

/// Login names that belong to people on this machine: the ones with a home
/// directory, plus whoever is running this process.
///
/// The distinction matters because a service account is a role, not an
/// identity — and renaming one does damage. `avahi` was being aliased to
/// `user2`, which turned `avahi-daemon: running [...]` into
/// `user2-daemon: running [...]` and lost what the process was.
fn detected_human_logins() -> &'static HashSet<String> {
    static LOGINS: OnceLock<HashSet<String>> = OnceLock::new();
    LOGINS.get_or_init(|| {
        let mut out = HashSet::new();
        // On Windows the homes stand next to one's own.
        let profile = std::env::var_os("USERPROFILE").map(std::path::PathBuf::from);
        let beside = profile.as_deref().and_then(std::path::Path::parent);
        let roots = [Some("/home".as_ref()), Some("/Users".as_ref()), beside];
        for root in roots.into_iter().flatten() {
            if let Ok(entries) = std::fs::read_dir(root) {
                for entry in entries.flatten() {
                    if let Some(name) = entry.file_name().to_str()
                        && !name.starts_with('.')
                        && !SHARED_HOMES.contains(&name)
                    {
                        out.insert(name.to_string());
                    }
                }
            }
        }
        for var in ["USER", "LOGNAME", "USERNAME"] {
            if let Ok(u) = std::env::var(var)
                && !u.is_empty()
            {
                out.insert(u);
            }
        }
        out
    })
}

/// Tests must not depend on which accounts exist on the machine running
/// them, so they can name the logins to treat as human.
#[cfg(test)]
fn test_logins() -> &'static Mutex<Option<HashSet<String>>> {
    static OVERRIDE: OnceLock<Mutex<Option<HashSet<String>>>> = OnceLock::new();
    OVERRIDE.get_or_init(|| Mutex::new(None))
}

/// Logins seen in snapshots from elsewhere; see [`apply_foreign`].
fn foreign_logins() -> &'static Mutex<HashSet<String>> {
    static LOGINS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    LOGINS.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Whether `name` is a role rather than a person: an account of this machine
/// without a home of its own, or one of the prefixes services use everywhere.
fn is_service_account(name: &str) -> bool {
    static ACCOUNTS: OnceLock<HashSet<String>> = OnceLock::new();
    let accounts = ACCOUNTS.get_or_init(|| {
        let passwd = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
        let name = |line: &str| line.split(':').next().map(String::from);
        passwd.lines().filter_map(name).collect()
    });
    let prefixed = name.starts_with("systemd") || name.starts_with('_');
    name == "root"
        || prefixed
        || name.chars().all(|c| c.is_ascii_digit())
        || (accounts.contains(name) && !detected_human_logins().contains(name))
}

/// Whether `name` belongs to a person rather than to a service.
fn is_human_login(name: &str) -> bool {
    if foreign_logins()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(name)
    {
        return true;
    }
    #[cfg(test)]
    if let Some(set) = test_logins()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
    {
        return set.contains(name);
    }
    detected_human_logins().contains(name)
}

/// Every human login this machine knows about.
fn human_login_names() -> Vec<String> {
    #[cfg(test)]
    if let Some(set) = test_logins()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
    {
        return set.iter().cloned().collect();
    }
    detected_human_logins().iter().cloned().collect()
}

/// Map a login name to a stable alias for this process's lifetime.
///
/// Stable so the same user does not flicker between `user1` and `user2`
/// across ticks — a process list that renames its users every second is
/// unreadable. System accounts keep their names: `root` identifies a role,
/// not a person, and hiding it would make the output less useful for no gain.
pub fn alias_user(name: &str) -> String {
    // Only people get aliased. Service accounts (root, avahi, systemd-*)
    // name a role and carry no identity, and renaming them makes the output
    // worse for nothing.
    if name.is_empty() || !is_human_login(name) {
        return name.to_string();
    }
    static ALIASES: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    let map = ALIASES.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = map.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(alias) = map.get(name) {
        return alias.clone();
    }
    let alias = format!("user{}", map.len() + 1);
    map.insert(name.to_string(), alias.clone());
    alias
}

/// Replace an IP with one from a documentation range (RFC 5737 / RFC 3849),
/// keeping the shape recognisable — a screenshot should still look like it
/// shows an address, and those ranges can never route anywhere real.
///
/// Loopback and unspecified addresses pass through: `127.0.0.1` identifies
/// nobody, and masking it would only confuse.
pub fn mask_ip(text: &str) -> String {
    match text.parse::<IpAddr>() {
        Ok(ip) if ip.is_loopback() || ip.is_unspecified() => text.to_string(),
        Ok(IpAddr::V4(_)) => {
            // Vary the last octet with the input so several addresses in one
            // snapshot stay distinguishable from each other.
            format!("203.0.113.{}", 1 + (stable_byte(text) % 250))
        }
        Ok(IpAddr::V6(_)) => format!("2001:db8::{:x}", 1 + (stable_byte(text) % 250)),
        // Not an address (a hostname, or "—"): mask a hostname, keep the rest.
        Err(_) if text.contains('.') && !text.starts_with('—') => "host.example".to_string(),
        Err(_) => text.to_string(),
    }
}

/// Replace every IP address in a longer text, whatever stands around it: a
/// flag, a URL, a list, a port. Loopback, `0.0.0.0` and netmasks stay, and so
/// do documentation addresses, which are what an earlier pass has put there.
fn mask_ips(text: &str) -> String {
    let part_of_address = |c: char| c.is_ascii_hexdigit() || c == '.' || c == ':';
    let replaced = |run: &str| -> Option<String> {
        let (host, port) = match run.parse::<IpAddr>() {
            Ok(_) => (run, ""),
            Err(_) => run.split_at(run.rfind(':')?),
        };
        let keep = match host.parse::<IpAddr>().ok()? {
            IpAddr::V4(ip) => ip.octets()[0] == 255 || ip.is_documentation(),
            IpAddr::V6(ip) => ip.segments()[..2] == [0x2001, 0xdb8],
        };
        let digits = host.contains(|c: char| c.is_ascii_digit());
        (digits && !keep).then(|| format!("{}{port}", mask_ip(host)))
    };
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(part_of_address) {
        let tail = &rest[start..];
        let end = tail.find(|c| !part_of_address(c)).unwrap_or(tail.len());
        // `v1.2.3.4` is a version, and `std::dec` is a name.
        let joined = |c: char| c.is_alphanumeric() || c == '_';
        let inside_word = rest[..start].chars().next_back().is_some_and(joined)
            || tail[end..].chars().next().is_some_and(joined);
        let run = tail[..end].trim_end_matches(['.', ':']);
        out.push_str(&rest[..start]);
        match replaced(run).filter(|_| !inside_word) {
            Some(masked) => out.push_str(&masked),
            None => out.push_str(run),
        }
        out.push_str(&tail[run.len()..end]);
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

/// Mask the host part of an `address:port`, keeping the port — which side of
/// a connection is which, and to what service, is the interesting part.
fn mask_address(text: &str) -> String {
    // IPv6 literals are bracketed: [::1]:8080.
    if let Some(rest) = text.strip_prefix('[')
        && let Some((host, port)) = rest.split_once("]:")
    {
        return format!("[{}]:{}", mask_ip(host), port);
    }
    match text.rsplit_once(':') {
        Some((host, port)) if port.chars().all(|c| c.is_ascii_digit()) => {
            format!("{}:{}", mask_ip(host), port)
        }
        _ => mask_ip(text),
    }
}

/// A small stable number derived from a string (FNV-1a, truncated). Only used
/// to keep distinct inputs visibly distinct; it is not a security property.
fn stable_byte(text: &str) -> u8 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    (hash & 0xff) as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Guard for the process-wide switch. Tests run in parallel in one
    /// process, so a test that flips it must also hold the lock — otherwise
    /// it turns redaction on underneath a test asserting it is off.
    static SWITCH: Mutex<()> = Mutex::new(());

    struct On(#[allow(dead_code)] std::sync::MutexGuard<'static, ()>);
    impl On {
        /// Redaction on, with a fixed idea of which accounts are people —
        /// otherwise these tests would pass or fail depending on who has a
        /// home directory on the machine running them.
        fn new() -> Self {
            let guard = SWITCH.lock().unwrap_or_else(|e| e.into_inner());
            *test_logins().lock().unwrap_or_else(|e| e.into_inner()) = Some(
                ["mariesantos", "santos", "someone-else", "marie"]
                    .into_iter()
                    .map(String::from)
                    .collect(),
            );
            set_enabled(true);
            On(guard)
        }
    }
    impl Drop for On {
        fn drop(&mut self) {
            set_enabled(false);
            *test_logins().lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }

    #[test]
    fn disabled_by_default_changes_nothing() {
        let _lock = SWITCH.lock().unwrap_or_else(|e| e.into_inner());
        set_enabled(false);
        let before = json!({"system": {"hostname": "basalt"}});
        let mut after = before.clone();
        apply(&mut after);
        assert_eq!(before, after, "redaction must be opt-in");
    }

    #[test]
    fn home_paths_lose_the_login_name() {
        assert_eq!(mask_home("/home/jane/src/x"), "/home/user/src/x");
        assert_eq!(mask_home("/Users/jane/Library"), "/Users/user/Library");
        assert_eq!(
            mask_home("node /home/jane/a.js --out /home/jane/b"),
            "node /home/user/a.js --out /home/user/b"
        );
        // A bare home directory with nothing after it still gets masked.
        assert_eq!(mask_home("/home/jane"), "/home/user");
        let windows = r#""C:\Users\jane\a.exe" --in C:\Users\JANEDO~1\b /home/jane/c"#;
        assert_eq!(
            mask_home(windows),
            r#""C:\Users\user\a.exe" --in C:\Users\user\b /home/user/c"#
        );
    }

    #[test]
    fn passwords_behind_one_letter_flags_are_masked() {
        let args = |line: &str| -> String {
            let args: Vec<String> = line.split(' ').map(String::from).collect();
            mask_args(&args).join(" ")
        };
        for (line, masked) in [
            (
                "/usr/bin/mysql -u me -pS3 shop",
                "/usr/bin/mysql -u me -p*** shop",
            ),
            ("mysqldump -pS3 shop", "mysqldump -p*** shop"),
            ("sshpass -p S3 ssh box", "sshpass -p *** ssh box"),
            ("redis-cli -a S3 ping", "redis-cli -a *** ping"),
            (
                "curl -s -u me:S3 example.org",
                "curl -s -u me:*** example.org",
            ),
            ("sudo curl --user me:S3 x", "sudo curl --user me:*** x"),
            ("curl -ume:S3 x", "curl -ume:*** x"),
            // No password in these.
            ("mysql -p shop", "mysql -p shop"),
            ("curl -u me x", "curl -u me x"),
            ("mkdir -p a/b", "mkdir -p a/b"),
            ("sort -u a:b", "sort -u a:b"),
        ] {
            assert_eq!(args(line), masked);
            // A second pass, over the joined line, changes nothing.
            assert_eq!(mask_secrets(masked), masked);
            // Joined from the start, more may go, but never less.
            assert!(!mask_secrets(line).contains("S3"), "{}", mask_secrets(line));
        }
    }

    #[test]
    fn a_script_in_an_argument_stays_on_one_line() {
        let args = ["sh", "-c", "cd /srv\nmake\tall"].map(String::from);
        assert_eq!(join_args(&args), "sh -c cd /srv make all");
    }

    #[test]
    fn a_windows_account_id_does_not_name_the_machine() {
        assert_eq!(
            mask_sids("run S-1-5-21-111-222-333-1001, S-1-5-21-444-555-666-500_Classes"),
            "run S-1-5-21-0-0-0-1001, S-1-5-21-0-0-0-500_Classes"
        );
        assert_eq!(mask_sids("S-1-5-18"), "S-1-5-18", "every Windows has it");
        // Anything else is untouched.
        assert_eq!(mask_home("/usr/bin/ferrisight"), "/usr/bin/ferrisight");
        assert_eq!(mask_home(""), "");
    }

    #[test]
    fn secrets_in_argv_are_masked_in_every_shape() {
        assert_eq!(mask_secrets("app --token abc123"), "app --token ***");
        assert_eq!(mask_secrets("app --token=abc123"), "app --token=***");
        assert_eq!(mask_secrets("app --api-key=k"), "app --api-key=***");
        // Where the value ends is unknown here, so the rest goes with it.
        assert_eq!(
            mask_secrets("AWS_SECRET_ACCESS_KEY=zzz aws s3 ls"),
            "AWS_SECRET_ACCESS_KEY=***"
        );
        assert_eq!(mask_secrets("app --password hunter2"), "app --password ***");
        assert_eq!(
            mask_secrets("psql postgres://bob:hunter2@db.internal/app"),
            "psql postgres://bob:***@db.internal/app"
        );
        // A flag that merely looks alike keeps its value.
        assert_eq!(
            mask_secrets("git log --author marie"),
            "git log --author marie"
        );
        assert_eq!(mask_secrets("app --authors 3"), "app --authors 3");
        // A missing value must not swallow the following flag.
        assert_eq!(
            mask_secrets("app --token --verbose"),
            "app --token --verbose"
        );
    }

    fn masked(args: &[&str]) -> String {
        mask_args(&args.iter().map(|a| (*a).to_string()).collect::<Vec<_>>()).join(" ")
    }

    /// The arguments still know where a value ends, so all of it goes and
    /// nothing after it.
    #[test]
    fn a_secret_with_spaces_goes_whole() {
        assert_eq!(
            masked(&["app", "--password", "correct horse battery", "run"]),
            "app --password *** run"
        );
        assert_eq!(
            masked(&["app", "--password=a b c", "run"]),
            "app --password=*** run"
        );
        assert_eq!(
            masked(&["env", "AWS_SECRET_ACCESS_KEY=z z", "aws", "s3", "ls"]),
            "env AWS_SECRET_ACCESS_KEY=*** aws s3 ls"
        );
        assert_eq!(masked(&["app", "KEY=abc", "-v"]), "app KEY=*** -v");
        // A password may start with a dash; a flag is still a flag.
        assert_eq!(masked(&["app", "--token", "-x9kq"]), "app --token ***");
        assert_eq!(masked(&["app", "--token", "-v", "x"]), "app --token -v x");
        assert_eq!(
            masked(&["app", "--key-bindings", "vim"]),
            "app --key-bindings vim"
        );
        // The snapshot pass runs over this again and must not eat what follows.
        let once = masked(&["app", "--token", "abc", "run", "job"]);
        assert_eq!(mask_secrets(&once), "app --token *** run job");
    }

    #[test]
    fn secrets_inside_scripts_headers_and_urls_are_masked() {
        for (args, secret) in [
            (
                vec!["sh", "-c", "app --password hunter2 horse; ls"],
                "hunter2",
            ),
            (
                vec!["sh", "-c", "app --password hunter2 horse; ls"],
                "horse",
            ),
            (vec!["sh", "-c", "export TOKEN=hunter2; app"], "hunter2"),
            (
                vec!["curl", "-H", "Authorization: Bearer hunter2"],
                "hunter2",
            ),
            (vec!["curl", "-H", "X-Api-Key: hunter2"], "hunter2"),
            (
                vec!["curl", "https://x.example/a?b=1&token=hunter2"],
                "hunter2",
            ),
            (vec!["app", "postgres://u:hunt@er2@db/app"], "er2"),
        ] {
            let text = masked(&args);
            assert!(!text.contains(secret), "`{secret}` survived: {text}");
        }
        assert_eq!(
            masked(&["curl", "https://x.example/a?b=1&token=t&c=2"]),
            "curl https://x.example/a?b=1&token=***&c=2"
        );
    }

    #[test]
    fn addresses_are_masked_wherever_they_stand() {
        for text in [
            "app --addr 10.23.45.67",
            "app --addr=10.23.45.67:80",
            "curl http://10.23.45.67:8080/x",
            "ssh marie@10.23.45.67",
            "app 10.23.45.67,10.23.45.68",
            "listening on 10.23.45.67.",
            "app [2606:4700:4700::1111]:443",
        ] {
            let out = mask_ips(text);
            assert!(
                !out.contains("10.23.") && !out.contains("2600:"),
                "{text} -> {out}"
            );
        }
        assert!(mask_ips("curl http://10.23.45.67:8080/x").ends_with(":8080/x"));
        // Nothing here names a machine.
        for text in [
            "app --bind 127.0.0.1:80 [::1]:80 0.0.0.0",
            "netmask 255.255.255.0",
            "Linux 7.0.0-48-generic",
            "app v1.2.3.4 std::dec abc::def 06:41:10",
            "pci 0000:01:00.0 usb 046d:c52b",
            "already 203.0.113.7:80",
        ] {
            assert_eq!(mask_ips(text), text);
        }
    }

    /// A recording made without `--redact`, or another machine's snapshot,
    /// used to reach the screen as it was.
    #[test]
    fn a_foreign_snapshot_is_redacted_too() {
        let _on = On::new();
        let mut snap = json!({
            "system": {"hostname": "farbox"},
            "processcount": {"processes": [
                {"pid": "1", "user": "stranger", "cmdline": "app --password two words --host nas.local"},
                {"pid": "2", "user": "root", "cmdline": "sshd: stranger@10.1.2.3"},
            ]},
        });
        apply_foreign(&mut snap);
        let text = snap.to_string();
        for leak in [
            "farbox",
            "stranger",
            "two",
            "words",
            "nas.local",
            "10.1.2.3",
        ] {
            assert!(!text.contains(leak), "`{leak}` survived: {text}");
        }
        assert!(text.contains("root"), "a role keeps its name: {text}");
    }

    /// Other machines are named inside command lines — `--fleet
    /// box.tailnet.ts.net:61208` identifies a whole fleet, and the identity
    /// sweep only knows about the local host.
    #[test]
    fn other_hosts_in_argv_are_masked() {
        assert_eq!(
            mask_fqdns("app --fleet box.tailnet.ts.net:61208"),
            "app --fleet host.example:61208"
        );
        assert_eq!(
            mask_fqdns("app --fleet=box.tailnet.ts.net:61208"),
            "app --fleet=host.example:61208"
        );
        assert_eq!(
            mask_fqdns("curl https://a.b.example"),
            "curl https://a.b.example"
        );
        // Things that merely contain dots must survive.
        assert_eq!(
            mask_fqdns("/usr/bin/python3.13 -m x"),
            "/usr/bin/python3.13 -m x"
        );
        assert_eq!(
            mask_fqdns("app --addr 10.0.0.7:80"),
            "app --addr 10.0.0.7:80"
        );
        assert_eq!(mask_fqdns("node app.test.js"), "node app.test.js");
        assert_eq!(mask_fqdns("--flag a.b"), "--flag a.b");
    }

    #[test]
    fn users_get_stable_aliases_and_roles_are_kept() {
        let _on = On::new();
        let first = alias_user("mariesantos");
        assert!(first.starts_with("user"), "a login name is aliased");
        assert_eq!(
            alias_user("mariesantos"),
            first,
            "the same user must keep the same alias across ticks"
        );
        assert_ne!(
            alias_user("someone-else"),
            first,
            "distinct users stay distinct"
        );
        assert_eq!(alias_user("root"), "root", "a role is not an identity");
        assert_eq!(
            alias_user("avahi"),
            "avahi",
            "a service account keeps its name — renaming it mangles the \
             command lines that contain it"
        );
        assert_eq!(alias_user(""), "");
    }

    #[test]
    fn addresses_become_documentation_addresses() {
        let masked = mask_ip("198.51.100.193");
        assert!(masked.starts_with("203.0.113."), "got {masked}");
        assert_eq!(mask_ip("198.51.100.193"), masked, "stable for one input");
        assert_ne!(mask_ip("8.8.8.8"), masked, "distinct inputs stay distinct");
        assert!(mask_ip("2606:4700:4700::1001").starts_with("2001:db8::"));
        // Loopback identifies nobody.
        assert_eq!(mask_ip("127.0.0.1"), "127.0.0.1");
        assert_eq!(mask_ip("::1"), "::1");
        // A tailnet FQDN is as identifying as an address.
        assert_eq!(mask_ip("box.tailnet.ts.net"), "host.example");
        // The port survives, because which service is the interesting part.
        assert!(mask_address("192.168.1.9:5432").ends_with(":5432"));
        assert!(mask_address("[2001:4860::8888]:443").ends_with("]:443"));
    }

    #[test]
    fn word_replacement_respects_boundaries() {
        assert_eq!(
            replace_word("sshd: marie@pts/3", "marie", "user1"),
            "sshd: user1@pts/3"
        );
        assert_eq!(replace_word("marie", "marie", "user1"), "user1");
        // Inside a longer word it must be left alone, or a short login name
        // rewrites half the command lines on the box.
        assert_eq!(replace_word("marietta", "marie", "user1"), "marietta");
        assert_eq!(replace_word("my_marieb", "marie", "user1"), "my_marieb");
        assert_eq!(
            replace_word("/opt/marie/bin", "marie", "user1"),
            "/opt/user1/bin"
        );
        assert_eq!(
            replace_word("nothing here", "marie", "user1"),
            "nothing here"
        );
    }

    /// The identifiers turn up in strings no plugin owns — the hostname
    /// inside a service's own advertisement, the login name inside an sshd
    /// session line. Found by diffing a redacted snapshot against the plain one.
    #[test]
    fn the_sweep_catches_identifiers_inside_other_text() {
        let _on = On::new();
        let mut snap = json!({
            "system": {"hostname": "basalt"},
            "processcount": {"processes": [
                {"pid": "1", "user": "santos", "cmdline": "sshd-session: santos@pts/21"},
                {"pid": "2", "user": "avahi", "cmdline": "avahi-daemon: running [basalt-2.local]"},
            ]},
        });
        apply(&mut snap);
        let text = serde_json::to_string(&snap).unwrap();
        assert!(!text.contains("basalt"), "hostname survived: {text}");
        assert!(!text.contains("santos"), "login name survived: {text}");
        // The shape of the line survives, so it still tells you what it is.
        assert!(text.contains("sshd-session:"));
        // A service account keeps its name, so the line still says what it
        // is; only the hostname inside it is replaced.
        assert!(
            text.contains("avahi-daemon: running [host.example]"),
            "the line's shape must survive: {text}"
        );
    }

    /// `/api/4/fleet` is composed in a handler rather than collected, and
    /// went on naming real hosts after everything else was redacted. Its
    /// aliases have to match the ones the history endpoint uses, or the
    /// comparison chart cannot join them.
    #[test]
    fn fleet_hosts_and_history_keys_agree() {
        let _on = On::new();
        let mut hosts = vec![
            json!({"hostname": "basalt", "target": "local"}),
            json!({"hostname": "granite", "target": "box.tailnet.ts.net:61208"}),
        ];
        // The local entry carries the literal target "local".
        hosts[0]["target"] = Value::String(String::new());
        apply_fleet(&mut hosts);
        assert_eq!(
            hosts[0]["hostname"], "host",
            "the local host is simply `host`"
        );
        // The alias number depends on what else this process has aliased, so
        // what matters is that both endpoints agree on it — not its value.
        let alias = hosts[1]["target"].as_str().unwrap().to_string();
        assert!(
            alias.starts_with("host-") && alias.ends_with(":61208"),
            "got {alias}"
        );
        assert_eq!(hosts[1]["hostname"], alias.trim_end_matches(":61208"));

        let mut hist = json!({
            "local": {"cpu": [1.0]},
            "box.tailnet.ts.net:61208": {"cpu": [2.0]},
        });
        apply_fleet_history_keys(&mut hist);
        let keys: Vec<String> = hist.as_object().unwrap().keys().cloned().collect();
        assert!(
            keys.contains(&"local".to_string()),
            "the local key is not a host name"
        );
        assert!(
            keys.contains(&alias),
            "history must use the same alias as the roster: {keys:?} vs {alias}"
        );
        let text = serde_json::to_string(&hist).unwrap();
        assert!(!text.contains("tailnet"), "the target survived: {text}");
    }

    #[test]
    fn a_whole_snapshot_is_scrubbed() {
        let _on = On::new();
        let mut snap = json!({
            "system": {"hostname": "basalt", "distro": "Ubuntu 26.04"},
            "ip": {"public_ip": "198.51.100.193", "gateway": "192.168.1.1"},
            "wifi": {"wifi": [{"interface": "wlp14s0", "ssid": "Santos Home"}]},
            "smart": {"smart": [{"device": "/dev/nvme0n1", "serial": "S4EWNX0R123456"}]},
            "processcount": {
                "processes": [{
                    "pid": "42", "user": "mariesantos",
                    "cmdline": "/home/mariesantos/.cargo/bin/app --token sekret --fleet box.tailnet.ts.net:61208",
                    "cmd_basename": "app",
                }],
                "process_tree": [{
                    "pid": 42, "user": "mariesantos", "cmdline": "/home/mariesantos/app",
                    "children": [{"pid": 43, "user": "mariesantos",
                                  "cmdline": "/home/mariesantos/child --password p"}],
                }],
            },
            "fleet": [{"hostname": "granite", "target": "granite.tailnet.ts.net:61208"}],
        });
        apply(&mut snap);

        let text = serde_json::to_string(&snap).unwrap();
        for leak in [
            "basalt",
            "mariesantos",
            "198.51.100.193",
            "sekret",
            "Santos Home",
            "S4EWNX0R123456",
            "granite",
            "box.tailnet.ts.net",
        ] {
            assert!(!text.contains(leak), "`{leak}` survived redaction: {text}");
        }
        // …while the parts that make a screenshot useful survive.
        assert_eq!(snap["system"]["distro"], "Ubuntu 26.04");
        assert_eq!(snap["smart"]["smart"][0]["device"], "/dev/nvme0n1");
        assert_eq!(snap["processcount"]["processes"][0]["pid"], "42");
        assert!(
            snap["processcount"]["process_tree"][0]["children"][0]["cmdline"]
                .as_str()
                .unwrap()
                .contains("/home/user/"),
            "nested tree nodes must be redacted too"
        );
    }
}
