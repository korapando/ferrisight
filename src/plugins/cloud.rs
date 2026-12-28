//! Cloud instance metadata plugin.
//!
//! Mirrors glances' `cloud` plugin: detect whether the host is running on a
//! cloud provider and, when it is, report the instance type and region.
//!
//! Detection uses the DMI product name exposed at
//! `/sys/devices/virtual/dmi/id/product_name` (Linux). Recognized strings:
//! - `"Google Compute Engine"` → GCP
//! - `"Amazon EC2"` → AWS
//! - `"Microsoft Corporation"` / `"Virtual Machine"` → Azure (best-effort)
//!
//! When a provider is identified, the instance type and region are fetched
//! from the provider's metadata endpoint with a 1-second timeout:
//! - AWS: `http://169.254.169.254/latest/meta-data/instance-type` and
//!   `…/placement/region` (IMDSv1 — no token required for the basic path).
//! - GCP: `http://metadata.google.internal/computeMetadata/v1/instance/`
//!   with the `Metadata-Flavor: Google` header; the machine type and zone
//!   are parsed from the GCP path-style responses.
//!
//! Cloud metadata is static for the lifetime of a process, so the result is
//! detected once and cached. On non-Linux platforms (or when DMI is
//! unavailable) the plugin reports `{"provider": "none"}`.
//!
//! Stats JSON (the value returned by [`Plugin::stats`]):
//! ```json
//! {"provider": "aws", "instance_type": "t3.medium", "region": "us-east-1"}
//! ```
//! When not on a cloud:
//! ```json
//! {"provider": "none"}
//! ```

#[cfg(target_os = "linux")]
use std::io::{Read, Write};
#[cfg(target_os = "linux")]
use std::net::TcpStream;
#[cfg(target_os = "linux")]
use std::time::Duration;

use serde_json::{Value, json};

use crate::plugins::Plugin;

/// Linux DMI product-name path.
#[cfg(target_os = "linux")]
const DMI_PRODUCT_NAME: &str = "/sys/devices/virtual/dmi/id/product_name";

/// Connect/read timeout for cloud metadata HTTP requests. An endpoint
/// that doesn't respond in a second is treated as unreachable.
#[cfg(target_os = "linux")]
const META_TIMEOUT: Duration = Duration::from_secs(1);

