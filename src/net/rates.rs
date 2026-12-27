//! Per-interface throughput from successive netlink counter snapshots.

use super::netlink::LinkStats;
use std::collections::HashMap;
use std::time::Instant;

#[derive(Debug, Clone, PartialEq)]
pub struct IfaceRate {
    pub name: String,
    pub rx_bps: Option<f64>,
    pub tx_bps: Option<f64>,
}

/// Remembers the previous counters of every interface seen in the last `update`.
#[derive(Default)]
pub struct RateTracker {
    prev: HashMap<String, (Instant, u64, u64)>,
}

/// Bytes per second, or `None` when the counter went backwards (interface reset or
/// 32-bit wrap) or no time has passed.
fn rate(prev: u64, now: u64, secs: f64) -> Option<f64> {
    (now >= prev && secs > 0.0).then(|| (now - prev) as f64 / secs)
}

impl RateTracker {
    /// Interfaces absent from `links` are forgotten, so one that reappears starts over.
    pub fn update(&mut self, now: Instant, links: &[LinkStats]) -> Vec<IfaceRate> {
        let mut next = HashMap::with_capacity(links.len());
        let out = links
            .iter()
            .map(|l| {
                let (rx_bps, tx_bps) = match self.prev.get(&l.name) {
                    Some(&(at, rx, tx)) => {
                        let secs = now.saturating_duration_since(at).as_secs_f64();
                        (rate(rx, l.rx_bytes, secs), rate(tx, l.tx_bytes, secs))
                    }
                    None => (None, None),
                };
                next.insert(l.name.clone(), (now, l.rx_bytes, l.tx_bytes));
                IfaceRate {
                    name: l.name.clone(),
                    rx_bps,
                    tx_bps,
                }
            })
            .collect();
        self.prev = next;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::netlink::LinkStats;
    use std::time::{Duration, Instant};

    fn link(name: &str, rx: u64, tx: u64) -> LinkStats {
        LinkStats {
            index: 1,
            name: name.into(),
            rx_bytes: rx,
            tx_bytes: tx,
            rx_packets: 0,
            tx_packets: 0,
            rx_errors: 0,
            tx_errors: 0,
            rx_dropped: 0,
            tx_dropped: 0,
            up: true,
        }
    }

    #[test]
    fn rate_is_delta_over_wall() {
        let mut t = RateTracker::default();
        let t0 = Instant::now();
        t.update(t0, &[link("wlan0", 0, 0)]);
        let r = t.update(
            t0 + Duration::from_secs(2),
            &[link("wlan0", 1_000_000, 200_000)],
        );
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].name, "wlan0");
        assert_eq!(r[0].rx_bps, Some(500_000.0));
        assert_eq!(r[0].tx_bps, Some(100_000.0));
    }

    #[test]
    fn first_sample_has_no_rate() {
        let r = RateTracker::default().update(Instant::now(), &[link("wlan0", 5, 5)]);
        assert_eq!((r[0].rx_bps, r[0].tx_bps), (None, None));
    }

    #[test]
    fn counter_decrease_is_none_not_negative() {
        let mut t = RateTracker::default();
        let t0 = Instant::now();
        t.update(t0, &[link("wlan0", 1000, 1000)]);
        let r = t.update(t0 + Duration::from_secs(1), &[link("wlan0", 10, 3000)]);
        assert_eq!(r[0].rx_bps, None, "rx went backwards (interface reset)");
        assert_eq!(r[0].tx_bps, Some(2000.0), "tx unaffected");
        // and the next tick recovers from the new baseline
        let r = t.update(t0 + Duration::from_secs(2), &[link("wlan0", 110, 3000)]);
        assert_eq!(r[0].rx_bps, Some(100.0));
    }

    #[test]
    fn vanished_interface_is_dropped() {
        let mut t = RateTracker::default();
        let t0 = Instant::now();
        t.update(t0, &[link("wlan0", 0, 0), link("tun0", 0, 0)]);
        let r = t.update(t0 + Duration::from_secs(1), &[link("wlan0", 10, 10)]);
        assert_eq!(r.len(), 1);
        // tun0 returns later: it is a first sample again, not a rate over the gap
        let r = t.update(
            t0 + Duration::from_secs(2),
            &[link("wlan0", 20, 20), link("tun0", 99, 99)],
        );
        assert_eq!(r[1].name, "tun0");
        assert_eq!(r[1].rx_bps, None);
    }

    #[test]
    fn zero_elapsed_time_gives_none_not_infinity() {
        let mut t = RateTracker::default();
        let t0 = Instant::now();
        t.update(t0, &[link("wlan0", 0, 0)]);
        let r = t.update(t0, &[link("wlan0", 100, 100)]);
        assert_eq!(r[0].rx_bps, None);
    }
}
