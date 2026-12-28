//! RAID status plugin.
//!
//! Mirrors glances' `raid` plugin. On Linux this reads `/proc/mdstat`, the
//! kernel's software-RAID status pseudo-file exposed by the `md` (mdadm)
//! driver. Each line describes one array:
//!
//! ```text
//! Personalities : [raid1] [raid6] [raid5] [raid4]
//! md0 : active raid1 sda1[0] sdb1[1]
//!       2095104 blocks super 1.2 [2/2] [UU]
//!       [>....................]  resync =  0.0% (5184/2095104) finish=100min speed=5184K/sec
//!
//! md1 : active raid5 sdc1[0] sdd1[1] sde1[2]
//!       6291456 blocks super 1.2 level 5, 512k chunk, algorithm 2 [3/3] [UUU]
//! unused devices: <none>
//! ```
//!
//! The parser extracts:
//! - **name**   — the array device (`md0`, `md1`).
//! - **level**  — the RAID personality (`1`, `5`, `6`, `10`, …).
//! - **state**  — `active` or `inactive` (the token after the colon).
//! - **devices** — per-component name + state (`up`/`down`/`spare`/`rebuilding`).
//! - **sync**   — sync percentage string (e.g. `"100%"` when healthy,
//!   `"0.0%"` mid-resync).
//!
//! On non-Linux platforms (or when no arrays exist) the plugin reports an empty
//! list — glances does the same when it can't enumerate a source.
//!
//! Stats JSON:
//! ```json
//! {"raid": [{"name": "md0", "level": "1", "state": "active",
//!            "devices": [{"name": "sda1", "state": "up"}],
//!            "sync": "100%"}], "time": 0.0}
//! ```

use serde_json::{Value, json};

use crate::plugins::Plugin;

/// Linux software-RAID status pseudo-file.
#[cfg(target_os = "linux")]
const PROC_MDSTAT: &str = "/proc/mdstat";

/// RAID array statistics.
pub struct RaidPlugin {
    /// Cached snapshot built during the last `update`.
    snapshot: Value,
}

impl RaidPlugin {
    pub fn new() -> Self {
        Self {
            snapshot: empty_snapshot(),
        }
    }
}

impl Default for RaidPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for RaidPlugin {
    fn name(&self) -> &'static str {
        "raid"
    }

    fn update(&mut self, _system: &sysinfo::System) {
        self.snapshot = collect();
    }

    fn stats(&self) -> Value {
        self.snapshot.clone()
    }
}

/// Build the empty/placeholder snapshot used before the first read and on
/// platforms without `/proc` support.
fn empty_snapshot() -> Value {
    json!({ "raid": [], "time": 0.0 })
}

/// Collect the current RAID snapshot.
///
/// On Linux this parses `/proc/mdstat`; elsewhere it returns the empty
/// placeholder. Failures (missing file, unreadable) degrade to an empty list
/// rather than propagating — a RAID outage should never crash the monitor.
fn collect() -> Value {
    #[cfg(target_os = "linux")]
    {
        let Ok(contents) = std::fs::read_to_string(PROC_MDSTAT) else {
            return empty_snapshot();
        };
        let arrays = parse_mdstat(&contents);
        json!({ "raid": arrays, "time": 0.0 })
    }
    #[cfg(not(target_os = "linux"))]
    {
        empty_snapshot()
    }
}

/// A parsed RAID array from `/proc/mdstat`.
///
/// Exposed (and tested) so the parsing logic can be verified without a live
/// `/proc/mdstat`.
#[derive(Debug, Clone, PartialEq)]
pub struct RaidArray {
    /// Array device name, e.g. `"md0"`.
    pub name: String,
    /// RAID level, e.g. `"1"`, `"5"`.
    pub level: String,
    /// Array state: `"active"` or `"inactive"`.
    pub state: String,
    /// Per-component devices with their individual states.
    pub devices: Vec<RaidDevice>,
    /// Sync percentage string, e.g. `"100%"` or `"0.0%"`.
    pub sync: String,
}

/// A single component device within a RAID array.
#[derive(Debug, Clone, PartialEq)]
pub struct RaidDevice {
    /// Device name, e.g. `"sda1"`.
    pub name: String,
    /// Device state: `"up"`, `"down"`, `"spare"`, or `"rebuilding"`.
    pub state: String,
}

