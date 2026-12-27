//! Pure parsing of rtnetlink dumps (`RTM_GETLINK` / `RTM_GETADDR`). Input is untrusted:
//! every length is checked before slicing and parsing stops at the first inconsistency.
//! The socket itself lives in `netlink_sys.rs`.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Most messages / bytes of one dump we will look at.
pub const MAX_MESSAGES: usize = 256;
pub const MAX_BYTES: usize = 256 * 1024;

const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
const RTM_NEWLINK: u16 = 16;
const RTM_GETLINK: u16 = 18;
const RTM_NEWADDR: u16 = 20;
const RTM_GETADDR: u16 = 22;
const NLM_F_REQUEST_DUMP: u16 = 0x1 | 0x300;
const IFLA_IFNAME: u16 = 3;
const IFLA_STATS: u16 = 7;
const IFLA_STATS64: u16 = 23;
const IFA_ADDRESS: u16 = 1;
const IFA_LOCAL: u16 = 2;
const IFF_UP: u32 = 0x1;
const AF_INET: u8 = 2;
const AF_INET6: u8 = 10;
const NLMSG_HDRLEN: usize = 16;
const IFINFOMSG_LEN: usize = 16;
const IFADDRMSG_LEN: usize = 8;
const NLA_TYPE_MASK: u16 = 0x3fff;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DumpKind {
    Links,
    Addrs,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LinkStats {
    pub index: u32,
    pub name: String,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub rx_packets: u64,
    pub tx_packets: u64,
    pub rx_errors: u64,
    pub tx_errors: u64,
    pub rx_dropped: u64,
    pub tx_dropped: u64,
    pub up: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Addr {
    pub iface: String,
    pub ip: IpAddr,
    pub prefix: u8,
}

/// What one received datagram tells the dump loop.
#[derive(Debug, PartialEq, Eq)]
pub enum Scan {
    More,
    Done,
    /// Kernel refused the request; the value is a positive errno.
    Error(i32),
}

fn u16_at(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_ne_bytes(b.get(o..o + 2)?.try_into().ok()?))
}
fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(b.get(o..o + 4)?.try_into().ok()?))
}
fn u64_at(b: &[u8], o: usize) -> Option<u64> {
    Some(u64::from_ne_bytes(b.get(o..o + 8)?.try_into().ok()?))
}
fn align4(n: usize) -> usize {
    n.saturating_add(3) & !3
}

/// The request that asks the kernel to dump all links or all addresses. The body is a
/// zeroed `ifinfomsg` (16 bytes) / `ifaddrmsg` (8 bytes, `ifa_family = AF_UNSPEC`): strict
/// kernels reject any other size.
pub fn build_request(kind: DumpKind) -> Vec<u8> {
    let (ty, body) = match kind {
        DumpKind::Links => (RTM_GETLINK, IFINFOMSG_LEN),
        DumpKind::Addrs => (RTM_GETADDR, IFADDRMSG_LEN),
    };
    let mut v = Vec::with_capacity(NLMSG_HDRLEN + body);
    v.extend(((NLMSG_HDRLEN + body) as u32).to_ne_bytes());
    v.extend(ty.to_ne_bytes());
    v.extend(NLM_F_REQUEST_DUMP.to_ne_bytes());
    v.extend(1u32.to_ne_bytes()); // seq
    v.extend(0u32.to_ne_bytes()); // pid: kernel assigns
    v.resize(NLMSG_HDRLEN + body, 0);
    v
}

/// Walks the netlink messages in `buf`, yielding `(nlmsg_type, payload)`. Stops (without
/// panicking) at a length that is shorter than a header or runs past the buffer, after
/// `MAX_MESSAGES` messages, and beyond `MAX_BYTES`.
struct Messages<'a> {
    buf: &'a [u8],
    off: usize,
    count: usize,
    limit: usize,
}

fn messages(buf: &[u8]) -> Messages<'_> {
    messages_up_to(buf, MAX_MESSAGES)
}

fn messages_up_to(buf: &[u8], limit: usize) -> Messages<'_> {
    Messages {
        buf: &buf[..buf.len().min(MAX_BYTES)],
        off: 0,
        count: 0,
        limit,
    }
}

