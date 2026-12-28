//! System info plugin.
//!
//! Mirrors glances' `system` plugin: hostname, OS name/version, kernel
//! version, and the sysinfo-reported system name. These are all static
//! platform queries (`System::host_name`, `System::name`, etc.) so `update`
//! is cheap and idempotent.
//!
//! In addition to the sysinfo-reported fields, this plugin reads the Linux
//! distribution name + version from `/etc/os-release` (e.g. "Ubuntu 26.04")
//! and the **current** CPU frequency from
//! `/sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq` (the live
//! frequency, as opposed to the nominal max from `sysinfo::Cpu::frequency()`).
//! Both let the TUI header match glances' "Ubuntu 26.04 64bit / Linux
//! <kernel>" line and show a dynamic `current/max GHz` CPU info line.

use serde_json::{Value, json};

use crate::plugins::Plugin;

/// Static system identity statistics.
pub struct SystemPlugin {
    hostname: Option<String>,
    os_name: Option<String>,
    os_version: Option<String>,
    kernel_version: Option<String>,
    system_name: Option<String>,
    arch: String,
    /// Linux distribution name from `/etc/os-release` `NAME=` (e.g. "Ubuntu").
    /// Falls back to `os_name` when the file is unavailable.
    os_distro: Option<String>,
    /// CPU brand string (e.g. "AMD Ryzen 9 7950X 16-Core Processor"), from the
    /// first logical CPU. All cores share the same brand on a homogeneous box.
    cpu_brand: Option<String>,
    /// Nominal (max) CPU frequency in MHz, from the first logical CPU
    /// (`sysinfo::Cpu::frequency()`).
    cpu_frequency_mhz: u64,
    /// Current CPU frequency in MHz, read from
    /// `/sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq` (stored in KHz
    /// by the kernel). `0` when unavailable (non-Linux, no cpufreq, or the
    /// file is unreadable).
    cpu_current_freq_mhz: u64,
}

impl SystemPlugin {
    pub fn new() -> Self {
        Self {
            hostname: None,
            os_name: None,
            os_version: None,
            kernel_version: None,
            system_name: None,
            arch: String::new(),
            os_distro: None,
            cpu_brand: None,
            cpu_frequency_mhz: 0,
            cpu_current_freq_mhz: 0,
        }
    }
}

impl Default for SystemPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for SystemPlugin {
    fn name(&self) -> &'static str {
        "system"
    }

    fn update(&mut self, _system: &sysinfo::System) {
        // Host identity (hostname, OS, kernel, arch, distro) is immutable for
        // the process lifetime; read it once instead of re-querying sysinfo
        // and re-parsing /etc/os-release on every tick.
        if self.hostname.is_none() {
            self.hostname = sysinfo::System::host_name();
            self.os_name = sysinfo::System::name();
            self.os_version = sysinfo::System::os_version();
            self.kernel_version = sysinfo::System::kernel_version();
            self.system_name = sysinfo::System::name();
            self.arch = sysinfo::System::cpu_arch();

            // Distribution name from /etc/os-release (e.g. "Ubuntu"). Falls
            // back to sysinfo's OS name when the file is unavailable — with
            // "Darwin" mapped to the name people actually call it: the OS is
            // macOS; Darwin is its kernel (reported via `kernel_name`).
            self.os_distro = read_os_release_name()
                .or_else(|| self.os_name.clone())
                .map(|d| if d == "Darwin" { "macOS".into() } else { d });
        }

        // CPU brand comes from the per-CPU list (homogeneous boxes share one
        // brand, so cpu0 is representative).
        if let Some(cpu) = _system.cpus().first() {
            let brand = cpu.brand();
            if !brand.is_empty() {
                self.cpu_brand = Some(brand.to_string());
            }
        }

        // MAX frequency: the hardware ceiling from cpufreq's
        // `cpuinfo_max_freq` (boost clock — 5.76GHz on a 9950X3D), read once.
        // sysinfo's `Cpu::frequency()` is NOT a max — on Linux it samples the
        // CURRENT MHz from /proc/cpuinfo, which made the old "cur/max"
        // display show two different instantaneous readings ("5.56/2.98").
        // It remains only as a fallback where cpufreq is absent (macOS
        // reports the nominal clock there).
        if self.cpu_frequency_mhz == 0 {
            self.cpu_frequency_mhz = read_cpuinfo_max_freq_mhz()
                .unwrap_or_else(|| _system.cpus().first().map(|c| c.frequency()).unwrap_or(0));
        }

        // CURRENT frequency: the average of `scaling_cur_freq` across every
        // core (psutil/glances semantics) — a single core's reading flaps
        // between idle and boost and reads as noise. `0` when cpufreq is
        // absent (non-Linux); the display omits the current part then.
        self.cpu_current_freq_mhz = read_avg_cur_freq_mhz();
    }

    fn stats(&self) -> Value {
        json!({
            "hostname": self.hostname,
            "os_name": self.os_name,
            "os_version": self.os_version,
            "kernel_version": self.kernel_version,
            "kernel_name": kernel_name(),
            "system_name": self.system_name,
            "arch": self.arch,
            "os_distro": self.os_distro,
            "cpu_brand": self.cpu_brand,
            "cpu_frequency_mhz": self.cpu_frequency_mhz,
            "cpu_current_freq_mhz": self.cpu_current_freq_mhz,
        })
    }
}

