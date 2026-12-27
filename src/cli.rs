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
    pub once: bool,
    pub name: Option<String>,
    pub disk: String,
    /// Subtracted from the load averages; `None` picks 15 on MediaTek (it idles there) and 0
    /// elsewhere, see `sample::cpu::load_floor`.
    pub load_floor: Option<f64>,
    pub wifi_details: bool,
    pub gpu: bool,
    pub all_ifaces: bool,
    pub version: bool,
    /// Hidden: the header becomes a counter line (tests/tui_pty.rs reads it).
    pub selftest_status: bool,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            interval: Duration::from_secs(2),
            sensor_interval: Duration::from_secs(30),
            svcs: vec![Svc {
                name: "sshd".into(),
                port: 8022,
            }],
            ping: None,
            no_cmdline: false,
            json: false,
            selftest: Selftest::None,
            help: false,
            once: false,
            name: None,
            disk: "/data".into(),
            load_floor: None,
            wifi_details: false,
            gpu: true,
            all_ifaces: false,
            version: false,
            selftest_status: false,
        }
    }
}

pub const MIN_INTERVAL: Duration = Duration::from_millis(100);
pub const MIN_SENSOR_INTERVAL: Duration = Duration::from_secs(5);
/// Upper bound for both intervals: far above any use, far below `Duration`/`Instant` overflow.
pub const MAX_INTERVAL: Duration = Duration::from_secs(24 * 3600);

/// Flags that take no value; `--json=false` is an error, not a silent `--json`.
const SWITCHES: &[&str] = &[
    "--no-cmdline",
    "--json",
    "--once",
    "--gpu",
    "--no-gpu",
    "--all-ifaces",
    "--wifi-details",
    "--version",
    "--help",
    "--selftest-status",
    "--selftest-panic",
    "--selftest-panic-thread",
];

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
        if inline.is_some() && SWITCHES.contains(&flag) {
            return Err(format!("{flag} takes no value"));
        }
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
                c.interval = d.clamp(MIN_INTERVAL, MAX_INTERVAL);
            }
            "--sensor-interval" => {
                let d = parse_duration(&value()?)?;
                if d.is_zero() {
                    return Err("--sensor-interval must be above 0".into());
                }
                c.sensor_interval = d.clamp(MIN_SENSOR_INTERVAL, MAX_INTERVAL);
            }
            "--svc" => c.svcs = parse_svcs(&value()?)?,
            "--ping" => c.ping = Some(parse_ping(&value()?)?),
            "--no-cmdline" => c.no_cmdline = true,
            "--json" => c.json = true,
            "--once" => c.once = true,
            "--gpu" => c.gpu = true,
            "--no-gpu" => c.gpu = false,
            "--all-ifaces" => c.all_ifaces = true,
            "--wifi-details" => c.wifi_details = true,
            "--version" | "-V" => c.version = true,
            "--name" => c.name = Some(non_empty(flag, value()?)?),
            "--disk" => c.disk = non_empty(flag, value()?)?,
            "--load-floor" => {
                let v = value()?;
                c.load_floor = Some(
                    v.parse::<f64>()
                        .ok()
                        .filter(|f| f.is_finite() && (0.0..=1000.0).contains(f))
                        .ok_or_else(|| {
                            format!("--load-floor needs a number from 0 to 1000, got '{v}'")
                        })?,
                );
            }
            "--help" | "-h" => c.help = true,
            "--selftest-status" => c.selftest_status = true,
            "--selftest-panic" => c.selftest = Selftest::Panic,
            "--selftest-panic-thread" => c.selftest = Selftest::PanicThread,
            _ => return Err(format!("unknown argument '{arg}' (see --help)")),
        }
    }
    if c.once && c.json {
        return Err("--once and --json cannot be combined".into());
    }
    if c.wifi_details && !c.json {
        return Err("--wifi-details only applies to --json".into());
    }
    Ok(c)
}

fn non_empty(flag: &str, v: String) -> Result<String, String> {
    if v.trim().is_empty() {
        Err(format!("{flag} needs a non-empty value"))
    } else {
        Ok(v)
    }
}

pub const USAGE: &str = "\
termtop: a small system monitor for unrooted Termux

