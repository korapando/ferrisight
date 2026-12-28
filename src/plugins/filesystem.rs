//! Filesystem plugin.
//!
//! Mirrors glances' `fs` plugin: per-mountpoint total/used/available, fs type,
//! and device name. The plugin owns its own [`sysinfo::Disks`] (each `Disk`
//! in sysinfo represents a mounted filesystem) for **enumeration**, but the
//! usage numbers come from `statvfs(2)` — sysinfo only exposes total and
//! available space, and `total - available` silently counts the root-reserved
//! blocks (ext4 reserves ~5%) as "used". glances (via psutil) computes:
//!
//! - `used   = (f_blocks - f_bfree) * f_frsize`   — blocks actually allocated
//! - `free   = f_bavail * f_frsize`               — usable by non-root
//! - `percent = used / (used + free)`             — reserved blocks excluded
//!
//! which also matches `df`'s `Use%`. On a 3.6T ext4 root that's the
//! difference between 62.3% and 60.3% (~186 GiB of reserved blocks).

use serde_json::{Value, json};

use crate::plugins::Plugin;
use crate::plugins::memory::percent_of;

/// Filesystem usage statistics.
pub struct FilesystemPlugin {
    disks: sysinfo::Disks,
    /// Cached snapshot built during the last `update`.
    snapshot: Value,
}

impl FilesystemPlugin {
    pub fn new() -> Self {
        Self {
            disks: sysinfo::Disks::new_with_refreshed_list(),
            snapshot: json!({ "filesystems": [] }),
        }
    }
}

impl Default for FilesystemPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for FilesystemPlugin {
    fn name(&self) -> &'static str {
        "fs"
    }

    fn update(&mut self, _system: &sysinfo::System) {
        // Refresh each disk's free-space counters in place.
        for disk in self.disks.list_mut() {
            disk.refresh();
        }

        let entries: Vec<Value> = self
            .disks
            .list()
            .iter()
            .map(|disk| {
                let mount = disk.mount_point().to_string_lossy();
                let (total, used, avail) = statvfs_usage(&mount).unwrap_or_else(|| {
                    // Fallback (statvfs failure): sysinfo's counters. `used`
                    // then includes reserved blocks — still better than a hole.
                    let total = disk.total_space();
                    let available = disk.available_space();
                    (total, total.saturating_sub(available), available)
                });
                json!({
                    "device_name": disk.name().to_string_lossy(),
                    "fs_type": disk.file_system().to_string_lossy(),
                    "mount_point": mount,
                    "size": total,
                    "used": used,
                    "free": avail,
                    "percent": round1(percent_of(used, used.saturating_add(avail))),
                })
            })
            .collect();

        self.snapshot = json!({ "filesystems": entries });
    }

    fn stats(&self) -> Value {
        self.snapshot.clone()
    }
}

/// `(total, used, available)` bytes for a mount point via `statvfs(2)`,
/// using psutil's field mapping so the numbers agree with glances and `df`:
/// `used` counts allocated blocks only (`f_blocks - f_bfree`), `available`
/// is what non-root users can write (`f_bavail`). `None` if the call fails
/// (mount vanished, permission).
#[cfg(unix)]
// The counter fields' integer widths differ across platforms (u32 on some
// BSDs) — the u64 casts are load-bearing there even where clippy sees a
// same-type cast on Linux.
#[allow(clippy::unnecessary_cast)]
// SAFETY: `statvfs` is a plain C call over a NUL-terminated path and an
// out-parameter we own. `zeroed()` is a valid initial state for the struct —
// it is all integers — and the kernel overwrites what it fills. A nonzero
// return means it wrote nothing useful, and we bail.
#[allow(unsafe_code)]
fn statvfs_usage(mount_point: &str) -> Option<(u64, u64, u64)> {
    let c_path = std::ffi::CString::new(mount_point).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut st) } != 0 {
        return None;
    }
    let frsize = st.f_frsize as u64;
    let total = (st.f_blocks as u64).saturating_mul(frsize);
    let free = (st.f_bfree as u64).saturating_mul(frsize);
    let avail = (st.f_bavail as u64).saturating_mul(frsize);
    Some((total, total.saturating_sub(free), avail))
}

#[cfg(not(unix))]
fn statvfs_usage(_mount_point: &str) -> Option<(u64, u64, u64)> {
    None
}

fn round1(v: f32) -> f64 {
    // Round in f64 space: rounding an f32 and widening it for JSON emission
    // reintroduces representation garbage (96.1_f32 as f64 = 96.09999847…).
    (v as f64 * 10.0).round() / 10.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_is_fs() {
        assert_eq!(FilesystemPlugin::new().name(), "fs");
    }

    #[test]
    fn stats_has_filesystems_array() {
        let mut p = FilesystemPlugin::new();
        let sys = sysinfo::System::new();
        p.update(&sys);
        let s = p.stats();
        assert!(s.get("filesystems").is_some());
        assert!(s["filesystems"].is_array());
        // If any filesystems exist, each entry has the expected keys.
        if let Some(arr) = s["filesystems"].as_array()
            && let Some(first) = arr.first()
        {
            for key in [
                "device_name",
                "fs_type",
                "mount_point",
                "size",
                "used",
                "free",
                "percent",
            ] {
                assert!(first.get(key).is_some(), "missing field: {key}");
            }
            // used + free ≤ size: the root-reserved blocks are in `size` but
            // in neither `used` (not allocated) nor `free` (not writable by
            // non-root) — the psutil/glances convention.
            let size = first["size"].as_u64().unwrap();
            let used = first["used"].as_u64().unwrap();
            let free = first["free"].as_u64().unwrap();
            assert!(used + free <= size, "used {used} + free {free} > {size}");
            let percent = first["percent"].as_f64().unwrap();
            assert!((0.0..=100.0).contains(&percent));
        }
    }

    /// The percent must follow psutil's formula — used/(used+avail), NOT
    /// used/total — so it agrees with glances and `df` on filesystems with
    /// root-reserved blocks.
    #[cfg(unix)]
    #[test]
    fn percent_matches_statvfs_math_for_root() {
        let mut p = FilesystemPlugin::new();
        p.update(&sysinfo::System::new());
        let s = p.stats();
        let Some(root) = s["filesystems"]
            .as_array()
            .and_then(|a| a.iter().find(|f| f["mount_point"] == "/"))
        else {
            return; // containerized test env without a real root mount
        };
        let (_, used, avail) = statvfs_usage("/").expect("statvfs on /");
        let expect = f64::from(percent_of(used, used.saturating_add(avail)));
        let got = root["percent"].as_f64().unwrap();
        assert!(
            (got - expect).abs() < 0.5,
            "percent {got} should track statvfs math {expect}"
        );
    }
}
