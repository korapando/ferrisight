//! Session persistence: the TUI's panel toggles survive restarts.
//!
//! On clean exit the current [`TuiState`] display preferences (panel
//! visibility, bits/bytes, tree mode, sort key) are captured into
//! `~/.config/ferrisight/session.json`; the next launch restores them. Every
//! field is optional, so a hand-edited or older file only overrides what it
//! actually names — absent fields keep the built-in defaults.
//!
//! This is *state*, not configuration: it records the last thing the user
//! did in the UI, and it is rewritten on every clean exit. Ephemeral,
//! per-session things (filter text, cursor position, pinned snapshot,
//! detail/follow PID) deliberately do not persist — coming back to
//! yesterday's regex filter reads as "where did my processes go?".

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{SortKey, TuiState};

/// The persisted subset of [`TuiState`]. All fields optional (see module
/// docs). Field names are the `TuiState` field names, so the file is
/// self-explanatory to anyone who opens it.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionState {
    pub show_percpu: Option<bool>,
    pub show_left_sidebar: Option<bool>,
    pub show_quicklook: Option<bool>,
    pub show_diskio: Option<bool>,
    pub show_network: Option<bool>,
    pub show_ports: Option<bool>,
    pub show_connections: Option<bool>,
    pub show_sensors: Option<bool>,
    pub show_wifi: Option<bool>,
    pub show_irq: Option<bool>,
    pub show_folders: Option<bool>,
    pub show_amps: Option<bool>,
    pub show_smart: Option<bool>,
    pub show_raid: Option<bool>,
    pub show_gpu: Option<bool>,
    pub show_containers: Option<bool>,
    pub show_processlist: Option<bool>,
    pub show_sparklines: Option<bool>,
    pub show_io_columns: Option<bool>,
    pub show_alerts: Option<bool>,
    pub show_gpu_expanded: Option<bool>,
    pub network_bits: Option<bool>,
    pub tree_mode: Option<bool>,
    /// Sort key as its `sort_key_str` name (`"auto"`, `"cpu"`, …).
    pub sort_key: Option<String>,
    /// Theme preset name, when the session's theme came from `--theme` or
    /// the `C` cycle key (`None` when the config `[theme]` is active — that
    /// keeps following the config on restart). Filled by the save hook in
    /// `TuiApp::run`, not by [`capture`](SessionState::capture): the active
    /// preset lives on `TuiApp`, not `TuiState`.
    pub theme: Option<String>,
}

/// Apply `$body` to every persisted boolean field — single source of truth
/// for the capture/apply pairing (a field listed here but missing from the
/// struct, or vice versa, is a compile error).
macro_rules! for_each_flag {
    ($body:ident) => {
        $body!(show_percpu);
        $body!(show_left_sidebar);
        $body!(show_quicklook);
        $body!(show_diskio);
        $body!(show_network);
        $body!(show_ports);
        $body!(show_connections);
        $body!(show_sensors);
        $body!(show_wifi);
        $body!(show_irq);
        $body!(show_folders);
        $body!(show_amps);
        $body!(show_smart);
        $body!(show_raid);
        $body!(show_gpu);
        $body!(show_containers);
        $body!(show_processlist);
        $body!(show_sparklines);
        $body!(show_io_columns);
        $body!(show_alerts);
        $body!(show_gpu_expanded);
        $body!(network_bits);
        $body!(tree_mode);
    };
}

impl SessionState {
    /// The default session file: `~/.config/ferrisight/session.json`
    /// (alongside the config, so there's one ferrisight directory to find).
    pub fn default_path() -> Option<PathBuf> {
        let home = std::env::var_os("HOME")?;
        Some(Path::new(&home).join(".config/ferrisight/session.json"))
    }

    /// Snapshot the persisted subset of `state`.
    pub fn capture(state: &TuiState) -> Self {
        let mut s = Self::default();
        macro_rules! grab {
            ($f:ident) => {
                s.$f = Some(state.$f);
            };
        }
        for_each_flag!(grab);
        s.sort_key = Some(sort_key_str(state.sort_key).to_string());
        s
    }