/// Parse `/proc/mdstat` into a list of RAID array JSON objects.
///
/// This is the core parsing function, exposed so it can be tested without a
/// live `/proc` filesystem. It handles the two common line formats:
///
/// 1. The array header line: `md0 : active raid1 sda1[0] sdb1[1]`
/// 2. The status line: `2095104 blocks super 1.2 [2/2] [UU]`
/// 3. Optional resync line: `[>...]  resync = 0.0% (5184/2095104) ...`
///
/// Device up/down state is derived from the `[UU]` pattern on the status line:
/// `U` = up, `_` = down, `R` = rebuilding (sparse). When a resync line mentions
/// `recovery` or `resync`, in-progress devices are marked `"rebuilding"`.
pub fn parse_mdstat(contents: &str) -> Vec<Value> {
    let arrays = parse_mdstat_struct(contents);
    arrays.into_iter().map(array_to_json).collect()
}

/// Parse `/proc/mdstat` into a list of [`RaidArray`] structs (the internal,
/// strongly-typed form that [`parse_mdstat`] wraps into JSON).
fn parse_mdstat_struct(contents: &str) -> Vec<RaidArray> {
    let lines: Vec<&str> = contents.lines().collect();
    let mut arrays = Vec::new();

    let mut i = 0;
    while i < lines.len() {
        let line = lines[i].trim();

        // Array header lines start with "md" + digits + " : ".
        // e.g. "md0 : active raid1 sda1[0] sdb1[1]"
        if let Some((name, rest)) = split_array_header(line) {
            // rest = "active raid1 sda1[0] sdb1[1]"
            let mut parts = rest.split_whitespace();
            let state = parts.next().unwrap_or("active").to_string();
            // "raid1" → level "1"; "raid5" → "5"; "raid10" → "10"
            let raid_tok = parts.next().unwrap_or("");
            let level = raid_tok
                .strip_prefix("raid")
                .unwrap_or(raid_tok)
                .to_string();

            // Device names: sda1[0], sdb1[1](S), sdc1[2](F)
            // The [N] suffix is the role index; (S) = spare, (F) = faulted.
            let mut dev_names: Vec<String> = Vec::new();
            let mut dev_flags: Vec<char> = Vec::new();
            for tok in parts {
                if let Some((dev, flag)) = parse_device_token(tok) {
                    dev_names.push(dev);
                    dev_flags.push(flag);
                }
            }

            // Look ahead at the next 1–2 lines for the status line (blocks +
            // [n/m] + [UU]) and an optional resync line.
            let mut up_down: Vec<char> = Vec::new();
            let mut sync = "100%".to_string();
            let mut recovering = false;

            // The status line is the next line that contains "blocks".
            let mut j = i + 1;
            while j < lines.len() && j <= i + 3 {
                let s = lines[j].trim();
                if s.contains("blocks") {
                    if let Some(uu) = extract_up_down_pattern(s) {
                        up_down = uu;
                    }
                    break;
                }
                j += 1;
            }

            // The resync line follows the status line (may or may not exist).
            let mut k = i + 2;
            while k < lines.len() && k <= i + 5 {
                let s = lines[k].trim();
                if s.contains("resync") || s.contains("recovery") || s.contains("check") {
                    sync = extract_sync_percent(s).unwrap_or_else(|| "0%".to_string());
                    if s.contains("recovery") || s.contains("resync") {
                        recovering = true;
                    }
                    break;
                }
                k += 1;
            }

            // Build per-device states. If we have a [UU] pattern, use it;
            // otherwise default all to "up".
            let devices = dev_names
                .iter()
                .enumerate()
                .map(|(idx, name)| {
                    let state = if let Some(flag) = dev_flags.get(idx).copied() {
                        match flag {
                            'S' => "spare",
                            'F' => "down",
                            'W' => "rebuilding",
                            _ => up_down_state(idx, &up_down, recovering),
                        }
                    } else {
                        up_down_state(idx, &up_down, recovering)
                    };
                    RaidDevice {
                        name: name.clone(),
                        state: state.to_string(),
                    }
                })
                .collect();

            arrays.push(RaidArray {
                name,
                level,
                state,
                devices,
                sync,
            });
        }

        i += 1;
    }

    arrays
}

/// Split an array header line `md0 : active raid1 ...` into `(name, rest)`.
///
/// Returns `None` for non-header lines (Personalities, unused devices, etc.).
fn split_array_header(line: &str) -> Option<(String, &str)> {
    let colon = line.find(" : ")?;
    let name = line[..colon].trim();
    // Must be an md device: "md0", "md127", etc.
    if !name.starts_with("md") || name.len() < 3 {
        return None;
    }
    // After "md", must be all digits.
    if !name[2..].chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some((name.to_string(), &line[colon + 3..]))
}

