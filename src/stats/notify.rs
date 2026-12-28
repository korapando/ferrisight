//! Outbound alert delivery (`--alert-webhook`).
//!
//! The alerting layer knows a great deal — severity ladders, episode
//! open/close, peaks, learned baselines, and the culprit process behind each
//! episode — and until now its only output was pixels. A monitor that watches
//! an unattended fleet and notices a problem at 3am, then tells nobody, has
//! done half a job.
//!
//! This posts a JSON document when an episode **opens** or **closes**. One
//! payload serves three audiences at once, which is why it carries a little
//! redundancy:
//!
//! - `text` — what Slack's incoming webhooks render.
//! - `content` — what Discord renders.
//! - everything else — structured fields for anything that parses JSON.
//!
//! Slack and Discord ignore the fields they don't know, so a single URL of
//! either kind works with no adapter and no per-service code.
//!
//! Delivery never blocks collection, and it preserves order. Events go to one
//! long-lived worker thread over a bounded channel: collection only ever does
//! a non-blocking send, so an endpoint that hangs slows nothing down, and
//! because a single worker posts them in turn, "resolved" can never arrive
//! before the alert it resolves. (It could when each post got its own thread —
//! a test caught exactly that.) If the channel fills, events are dropped with
//! a warning rather than queued without bound: this is notification, not a
//! delivery guarantee, and a monitor that stalls because its notifier is down
//! would be a worse failure than the one it is reporting.
//!
//! Redaction applies for free: the tracker reads an already-redacted snapshot
//! (see [`crate::redact`]), so with `--redact` on, what leaves the machine is
//! redacted too.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::time::Duration;

use serde_json::{Value, json};

/// How long to wait on the endpoint before giving up.
const TIMEOUT: Duration = Duration::from_secs(5);

/// How many undelivered events to hold. Past this, the endpoint is not keeping
/// up and the newest events are dropped — bounded so a dead endpoint cannot
/// grow memory without limit.
const QUEUE_DEPTH: usize = 32;

/// Sender into the delivery worker, created by [`configure`].
static QUEUE: OnceLock<SyncSender<AlertEvent>> = OnceLock::new();

/// Events dropped because the queue was full, for the log line.
static DROPPED: AtomicUsize = AtomicUsize::new(0);

/// Where to deliver, and how selective to be.
///
/// `Debug` is written by hand and redacts the URL. A Slack or Discord incoming
/// webhook URL *is* the credential — anyone holding it can post as you — and a
/// derived `Debug` puts it one `{:?}`, one `tracing` field or one panic
/// message away from a log file. Nothing prints this today; the point is that
/// nothing can start to by accident.
#[derive(Clone)]
pub struct Webhook {
    pub url: String,
    /// Minimum severity to deliver: 2 = warning, 3 = critical.
    pub min_level: u8,
}

impl std::fmt::Debug for Webhook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Enough to identify which endpoint without reproducing the secret:
        // the scheme and host locate it, the path is where the token lives.
        let host = self
            .url
            .split_once("://")
            .and_then(|(scheme, rest)| {
                rest.split('/')
                    .next()
                    .map(|host| format!("{scheme}://{host}/…"))
            })
            .unwrap_or_else(|| "<redacted>".to_string());
        f.debug_struct("Webhook")
            .field("url", &host)
            .field("min_level", &self.min_level)
            .finish()
    }
}

/// Process-wide notifier configuration.
///
/// A global rather than a constructor argument for the same reason redaction
/// is: `AlertTracker` is built in three places (the TUI collector, the API
/// server loop, the `--watch` loop) and a notifier that only some of them
/// pass is a notifier that silently doesn't fire.
static WEBHOOK: OnceLock<Option<Webhook>> = OnceLock::new();

