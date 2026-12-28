//! USB devices plugin.
//!
//! Mirrors glances' `usb` plugin. On Linux it enumerates the USB sysfs tree at
//! `/sys/bus/usb/devices/`: each entry that carries an `idVendor` file is a
//! real device (hub endpoints and interface descriptors like `1-2:1.0` do not),
//! and exposes `idVendor`, `idProduct`, `manufacturer`, `product`, `speed`,
//! `busnum`, and `devnum` files. The `speed` file holds the negotiated link
//! speed in Mbit/s as a bare integer (e.g. `12`, `480`, `10000`); we render it
//! in the glances-style `"<n>Mb/s"` form.
//!
//! When sysfs yields no `product`/`manufacturer` name for a device (some
//! firmware omits the string descriptors), the plugin falls back to
//! `lsusb --version`-style output parsing to recover a human-readable name.
//! `lsusb` is only invoked when sysfs is incomplete, so a host without
//! `lsusb` still gets a full device list from sysfs alone. On non-Linux
//! platforms (or when neither source is available) the plugin reports an empty
//! list — a missing source should never crash the monitor.
//!
//! Stats JSON:
//! ```json
//! {"usb": [{"bus": 1, "device": 5, "name": "Logitech USB Receiver",
//!           "vendor": "046d", "product": "c52b", "speed": "12Mb/s"}],
//!  "time": 0.0}
//! ```

use serde_json::{Value, json};

use crate::plugins::Plugin;

/// Root of the Linux USB sysfs tree.
#[cfg(target_os = "linux")]
const USB_ROOT: &str = "/sys/bus/usb/devices";

/// Minimum seconds between sysfs walks. USB topology changes only on
/// hotplug; scanning every refresh tick is wasted IO.
const MIN_SCAN_INTERVAL_SECS: u64 = 10;

/// USB devices (Linux `/sys/bus/usb/devices`, with an `lsusb` fallback for
/// device names).
pub struct UsbPlugin {
    snapshot: Value,
    /// When the last sysfs walk ran; walks are throttled to
    /// [`MIN_SCAN_INTERVAL_SECS`].
    last_scan: Option<std::time::Instant>,
}

impl UsbPlugin {
    pub fn new() -> Self {
        Self {
            snapshot: empty_snapshot(),
            last_scan: None,
        }
    }
}

impl Default for UsbPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for UsbPlugin {
    fn name(&self) -> &'static str {
        "usb"
    }

    fn update(&mut self, _system: &sysinfo::System) {
        // Throttle: the device list only changes on hotplug, and each scan is
        // a sysfs walk (plus a possible `lsusb` fork) per tick otherwise.
        if let Some(t) = self.last_scan
            && t.elapsed().as_secs() < MIN_SCAN_INTERVAL_SECS
        {
            return;
        }
        self.last_scan = Some(std::time::Instant::now());
        self.snapshot = collect();
    }

    fn stats(&self) -> Value {
        self.snapshot.clone()
    }
}

/// Build the empty/placeholder snapshot used before the first read and on
/// platforms without USB sysfs support.
fn empty_snapshot() -> Value {
    json!({ "usb": [], "time": 0.0 })
}

/// Collect the current USB device list.
///
/// On Linux this walks `/sys/bus/usb/devices/*` and, for devices whose sysfs
/// `product` name is missing, consults `lsusb` as a fallback. Elsewhere it
/// returns the empty placeholder. Failures (missing tree, unreadable files)
/// degrade to an empty list rather than propagating — a USB enumeration
/// outage should never crash the monitor.
fn collect() -> Value {
    #[cfg(target_os = "linux")]
    {
        let devices = read_sysfs_usb_devices();
        json!({ "usb": devices, "time": 0.0 })
    }
    #[cfg(not(target_os = "linux"))]
    {
        empty_snapshot()
    }
}

/// One parsed USB device, in the JSON shape emitted by [`UsbPlugin::stats`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbDevice {
    /// USB bus number (`busnum`).
    pub bus: u64,
    /// Device number on the bus (`devnum`).
    pub device: u64,
    /// Human-readable name: sysfs `product`, else `lsusb` description, else
    /// `"vendor:product"` fallback.
    pub name: String,
    /// Vendor ID (4 lowercase hex digits, e.g. `"046d"`).
    pub vendor: String,
    /// Product ID (4 lowercase hex digits, e.g. `"c52b"`).
    pub product: String,
    /// Negotiated link speed in glances form (`"12Mb/s"`, `"480Mb/s"`). Empty
    /// when the device exposes no `speed` file.
    pub speed: String,
}

