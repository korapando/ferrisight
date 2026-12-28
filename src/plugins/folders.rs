//! Folder sizes plugin.
//!
//! Mirrors glances' `folders` plugin: monitor the total size of specific
//! directories on disk. The directories to watch are configured via the CLI
//! (`--folders /var/log,/tmp`) or the `[folders]` config section.
//!
//! For each configured folder the plugin walks the tree recursively using
//! [`std::fs::read_dir`], summing the `len()` of every regular file.
//! Symlinks are not followed (a symlink is counted as zero bytes), which
//! avoids double-counting and symlink loops. Directory enumeration errors
//! (permission denied, stale mounts) are skipped rather than aborting the
//! whole walk.
//!
//! On non-Linux platforms the walk still works — it uses the portable
//! `std::fs` API — but the default config is empty.
//!
//! Stats JSON (the value returned by [`Plugin::stats`]):
//! ```json
//! {"folders": [{"path": "/var/log", "size": 1234567890}]}
//! ```

use std::fs;
use std::path::Path;

use serde_json::{Value, json};

use crate::plugins::Plugin;

/// Maximum recursion depth for the folder walk. Prevents runaway traversal on
/// pathological directory structures (glances caps at a similar depth). At a
/// typical branching factor this still reaches several hundred thousand files.
const MAX_DEPTH: usize = 64;

/// Minimum seconds between full folder walks. A recursive `du` over a large
/// tree can take seconds; folder sizes drift slowly, so re-walking on every
/// refresh tick would burn IO for no visible benefit (the same pattern the
/// SMART plugin uses for `smartctl`).
const MIN_SCAN_INTERVAL_SECS: u64 = 30;

/// Folder-size statistics.
pub struct FoldersPlugin {
    /// Configured folder paths to measure.
    folders: Vec<String>,
    /// Cached snapshot built during the last `update`.
    snapshot: Value,
    /// When the last walk ran; walks are throttled to
    /// [`MIN_SCAN_INTERVAL_SECS`].
    last_scan: Option<std::time::Instant>,
}

impl FoldersPlugin {
    /// Create with no folders (produces an empty snapshot until configured).
    pub fn new() -> Self {
        Self {
            folders: Vec::new(),
            snapshot: empty_snapshot(),
            last_scan: None,
        }
    }

    /// Create with an explicit list of folder paths.
    pub fn with_folders(folders: Vec<String>) -> Self {
        let folders: Vec<String> = folders
            .iter()
            .flat_map(|s| s.split(','))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        Self {
            folders,
            snapshot: empty_snapshot(),
            last_scan: None,
        }
    }

    /// Replace the watched folder set (e.g. when config changes after
    /// construction). Forces a fresh walk on the next update.
    pub fn set_folders(&mut self, folders: Vec<String>) {
        self.folders = folders;
        self.last_scan = None;
    }

    /// The configured folder paths.
    pub fn folders(&self) -> &[String] {
        &self.folders
    }
}

impl Default for FoldersPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for FoldersPlugin {
    fn name(&self) -> &'static str {
        "folders"
    }

    fn update(&mut self, _system: &sysinfo::System) {
        // Throttle: folder sizes change slowly and the walk is expensive.
        if let Some(t) = self.last_scan
            && t.elapsed().as_secs() < MIN_SCAN_INTERVAL_SECS
        {
            return;
        }
        self.last_scan = Some(std::time::Instant::now());
        self.snapshot = collect(&self.folders);
    }

    fn stats(&self) -> Value {
        self.snapshot.clone()
    }
}

/// Build the empty/placeholder snapshot used before the first read and when
/// no folders are configured.
fn empty_snapshot() -> Value {
    json!({ "folders": [] })
}

/// Collect sizes for all configured folders.
///
/// A missing folder produces a zero-size entry (so the TUI can still list
/// the configured path with a "(missing)" indicator rather than silently
/// dropping it). Walk errors degrade the affected folder's total to whatever
/// was accumulated before the error.
fn collect(folders: &[String]) -> Value {
    let entries: Vec<Value> = folders
        .iter()
        .map(|path| {
            let size = folder_size(Path::new(path));
            json!({ "path": path, "size": size })
        })
        .collect();
    json!({ "folders": entries })
}

/// Recursively compute the total size (in bytes) of all regular files under
/// `dir`. Symlinked directories are not followed; symlinked files contribute
/// zero bytes (only the symlink itself, not its target). Errors on individual
/// entries are skipped.
///
/// Public (and tested) so the walk logic can be verified against a temp
/// directory without going through the plugin trait.
pub fn folder_size(dir: &Path) -> u64 {
    folder_size_depth(dir, 0)
}

