//! Parsers for `termux-wifi-connectioninfo` and `ip -o addr`, and the Tailscale check.

use super::netlink::Addr;
use crate::json::{scan_flat, JsonVal};
use std::net::IpAddr;

#[derive(Debug, Clone, PartialEq)]
pub struct Wifi {
    pub rssi_dbm: Option<i32>,
    pub link_mbps: Option<u32>,
    /// `"2.4G"`, `"5G"` or `"6G"`.
    pub band: Option<&'static str>,
    /// Untrusted; `None` when Android hides it (`<unknown ssid>`).
    pub ssid: Option<String>,
    pub bssid: Option<String>,
}

/// Most addresses kept from one `ip -o addr` listing.
const MAX_ADDRS: usize = 256;

/// Parses `ip -o addr` (the fallback when `RTM_GETADDR` is refused). Malformed lines are
/// skipped; an `@peer` suffix on the interface name is dropped.
pub fn parse_ip_addr(s: &str) -> Vec<Addr> {
    let mut out = Vec::new();
    for line in s.lines() {
        let mut t = line.split_whitespace();
        let (Some(idx), Some(name), Some(fam), Some(cidr)) =
            (t.next(), t.next(), t.next(), t.next())
        else {
            continue;
        };
        if !idx.ends_with(':') || !matches!(fam, "inet" | "inet6") {
            continue;
        }
        let (ip, prefix) = match cidr.split_once('/') {
            Some((ip, p)) => (ip, p.parse::<u8>().ok()),
            None => (cidr, Some(if fam == "inet" { 32 } else { 128 })),
        };
        let max = if fam == "inet" { 32 } else { 128 };
        let (Ok(ip), Some(prefix)) = (ip.parse::<IpAddr>(), prefix) else {
            continue;
        };
        if prefix > max || ip.is_ipv4() != (fam == "inet") {
            continue;
        }
        let iface = name.trim_end_matches(':').split('@').next().unwrap_or(name);
        if iface.is_empty() {
            continue;
        }
        out.push(Addr {
            iface: iface.to_string(),
            ip,
            prefix,
        });
        if out.len() == MAX_ADDRS {
            break;
        }
    }
    out
}

/// Tailscale is up when a `tun*`/`tailscale*` interface holds an address in 100.64.0.0/10
/// (any prefix length). The same address on another interface (e.g. cellular `rmnet_data*`)
/// is carrier-grade NAT, not Tailscale.
pub fn tailscale_up(addrs: &[Addr]) -> bool {
    addrs.iter().any(|a| {
        (a.iface.starts_with("tun") || a.iface.starts_with("tailscale"))
            && matches!(a.ip, IpAddr::V4(v4) if v4.octets()[0] == 100 && (64..=127).contains(&v4.octets()[1]))
    })
}

const UNKNOWN_SSID: &str = "<unknown ssid>";
/// What Android reports when it has no BSSID to give.
const PLACEHOLDER_BSSID: &str = "02:00:00:00:00:00";

fn band(mhz: u32) -> Option<&'static str> {
    match mhz {
        2400..=2500 => Some("2.4G"),
        4900..=5895 => Some("5G"),
        5925..=7125 => Some("6G"),
        _ => None,
    }
}