impl UsbDevice {
    /// Serialize a device into the JSON object shape emitted in the snapshot.
    pub fn to_json(&self) -> Value {
        json!({
            "bus": self.bus,
            "device": self.device,
            "name": self.name,
            "vendor": self.vendor,
            "product": self.product,
            "speed": self.speed,
        })
    }
}

/// Read the USB device list from the Linux sysfs tree, using `lsusb` as a
/// fallback for device names when sysfs `product` is empty.
#[cfg(target_os = "linux")]
fn read_sysfs_usb_devices() -> Vec<Value> {
    let Ok(entries) = std::fs::read_dir(USB_ROOT) else {
        return Vec::new();
    };

    // Collect the raw sysfs devices first (so the `lsusb` fallback map is only
    // built when at least one device is missing a name).
    let mut raw: Vec<UsbDevice> = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        // Only real devices carry `idVendor`; interface descriptors
        // (`1-2:1.0`) and hub endpoints do not, so this filters them out.
        let Some(device) = parse_sysfs_device(&dir) else {
            continue;
        };
        raw.push(device);
    }

    // If any device lacks a sysfs name, build a (bus,device)→lsusb-name map
    // and fill in the blanks. lsusb is optional; when absent the devices keep
    // their vendor:product fallback names.
    let needs_lsusb = raw.iter().any(|d| d.name.is_empty());
    if needs_lsusb {
        let lsusb_map = lsusb_name_map();
        for dev in &mut raw {
            if dev.name.is_empty()
                && let Some(name) = lsusb_map.get(&(dev.bus, dev.device))
            {
                dev.name = name.clone();
            }
            // Final fallback: vendor:product.
            if dev.name.is_empty() {
                dev.name = format!("{}:{}", dev.vendor, dev.product);
            }
        }
    }

    // Stable, human-friendly ordering: by bus then device number.
    raw.sort_by(|a, b| a.bus.cmp(&b.bus).then_with(|| a.device.cmp(&b.device)));
    raw.iter().map(UsbDevice::to_json).collect()
}

/// Parse a single USB device directory from sysfs into an [`UsbDevice`].
///
/// Returns `None` when the directory is not a real device (no `idVendor`) or
/// the bus/device numbers can't be read. A device with no `product` name
/// yields an empty `name` (the caller fills it from `lsusb`).
#[cfg(target_os = "linux")]
fn parse_sysfs_device(dir: &std::path::Path) -> Option<UsbDevice> {
    // idVendor is the marker that distinguishes a device from an interface.
    let vendor = read_sysfs_field(dir, "idVendor")?;
    let product = read_sysfs_field(dir, "idProduct").unwrap_or_default();

    let bus = read_sysfs_field(dir, "busnum")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let devnum = read_sysfs_field(dir, "devnum")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);

    // Prefer the `product` string descriptor, then `manufacturer product`.
    let mut name = read_sysfs_field(dir, "product").unwrap_or_default();
    if name.is_empty() {
        let manufacturer = read_sysfs_field(dir, "manufacturer").unwrap_or_default();
        if !manufacturer.is_empty() && !product.is_empty() {
            name = format!("{manufacturer} {product}");
        } else if !manufacturer.is_empty() {
            name = manufacturer;
        }
    }

    let speed = read_sysfs_field(dir, "speed")
        .map(|s| format_speed(&s))
        .unwrap_or_default();

    Some(UsbDevice {
        bus,
        device: devnum,
        name,
        vendor: vendor.to_lowercase(),
        product: product.to_lowercase(),
        speed,
    })
}

/// Read a sysfs attribute file, returning its trimmed contents. Returns
/// `None` when the file is missing or unreadable.
#[cfg(target_os = "linux")]
fn read_sysfs_field(dir: &std::path::Path, field: &str) -> Option<String> {
    std::fs::read_to_string(dir.join(field))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Format a raw sysfs `speed` value (Mbit/s as a bare integer, possibly with
/// a trailing newline or whitespace) into the glances-style `"<n>Mb/s"` form.
///
/// Non-numeric values (e.g. an unknown-speed device reporting an empty or
/// symbolic speed) yield an empty string so the caller can omit the field.
/// Exposed (and tested) so the formatting logic can be verified without a live
/// sysfs tree.
pub fn format_speed(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    // Some kernels emit a trailing unit or a low/full/high word for legacy
    // speeds; accept a leading integer and ignore any trailing non-digits.
    let digits: String = trimmed.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return String::new();
    }
    format!("{digits}Mb/s")
}

/// A parsed `lsusb` list line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LsusbEntry {
    pub bus: u64,
    pub device: u64,
    pub vendor: String,
    pub product: String,
    /// The trailing description after the `ID vendor:product` token, trimmed.
    pub name: String,
}

