//! End-to-end check that an alert episode actually reaches a webhook.
//!
//! The unit tests cover payload shape; this covers the part that can quietly
//! not happen — an episode opening and closing inside `AlertTracker` and a
//! real HTTP POST arriving at a real socket as a result. It runs against a
//! throwaway listener rather than a mock, so the request has to be
//! well-formed enough for an ordinary HTTP server to read.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{Value, json};

use ferrisight::stats::AlertTracker;
use ferrisight::stats::notify::{Webhook, configure};

/// Accept `count` POSTs, answer 200, and hand back the bodies.
fn receiver(count: usize) -> (u16, mpsc::Receiver<Value>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for _ in 0..count {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            let mut reader = BufReader::new(stream);
            // Headers, then exactly Content-Length bytes of body.
            let mut length = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    return;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = v.trim().parse().unwrap_or(0);
                }
                if line == "\r\n" || line == "\n" {
                    break;
                }
            }
            let mut body = vec![0u8; length];
            if reader.read_exact(&mut body).is_err() {
                return;
            }
            let mut stream = reader.into_inner();
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
            let _ = stream.flush();
            if let Ok(v) = serde_json::from_slice::<Value>(&body) {
                let _ = tx.send(v);
            }
        }
    });
    (port, rx)
}

fn snapshot(cpu: f64) -> Value {
    json!({
        "system": { "hostname": "host" },
        "cpu": { "total": cpu, "iowait": 0.0 },
        "processcount": { "top_cpu": [
            { "name": "ffmpeg", "pid": "4212", "cpu_percent": cpu }
        ]},
    })
}

#[test]
fn an_episode_opening_and_closing_reaches_the_webhook() {
    let (port, rx) = receiver(2);
    configure(Some(Webhook {
        url: format!("http://127.0.0.1:{port}/hook"),
        min_level: 2,
    }));

    let mut tracker = AlertTracker::new();
    // Cross the ladder: the episode opens.
    tracker.update(&snapshot(97.0));
    // Fall back below warning: it closes.
    tracker.update(&snapshot(1.0));

    // Order is part of the contract: a single delivery worker posts events in
    // turn, so "resolved" can never arrive before the alert it resolves. With
    // a thread per post it could, and did.
    let opened = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("an opened event must arrive");
    assert_eq!(opened["event"], "opened");
    assert_eq!(opened["metric"], "cpu");
    assert_eq!(opened["severity"], "critical");
    assert_eq!(opened["hostname"], "host");
    assert_eq!(opened["peak"], 97.0);
    assert!(
        opened["text"].as_str().unwrap().contains("CRITICAL"),
        "chat clients read `text`: {opened}"
    );
    assert_eq!(
        opened["text"], opened["content"],
        "Slack reads `text`, Discord reads `content`"
    );
    // The culprit is the thing no other monitor's alert carries.
    assert!(
        opened["culprit"].as_str().unwrap_or("").contains("ffmpeg"),
        "the episode should name who caused it: {opened}"
    );

    let closed = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("a closed event must arrive");
    assert_eq!(closed["event"], "closed");
    assert_eq!(closed["metric"], "cpu");
    assert!(
        closed["duration_s"].is_number(),
        "a closed episode reports how long it lasted: {closed}"
    );
    assert!(
        closed["text"].as_str().unwrap().starts_with("resolved:"),
        "got {closed}"
    );

    // A steady state afterwards must not re-fire: a flapping threshold would
    // otherwise become a notification storm.
    tracker.update(&snapshot(1.0));
    tracker.update(&snapshot(1.0));
    assert!(
        rx.recv_timeout(Duration::from_millis(600)).is_err(),
        "an already-reported episode must not be delivered again"
    );
}
