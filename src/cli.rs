//! Command-line parsing. Everything the loop needs is in [`Config`].

use crate::net::probes::{parse_ping, parse_svcs, Svc};
use std::net::SocketAddr;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Selftest {
    None,
    /// Hidden: panic on the main thread (tests/panic_restore.rs).
    Panic,
    /// Hidden: panic on a background thread.
    PanicThread,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub interval: Duration,
    pub sensor_interval: Duration,
    pub svcs: Vec<Svc>,
    pub ping: Option<SocketAddr>,
    pub no_cmdline: bool,
    pub json: bool,
    pub selftest: Selftest,
    pub help: bool,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            interval: Duration::from_secs(1),
            sensor_interval: Duration::from_secs(10),
            svcs: vec![
                Svc {
                    name: "sshd".into(),
                    port: 8022,
                },
                Svc {
                    name: "ntfy".into(),
                    port: 8095,
                },
            ],
            ping: None,
            no_cmdline: false,
            json: false,
            selftest: Selftest::None,
            help: false,
        }
    }
}

pub const MIN_INTERVAL: Duration = Duration::from_millis(100);
pub const MIN_SENSOR_INTERVAL: Duration = Duration::from_secs(5);

/// `500ms`, `2s` or a bare number of seconds (digits only).
pub fn parse_duration(s: &str) -> Result<Duration, String> {
    let bad = || format!("bad duration '{s}' (use 500ms, 2s or a number of seconds)");
    let (digits, ms) = match (s.strip_suffix("ms"), s.strip_suffix('s')) {
        (Some(d), _) => (d, true),
        (None, Some(d)) => (d, false),
        _ => (s, false),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    let n: u64 = digits.parse().map_err(|_| bad())?;
    Ok(if ms {
        Duration::from_millis(n)
    } else {
        Duration::from_secs(n)
    })
}

/// `args` excludes the program name.
pub fn parse_args(args: &[String]) -> Result<Config, String> {
    let mut c = Config::default();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v.to_string())),
            _ => (arg.as_str(), None),
        };
        let mut value = || {
            inline
                .clone()
                .or_else(|| it.next().cloned())
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match flag {
            "--interval" => {
                let d = parse_duration(&value()?)?;
                if d.is_zero() {
                    return Err("--interval must be above 0".into());
                }
                c.interval = d.max(MIN_INTERVAL);
            }
            "--sensor-interval" => {
                let d = parse_duration(&value()?)?;
                if d.is_zero() {
                    return Err("--sensor-interval must be above 0".into());
                }
                c.sensor_interval = d.max(MIN_SENSOR_INTERVAL);
            }
            "--svc" => c.svcs = parse_svcs(&value()?)?,
            "--ping" => c.ping = Some(parse_ping(&value()?)?),
            "--no-cmdline" => c.no_cmdline = true,
            "--json" => c.json = true,
            "--help" | "-h" => c.help = true,
            "--selftest-panic" => c.selftest = Selftest::Panic,
            "--selftest-panic-thread" => c.selftest = Selftest::PanicThread,
            _ => return Err(format!("unknown argument '{arg}' (see --help)")),
        }
    }
    Ok(c)
}

pub const USAGE: &str = "\
termtop: a small system monitor for unrooted Termux

usage: termtop [options]
  --interval D         screen refresh (default 1s, minimum 100ms)
  --sensor-interval D  battery poll; wifi and addresses poll at 2x and 3x (default 10s, minimum 5s)
  --svc name:port,...  services to probe on loopback (empty list turns them off)
  --ping IP:PORT       probe latency to an IP literal (off by default)
  --no-cmdline         never read process command lines
  --json               print one snapshot as JSON and exit
  -h, --help           this text

D is 500ms, 2s or a number of seconds.
";

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(a: &[&str]) -> Result<Config, String> {
        parse_args(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn defaults() {
        let c = parse(&[]).unwrap();
        assert_eq!(c.interval, Duration::from_secs(1));
        assert_eq!(c.sensor_interval, Duration::from_secs(10));
        assert_eq!(c.svcs.len(), 2);
        assert!(c.ping.is_none() && !c.no_cmdline && !c.json);
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("500ms").unwrap(), Duration::from_millis(500));
        assert_eq!(parse_duration("2s").unwrap(), Duration::from_secs(2));
        assert_eq!(parse_duration("3").unwrap(), Duration::from_secs(3));
        for bad in [
            "",
            "ms",
            "-1",
            "1.5s",
            "1m",
            "abc",
            "1s2",
            "99999999999999999999s",
            "+5",
        ] {
            assert!(parse_duration(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn interval_min_100ms_and_rejects_zero() {
        assert_eq!(
            parse(&["--interval", "20ms"]).unwrap().interval,
            MIN_INTERVAL
        );
        assert_eq!(
            parse(&["--interval=250ms"]).unwrap().interval,
            Duration::from_millis(250)
        );
        assert!(parse(&["--interval", "0"]).is_err());
        assert!(parse(&["--interval", "0ms"]).is_err());
        assert!(parse(&["--interval"]).is_err(), "missing value");
    }

    #[test]
    fn sensor_interval_clamped_to_5s() {
        assert_eq!(
            parse(&["--sensor-interval", "1s"]).unwrap().sensor_interval,
            MIN_SENSOR_INTERVAL
        );
        assert_eq!(
            parse(&["--sensor-interval", "30s"])
                .unwrap()
                .sensor_interval,
            Duration::from_secs(30)
        );
        assert!(parse(&["--sensor-interval", "0"]).is_err());
    }

    #[test]
    fn unknown_flag_errors() {
        assert!(parse(&["--bogus"]).unwrap_err().contains("--bogus"));
        assert!(parse(&["positional"]).is_err());
    }

    #[test]
    fn ping_hostname_rejected_and_svc_validated() {
        assert!(parse(&["--ping", "example.com:80"]).is_err());
        assert_eq!(
            parse(&["--ping", "1.1.1.1:443"]).unwrap().ping,
            Some("1.1.1.1:443".parse().unwrap())
        );
        assert!(parse(&["--svc", "a:0"]).is_err());
        assert_eq!(
            parse(&["--svc", "web:8080"]).unwrap().svcs,
            vec![Svc {
                name: "web".into(),
                port: 8080
            }]
        );
        assert!(
            parse(&["--svc", ""]).unwrap().svcs.is_empty(),
            "empty list turns the probes off"
        );
    }

    #[test]
    fn help_flag_and_usage_hides_selftests() {
        assert!(parse(&["--help"]).unwrap().help);
        assert!(parse(&["-h"]).unwrap().help);
        assert!(!USAGE.contains("selftest"));
        assert!(USAGE.contains("--interval") && USAGE.contains("--ping"));
    }

    #[test]
    fn switches_and_hidden_selftests() {
        let c = parse(&["--no-cmdline", "--json", "--selftest-panic"]).unwrap();
        assert!(c.no_cmdline && c.json);
        assert_eq!(c.selftest, Selftest::Panic);
        assert_eq!(
            parse(&["--selftest-panic-thread"]).unwrap().selftest,
            Selftest::PanicThread
        );
    }
}