/// Parse a single `lsusb` list line.
///
/// `lsusb` (without `-v`) emits one line per device:
/// ```text
/// Bus 001 Device 005: ID 1b1c:0c3f Corsair iCUE LINK System Hub
/// ```
/// The description after `ID xxxx:yyyy` is optional (root hubs and unnamed
/// devices omit it). Returns `None` for lines that don't match the expected
/// shape (e.g. the `lsusb -t` tree format or the `lsusb -v` verbose dump).
pub fn parse_lsusb_line(line: &str) -> Option<LsusbEntry> {
    let line = line.trim();
    let mut tokens = line.split_whitespace();
    // "Bus"
    if tokens.next()? != "Bus" {
        return None;
    }
    let bus_str = tokens.next()?;
    if tokens.next()? != "Device" {
        return None;
    }
    // "005:" — the device number carries a trailing ':' (no space before it).
    let dev_token = tokens.next()?;
    let dev_str = dev_token.trim_end_matches(':');
    if tokens.next()? != "ID" {
        return None;
    }
    // "1b1c:0c3f" — vendor:product, with an optional trailing description.
    let vid_pid = tokens.next()?;
    let name: String = tokens.collect::<Vec<_>>().join(" ");
    let (vendor, product) = vid_pid
        .split_once(':')
        .filter(|(v, p)| !v.is_empty() && !p.is_empty())
        .map(|(v, p)| (v.to_lowercase(), p.to_lowercase()))
        .unwrap_or_else(|| (vid_pid.to_lowercase(), String::new()));

    let bus = bus_str.parse::<u64>().ok()?;
    let device = dev_str.parse::<u64>().ok()?;
    Some(LsusbEntry {
        bus,
        device,
        vendor,
        product,
        name,
    })
}