/// Parse a device token like `sda1[0]` or `sdb1[1](S)` into `(name, flag)`.
///
/// The `[N]` suffix is the role index (stripped). A parenthesized flag may
/// follow: `(S)` = spare, `(F)` = faulted, `(W)` = write-mostly/rebuilding.
/// Returns `None` for tokens that don't match the device+role pattern.
fn parse_device_token(tok: &str) -> Option<(String, char)> {
    // Find the opening '[' for the role index.
    let bracket = tok.find('[')?;
    let name = tok[..bracket].to_string();
    if name.is_empty() {
        return None;
    }
    // Everything after the closing ']' may be a flag like (S), (F), (W).
    let after_bracket = &tok[bracket..];
    let close = after_bracket.find(']')?;
    let flag_str = &after_bracket[close + 1..];
    let flag = if flag_str.starts_with('(') && flag_str.ends_with(')') {
        flag_str[1..flag_str.len() - 1]
            .chars()
            .next()
            .unwrap_or(' ')
    } else {
        ' '
    };
    Some((name, flag))
}

/// Extract the `[UU]` / `[U_]` device up/down pattern from a status line.
///
/// The pattern is the last `[...]` token on the blocks line that contains only
/// `U`, `_`, or `R` characters. Returns the chars (one per device).
fn extract_up_down_pattern(line: &str) -> Option<Vec<char>> {
    // Find all [...] tokens; the [UU] one is typically the last and contains
    // only U/_/R.
    let mut last_pattern: Option<Vec<char>> = None;
    let bytes = line.as_bytes();
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'['
            && let Some(end) = line[idx + 1..].find(']')
        {
            let inner = &line[idx + 1..idx + 1 + end];
            if !inner.is_empty() && inner.chars().all(|c| c == 'U' || c == '_' || c == 'R') {
                last_pattern = Some(inner.chars().collect());
            }
            idx = idx + 1 + end + 1;
            continue;
        }
        idx += 1;
    }
    last_pattern
}

/// Extract the sync percentage from a resync/recovery line.
///
/// Looks for `resync =  0.0%` or `recovery = 50.0%` patterns. The `=` that
/// follows the `resync`/`recovery`/`check` keyword is used — not the `=`
/// characters inside the progress bar (`[======>...]`).
fn extract_sync_percent(line: &str) -> Option<String> {
    // Find the keyword (resync/recovery/check) first, then the '=' after it.
    let kw_pos = line
        .find("resync")
        .or_else(|| line.find("recovery"))
        .or_else(|| line.find("check"))?;
    let after_kw = &line[kw_pos..];
    let eq = after_kw.find('=')?;
    let after = after_kw[eq + 1..].trim_start();
    // Take characters until '%'.
    let pct_end = after.find('%')?;
    let pct_str = after[..pct_end].trim();
    if pct_str.is_empty() {
        return None;
    }
    Some(format!("{pct_str}%"))
}

/// Map a device index + `[UU]` pattern to a state string.
///
/// `U` → up, `_` → down, `R` → rebuilding. Falls back to `"up"` when the
/// pattern is shorter than the device count (defensive — the kernel always
/// provides one char per device).
fn up_down_state(idx: usize, up_down: &[char], recovering: bool) -> &'static str {
    match up_down.get(idx).copied() {
        Some('U') => "up",
        Some('_') => "down",
        Some('R') => "rebuilding",
        Some(_) => "up",
        None => {
            if recovering {
                "rebuilding"
            } else {
                "up"
            }
        }
    }
}

