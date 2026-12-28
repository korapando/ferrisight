//! Fire one synthetic alert episode at a webhook, to see what arrives.
//!
//! `cargo run --example webhook_demo -- http://127.0.0.1:17999/hook`
fn main() {
    let url = std::env::args().nth(1).expect("usage: webhook_demo <url>");
    ferrisight::stats::notify::configure(Some(ferrisight::stats::notify::Webhook {
        url,
        min_level: 2,
    }));
    let mut tracker = ferrisight::stats::AlertTracker::new();
    let snap = |cpu: f64| {
        serde_json::json!({
            "system": { "hostname": "host" },
            "cpu": { "total": cpu, "iowait": 0.0 },
            "processcount": { "top_cpu": [
                { "name": "ffmpeg", "pid": "4212", "cpu_percent": cpu }
            ]},
        })
    };
    tracker.update(&snap(97.4));
    std::thread::sleep(std::time::Duration::from_millis(1200));
    tracker.update(&snap(0.9));
    std::thread::sleep(std::time::Duration::from_millis(1200));
}
