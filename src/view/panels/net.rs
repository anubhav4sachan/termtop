//! Network box: the selected interface's rates and totals, its address and the reachability
//! of what this phone serves.

use super::{fit, join_fitting};
use crate::graph::braille;
use crate::net::probes::ProbeResult;
use crate::view::fmt;
use crate::view::state::State;
use crate::view::text::clean;
use std::net::IpAddr;

fn probe_word(r: ProbeResult) -> String {
    match r {
        ProbeResult::Ok(d) => format!("{}ms", d.as_millis().max(1)),
        ProbeResult::Refused => "refused".into(),
        ProbeResult::Timeout => "timeout".into(),
    }
}

/// The interface's first address, IPv4 preferred.
fn address(st: &State, iface: &str) -> Option<IpAddr> {
    let mine = || st.addrs.iter().filter(|a| a.iface == iface);
    mine()
        .find(|a| a.ip.is_ipv4())
        .or_else(|| mine().next())
        .map(|a| a.ip)
}

fn status_line(st: &State, name: &str, w: usize) -> String {
    let mut parts: Vec<String> = Vec::new();
    parts.push(address(st, name).map_or("no address".into(), |ip| ip.to_string()));
    if st.tailscale == Some(true) && (name.starts_with("tun") || name.starts_with("tailscale")) {
        parts.push("ts:up".into());
    }
    if name.starts_with("wlan") {
        if let Some(wf) = &st.wifi {
            let mut t = String::from("wifi");
            if let Some(r) = wf.rssi_dbm {
                t += &format!(" {r}dBm");
            }
            if let Some(b) = wf.band {
                t += &format!(" {b}");
            }
            if let Some(m) = wf.link_mbps {
                t += &format!(" {m}M");
            }
            parts.push(t);
        }
    }
    parts.push(format!("ssh {}", st.ssh_sessions()));
    if !st.services.is_empty() {
        let svcs: Vec<String> = st
            .services
            .iter()
            .map(|(s, r)| {
                format!(
                    "{}:{}",
                    clean(&s.name),
                    if matches!(r, ProbeResult::Ok(_)) {
                        "ok"
                    } else {
                        "down"
                    }
                )
            })
            .collect();
        parts.push(svcs.join(" "));
    }
    if st.ping_on {
        parts.push(match st.ping {
            Some(r) => format!("ping {}", probe_word(r)),
            None => "ping n/a".into(),
        });
    }
    join_fitting(&parts, "  ", w)
}

pub fn net_panel(st: &State, w: usize, h: usize) -> Vec<String> {
    let Some(i) = st.selected_iface() else {
        return fit(vec!["no network interface".into()], w, h);
    };
    let name = clean(&i.name);
    let rates = format!(
        "{name}  ▼ {}  ▲ {}",
        fmt::rate(i.rx_bps),
        fmt::rate(i.tx_bps)
    );
    let totals = format!(
        "tot ▼ {} ▲ {}",
        fmt::bytes(i.rx_bytes),
        fmt::bytes(i.tx_bytes)
    );
    let mut lines = vec![
        join_fitting(&[rates, totals], "   ", w),
        status_line(st, &i.name, w),
    ];
    if h >= 3 {
        let (rx, tx) = st.net_hist.get(&i.name).map_or((vec![], vec![]), |(r, t)| {
            (
                r.iter().copied().collect::<Vec<f32>>(),
                t.iter().copied().collect::<Vec<f32>>(),
            )
        });
        let max = rx.iter().chain(&tx).copied().fold(1024.0, f32::max);
        let half = w.saturating_sub(6) / 2;
        // two samples per cell: a one-row braille area graph, scaled to the busier direction
        let one_row = |v: &[f32]| {
            braille(v, half, 1, max)
                .into_iter()
                .next()
                .unwrap_or_default()
        };
        lines.push(format!("▼ {} ▲ {}", one_row(&rx), one_row(&tx)));
    }
    fit(lines, w, h)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::state::demo;

    #[test]
    fn a_name_with_control_bytes_still_finds_its_own_address() {
        // `clean` drops the BEL, leaving "wlan0": the other interface's address must not show
        let mut st = demo::state();
        let other = st
            .addrs
            .iter()
            .find(|a| a.iface == "wlan0")
            .unwrap()
            .clone();
        st.ifaces[0].name = "wlan\x070".into();
        st.addrs.retain(|a| a.iface != "wlan0");
        st.addrs.push(crate::net::netlink::Addr {
            iface: "wlan0".into(),
            ..other.clone()
        });
        let shown = net_panel(&st, 80, 2).join("");
        assert!(
            shown.contains("no address") && !shown.contains(&other.ip.to_string()),
            "{shown}"
        );
    }

    #[test]
    fn net_panel_hides_idle_ccmni_unless_all_ifaces() {
        let mut st = demo::state();
        assert_eq!(st.visible_ifaces().len(), 1);
        st.ui.iface_sel = 1; // wraps: there is only one visible
        assert!(net_panel(&st, 80, 2)[0].starts_with("wlan0"));
        assert!(!net_panel(&st, 80, 2).join("").contains("ccmni0"));
        st.all_ifaces = true;
        assert_eq!(st.visible_ifaces().len(), 2);
        assert!(
            net_panel(&st, 80, 2)[0].starts_with("ccmni0"),
            "n reaches the hidden one"
        );
    }

    #[test]
    fn net_panel_shows_rates_and_totals() {
        let l = net_panel(&demo::state(), 100, 2);
        assert!(
            l[0].contains("▼ 1.2M/s") && l[0].contains("▲ 80K/s"),
            "{l:?}"
        );
        assert!(l[0].contains("tot ▼ 3.1G ▲ 200M"), "{l:?}");
    }

    #[test]
    fn unknown_rate_is_na_not_zero() {
        let mut st = demo::state();
        st.ifaces[0].rx_bps = None;
        assert!(net_panel(&st, 80, 2)[0].contains("▼ n/a"));
    }

    #[test]
    fn status_line_has_address_wifi_ssh_services_and_ping() {
        let l = net_panel(&demo::state(), 120, 2);
        for want in [
            "192.168.1.20",
            "wifi -52dBm 5G 866M",
            "ssh 2",
            "sshd:ok ntfy:down",
            "ping 12ms",
        ] {
            assert!(l[1].contains(want), "{want} in {:?}", l[1]);
        }
    }

    #[test]
    fn graph_line_only_when_there_is_room() {
        let mut st = demo::state();
        let (rx, tx) = st
            .net_hist
            .entry("wlan0".into())
            .or_insert_with(|| (crate::graph::Ring::new(8), crate::graph::Ring::new(8)));
        rx.push(1e6);
        tx.push(1e3);
        assert!(
            net_panel(&st, 80, 3)[2]
                .chars()
                .any(|c| ('\u{2801}'..='\u{28ff}').contains(&c)),
            "braille dots"
        );
        assert_eq!(net_panel(&st, 80, 2).len(), 2);
    }

    #[test]
    fn no_interfaces() {
        let mut st = demo::state();
        st.ifaces.clear();
        assert_eq!(net_panel(&st, 40, 2)[0], "no network interface");
    }

    #[test]
    fn only_a_vpn_interface_with_tailscale_up_says_so() {
        let mut st = demo::state();
        let says = |st: &State, name| status_line(st, name, 80).contains("ts:up");
        assert!(says(&st, "tun0") && says(&st, "tailscale0"));
        assert!(!says(&st, "wlan0"));
        st.tailscale = Some(false);
        assert!(!says(&st, "tun0") && !says(&st, "tailscale0"));
    }
}