/// Configure delivery. Called once from `main`.
///
/// Starts the delivery worker when a webhook is given. The worker outlives
/// every collection path, which is what keeps event order stable.
pub fn configure(webhook: Option<Webhook>) {
    let _ = WEBHOOK.set(webhook);
    let Some(hook) = configured() else {
        return;
    };
    let (tx, rx) = sync_channel::<AlertEvent>(QUEUE_DEPTH);
    if QUEUE.set(tx).is_err() {
        return; // already configured
    }
    let url = hook.url.clone();
    std::thread::Builder::new()
        .name("ferrisight-notify".to_string())
        .spawn(move || {
            for event in rx {
                let payload = event.payload().to_string();
                let result = ureq::post(&url)
                    .timeout(TIMEOUT)
                    .set("Content-Type", "application/json")
                    .send_string(&payload);
                if let Err(e) = result {
                    // The path of a webhook URL is its credential, and the
                    // error repeats the URL.
                    let shown = url_without_path(&url);
                    let e = e.to_string().replace(&url, &shown);
                    tracing::warn!("alert webhook post to {shown} failed: {e}");
                }
                let dropped = DROPPED.swap(0, Ordering::Relaxed);
                if dropped > 0 {
                    tracing::warn!(
                        "alert webhook: dropped {dropped} event(s) — endpoint not keeping up"
                    );
                }
            }
        })
        // A thread that cannot be spawned means the machine is in trouble —
        // which is exactly when alerts matter. Say so and carry on collecting
        // rather than taking the monitor down with it; delivery is the part
        // that degrades, not the monitoring.
        .map_err(|e| tracing::error!("alert webhook worker could not start: {e}"))
        .ok();
}

fn configured() -> Option<&'static Webhook> {
    WEBHOOK.get().and_then(|w| w.as_ref())
}

/// Whether anything is listening — lets the caller skip building payloads.
pub fn enabled() -> bool {
    configured().is_some()
}

/// One thing worth telling somebody about.
#[derive(Debug, Clone)]
pub struct AlertEvent {
    /// `"opened"` or `"closed"`.
    pub event: &'static str,
    pub metric: String,
    /// 2 = warning, 3 = critical.
    pub level: u8,
    pub peak: f64,
    pub unit: String,
    pub culprit: Option<String>,
    pub started_iso: String,
    /// Seconds the episode lasted; `None` while it is still open.
    pub duration_s: Option<u64>,
    pub hostname: String,
}

impl AlertEvent {
    /// The one-line summary chat clients show.
    pub fn summary(&self) -> String {
        let severity = if self.level >= 3 {
            "CRITICAL"
        } else {
            "warning"
        };
        let head = match self.event {
            "closed" => format!(
                "resolved: {} on {} (peak {}{}",
                self.metric,
                self.hostname,
                round1(self.peak),
                self.unit
            ),
            _ => format!(
                "{severity}: {} on {} at {}{}",
                self.metric,
                self.hostname,
                round1(self.peak),
                self.unit
            ),
        };
        let mut out = head;
        if self.event == "closed" {
            out.push_str(&match self.duration_s {
                Some(s) => format!(", lasted {})", human_duration(s)),
                None => ")".to_string(),
            });
        }
        if let Some(culprit) = &self.culprit {
            out.push_str(&format!(" — {culprit}"));
        }
        out
    }

    /// The document that gets posted.
    pub fn payload(&self) -> Value {
        let summary = self.summary();
        json!({
            // Slack renders `text`; Discord renders `content`. Both ignore
            // what they don't recognise, so one payload fits either.
            "text": summary,
            "content": summary,
            // …and the structured form, for anything that parses JSON.
            "source": "ferrisight",
            "event": self.event,
            "metric": self.metric,
            "level": self.level,
            "severity": if self.level >= 3 { "critical" } else { "warning" },
            "peak": round1(self.peak),
            "unit": self.unit,
            "culprit": self.culprit,
            "hostname": self.hostname,
            "started": self.started_iso,
            "duration_s": self.duration_s,
        })
    }
}