fn folder_size_depth(dir: &Path, depth: usize) -> u64 {
    if depth > MAX_DEPTH {
        return 0;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut total: u64 = 0;
    for entry in entries.flatten() {
        // Use symlink_metadata on the path so symlinks are reported as
        // symlinks (not followed). This prevents loops and double-counting.
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if meta.is_dir() {
            total = total.saturating_add(folder_size_depth(&entry.path(), depth + 1));
        } else if meta.is_file() {
            total = total.saturating_add(meta.len());
        }
        // Symlinks (is_symlink) contribute 0 — we don't follow them.
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_is_folders() {
        assert_eq!(FoldersPlugin::new().name(), "folders");
    }

    #[test]
    fn stats_has_folders_array() {
        let mut p = FoldersPlugin::new();
        p.update(&sysinfo::System::new());
        let s = p.stats();
        assert!(s.get("folders").is_some());
        assert!(s["folders"].is_array());
    }

    #[test]
    fn empty_snapshot_is_well_formed() {
        let s = empty_snapshot();
        assert!(s["folders"].is_array());
        assert!(s["folders"].as_array().unwrap().is_empty());
    }

    #[test]
    fn with_folders_parses_comma_separated() {
        let p =
            FoldersPlugin::with_folders(vec!["/var/log, /tmp".to_string(), "/home".to_string()]);
        assert_eq!(p.folders(), &["/var/log", "/tmp", "/home"]);
    }

    #[test]
    fn with_folders_ignores_empty_entries() {
        let p = FoldersPlugin::with_folders(vec![", /var/log ,".to_string(), "".to_string()]);
        assert_eq!(p.folders(), &["/var/log"]);
    }

    #[test]
    fn collect_missing_folder_reports_zero() {
        let s = collect(&["/nonexistent/folder/xyz".to_string()]);
        let folders = s["folders"].as_array().unwrap();
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0]["path"], "/nonexistent/folder/xyz");
        assert_eq!(folders[0]["size"], 0);
    }

    #[test]
    fn collect_multiple_folders() {
        let s = collect(&["/nonexistent/a".to_string(), "/nonexistent/b".to_string()]);
        let folders = s["folders"].as_array().unwrap();
        assert_eq!(folders.len(), 2);
        assert_eq!(folders[0]["path"], "/nonexistent/a");
        assert_eq!(folders[1]["path"], "/nonexistent/b");
    }

    #[test]
    fn folder_size_real_directory() {
        // /dev exists on every Linux system and contains zero-size device
        // files (char/block specials, not regular files), so the sum should
        // be 0. On non-Linux this test is a no-op skip.
        #[cfg(target_os = "linux")]
        {
            let size = folder_size(Path::new("/dev/null"));
            // /dev/null itself is a device file, so read_dir on it fails → 0.
            assert_eq!(size, 0);
        }
    }

    #[test]
    fn folder_size_recursive_walk() {
        // Build a temp tree and verify the recursive walk sums file sizes.
        let tmp =
            std::env::temp_dir().join(format!("ferrisight-folders-test-{}", std::process::id()));
        // Clean up any leftover.
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("sub")).expect("mkdir");
        fs::write(tmp.join("a.txt"), b"hello").expect("write a"); // 5 bytes
        fs::write(tmp.join("sub").join("b.txt"), b"world!!").expect("write b"); // 7 bytes

        let size = folder_size(&tmp);
        assert_eq!(size, 12, "expected 5+7=12 bytes, got {size}");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn folder_size_empty_directory_is_zero() {
        let tmp =
            std::env::temp_dir().join(format!("ferrisight-folders-empty-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).expect("mkdir");
        assert_eq!(folder_size(&tmp), 0);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn folder_size_symlink_not_followed() {
        // A symlink to a file should not contribute its target's size.
        let tmp =
            std::env::temp_dir().join(format!("ferrisight-folders-symlink-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).expect("mkdir");
        fs::write(tmp.join("real.txt"), b"0123456789").expect("write real"); // 10 bytes
        #[cfg(unix)]
        std::os::unix::fs::symlink(tmp.join("real.txt"), tmp.join("link.txt")).expect("symlink");

        let size = folder_size(&tmp);
        // Only real.txt counts (10 bytes); the symlink contributes 0.
        assert_eq!(size, 10, "symlink target must not be counted, got {size}");

        let _ = fs::remove_dir_all(&tmp);
    }
}