    /// Overwrite `state`'s fields with the ones this session names.
    pub fn apply(&self, state: &mut TuiState) {
        macro_rules! put {
            ($f:ident) => {
                if let Some(v) = self.$f {
                    state.$f = v;
                }
            };
        }
        for_each_flag!(put);
        if let Some(k) = self.sort_key.as_deref()
            && let Some(sk) = parse_sort_key(k)
        {
            state.sort_key = sk;
        }
    }

    /// Load from `path`. Any failure (missing file, malformed JSON) yields
    /// `None` — a broken session file must never block startup.
    pub fn load_from(path: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(path).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// Load from the default path (no-op without `$HOME`).
    pub fn load_default() -> Option<Self> {
        Self::load_from(&Self::default_path()?)
    }

    /// Write to `path`, creating parent directories. Errors are returned so
    /// the caller can decide to ignore them (exit-path saves are
    /// best-effort).
    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        std::fs::write(path, text)
    }

    /// Best-effort save to the default path (exit hook — never fails the
    /// caller).
    pub fn save_default(&self) {
        let Some(path) = Self::default_path() else {
            return;
        };
        // Runs on the way out, with the terminal already restored, so a
        // warning here is visible and lands after the UI is gone. Not `once`:
        // this happens at most once per run anyway.
        if let Err(e) = self.save_to(&path) {
            tracing::warn!(
                "cannot save session layout to {}: {e} (the next run starts with defaults)",
                path.display()
            );
        }
    }
}

/// Stable string name for a [`SortKey`] (used in the session file).
fn sort_key_str(key: SortKey) -> &'static str {
    match key {
        SortKey::Auto => "auto",
        SortKey::Cpu => "cpu",
        SortKey::Memory => "memory",
        SortKey::Name => "name",
        SortKey::User => "user",
        SortKey::Io => "io",
        SortKey::CpuNumber => "cpu_number",
        SortKey::CpuTimes => "cpu_times",
    }
}

/// Inverse of [`sort_key_str`]; `None` for unknown names (newer file).
fn parse_sort_key(s: &str) -> Option<SortKey> {
    Some(match s {
        "auto" => SortKey::Auto,
        "cpu" => SortKey::Cpu,
        "memory" => SortKey::Memory,
        "name" => SortKey::Name,
        "user" => SortKey::User,
        "io" => SortKey::Io,
        "cpu_number" => SortKey::CpuNumber,
        "cpu_times" => SortKey::CpuTimes,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "ferrisight-session-test-{}-{name}.json",
            std::process::id()
        ))
    }

    #[test]
    fn round_trip_preserves_toggles_and_sort() {
        let state = TuiState {
            show_network: false,
            show_gpu_expanded: true,
            network_bits: true,
            tree_mode: true,
            sort_key: SortKey::Io,
            ..Default::default()
        };

        let path = scratch_path("roundtrip");
        SessionState::capture(&state).save_to(&path).expect("save");
        let loaded = SessionState::load_from(&path).expect("load");
        std::fs::remove_file(&path).ok();

        let mut restored = TuiState::default();
        loaded.apply(&mut restored);
        assert!(!restored.show_network);
        assert!(restored.show_gpu_expanded);
        assert!(restored.network_bits);
        assert!(restored.tree_mode);
        assert_eq!(restored.sort_key, SortKey::Io);
        // Untouched fields keep their defaults.
        assert_eq!(
            restored.show_processlist,
            TuiState::default().show_processlist
        );
    }

    #[test]
    fn absent_fields_do_not_clobber_defaults() {
        let empty: SessionState = serde_json::from_str("{}").expect("parse");
        let mut state = TuiState::default();
        let before = state.clone();
        empty.apply(&mut state);
        assert_eq!(state.show_network, before.show_network);
        assert_eq!(state.sort_key, before.sort_key);
    }

    #[test]
    fn malformed_file_yields_none() {
        let path = scratch_path("malformed");
        std::fs::write(&path, "{not json").expect("write");
        assert!(SessionState::load_from(&path).is_none());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn unknown_sort_key_is_ignored() {
        let s: SessionState =
            serde_json::from_str(r#"{"sort_key": "warp_factor"}"#).expect("parse");
        let mut state = TuiState::default();
        s.apply(&mut state);
        assert_eq!(state.sort_key, SortKey::Auto);
    }
}