// ---------------------------------------------------------------------------
// /etc/os-release distro parsing (pure helpers — unit-tested)
// ---------------------------------------------------------------------------

/// Read the `NAME=` field from `/etc/os-release` (e.g. "Ubuntu").
///
/// Returns `None` when the file is absent or has no `NAME=` line. The value
/// has its surrounding quotes stripped. On Linux this is the canonical source
/// of the distribution name; glances uses the same file for its OS label.
fn read_os_release_name() -> Option<String> {
    let contents = std::fs::read_to_string("/etc/os-release").ok()?;
    parse_os_release_field(&contents, "NAME")
}

/// Parse a single `KEY=value` field from an `os-release`-style file.
///
/// Returns the first matching key's value with surrounding quotes stripped.
/// Lines beginning with `#` are comments and skipped.
fn parse_os_release_field(contents: &str, key: &str) -> Option<String> {
    let prefix = format!("{key}=");
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix(&prefix) {
            let val = rest.trim();
            // Strip one layer of surrounding quotes (single or double).
            let val = val
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .or_else(|| val.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
                .unwrap_or(val);
            return Some(val.to_string());
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Current CPU frequency (cpufreq sysfs)
// ---------------------------------------------------------------------------

/// The hardware maximum (boost) frequency in MHz from
/// `/sys/devices/system/cpu/cpu0/cpufreq/cpuinfo_max_freq` (kHz). `None`
/// off-Linux or when cpufreq is absent (some VMs).
fn read_cpuinfo_max_freq_mhz() -> Option<u64> {
    std::fs::read_to_string("/sys/devices/system/cpu/cpu0/cpufreq/cpuinfo_max_freq")
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
        .map(|khz| khz / 1000)
}

/// The average current frequency (MHz) across all cores, from each
/// `cpuN/cpufreq/scaling_cur_freq`. Averaging matches psutil/glances — one
/// core alone flaps between idle and boost clock every sample. Returns `0`
/// when no cpufreq files are readable (non-Linux, some containers).
fn read_avg_cur_freq_mhz() -> u64 {
    let Ok(entries) = std::fs::read_dir("/sys/devices/system/cpu") else {
        return 0;
    };
    let (mut sum_khz, mut n) = (0u64, 0u64);
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with("cpu") || !name[3..].chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(entry.path().join("cpufreq/scaling_cur_freq"))
            && let Ok(khz) = text.trim().parse::<u64>()
        {
            sum_khz += khz;
            n += 1;
        }
    }
    (sum_khz / 1000).checked_div(n).unwrap_or(0)
}

/// The kernel's name for the header's "{os} / {kernel_name} {version}"
/// segment: Linux boxes run Linux, macOS runs Darwin. Falls back to the OS
/// name elsewhere (best available label).
fn kernel_name() -> &'static str {
    if cfg!(target_os = "linux") {
        "Linux"
    } else if cfg!(target_os = "macos") {
        "Darwin"
    } else {
        "kernel"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_is_system() {
        assert_eq!(SystemPlugin::new().name(), "system");
    }

    #[test]
    fn stats_fields_present() {
        let mut p = SystemPlugin::new();
        let sys = sysinfo::System::new();
        p.update(&sys);
        let s = p.stats();
        for key in [
            "hostname",
            "os_name",
            "os_version",
            "kernel_version",
            "system_name",
            "arch",
            "os_distro",
            "cpu_brand",
            "cpu_frequency_mhz",
            "cpu_current_freq_mhz",
        ] {
            assert!(s.get(key).is_some(), "missing field: {key}");
        }
        // arch should be a non-empty string on a supported platform.
        assert!(!s["arch"].as_str().unwrap().is_empty());
    }

    #[test]
    fn cpu_brand_present_on_live_system() {
        // On a real machine the collector refreshes with CpuRefreshKind::everything(),
        // so sysinfo populates the CPU brand. A bare System::new() may not have
        // refreshed the CPU list, so we do a targeted refresh here to mirror the
        // collector's behavior, then assert the brand surfaces in the stats.
        use sysinfo::{CpuRefreshKind, RefreshKind};
        let mut sys = sysinfo::System::new();
        sys.refresh_specifics(RefreshKind::nothing().with_cpu(CpuRefreshKind::everything()));
        let mut p = SystemPlugin::new();
        p.update(&sys);
        let s = p.stats();
        assert!(s.get("cpu_brand").is_some(), "cpu_brand field must exist");
        // When the kernel exposes a brand (every supported platform does),
        // it must be a non-empty string.
        if let Some(brand) = s["cpu_brand"].as_str() {
            assert!(!brand.is_empty(), "cpu_brand should not be empty when set");
        }
        // cpu_frequency_mhz is a u64 >= 0 (may be 0 if the platform didn't fill it).
        let freq = s["cpu_frequency_mhz"].as_u64().unwrap_or(0);
        assert!(freq < 100_000, "implausible CPU frequency: {freq}");
    }

    #[test]
    fn current_freq_is_plausible() {
        // On a Linux host with cpufreq, the current frequency is a plausible
        // MHz value; on CI/sandboxed hosts the file is absent and we get 0.
        let mut p = SystemPlugin::new();
        p.update(&sysinfo::System::new());
        let cur = p.stats()["cpu_current_freq_mhz"].as_u64().unwrap_or(0);
        assert!(cur < 100_000, "implausible current CPU frequency: {cur}");
    }

    // --- os-release parsing (pure helpers) ---

    #[test]
    fn parse_os_release_name_strips_quotes() {
        let contents = "NAME=\"Ubuntu\"\nVERSION_ID=\"26.04\"\nID=ubuntu\n";
        assert_eq!(
            parse_os_release_field(contents, "NAME"),
            Some("Ubuntu".to_string())
        );
        assert_eq!(
            parse_os_release_field(contents, "VERSION_ID"),
            Some("26.04".to_string())
        );
        // Unquoted value.
        assert_eq!(
            parse_os_release_field(contents, "ID"),
            Some("ubuntu".to_string())
        );
    }

    #[test]
    fn parse_os_release_field_skips_comments_and_missing() {
        let contents = "# NAME=Comment\nNAME=\"Fedora\"\n";
        assert_eq!(
            parse_os_release_field(contents, "NAME"),
            Some("Fedora".to_string())
        );
        // Missing key → None.
        assert_eq!(parse_os_release_field(contents, "PRETTY_NAME"), None);
    }

    #[test]
    fn parse_os_release_field_empty_returns_none() {
        assert_eq!(parse_os_release_field("", "NAME"), None);
    }

    #[test]
    fn parse_os_release_single_quotes() {
        let contents = "NAME='Debian'\n";
        assert_eq!(
            parse_os_release_field(contents, "NAME"),
            Some("Debian".to_string())
        );
    }
}
