//! Network interface plugin.
//!
//! Mirrors glances' `network` plugin: per-interface rx/tx byte counts plus a
//! per-second rate computed against the previous sample. The plugin owns its
//! own [`sysinfo::Networks`] (refreshed on each `update`) because networks
//! aren't part of `System`.
//!
//! Rate computation needs the *previous* totals, so it happens in `update`
//! (which is `&mut self`); `stats` just returns the most recent cached
//! snapshot.

use std::collections::HashMap;
use std::time::Instant;

use serde_json::{Value, json};

use crate::plugins::Plugin;

/// Per-interface network statistics.
pub struct NetworkPlugin {
    networks: sysinfo::Networks,
    /// Timestamp of the previous update, for rate computation.
    last: Option<Instant>,
    /// Previous total bytes received per interface.
    prev_rx: HashMap<String, u64>,
    /// Previous total bytes transmitted per interface.
    prev_tx: HashMap<String, u64>,
    /// Elapsed seconds since the previous update (0 on the first sample).
    elapsed: f64,
    /// Cached snapshot built during the last `update`.
    snapshot: Value,
}

impl NetworkPlugin {
    pub fn new() -> Self {
        Self {
            networks: sysinfo::Networks::new_with_refreshed_list(),
            last: None,
            prev_rx: HashMap::new(),
            prev_tx: HashMap::new(),
            elapsed: 0.0,
            snapshot: json!({ "interfaces": {}, "time_since_update": 0.0 }),
        }
    }
}

impl Default for NetworkPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for NetworkPlugin {
    fn name(&self) -> &'static str {
        "network"
    }

    fn update(&mut self, _system: &sysinfo::System) {
        self.networks.refresh(true);

        let now = Instant::now();
        let elapsed = self
            .last
            .map(|t| now.duration_since(t).as_secs_f64())
            .unwrap_or(0.0);

        // Build an ordered Vec of interface snapshots. sysinfo 0.33 has no
        // `NetworkData::is_up()`, so we infer liveness from non-zero traffic or
        // a non-empty set of assigned IP networks. The Vec preserves the sort
        // we apply here (by total activity descending), unlike a serde_json::Map
        // which re-sorts keys alphabetically.
        let mut new_rx: HashMap<String, u64> = HashMap::new();
        let mut new_tx: HashMap<String, u64> = HashMap::new();

        // First pass: collect raw values so we can sort before emitting JSON.
        struct Iface {
            name: String,
            rx: u64,
            tx: u64,
            rx_rate: f64,
            tx_rate: f64,
            is_up: bool,
        }
        let mut ifaces: Vec<Iface> = Vec::new();
        for (name, data) in self.networks.list() {
            let rx = data.total_received();
            let tx = data.total_transmitted();
            new_rx.insert(name.clone(), rx);
            new_tx.insert(name.clone(), tx);

            let (rx_rate, tx_rate) = if elapsed > 0.0 {
                let prev_rx = self.prev_rx.get(name).copied().unwrap_or(rx);
                let prev_tx = self.prev_tx.get(name).copied().unwrap_or(tx);
                (
                    (rx.saturating_sub(prev_rx)) as f64 / elapsed,
                    (tx.saturating_sub(prev_tx)) as f64 / elapsed,
                )
            } else {
                (0.0, 0.0)
            };

            // sysinfo 0.33 exposes no direct is_up(); treat an interface as up
            // when it carries any traffic or has an assigned IP network.
            let is_up = rx + tx > 0 || !data.ip_networks().is_empty();

            ifaces.push(Iface {
                name: name.clone(),
                rx,
                tx,
                rx_rate,
                tx_rate,
                is_up,
            });
        }

        // Sort by total activity (rx + tx) descending so the busiest real
        // interfaces (enp15s0, wlp14s0, tailscale0, …) surface ahead of idle
        // docker bridges (br-*, docker0).
        ifaces.sort_by_key(|i| std::cmp::Reverse(i.rx.saturating_add(i.tx)));

        let interfaces: Vec<Value> = ifaces
            .iter()
            .map(|i| {
                json!({
                    "interface_name": i.name,
                    "rx": i.rx,
                    "tx": i.tx,
                    "rx_per_sec": i.rx_rate,
                    "tx_per_sec": i.tx_rate,
                    "cumulative_rx": i.rx,
                    "cumulative_tx": i.tx,
                    "is_up": i.is_up,
                })
            })
            .collect();

        self.prev_rx = new_rx;
        self.prev_tx = new_tx;
        self.last = Some(now);
        self.elapsed = elapsed;
        self.snapshot = json!({
            "interfaces": interfaces,
            "time_since_update": elapsed,
        });
    }

    fn stats(&self) -> Value {
        self.snapshot.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_is_network() {
        assert_eq!(NetworkPlugin::new().name(), "network");
    }

    #[test]
    fn stats_has_interfaces_and_time() {
        let mut p = NetworkPlugin::new();
        let sys = sysinfo::System::new();
        p.update(&sys);
        let s = p.stats();
        assert!(s.get("interfaces").is_some());
        assert!(s.get("time_since_update").is_some());
        assert!(s["interfaces"].is_array());
        // First sample has elapsed == 0 → rates are 0.
        assert_eq!(s["time_since_update"].as_f64().unwrap(), 0.0);
    }

    #[test]
    fn interfaces_sorted_by_total_activity_descending() {
        // The snapshot must be an array (not a serde_json::Map, which sorts keys
        // alphabetically) and ordered by rx+tx descending.
        let mut p = NetworkPlugin::new();
        let sys = sysinfo::System::new();
        p.update(&sys);
        let s = p.stats();
        let ifaces = s["interfaces"].as_array().expect("interfaces array");
        let totals: Vec<u128> = ifaces
            .iter()
            .map(|i| {
                let rx = i["rx"].as_u64().unwrap_or(0) as u128;
                let tx = i["tx"].as_u64().unwrap_or(0) as u128;
                rx + tx
            })
            .collect();
        for w in totals.windows(2) {
            assert!(
                w[0] >= w[1],
                "interfaces not sorted by activity desc: {totals:?}"
            );
        }
    }

    #[test]
    fn each_interface_has_is_up_field() {
        let mut p = NetworkPlugin::new();
        let sys = sysinfo::System::new();
        p.update(&sys);
        let s = p.stats();
        let ifaces = s["interfaces"].as_array().expect("interfaces array");
        // There is always at least `lo` on a real host.
        assert!(!ifaces.is_empty(), "expected at least one interface");
        for i in ifaces {
            assert!(
                i.get("is_up").is_some(),
                "interface missing is_up: {:?}",
                i["interface_name"]
            );
            // is_up must be a boolean.
            assert!(i["is_up"].is_boolean());
        }
    }
}
