//! Loopback service probes and the optional `--ping` TCP latency probe.

use std::io;
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

const MAX_SVCS: usize = 16;
const MAX_NAME: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Svc {
    pub name: String,
    pub port: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeResult {
    Ok(Duration),
    Refused,
    Timeout,
}

/// Parses `--svc name:port,name:port`. Names are `[A-Za-z0-9_.-]` up to 32 chars, ports
/// 1..=65535, at most 16 services. An empty string means no services.
pub fn parse_svcs(s: &str) -> Result<Vec<Svc>, String> {
    if s.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for item in s.split(',') {
        let item = item.trim();
        let (name, port) = item
            .split_once(':')
            .ok_or_else(|| format!("service '{item}' must look like name:port"))?;
        let name_ok = !name.is_empty()
            && name.len() <= MAX_NAME
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
        if !name_ok {
            return Err(format!(
                "bad service name '{name}' (letters, digits, _ . -; max {MAX_NAME})"
            ));
        }
        let port = (!port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
            .then(|| port.parse::<u16>().ok())
            .flatten()
            .filter(|p| *p != 0)
            .ok_or_else(|| format!("bad port '{port}' for '{name}' (1-65535)"))?;
        out.push(Svc {
            name: name.to_string(),
            port,
        });
    }
    if out.len() > MAX_SVCS {
        return Err(format!("at most {MAX_SVCS} services"));
    }
    Ok(out)
}

/// `--ping ip:port`: an IP literal only (no resolver on Android for a static binary).
pub fn parse_ping(s: &str) -> Result<SocketAddr, String> {
    let a: SocketAddr = s
        .trim()
        .parse()
        .map_err(|_| format!("--ping needs an IP literal like 1.1.1.1:443, got '{s}'"))?;
    if a.port() == 0 {
        return Err("--ping port must be 1-65535".into());
    }
    Ok(a)
}

fn classify(e: &io::Error) -> ProbeResult {
    match e.kind() {
        io::ErrorKind::ConnectionRefused => ProbeResult::Refused,
        // timeouts, unreachable networks and the rest: nothing answered
        _ => ProbeResult::Timeout,
    }
}

/// One TCP connect. `Refused` (something answered "no") is distinct from `Ok` so a closed
/// port is never shown as a very fast round trip.
pub fn probe_tcp(addr: SocketAddr, timeout: Duration) -> ProbeResult {
    let t = Instant::now();
    match TcpStream::connect_timeout(&addr, timeout) {
        Ok(_) => ProbeResult::Ok(t.elapsed()),
        Err(e) => classify(&e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn parse_svcs_default_style() {
        let s = parse_svcs("sshd:8022,ntfy:8095").unwrap();
        assert_eq!(
            s,
            vec![
                Svc {
                    name: "sshd".into(),
                    port: 8022
                },
                Svc {
                    name: "ntfy".into(),
                    port: 8095
                }
            ]
        );
        assert_eq!(parse_svcs("").unwrap(), vec![]);
        assert_eq!(parse_svcs("a-b_c.d:1, x:65535").unwrap().len(), 2);
    }

    #[test]
    fn parse_svcs_rejects_port_0_and_65536() {
        assert!(parse_svcs("a:0").is_err());
        assert!(parse_svcs("a:65536").is_err());
        assert!(parse_svcs("a:-1").is_err());
        assert!(parse_svcs("a:http").is_err());
        assert!(parse_svcs("a:+80").is_err(), "a sign is not a port digit");
    }

    #[test]
    fn parse_svcs_rejects_malformed_names_and_too_many() {
        for bad in [
            "noport",
            ":80",
            "a:",
            "a b:80",
            "a\x1b[2J:80",
            "ünï:80",
            &format!("{}:80", "n".repeat(33)),
        ] {
            assert!(parse_svcs(bad).is_err(), "{bad:?}");
        }
        let many: Vec<String> = (1..=17).map(|i| format!("s{i}:{i}")).collect();
        assert!(
            parse_svcs(&many.join(",")).is_err(),
            "more than 16 services"
        );
    }

    #[test]
    fn parse_ping_accepts_ip_literals() {
        assert_eq!(
            parse_ping("1.1.1.1:443").unwrap(),
            "1.1.1.1:443".parse().unwrap()
        );
        assert!(parse_ping("[2001:db8::1]:80").is_ok());
    }

    #[test]
    fn parse_ping_rejects_hostname() {
        for bad in [
            "example.com:80",
            "localhost:80",
            "1.1.1.1",
            "1.1.1.1:0",
            "1.1.1.1:99999",
            "",
        ] {
            assert!(parse_ping(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn refused_is_not_a_low_rtt() {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        // listener dropped: nothing is there
        let r = probe_tcp(
            format!("127.0.0.1:{port}").parse().unwrap(),
            Duration::from_secs(1),
        );
        assert_eq!(r, ProbeResult::Refused);
    }

    #[test]
    fn only_refusal_is_refused() {
        let e = |k| io::Error::from(k);
        assert_eq!(
            classify(&e(io::ErrorKind::ConnectionRefused)),
            ProbeResult::Refused
        );
        for k in [
            io::ErrorKind::TimedOut,
            io::ErrorKind::WouldBlock,
            io::ErrorKind::NetworkUnreachable,
        ] {
            assert_eq!(classify(&e(k)), ProbeResult::Timeout, "{k:?}");
        }
    }

    #[test]
    fn open_port_reports_rtt() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let r = probe_tcp(l.local_addr().unwrap(), Duration::from_secs(1));
        assert!(
            matches!(r, ProbeResult::Ok(d) if d < Duration::from_secs(1)),
            "{r:?}"
        );
    }

    #[test]
    fn service_name_and_count_limits_are_inclusive() {
        let name = "a".repeat(MAX_NAME);
        assert!(parse_svcs(&format!("{name}:1")).is_ok());
        assert!(parse_svcs(&format!("{name}a:1")).is_err());
        let list = |n| vec!["s:1"; n].join(",");
        assert_eq!(parse_svcs(&list(MAX_SVCS)).unwrap().len(), MAX_SVCS);
        assert!(parse_svcs(&list(MAX_SVCS + 1)).is_err());
    }
}