/// Run `lsusb` (no arguments) and parse its output into a
/// `(bus, device) → name` map. Returns an empty map when `lsusb` is missing or
/// fails — callers fall back to the sysfs-only name.
#[cfg(target_os = "linux")]
fn lsusb_name_map() -> std::collections::HashMap<(u64, u64), String> {
    use std::process::Command;
    let mut map = std::collections::HashMap::new();
    let Ok(output) = Command::new("lsusb").output() else {
        return map;
    };
    if !output.status.success() {
        return map;
    }
    let Ok(text) = String::from_utf8(output.stdout) else {
        return map;
    };
    for line in text.lines() {
        if let Some(entry) = parse_lsusb_line(line)
            && !entry.name.is_empty()
        {
            map.insert((entry.bus, entry.device), entry.name);
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_is_usb() {
        assert_eq!(UsbPlugin::new().name(), "usb");
    }

    #[test]
    fn stats_has_usb_and_time() {
        let mut p = UsbPlugin::new();
        p.update(&sysinfo::System::new());
        let s = p.stats();
        assert!(s.get("usb").is_some());
        assert!(s.get("time").is_some());
        assert!(s["usb"].is_array());
    }

    #[test]
    fn empty_snapshot_is_well_formed() {
        let s = empty_snapshot();
        assert!(s["usb"].is_array());
        assert!(s["usb"].as_array().unwrap().is_empty());
        assert_eq!(s["time"], 0.0);
    }

    #[test]
    fn format_speed_bare_integer() {
        assert_eq!(format_speed("12"), "12Mb/s");
        assert_eq!(format_speed("480"), "480Mb/s");
        assert_eq!(format_speed("10000"), "10000Mb/s");
    }

    #[test]
    fn format_speed_handles_whitespace_and_newlines() {
        // sysfs files commonly carry a trailing newline.
        assert_eq!(format_speed("12\n"), "12Mb/s");
        assert_eq!(format_speed("  480 \n"), "480Mb/s");
    }

    #[test]
    fn format_speed_empty_or_non_numeric_yields_empty() {
        assert_eq!(format_speed(""), "");
        assert_eq!(format_speed("\n"), "");
        assert_eq!(format_speed("low speed"), "");
        assert_eq!(format_speed("unknown"), "");
    }

    #[test]
    fn format_speed_ignores_trailing_non_digits() {
        // A hypothetical "480 Mb/s" form — take the leading integer only.
        assert_eq!(format_speed("480 Mb/s"), "480Mb/s");
    }

    #[test]
    fn parse_lsusb_line_full_with_description() {
        let e = parse_lsusb_line("Bus 001 Device 005: ID 1b1c:0c3f Corsair iCUE LINK System Hub")
            .expect("valid lsusb line");
        assert_eq!(e.bus, 1);
        assert_eq!(e.device, 5);
        assert_eq!(e.vendor, "1b1c");
        assert_eq!(e.product, "0c3f");
        assert_eq!(e.name, "Corsair iCUE LINK System Hub");
    }

    #[test]
    fn parse_lsusb_line_without_description() {
        // Root hubs and unnamed devices omit the trailing description.
        let e = parse_lsusb_line("Bus 001 Device 001: ID 1d6b:0002").expect("valid lsusb line");
        assert_eq!(e.bus, 1);
        assert_eq!(e.device, 1);
        assert_eq!(e.vendor, "1d6b");
        assert_eq!(e.product, "0002");
        assert_eq!(e.name, "");
    }

    #[test]
    fn parse_lsusb_line_rejects_malformed() {
        // Verbose (`-v`) and tree (`-t`) output, plus garbage, must not parse.
        assert!(parse_lsusb_line("Bus 001 Device 002: ID 046d:c52b").is_some());
        assert!(parse_lsusb_line(": ID 046d:c52b Logitech").is_none());
        assert!(parse_lsusb_line("Bus xyz Device 002: ID 046d:c52b Foo").is_none());
        assert!(parse_lsusb_line("/:  Bus 01.Port 001: Dev 001, Class=root_hub").is_none());
        assert!(parse_lsusb_line("  idVendor           0x046d Logitech, Inc.").is_none());
        assert!(parse_lsusb_line("").is_none());
    }

    #[test]
    fn parse_lsusb_line_lowercases_ids() {
        // lsusb emits uppercase hex; the snapshot normalizes to lowercase to
        // match sysfs `idVendor`/`idProduct` (which are lowercase).
        let e = parse_lsusb_line("Bus 001 Device 002: ID 046D:C52B Logitech USB Receiver")
            .expect("valid");
        assert_eq!(e.vendor, "046d");
        assert_eq!(e.product, "c52b");
    }

    #[test]
    fn usb_device_to_json_has_every_field() {
        let dev = UsbDevice {
            bus: 1,
            device: 5,
            name: "Logitech USB Receiver".to_string(),
            vendor: "046d".to_string(),
            product: "c52b".to_string(),
            speed: "12Mb/s".to_string(),
        };
        let v = dev.to_json();
        assert_eq!(v["bus"], 1);
        assert_eq!(v["device"], 5);
        assert_eq!(v["name"], "Logitech USB Receiver");
        assert_eq!(v["vendor"], "046d");
        assert_eq!(v["product"], "c52b");
        assert_eq!(v["speed"], "12Mb/s");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn collect_returns_array_of_devices_on_linux() {
        // On a Linux host with a USB sysfs tree, collect() must return a JSON
        // array (possibly empty when the tree is unreadable in a sandbox).
        // Every emitted entry must carry these fields with correct types.
        let s = collect();
        assert!(s["usb"].is_array());
        for dev in s["usb"].as_array().unwrap() {
            assert!(dev["bus"].is_u64(), "bus must be a number");
            assert!(dev["device"].is_u64(), "device must be a number");
            assert!(dev["name"].is_string(), "name must be a string");
            assert!(dev["vendor"].is_string(), "vendor must be a string");
            assert!(dev["product"].is_string(), "product must be a string");
            assert!(dev["speed"].is_string(), "speed must be a string");
            // Vendor/product IDs are 4 lowercase hex digits when present.
            let vendor = dev["vendor"].as_str().unwrap_or("");
            if !vendor.is_empty() {
                assert_eq!(vendor.len(), 4);
                assert!(
                    vendor
                        .chars()
                        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
                );
            }
        }
    }
}