/// Convert a [`RaidArray`] to its JSON representation.
fn array_to_json(arr: RaidArray) -> Value {
    let devices: Vec<Value> = arr
        .devices
        .iter()
        .map(|d| json!({ "name": d.name, "state": d.state }))
        .collect();
    json!({
        "name": arr.name,
        "level": arr.level,
        "state": arr.state,
        "devices": devices,
        "sync": arr.sync,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_is_raid() {
        assert_eq!(RaidPlugin::new().name(), "raid");
    }

    #[test]
    fn empty_snapshot_is_well_formed() {
        let s = empty_snapshot();
        assert!(s["raid"].is_array());
        assert!(s["raid"].as_array().unwrap().is_empty());
        assert_eq!(s["time"], 0.0);
    }

    #[test]
    fn stats_has_raid_and_time() {
        let mut p = RaidPlugin::new();
        p.update(&sysinfo::System::new());
        let s = p.stats();
        assert!(s.get("raid").is_some());
        assert!(s.get("time").is_some());
        assert!(s["raid"].is_array());
    }

    #[test]
    fn parse_mdstat_healthy_raid1() {
        let contents = "\
Personalities : [raid1] [raid6] [raid5] [raid4]
md0 : active raid1 sda1[0] sdb1[1]
      2095104 blocks super 1.2 [2/2] [UU]

unused devices: <none>
";
        let arrays = parse_mdstat(contents);
        assert_eq!(arrays.len(), 1);
        assert_eq!(arrays[0]["name"], "md0");
        assert_eq!(arrays[0]["level"], "1");
        assert_eq!(arrays[0]["state"], "active");
        assert_eq!(arrays[0]["sync"], "100%");
        let devices = arrays[0]["devices"].as_array().unwrap();
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0]["name"], "sda1");
        assert_eq!(devices[0]["state"], "up");
        assert_eq!(devices[1]["name"], "sdb1");
        assert_eq!(devices[1]["state"], "up");
    }

    #[test]
    fn parse_mdstat_resync_in_progress() {
        let contents = "\
Personalities : [raid1] [raid6] [raid5] [raid4]
md0 : active raid1 sda1[0] sdb1[1]
      2095104 blocks super 1.2 [2/1] [U_]
      [>....................]  resync =  0.0% (5184/2095104) finish=100min speed=5184K/sec
      bitmap: 0/1 pages [0KB], 65536KB chunk

unused devices: <none>
";
        let arrays = parse_mdstat(contents);
        assert_eq!(arrays.len(), 1);
        assert_eq!(arrays[0]["name"], "md0");
        assert_eq!(arrays[0]["sync"], "0.0%");
        let devices = arrays[0]["devices"].as_array().unwrap();
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0]["state"], "up");
        assert_eq!(devices[1]["state"], "down");
    }

    #[test]
    fn parse_mdstat_raid5_three_devices() {
        let contents = "\
Personalities : [raid6] [raid5] [raid4]
md1 : active raid5 sdc1[0] sdd1[1] sde1[2]
      6291456 blocks super 1.2 level 5, 512k chunk, algorithm 2 [3/3] [UUU]
      [>....................]  check =  0.0% (0/6291456) finish=10min speed=0K/sec

unused devices: <none>
";
        let arrays = parse_mdstat(contents);
        assert_eq!(arrays.len(), 1);
        assert_eq!(arrays[0]["name"], "md1");
        assert_eq!(arrays[0]["level"], "5");
        let devices = arrays[0]["devices"].as_array().unwrap();
        assert_eq!(devices.len(), 3);
        assert_eq!(devices[0]["name"], "sdc1");
        assert_eq!(devices[1]["name"], "sdd1");
        assert_eq!(devices[2]["name"], "sde1");
        for d in devices {
            assert_eq!(d["state"], "up");
        }
    }

    #[test]
    fn parse_mdstat_multiple_arrays() {
        let contents = "\
Personalities : [raid1] [raid5]
md0 : active raid1 sda1[0] sdb1[1]
      2095104 blocks super 1.2 [2/2] [UU]

md1 : active raid5 sdc1[0] sdd1[1] sde1[2]
      6291456 blocks super 1.2 level 5, 512k chunk, algorithm 2 [3/3] [UUU]

unused devices: <none>
";
        let arrays = parse_mdstat(contents);
        assert_eq!(arrays.len(), 2);
        assert_eq!(arrays[0]["name"], "md0");
        assert_eq!(arrays[0]["level"], "1");
        assert_eq!(arrays[1]["name"], "md1");
        assert_eq!(arrays[1]["level"], "5");
    }

    #[test]
    fn parse_mdstat_no_arrays() {
        let contents = "\
Personalities : 
unused devices: <none>
";
        let arrays = parse_mdstat(contents);
        assert!(arrays.is_empty());
    }

    #[test]
    fn parse_mdstat_empty_string() {
        assert!(parse_mdstat("").is_empty());
    }

    #[test]
    fn parse_mdstat_inactive_array() {
        let contents = "\
Personalities : [raid1]
md2 : inactive raid1 sda1[0](S) sdb1[1](S)
      2095104 blocks super 1.2

unused devices: <none>
";
        let arrays = parse_mdstat(contents);
        assert_eq!(arrays.len(), 1);
        assert_eq!(arrays[0]["name"], "md2");
        assert_eq!(arrays[0]["state"], "inactive");
        let devices = arrays[0]["devices"].as_array().unwrap();
        assert_eq!(devices.len(), 2);
        // Spare devices marked (S).
        assert_eq!(devices[0]["state"], "spare");
        assert_eq!(devices[1]["state"], "spare");
    }

    #[test]
    fn parse_mdstat_faulted_device() {
        // A raid1 where sdb1 has faulted: [U_].
        let contents = "\
Personalities : [raid1]
md0 : active raid1 sda1[0] sdb1[1](F)
      2095104 blocks super 1.2 [2/1] [U_]

unused devices: <none>
";
        let arrays = parse_mdstat(contents);
        assert_eq!(arrays.len(), 1);
        let devices = arrays[0]["devices"].as_array().unwrap();
        assert_eq!(devices[0]["name"], "sda1");
        assert_eq!(devices[0]["state"], "up");
        assert_eq!(devices[1]["name"], "sdb1");
        assert_eq!(devices[1]["state"], "down");
    }

    #[test]
    fn parse_mdstat_raid10_level() {
        // raid10 → level "10".
        let contents = "\
Personalities : [raid10]
md0 : active raid10 sda1[0] sdb1[1] sdc1[2] sdd1[3]
      4190208 blocks super 1.2 512K chunks 2 near-copies [4/4] [UUUU]

unused devices: <none>
";
        let arrays = parse_mdstat(contents);
        assert_eq!(arrays.len(), 1);
        assert_eq!(arrays[0]["level"], "10");
        assert_eq!(arrays[0]["sync"], "100%");
        let devices = arrays[0]["devices"].as_array().unwrap();
        assert_eq!(devices.len(), 4);
    }

    #[test]
    fn split_array_header_recognizes_md_device() {
        let (name, rest) = split_array_header("md0 : active raid1 sda1[0]").unwrap();
        assert_eq!(name, "md0");
        assert_eq!(rest, "active raid1 sda1[0]");
    }

    #[test]
    fn split_array_header_rejects_non_md() {
        assert!(split_array_header("Personalities : [raid1]").is_none());
        assert!(split_array_header("unused devices: <none>").is_none());
        assert!(split_array_header("md : active").is_none(), "no number");
        assert!(split_array_header("mdfoo : active").is_none());
    }

    #[test]
    fn extract_up_down_pattern_uu() {
        let line = "      2095104 blocks super 1.2 [2/2] [UU]";
        assert_eq!(extract_up_down_pattern(line), Some(vec!['U', 'U']));
    }

    #[test]
    fn extract_up_down_pattern_u_() {
        let line = "      2095104 blocks super 1.2 [2/1] [U_]";
        assert_eq!(extract_up_down_pattern(line), Some(vec!['U', '_']));
    }

    #[test]
    fn extract_up_down_pattern_none() {
        let line = "      2095104 blocks super 1.2";
        assert_eq!(extract_up_down_pattern(line), None);
    }

    #[test]
    fn extract_sync_percent_resync() {
        let line = "      [>....................]  resync =  0.0% (5184/2095104) finish=100min speed=5184K/sec";
        assert_eq!(extract_sync_percent(line), Some("0.0%".to_string()));
    }

    #[test]
    fn extract_sync_percent_partial() {
        let line = "      [======>..........]  resync = 35.2% (740000/2095104) finish=50min speed=5000K/sec";
        assert_eq!(extract_sync_percent(line), Some("35.2%".to_string()));
    }

    #[test]
    fn extract_sync_percent_no_percent() {
        let line = "      no sync here";
        assert_eq!(extract_sync_percent(line), None);
    }

    #[test]
    fn parse_device_token_normal() {
        let (name, flag) = parse_device_token("sda1[0]").unwrap();
        assert_eq!(name, "sda1");
        assert_eq!(flag, ' ');
    }

    #[test]
    fn parse_device_token_spare() {
        let (name, flag) = parse_device_token("sdb1[1](S)").unwrap();
        assert_eq!(name, "sdb1");
        assert_eq!(flag, 'S');
    }

    #[test]
    fn parse_device_token_faulted() {
        let (name, flag) = parse_device_token("sdc1[2](F)").unwrap();
        assert_eq!(name, "sdc1");
        assert_eq!(flag, 'F');
    }
}