fn short(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

/// Parses `termux-wifi-connectioninfo` stdout. `None` unless it carries at least one of RSSI,
/// link speed or frequency. Android's "unknown" values (SSID `<unknown ssid>`, placeholder
/// BSSID, RSSI outside -126..-1, negative speed) become `None`.
pub fn parse_wifi(s: &str) -> Option<Wifi> {
    let pairs = scan_flat(&s[s.find('{')?..]);
    let num = |k: &str| {
        pairs.iter().find_map(|(key, v)| match v {
            JsonVal::Num(n) if key == k && n.is_finite() => Some(*n),
            _ => None,
        })
    };
    let text = |k: &str| {
        pairs.iter().find_map(|(key, v)| match v {
            JsonVal::Str(t) if key == k && !t.is_empty() => Some(t.as_str()),
            _ => None,
        })
    };
    let (rssi, link, freq) = (num("rssi"), num("link_speed_mbps"), num("frequency_mhz"));
    if rssi.is_none() && link.is_none() && freq.is_none() {
        return None;
    }
    Some(Wifi {
        rssi_dbm: rssi.map(|r| r as i32).filter(|r| (-126..=-1).contains(r)),
        link_mbps: link
            .filter(|l| (1.0..=100_000.0).contains(l))
            .map(|l| l as u32),
        band: freq.filter(|f| *f >= 0.0).and_then(|f| band(f as u32)),
        ssid: text("ssid")
            .filter(|t| *t != UNKNOWN_SSID)
            .map(|t| short(t, 64)),
        bssid: text("bssid")
            .filter(|t| *t != PLACEHOLDER_BSSID)
            .map(|t| short(t, 32)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::IpAddr;

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(
            crate::testutil::manifest_dir()
                .join("tests/fixtures")
                .join(name),
        )
        .unwrap()
    }

    fn addr(iface: &str, ip: &str, prefix: u8) -> Addr {
        Addr {
            iface: iface.into(),
            ip: ip.parse::<IpAddr>().unwrap(),
            prefix,
        }
    }

    #[test]
    fn parse_ip_addr_real_capture() {
        let a = parse_ip_addr(&fixture("ip_addr.txt"));
        assert_eq!(a.len(), 10);
        assert!(a.contains(&addr("lo", "127.0.0.1", 8)));
        assert!(a.contains(&addr("wlan0", "192.0.2.70", 24)));
        assert!(a.contains(&addr("tun0", "100.64.0.7", 32)));
        assert!(a.contains(&addr("tun0", "fd7a:115c:a1e0::7", 128)));
    }

    #[test]
    fn parse_ip_addr_survives_garbage_and_strips_at_suffix() {
        let a = parse_ip_addr("garbage\n\n5: veth0@if4    inet 10.0.0.2/30 scope global veth0\n6: x inet notanip/24\n7: y inet 1.2.3.4/99\n");
        assert_eq!(a, vec![addr("veth0", "10.0.0.2", 30)]);
        assert!(parse_ip_addr("").is_empty());
    }

    #[test]
    fn parse_ip_addr_skips_empty_interface_names() {
        assert!(parse_ip_addr("5: @if4    inet 10.0.0.2/30 scope global\n").is_empty());
    }

    #[test]
    fn tailscale_tun0_slash32_yes() {
        assert!(tailscale_up(&[addr("tun0", "100.64.0.7", 32)]));
    }

    #[test]
    fn tailscale_tun0_slash10_yes() {
        assert!(tailscale_up(&[addr("tailscale0", "100.100.1.1", 10)]));
    }

    #[test]
    fn cgnat_on_rmnet_no() {
        assert!(!tailscale_up(&[addr("rmnet_data0", "100.64.1.2", 32)]));
        assert!(
            !tailscale_up(&[addr("tun0", "10.0.0.1", 24)]),
            "tun without a CGNAT address"
        );
        assert!(
            !tailscale_up(&[addr("tun0", "100.128.0.1", 32)]),
            "100.128/9 is outside 100.64/10"
        );
        assert!(!tailscale_up(&[]));
    }

    #[test]
    fn parse_wifi_unknown_ssid_is_none() {
        let w = parse_wifi(&fixture("wifi_unknown_ssid.json")).unwrap();
        assert_eq!(w.ssid, None);
        assert_eq!(w.bssid, None, "the all-placeholder BSSID is not data");
        assert_eq!(
            (w.rssi_dbm, w.link_mbps, w.band),
            (Some(-45), Some(390), Some("5G"))
        );
    }

    #[test]
    fn parse_wifi_with_ssid_keeps_it_raw_for_the_display_layer() {
        let w = parse_wifi(&fixture("wifi_with_ssid.json")).unwrap();
        assert_eq!(w.ssid.as_deref(), Some("Caf\u{e9}\u{1b}[2J"));
        assert_eq!(w.bssid.as_deref(), Some("00:11:22:33:44:55"));
        assert_eq!(
            (w.rssi_dbm, w.link_mbps, w.band),
            (Some(-61), Some(72), Some("2.4G"))
        );
    }

    #[test]
    fn parse_wifi_rejects_sentinels_and_noise() {
        let w = parse_wifi(r#"{"rssi":-127,"link_speed_mbps":-1,"frequency_mhz":6215}"#).unwrap();
        assert_eq!((w.rssi_dbm, w.link_mbps, w.band), (None, None, Some("6G")));
        let w = parse_wifi("Unsupported argument type\n{\"rssi\":-50}").unwrap();
        assert_eq!(w.rssi_dbm, Some(-50));
        assert!(parse_wifi("").is_none());
        assert!(
            parse_wifi("{\"foo\":1}").is_none(),
            "no wifi keys: not connected / not wifi output"
        );
        assert!(parse_wifi("not json").is_none());
        let w = parse_wifi(r#"{"rssi":5,"frequency_mhz":1234}"#).unwrap();
        assert_eq!((w.rssi_dbm, w.band), (None, None));
    }

    #[test]
    fn a_line_needs_both_an_index_and_an_address_family() {
        assert!(parse_ip_addr("7 tun0 inet 10.0.0.1/24").is_empty());
        assert!(parse_ip_addr("7: tun0 link/none 10.0.0.1/24").is_empty());
        assert_eq!(parse_ip_addr("7: tun0 inet 10.0.0.1/24").len(), 1);
    }
}