/// Cloud instance metadata.
///
/// Detection is performed once (in the first `update`) and cached, since
/// cloud placement does not change at runtime. Subsequent `update` calls are
/// a cheap no-op that re-emits the cached snapshot.
pub struct CloudPlugin {
    /// Detection result slot, filled by a one-shot background thread. Holds
    /// [`none_snapshot`] until detection completes.
    snapshot: std::sync::Arc<std::sync::Mutex<Value>>,
    /// Whether the one-shot detection thread has been spawned.
    detection_started: bool,
    /// Whether detection has *completed* — the placeholder snapshot is
    /// `provider: "none"`, indistinguishable from a real verdict, so
    /// [`settle`](Plugin::settle) needs an explicit completion signal.
    detection_done: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl CloudPlugin {
    pub fn new() -> Self {
        Self {
            snapshot: std::sync::Arc::new(std::sync::Mutex::new(none_snapshot())),
            detection_started: false,
            detection_done: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }
}

impl Default for CloudPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for CloudPlugin {
    fn name(&self) -> &'static str {
        "cloud"
    }

    fn update(&mut self, _system: &sysinfo::System) {
        // Detection runs exactly once, on a background thread: the metadata
        // probes have connect/read timeouts but the DNS resolution of
        // `metadata.google.internal` does NOT — on a misdetected host it can
        // hang the caller unboundedly, so it must never run on the tick.
        if !self.detection_started {
            self.detection_started = true;
            let slot = std::sync::Arc::clone(&self.snapshot);
            let done = std::sync::Arc::clone(&self.detection_done);
            std::thread::spawn(move || {
                // Same reasoning as the ip plugin: detection runs once, and a
                // panic that left this unset would make every one-shot wait out
                // its settle deadline for an answer that is never coming.
                let _guard = crate::plugins::ScanGuard::marking_done(done, "cloud detection");
                let detected = detect();
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = detected;
            });
        }
    }

    fn stats(&self) -> Value {
        self.snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn settle(&mut self, deadline: std::time::Instant) {
        // The detection thread's DNS probe has no timeout of its own, so the
        // deadline is the only bound here — never wait on the thread itself.
        while std::time::Instant::now() < deadline
            && self.detection_started
            && !self
                .detection_done
                .load(std::sync::atomic::Ordering::Acquire)
        {
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
    }
}

/// The "not on a cloud" snapshot.
fn none_snapshot() -> Value {
    json!({ "provider": "none" })
}

/// Detected cloud provider (the substring found in the DMI product name maps
/// to one of these).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Aws,
    Gcp,
    Azure,
    None,
}

impl Provider {
    /// Lowercase identifier used in the JSON output (`"aws"`, `"gcp"`, …).
    pub fn as_str(self) -> &'static str {
        match self {
            Provider::Aws => "aws",
            Provider::Gcp => "gcp",
            Provider::Azure => "azure",
            Provider::None => "none",
        }
    }
}

/// Classify a DMI product-name string into a [`Provider`].
///
/// Public (and tested) so the matching logic can be verified without a live
/// DMI tree. Matching is case-insensitive and substring-based: any product
/// name *containing* the marker is considered a match (e.g.
/// `"Google Compute Engine Project"` still matches GCP).
pub fn classify_product_name(product_name: &str) -> Provider {
    let lower = product_name.to_ascii_lowercase();
    if lower.contains("google compute engine") || lower.contains("google") {
        Provider::Gcp
    } else if lower.contains("amazon ec2") || lower.contains("amazon") {
        Provider::Aws
    } else if lower.contains("microsoft") || lower == "virtual machine" {
        Provider::Azure
    } else {
        Provider::None
    }
}

/// Detect the cloud provider and fetch instance metadata.
///
/// On Linux this reads the DMI product name; elsewhere it returns `none`.
/// Metadata fetches use a 1-second timeout and degrade gracefully — a
/// timeout or connection error yields the provider with empty type/region
/// rather than failing.
fn detect() -> Value {
    #[cfg(target_os = "linux")]
    {
        let product_name = match std::fs::read_to_string(DMI_PRODUCT_NAME) {
            Ok(s) => s.trim().to_string(),
            Err(_) => return none_snapshot(),
        };
        match classify_product_name(&product_name) {
            Provider::Aws => json!({
                "provider": Provider::Aws.as_str(),
                "instance_type": fetch_aws("instance-type").unwrap_or_default(),
                "region": fetch_aws("placement/region").unwrap_or_default(),
            }),
            Provider::Gcp => {
                let machine_type = fetch_gcp("instance/machine-type");
                let zone = fetch_gcp("instance/zone");
                json!({
                    "provider": Provider::Gcp.as_str(),
                    "instance_type": machine_type
                        .as_deref()
                        .map(strip_gcp_prefix)
                        .unwrap_or_default(),
                    "region": zone
                        .as_deref()
                        .map(gcp_zone_to_region)
                        .unwrap_or_default(),
                })
            }
            Provider::Azure => json!({
                "provider": Provider::Azure.as_str(),
                "instance_type": Value::Null,
                "region": Value::Null,
            }),
            Provider::None => none_snapshot(),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        none_snapshot()
    }
}

/// Fetch an AWS IMDSv1 metadata field. Returns the trimmed body on success.
///
/// GETs `http://169.254.169.254/latest/meta-data/<path>` with a 1-second
/// connect+read timeout. Returns `None` on any I/O error or timeout so a
/// non-cloud host (where 169.254.169.254 is unroutable) degrades cleanly.
#[cfg(target_os = "linux")]
fn fetch_aws(path: &str) -> Option<String> {
    let request = format!(
        "GET /latest/meta-data/{path} HTTP/1.0\r\nHost: 169.254.169.254\r\nConnection: close\r\n\r\n"
    );
    http_get("169.254.169.254", 80, &request)
}

/// Fetch a GCP metadata field. Returns the trimmed body on success.
///
/// GETs `http://metadata.google.internal/computeMetadata/v1/<path>` with the
/// `Metadata-Flavor: Google` header and a 1-second timeout.
#[cfg(target_os = "linux")]
fn fetch_gcp(path: &str) -> Option<String> {
    let request = format!(
        "GET /computeMetadata/v1/{path} HTTP/1.0\r\n\
         Host: metadata.google.internal\r\n\
         Metadata-Flavor: Google\r\n\
         Connection: close\r\n\r\n"
    );
    http_get("metadata.google.internal", 80, &request)
}

/// Perform a minimal HTTP/1.0 GET and return the response body (after the
/// blank line separating headers from body). Uses a blocking
/// [`TcpStream`] with a connect and per-read timeout of [`META_TIMEOUT`].
///
/// This avoids pulling in an HTTP client dependency; cloud metadata endpoints
/// respond with trivial bodies. The response is parsed by splitting on the
/// first `\r\n\r\n`; any chunked/encoding concerns are ignored (IMDS and GCP
/// metadata return plain text over HTTP/1.0 with `Connection: close`).
#[cfg(target_os = "linux")]
fn http_get(host: &str, port: u16, request: &str) -> Option<String> {
    let addr = format!("{host}:{port}");
    // Connect with a timeout. `TcpStream::connect_timeout` requires a
    // resolved `SocketAddr`; we resolve via `to_socket_addrs`.
    let socket_addrs = std::net::ToSocketAddrs::to_socket_addrs(&addr).ok()?;
    let mut stream = None;
    for sa in socket_addrs {
        if let Ok(s) = TcpStream::connect_timeout(&sa, META_TIMEOUT) {
            stream = Some(s);
            break;
        }
    }
    let mut stream = stream?;
    stream.set_read_timeout(Some(META_TIMEOUT)).ok()?;
    stream.set_write_timeout(Some(META_TIMEOUT)).ok()?;
    stream.write_all(request.as_bytes()).ok()?;
    let mut buf = Vec::with_capacity(512);
    stream.read_to_end(&mut buf).ok()?;
    let response = String::from_utf8_lossy(&buf).into_owned();
    // Split headers from body at the first blank line.
    let body = response.split("\r\n\r\n").nth(1).unwrap_or("").trim();
    if body.is_empty() {
        None
    } else {
        Some(body.to_string())
    }
}

/// Strip the GCP `projects/<id>/machineTypes/<name>` prefix, leaving just
/// the machine-type short name (e.g. `"e2-medium"`).
pub fn strip_gcp_prefix(value: &str) -> String {
    value.rsplit('/').next().unwrap_or(value).to_string()
}

/// Convert a GCP zone string (`projects/<id>/zones/us-central1-a` →
/// `us-central1`) into a region by dropping the trailing zone letter.
///
/// Public (and tested) so the transformation can be verified without a live
/// metadata endpoint.
pub fn gcp_zone_to_region(zone: &str) -> String {
    // Handle both the full path and the bare zone ("us-central1-a").
    let bare = zone.rsplit('/').next().unwrap_or(zone);
    // A zone looks like "us-central1-a"; drop the final dash+letter.
    if let Some(idx) = bare.rfind('-') {
        bare[..idx].to_string()
    } else {
        bare.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `settle` before any `update` returns immediately (nothing to wait
    /// for), and with detection pending it gives up at the deadline — the
    /// probe's DNS resolution has no timeout of its own.
    #[test]
    fn settle_is_bounded() {
        let mut p = CloudPlugin::new();
        let started = std::time::Instant::now();
        p.settle(std::time::Instant::now() + std::time::Duration::from_secs(10));
        assert!(started.elapsed() < std::time::Duration::from_secs(1));

        p.detection_started = true; // simulate a hung detection thread
        let started = std::time::Instant::now();
        p.settle(std::time::Instant::now() + std::time::Duration::from_millis(60));
        let waited = started.elapsed();
        assert!(waited >= std::time::Duration::from_millis(50));
        assert!(waited < std::time::Duration::from_secs(2));
    }

    #[test]
    fn name_is_cloud() {
        assert_eq!(CloudPlugin::new().name(), "cloud");
    }

    #[test]
    fn stats_before_update_is_none() {
        let p = CloudPlugin::new();
        let s = p.stats();
        assert_eq!(s["provider"], "none");
    }

    #[test]
    fn update_caches_and_detects_once() {
        // update() runs detection once and caches the result; a second
        // update must not re-detect (no panic, same snapshot shape).
        let mut p = CloudPlugin::new();
        p.update(&sysinfo::System::new());
        let first = p.stats();
        assert!(first.get("provider").is_some());
        p.update(&sysinfo::System::new());
        let second = p.stats();
        assert_eq!(first, second);
    }

    #[test]
    fn classify_google_compute_engine() {
        assert_eq!(
            classify_product_name("Google Compute Engine"),
            Provider::Gcp
        );
    }

    #[test]
    fn classify_amazon_ec2() {
        assert_eq!(classify_product_name("Amazon EC2"), Provider::Aws);
    }

    #[test]
    fn classify_microsoft_azure() {
        assert_eq!(
            classify_product_name("Microsoft Corporation"),
            Provider::Azure
        );
        assert_eq!(classify_product_name("Virtual Machine"), Provider::Azure);
    }

    #[test]
    fn classify_non_cloud() {
        assert_eq!(classify_product_name("System Product Name"), Provider::None);
        assert_eq!(classify_product_name("ThinkPad X1 Carbon"), Provider::None);
    }

    #[test]
    fn classify_is_case_insensitive() {
        assert_eq!(
            classify_product_name("google compute engine"),
            Provider::Gcp
        );
        assert_eq!(classify_product_name("AMAZON EC2"), Provider::Aws);
    }

    #[test]
    fn strip_gcp_prefix_machine_type() {
        // Full GCP metadata path → short name.
        assert_eq!(
            strip_gcp_prefix("projects/123456/machineTypes/e2-medium"),
            "e2-medium"
        );
        // Bare name → unchanged.
        assert_eq!(strip_gcp_prefix("n1-standard-4"), "n1-standard-4");
    }

    #[test]
    fn gcp_zone_to_region_bare_zone() {
        assert_eq!(gcp_zone_to_region("us-central1-a"), "us-central1");
        assert_eq!(gcp_zone_to_region("europe-west3-b"), "europe-west3");
    }

    #[test]
    fn gcp_zone_to_region_full_path() {
        assert_eq!(
            gcp_zone_to_region("projects/123456/zones/us-east1-b"),
            "us-east1"
        );
    }

    #[test]
    fn gcp_zone_to_region_no_dash() {
        // A zone with no dash is returned as-is (degenerate, shouldn't happen).
        assert_eq!(gcp_zone_to_region("weirdzone"), "weirdzone");
    }

    #[test]
    fn none_snapshot_is_well_formed() {
        let s = none_snapshot();
        assert_eq!(s["provider"], "none");
        assert!(s.get("instance_type").is_none());
    }
}