impl<'a> Iterator for Messages<'a> {
    type Item = (u16, &'a [u8]);
    fn next(&mut self) -> Option<Self::Item> {
        if self.count >= self.limit {
            return None;
        }
        let len = u32_at(self.buf, self.off)? as usize;
        let ty = u16_at(self.buf, self.off + 4)?;
        let end = self.off.checked_add(len)?;
        if len < NLMSG_HDRLEN || end > self.buf.len() {
            return None;
        }
        let payload = &self.buf[self.off + NLMSG_HDRLEN..end];
        self.off = align4(end);
        self.count += 1;
        Some((ty, payload))
    }
}

/// Classifies one datagram for the receive loop.
pub fn scan_datagram(datagram: &[u8]) -> Scan {
    // only looking for the end marker, so the parse cap does not apply (`MAX_BYTES` still does):
    // a datagram of hundreds of small messages would otherwise hide its `NLMSG_DONE`
    for (ty, payload) in messages_up_to(datagram, usize::MAX) {
        match ty {
            NLMSG_DONE => return Scan::Done,
            NLMSG_ERROR => {
                let e = u32_at(payload, 0).map_or(0, |v| v as i32);
                return if e < 0 {
                    Scan::Error(e.saturating_neg())
                } else {
                    Scan::Done
                };
            }
            _ => {}
        }
    }
    Scan::More
}

/// Walks the `rtattr`s after a fixed-size message header: `(type, payload)`.
fn attrs(mut b: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    std::iter::from_fn(move || {
        let len = u16_at(b, 0)? as usize;
        let ty = u16_at(b, 2)? & NLA_TYPE_MASK;
        if len < 4 || len > b.len() {
            b = &[];
            return None;
        }
        let payload = &b[4..len];
        b = b.get(align4(len)..).unwrap_or(&[]);
        Some((ty, payload))
    })
}

fn c_string(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

/// `(rx_packets, tx_packets, rx_bytes, tx_bytes, rx_errors, tx_errors, rx_dropped, tx_dropped)`
fn stats_fields(ty: u16, p: &[u8]) -> Option<[u64; 8]> {
    let (width, min) = match ty {
        IFLA_STATS64 => (8, 64),
        IFLA_STATS => (4, 32),
        _ => return None,
    };
    if p.len() < min {
        return None;
    }
    let mut out = [0u64; 8];
    for (i, o) in out.iter_mut().enumerate() {
        *o = if width == 8 {
            u64_at(p, i * 8)?
        } else {
            u32_at(p, i * 4)? as u64
        };
    }
    Some(out)
}

/// Interfaces from an `RTM_NEWLINK` dump. A link needs a name and counters to be listed.
pub fn parse_links(buf: &[u8]) -> Vec<LinkStats> {
    let mut out = Vec::new();
    for (ty, payload) in messages(buf) {
        if ty == NLMSG_DONE || ty == NLMSG_ERROR {
            break;
        }
        if ty != RTM_NEWLINK || payload.len() < IFINFOMSG_LEN {
            continue;
        }
        let index = u32_at(payload, 4).unwrap_or(0);
        let flags = u32_at(payload, 8).unwrap_or(0);
        let (mut name, mut s64, mut s32) = (None, None, None);
        for (aty, a) in attrs(&payload[IFINFOMSG_LEN..]) {
            match aty {
                IFLA_IFNAME => name = Some(c_string(a)),
                IFLA_STATS64 => s64 = stats_fields(aty, a),
                IFLA_STATS => s32 = stats_fields(aty, a),
                _ => {}
            }
        }
        let (Some(name), Some(f)) = (name.filter(|n| !n.is_empty()), s64.or(s32)) else {
            continue;
        };
        out.push(LinkStats {
            index,
            name,
            rx_packets: f[0],
            tx_packets: f[1],
            rx_bytes: f[2],
            tx_bytes: f[3],
            rx_errors: f[4],
            tx_errors: f[5],
            rx_dropped: f[6],
            tx_dropped: f[7],
            up: flags & IFF_UP != 0,
        });
    }
    out
}

pub fn link_names(links: &[LinkStats]) -> HashMap<u32, String> {
    links.iter().map(|l| (l.index, l.name.clone())).collect()
}

/// Addresses from an `RTM_NEWADDR` dump. `RTM_GETADDR` carries only `ifa_index` (and no
/// label for IPv6), so names come from `names`; an unknown index becomes `if<index>`.
pub fn parse_addrs(buf: &[u8], names: &HashMap<u32, String>) -> Vec<Addr> {
    let mut out = Vec::new();
    for (ty, payload) in messages(buf) {
        if ty == NLMSG_DONE || ty == NLMSG_ERROR {
            break;
        }
        if ty != RTM_NEWADDR || payload.len() < IFADDRMSG_LEN {
            continue;
        }
        let (family, prefix) = (payload[0], payload[1]);
        let index = u32_at(payload, 4).unwrap_or(0);
        // On point-to-point links IFA_ADDRESS is the peer; IFA_LOCAL is ours.
        let (mut local, mut address) = (None, None);
        for (aty, a) in attrs(&payload[IFADDRMSG_LEN..]) {
            match aty {
                IFA_LOCAL => local = Some(a),
                IFA_ADDRESS => address = Some(a),
                _ => {}
            }
        }
        let ip = match (family, local.or(address)) {
            (AF_INET, Some(a)) => <[u8; 4]>::try_from(a)
                .ok()
                .map(|o| IpAddr::V4(Ipv4Addr::from(o))),
            (AF_INET6, Some(a)) => <[u8; 16]>::try_from(a)
                .ok()
                .map(|o| IpAddr::V6(Ipv6Addr::from(o))),
            _ => None,
        };
        if let Some(ip) = ip {
            out.push(Addr {
                iface: names
                    .get(&index)
                    .cloned()
                    .unwrap_or_else(|| format!("if{index}")),
                ip,
                prefix,
            });
        }
    }
    out
}

#[cfg(test)]
/// Fixtures are stored as `[u32 len][datagram]...` exactly as `recv` returned them.
pub(crate) fn split_capture(cap: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut o = 0;
    while o + 4 <= cap.len() {
        let n = u32::from_ne_bytes(cap[o..o + 4].try_into().unwrap()) as usize;
        out.push(&cap[o + 4..o + 4 + n]);
        o += 4 + n;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    const LINK_FIXTURE: &[u8] = include_bytes!("../../tests/fixtures/rtm_getlink.bin");
    const ADDR_FIXTURE: &[u8] = include_bytes!("../../tests/fixtures/rtm_getaddr.bin");

    fn flat(cap: &[u8]) -> Vec<u8> {
        split_capture(cap).concat()
    }

    fn align4(n: usize) -> usize {
        (n + 3) & !3
    }

    fn attr(ty: u16, payload: &[u8]) -> Vec<u8> {
        let mut v = ((4 + payload.len()) as u16).to_ne_bytes().to_vec();
        v.extend(ty.to_ne_bytes());
        v.extend(payload);
        v.resize(align4(v.len()), 0);
        v
    }

    fn msg(ty: u16, body: &[u8]) -> Vec<u8> {
        let mut v = ((16 + body.len()) as u32).to_ne_bytes().to_vec();
        v.extend(ty.to_ne_bytes());
        v.extend([0u8; 10]); // flags, seq, pid
        v.extend(body);
        v.resize(align4(v.len()), 0);
        v
    }

    fn stats64(rx: u64, tx: u64) -> Vec<u8> {
        // rtnl_link_stats64 order: rx_packets, tx_packets, rx_bytes, tx_bytes, rx_errors,
        // tx_errors, rx_dropped, tx_dropped, ...
        let f = [rx / 10, tx / 10, rx, tx, 1, 2, 3, 4];
        let mut v: Vec<u8> = f.iter().flat_map(|x| x.to_ne_bytes()).collect();
        v.resize(192, 0);
        v
    }

    fn link_msg(index: i32, flags: u32, name: &str, stats: Vec<Vec<u8>>) -> Vec<u8> {
        let mut body = vec![0u8, 0, 0, 0];
        body.extend(index.to_ne_bytes());
        body.extend(flags.to_ne_bytes());
        body.extend([0u8; 4]);
        let mut n = name.as_bytes().to_vec();
        n.push(0);
        body.extend(attr(3, &n));
        for s in stats {
            body.extend(s);
        }
        msg(16, &body)
    }

    fn addr_msg(family: u8, prefix: u8, index: u32, attrs: Vec<Vec<u8>>) -> Vec<u8> {
        let mut body = vec![family, prefix, 0, 0];
        body.extend(index.to_ne_bytes());
        for a in attrs {
            body.extend(a);
        }
        msg(20, &body)
    }

    fn done() -> Vec<u8> {
        msg(3, &0i32.to_ne_bytes())
    }

    fn by_name<'a>(l: &'a [LinkStats], n: &str) -> &'a LinkStats {
        l.iter()
            .find(|x| x.name == n)
            .unwrap_or_else(|| panic!("{n} missing"))
    }

    #[test]
    fn parses_captured_dump() {
        let links = parse_links(&flat(LINK_FIXTURE));
        assert!(links.len() >= 30, "got {}", links.len());
        let (lo, wlan0, tun0) = (
            by_name(&links, "lo"),
            by_name(&links, "wlan0"),
            by_name(&links, "tun0"),
        );
        assert_eq!(lo.index, 1);
        assert!(lo.up && wlan0.up && tun0.up);
        assert!(!by_name(&links, "ccmni0").up);
        assert!(wlan0.rx_bytes > 0 && wlan0.tx_bytes > 0);
        assert_eq!(lo.rx_bytes, lo.tx_bytes);
    }

    #[test]
    fn truncated_buffer_does_not_panic() {
        let l = flat(LINK_FIXTURE);
        let a = flat(ADDR_FIXTURE);
        let names = HashMap::new();
        // Stride 7 (coprime with 4) still lands on every alignment, at a fraction of the cost.
        for n in (0..=l.len()).step_by(7).chain([l.len()]) {
            let _ = parse_links(&l[..n]);
        }
        for n in 0..=a.len() {
            let _ = parse_addrs(&a[..n], &names);
        }
    }

    #[test]
    fn oversized_attr_len_is_rejected() {
        let mut buf = link_msg(1, 1, "eth0", vec![attr(23, &stats64(1000, 2000))]);
        // second message: first attribute claims 0xFFF0 bytes, far beyond the buffer
        let mut bad = vec![0u8; 16];
        bad.extend(0xFFF0u16.to_ne_bytes());
        bad.extend(3u16.to_ne_bytes());
        bad.extend(b"wlan0\0\0\0");
        buf.extend(msg(16, &bad));
        let links = parse_links(&buf);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].name, "eth0");
        assert_eq!(links[0].rx_bytes, 1000);
    }

    #[test]
    fn bogus_message_length_stops_parsing() {
        let mut buf = link_msg(1, 1, "eth0", vec![attr(23, &stats64(1, 2))]);
        let mut short = link_msg(2, 1, "eth1", vec![attr(23, &stats64(1, 2))]);
        short[0..4].copy_from_slice(&8u32.to_ne_bytes()); // nlmsg_len < header
        buf.extend(short);
        buf.extend(link_msg(3, 1, "eth2", vec![attr(23, &stats64(1, 2))]));
        let names: Vec<String> = parse_links(&buf).into_iter().map(|l| l.name).collect();
        assert_eq!(names, vec!["eth0"]);
    }

    #[test]
    fn nlmsg_done_ends_the_dump() {
        let mut buf = link_msg(1, 1, "eth0", vec![attr(23, &stats64(1, 2))]);
        buf.extend(done());
        buf.extend(link_msg(2, 1, "after", vec![attr(23, &stats64(1, 2))]));
        assert_eq!(parse_links(&buf).len(), 1);
    }

    #[test]
    fn addresses_stop_at_done_and_at_an_error_message() {
        let a = |ip: [u8; 4]| addr_msg(2, 24, 1, vec![attr(2, &ip)]);
        let names = HashMap::new();
        let ips = |b: &[u8]| -> Vec<IpAddr> {
            parse_addrs(b, &names).into_iter().map(|x| x.ip).collect()
        };
        let ip = |o: [u8; 4]| IpAddr::V4(Ipv4Addr::from(o));
        // an NLMSG_DONE ends the dump: what follows it is not ours
        let mut buf = a([10, 0, 0, 1]);
        buf.extend(done());
        buf.extend(a([10, 0, 0, 2]));
        assert_eq!(ips(&buf), vec![ip([10, 0, 0, 1])]);
        // an NLMSG_ERROR (the kernel refusing the request) also ends it
        let mut buf = a([10, 0, 0, 1]);
        buf.extend(msg(2, &(-1i32).to_ne_bytes()));
        buf.extend(a([10, 0, 0, 2]));
        assert_eq!(ips(&buf), vec![ip([10, 0, 0, 1])]);
        // the same for links
        let mut buf = link_msg(1, 1, "eth0", vec![attr(23, &stats64(1, 2))]);
        buf.extend(msg(2, &(-1i32).to_ne_bytes()));
        buf.extend(link_msg(2, 1, "after", vec![attr(23, &stats64(1, 2))]));
        assert_eq!(parse_links(&buf).len(), 1);
    }

    #[test]
    fn stats32_fallback_used_when_no_stats64() {
        let s32: Vec<u8> = [10u32, 20, 3000, 4000, 5, 6, 7, 8]
            .iter()
            .flat_map(|x| x.to_ne_bytes())
            .collect();
        let l = parse_links(&link_msg(5, 0, "old0", vec![attr(7, &s32)]));
        assert_eq!(l.len(), 1);
        assert_eq!((l[0].rx_packets, l[0].tx_packets), (10, 20));
        assert_eq!((l[0].rx_bytes, l[0].tx_bytes), (3000, 4000));
        assert_eq!((l[0].rx_errors, l[0].tx_errors), (5, 6));
        assert_eq!((l[0].rx_dropped, l[0].tx_dropped), (7, 8));
        assert!(!l[0].up);
    }

    #[test]
    fn link_without_name_or_stats_is_skipped() {
        let mut buf = link_msg(1, 1, "nostats", vec![]);
        buf.extend(link_msg(2, 1, "short", vec![attr(23, &[0u8; 16])])); // stats too short
        buf.extend(link_msg(3, 1, "ok", vec![attr(23, &stats64(1, 2))]));
        let names: Vec<String> = parse_links(&buf).into_iter().map(|l| l.name).collect();
        assert_eq!(names, vec!["ok"]);
    }

    #[test]
    fn parse_links_caps_message_count() {
        let mut buf = Vec::new();
        for i in 0..300 {
            buf.extend(link_msg(
                i + 1,
                1,
                &format!("v{i}"),
                vec![attr(23, &stats64(1, 2))],
            ));
        }
        assert_eq!(parse_links(&buf).len(), MAX_MESSAGES);
    }

    #[test]
    fn request_header_sizes() {
        let l = build_request(DumpKind::Links);
        assert_eq!(l.len(), 32);
        assert_eq!(u32::from_ne_bytes(l[0..4].try_into().unwrap()), 16 + 16);
        assert_eq!(u16::from_ne_bytes(l[4..6].try_into().unwrap()), 18); // RTM_GETLINK
        let a = build_request(DumpKind::Addrs);
        assert_eq!(a.len(), 24);
        assert_eq!(u32::from_ne_bytes(a[0..4].try_into().unwrap()), 16 + 8);
        assert_eq!(u16::from_ne_bytes(a[4..6].try_into().unwrap()), 22); // RTM_GETADDR
        assert_eq!(a[16], 0, "ifa_family must be AF_UNSPEC");
        let flags = u16::from_ne_bytes(a[6..8].try_into().unwrap());
        assert_eq!(flags, 0x1 | 0x300, "NLM_F_REQUEST | NLM_F_DUMP");
    }

    #[test]
    fn done_after_many_small_messages_in_one_datagram_is_still_found() {
        // an address dump on a host with hundreds of addresses can put them all in one datagram
        let mut d: Vec<u8> = (0..300).flat_map(|_| msg(20, &[0u8; 4])).collect();
        d.extend(done());
        assert_eq!(scan_datagram(&d), Scan::Done);
    }

    #[test]
    fn scan_datagram_classifies_done_error_and_more() {
        assert_eq!(scan_datagram(&done()), Scan::Done);
        let mut with_link = link_msg(1, 1, "a", vec![attr(23, &stats64(1, 2))]);
        assert_eq!(scan_datagram(&with_link), Scan::More);
        with_link.extend(done());
        assert_eq!(scan_datagram(&with_link), Scan::Done);
        assert_eq!(
            scan_datagram(&msg(2, &(-1i32).to_ne_bytes())),
            Scan::Error(1)
        );
        assert_eq!(scan_datagram(&[1, 2, 3]), Scan::More);
    }

    #[test]
    fn parses_captured_addrs() {
        let links = parse_links(&flat(LINK_FIXTURE));
        let names = link_names(&links);
        let addrs = parse_addrs(&flat(ADDR_FIXTURE), &names);
        let lo = addrs
            .iter()
            .find(|a| a.iface == "lo" && a.ip == IpAddr::V4(Ipv4Addr::LOCALHOST))
            .expect("lo 127.0.0.1");
        assert_eq!(lo.prefix, 8);
        let tun = addrs
            .iter()
            .find(|a| a.iface == "tun0" && matches!(a.ip, IpAddr::V4(_)))
            .expect("tun0 v4");
        let IpAddr::V4(v4) = tun.ip else {
            unreachable!()
        };
        assert!(
            v4.octets()[0] == 100 && (64..128).contains(&v4.octets()[1]),
            "{v4}"
        );
        assert_eq!(tun.prefix, 32);
        assert!(addrs.iter().any(|a| a.iface == "wlan0" && a.ip.is_ipv6()));
    }

    #[test]
    fn addrs_resolve_names_from_index_map() {
        let names = HashMap::from([(7u32, "wlan0".to_string())]);
        let buf = addr_msg(2, 24, 7, vec![attr(1, &[192, 168, 1, 10])]);
        let a = parse_addrs(&buf, &names);
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].iface, "wlan0");
        assert_eq!(a[0].ip, IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)));
        assert_eq!(a[0].prefix, 24);
    }

    #[test]
    fn unknown_ifindex_gets_placeholder_name() {
        let a = parse_addrs(
            &addr_msg(2, 8, 99, vec![attr(1, &[10, 0, 0, 1])]),
            &HashMap::new(),
        );
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].iface, "if99");
    }

    #[test]
    fn point_to_point_prefers_local_over_peer_address() {
        // tun0: IFA_LOCAL is our address, IFA_ADDRESS the peer
        let buf = addr_msg(
            2,
            32,
            3,
            vec![attr(1, &[100, 64, 0, 9]), attr(2, &[100, 64, 0, 7])],
        );
        let a = parse_addrs(&buf, &HashMap::new());
        assert_eq!(a[0].ip, IpAddr::V4(Ipv4Addr::new(100, 64, 0, 7)));
    }

    #[test]
    fn addr_with_wrong_length_or_family_is_skipped() {
        let mut buf = addr_msg(2, 8, 1, vec![attr(1, &[1, 2, 3])]); // 3 bytes for AF_INET
        buf.extend(addr_msg(10, 64, 1, vec![attr(1, &[1, 2, 3, 4])])); // 4 bytes for AF_INET6
        buf.extend(addr_msg(17, 0, 1, vec![attr(1, &[1, 2, 3, 4])])); // unknown family
        assert!(parse_addrs(&buf, &HashMap::new()).is_empty());
    }

    #[test]
    fn only_link_messages_become_interfaces() {
        let s64 = attr(IFLA_STATS64, &[0u8; 64]);
        let mut buf = link_msg(1, 1, "eth9", vec![s64]);
        assert_eq!(parse_links(&buf).len(), 1);
        buf[4..6].copy_from_slice(&99u16.to_ne_bytes()); // same body, another message type
        assert!(parse_links(&buf).is_empty());
    }
}