usage: termtop [options]
  --interval D         screen refresh (default 2s, minimum 100ms)
  --sensor-interval D  battery poll; wifi and addresses poll at 2x and 3x (default 30s, minimum 5s)
  --svc name:port,...  services to probe on loopback (default sshd:8022; empty list turns them off)
  --ping IP:PORT       probe latency to an IP literal (off by default)
  --no-cmdline         never read process command lines
  --no-gpu             do not read the live Mali GPU counters (they are on by default)
  --all-ifaces         also list interfaces that never carried traffic
  --name NAME          name shown in the header and --once (default: the host name, or the device
                       model when Android only reports `localhost`)
  --disk PATH          filesystem for the storage line (default /data, falls back to /)
  --load-floor N       subtract N from the load averages (default: 15 on MediaTek, which idles
                       there, else 0)
  --once               print a 5-line summary and exit (fast; for .bashrc)
  --json               print one snapshot as JSON and exit
  --wifi-details       with --json: add SSID and BSSID if Android returns them
  -V, --version        print the version
  -h, --help           this text

D is 500ms, 2s or a number of seconds.
";

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn parse(a: &[&str]) -> Result<Config, String> {
        parse_args(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn defaults() {
        let c = parse(&[]).unwrap();
        // measured on the phone: 1 s / 10 s costs 1.7% of a core, 2 s / 30 s costs 0.86%
        assert_eq!(c.interval, Duration::from_secs(2));
        assert_eq!(c.sensor_interval, Duration::from_secs(30));
        assert_eq!(
            c.svcs,
            vec![Svc {
                name: "sshd".into(),
                port: 8022
            }],
            "only sshd is probed by default"
        );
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
    fn new_flags_and_their_defaults() {
        let d = parse(&[]).unwrap();
        assert_eq!((d.disk.as_str(), d.load_floor), ("/data", None));
        assert!(d.name.is_none() && !d.once && d.gpu && !d.all_ifaces && !d.version);
        let c = parse(&[
            "--once",
            "--name",
            "motonas",
            "--disk=/",
            "--load-floor",
            "15",
            "--gpu",
            "--all-ifaces",
            "--version",
        ])
        .unwrap();
        assert!(c.once && c.gpu && c.all_ifaces && c.version);
        assert_eq!(
            (c.name.as_deref(), c.disk.as_str(), c.load_floor),
            (Some("motonas"), "/", Some(15.0))
        );
    }

    #[test]
    fn gpu_counters_are_on_by_default_and_no_gpu_turns_them_off() {
        assert!(parse(&[]).unwrap().gpu);
        assert!(parse(&["--gpu"]).unwrap().gpu, "still accepted");
        assert!(!parse(&["--no-gpu"]).unwrap().gpu);
        assert!(parse(&["--no-gpu=1"]).is_err(), "a switch takes no value");
    }

    #[test]
    fn bad_values_for_new_flags_are_errors() {
        for bad in [
            &["--load-floor", "-1"][..],
            &["--load-floor", "nan"],
            &["--load-floor", "x"],
            &["--disk", ""],
            &["--name", ""],
            &["--once", "--json"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn wifi_details_flag_is_json_only() {
        assert!(parse(&["--wifi-details"]).unwrap_err().contains("--json"));
        assert!(parse(&["--wifi-details", "--once"]).is_err());
        assert!(parse(&["--wifi-details", "--json"]).unwrap().wifi_details);
    }

    #[test]
    fn hidden_selftest_panic_flag_is_accepted() {
        assert_eq!(
            parse(&["--selftest-panic"]).unwrap().selftest,
            Selftest::Panic
        );
        assert!(!USAGE.contains("selftest"));
        for f in [
            "--once",
            "--name",
            "--disk",
            "--load-floor",
            "--no-gpu",
            "--all-ifaces",
            "--wifi-details",
            "--version",
        ] {
            assert!(USAGE.contains(f), "{f} missing from --help");
        }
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

    #[test]
    fn absurd_intervals_are_clamped_not_a_panic_later() {
        // Duration * 3 and Instant + Duration both panic on overflow
        let c = parse(&[
            "--sensor-interval",
            "18446744073709551615s",
            "--interval",
            "18446744073709551615s",
        ])
        .unwrap();
        assert_eq!(c.sensor_interval, MAX_INTERVAL);
        assert_eq!(c.interval, MAX_INTERVAL);
        let _ = Instant::now() + c.interval;
        let _ = c.sensor_interval * 3;
    }

    #[test]
    fn switches_reject_an_inline_value() {
        for bad in [
            "--json=false",
            "--help=foo",
            "--once=1",
            "--gpu=no",
            "--no-cmdline=0",
            "--all-ifaces=x",
            "--version=1",
        ] {
            assert!(
                parse(&[bad]).unwrap_err().contains("takes no value"),
                "{bad}"
            );
        }
        assert!(parse(&["--name=x"]).is_ok(), "value flags still take =");
    }

    #[test]
    fn nothing_is_switched_on_by_default() {
        let c = Config::default();
        assert!(!c.help && !c.version && !c.once && !c.json && !c.selftest_status);
    }
}