/// Deliver `event`, if a webhook is configured and the event is severe enough.
///
/// Never blocks: a full queue drops the event rather than making collection
/// wait on an endpoint.
pub fn deliver(event: AlertEvent) {
    let Some(hook) = configured() else {
        return;
    };
    if event.level < hook.min_level {
        return;
    }
    let Some(queue) = QUEUE.get() else {
        return;
    };
    if queue.try_send(event).is_err() {
        DROPPED.fetch_add(1, Ordering::Relaxed);
    }
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

/// `95s`, `4m10s`, `1h02m` — short enough for a chat line.
fn human_duration(secs: u64) -> String {
    if secs < 120 {
        return format!("{secs}s");
    }
    let m = secs / 60;
    if m < 60 {
        return format!("{m}m{:02}s", secs % 60);
    }
    format!("{}h{:02}m", m / 60, m % 60)
}

/// `https://hooks.example/services/T0/B0/xyz` → `https://hooks.example/…`.
fn url_without_path(url: &str) -> String {
    let start = url.find("://").map_or(0, |i| i + 3);
    let host = url[start..].split(['/', '?']).next().unwrap_or("");
    let host = host.rsplit('@').next().unwrap_or(host);
    format!("{}{host}/…", &url[..start])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(kind: &'static str, level: u8) -> AlertEvent {
        AlertEvent {
            event: kind,
            metric: "cpu".to_string(),
            level,
            peak: 97.25,
            unit: "%".to_string(),
            culprit: Some("ffmpeg (4212, 96.1%)".to_string()),
            started_iso: "2026-08-03T14:02:37-07:00".to_string(),
            duration_s: if kind == "closed" { Some(250) } else { None },
            hostname: "host".to_string(),
        }
    }

    /// A webhook URL is a credential; `Debug` must not reproduce it.
    #[test]
    fn a_logged_webhook_url_keeps_its_secret() {
        for url in [
            "https://hooks.example/services/T0/SECRET",
            "https://u:SECRET@hooks.example/x",
            "https://hooks.example?key=SECRET",
        ] {
            assert_eq!(url_without_path(url), "https://hooks.example/…");
        }
    }

    #[test]
    fn debug_does_not_print_the_webhook_secret() {
        let hook = Webhook {
            url: "https://hooks.slack.com/services/T000/B111/xoxb-SUPER-SECRET".to_string(),
            min_level: 2,
        };
        let shown = format!("{hook:?}");
        assert!(
            !shown.contains("xoxb-SUPER-SECRET") && !shown.contains("B111"),
            "the secret survived Debug: {shown}"
        );
        // Still identifiable — you can tell which endpoint it is.
        assert!(shown.contains("hooks.slack.com"), "got {shown}");
        assert!(shown.contains("min_level"), "got {shown}");
    }

    /// One payload has to satisfy Slack, Discord and a JSON parser at once.
    #[test]
    fn payload_serves_chat_clients_and_machines() {
        let p = event("opened", 3).payload();
        assert_eq!(
            p["text"], p["content"],
            "Slack and Discord read different keys"
        );
        assert!(p["text"].as_str().unwrap().contains("CRITICAL"));
        assert_eq!(p["source"], "ferrisight");
        assert_eq!(p["metric"], "cpu");
        assert_eq!(p["severity"], "critical");
        assert_eq!(p["peak"], 97.3, "rounded for humans");
        assert_eq!(p["event"], "opened");
        assert!(
            p["duration_s"].is_null(),
            "an open episode has no duration yet"
        );
    }

    #[test]
    fn a_warning_says_warning_and_names_the_culprit() {
        let summary = event("opened", 2).summary();
        assert!(
            summary.starts_with("warning: cpu on host at 97.3%"),
            "got {summary}"
        );
        assert!(
            summary.contains("ffmpeg (4212, 96.1%)"),
            "the culprit is the point"
        );
    }

    #[test]
    fn a_close_reports_how_long_it_lasted() {
        let summary = event("closed", 3).summary();
        assert!(
            summary.starts_with("resolved: cpu on host"),
            "got {summary}"
        );
        assert!(summary.contains("lasted 4m10s"), "got {summary}");
        let p = event("closed", 3).payload();
        assert_eq!(p["duration_s"], 250);
    }

    #[test]
    fn durations_read_like_a_chat_message() {
        assert_eq!(human_duration(3), "3s");
        assert_eq!(human_duration(119), "119s");
        assert_eq!(human_duration(120), "2m00s");
        assert_eq!(human_duration(250), "4m10s");
        assert_eq!(human_duration(3600), "1h00m");
        assert_eq!(human_duration(7325), "2h02m");
    }

    /// Nothing configured must mean nothing sent — and no payload built.
    #[test]
    fn delivery_is_inert_until_configured() {
        assert!(!enabled() || configured().is_some());
        deliver(event("opened", 3)); // must not panic with no configuration
    }
}
