//! Slow-sensor threads (battery, Wi-Fi, addresses, probes), one thread each so a hung
//! `termux-*` command can only stall its own sensor.

use super::cmd::run_cmd;
use super::netlink::{link_names, parse_addrs, parse_links, Addr};
use super::probes::{probe_tcp, ProbeResult, Svc};
use super::wifi::{parse_ip_addr, parse_wifi, Wifi};
use crate::netlink_sys::netlink_dump;
use crate::sample::battery::{parse_battery, Battery, EtaState};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

const STACK: usize = 64 * 1024;
/// A worker never sleeps less than this between runs, so a zero interval cannot spin.
const MIN_EVERY: Duration = Duration::from_millis(50);
/// How long `stop` waits for threads before leaving a stuck one to die with the process.
const STOP_GRACE: Duration = Duration::from_millis(250);

pub struct SensorCfg {
    pub interval: Duration,
    pub cmd_timeout: Duration,
    pub probe_interval: Duration,
    pub probe_timeout: Duration,
    pub battery_cmd: Vec<String>,
    pub wifi_cmd: Vec<String>,
    pub addr_cmd: Vec<String>,
    pub use_netlink: bool,
    pub ping: Option<SocketAddr>,
    pub svcs: Vec<Svc>,
}

impl SensorCfg {
    /// The production sensors: `termux-*` tools from PATH, `ip`, netlink, loopback probes.
    pub fn from_config(cfg: &crate::cli::Config) -> SensorCfg {
        let argv = |a: &[&str]| a.iter().map(|s| s.to_string()).collect();
        SensorCfg {
            interval: cfg.sensor_interval,
            cmd_timeout: Duration::from_secs(5),
            probe_interval: Duration::from_secs(5),
            probe_timeout: Duration::from_secs(2),
            battery_cmd: argv(&["termux-battery-status"]),
            wifi_cmd: argv(&["termux-wifi-connectioninfo"]),
            addr_cmd: argv(&["ip", "-o", "addr"]),
            use_netlink: true,
            ping: cfg.ping,
            svcs: cfg.svcs.clone(),
        }
    }
}

#[derive(Default)]
pub struct Shared {
    /// Finalised by the battery thread (which owns the ETA average), so a fast UI tick cannot
    /// feed the same reading into the EMA twice.
    pub battery: Mutex<Option<Battery>>,
    pub wifi: Mutex<Option<Wifi>>,
    pub addrs: Mutex<Option<Vec<Addr>>>,
    pub ping: Mutex<Option<ProbeResult>>,
    pub services: Mutex<Option<Vec<(Svc, ProbeResult)>>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

struct Ctl {
    stop: bool,
    paused: bool,
    /// Bumped on every resume; a worker that sees a new value restarts its smoothing.
    resumes: u64,
    /// Bumped by `kick`; a worker that has not seen the new value runs its job now.
    kicks: u64,
}

struct Wake {
    ctl: Mutex<Ctl>,
    cv: Condvar,
}

pub struct Sensors {
    wake: Arc<Wake>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

/// A sensor job; the flag says the process was paused since its last run.
type Job = Box<dyn FnMut(bool) + Send>;

/// Battery 1×, Wi-Fi 2×, addresses 3× the sensor interval.
fn intervals(base: Duration) -> [Duration; 3] {
    [base, base * 2, base * 3]
}

fn argv(v: &[String]) -> Vec<&str> {
    v.iter().map(String::as_str).collect()
}

/// `run_cmd` then parse; `None` (shown as n/a) when the command or the parse fails.
pub(crate) fn run_parse<T>(
    cmd: &[String],
    timeout: Duration,
    parse: impl Fn(&str) -> Option<T>,
) -> Option<T> {
    let out = run_cmd(&argv(cmd), timeout)?;
    parse(&String::from_utf8_lossy(&out))
}

/// Addresses without a fork: `RTM_GETLINK` for names, then `RTM_GETADDR`. If the kernel
/// refuses either, fall back to `ip -o addr`.
pub(crate) fn read_addrs(cfg: &SensorCfg) -> Option<Vec<Addr>> {
    if cfg.use_netlink {
        let links = netlink_dump(crate::net::netlink::DumpKind::Links).ok();
        let addrs = netlink_dump(crate::net::netlink::DumpKind::Addrs).ok();
        if let (Some(l), Some(a)) = (links, addrs) {
            return Some(parse_addrs(&a, &link_names(&parse_links(&l))));
        }
    }
    // a real listing always has at least `lo`: an empty parse means unusable output
    run_parse(&cfg.addr_cmd, cfg.cmd_timeout, |s| {
        Some(parse_ip_addr(s)).filter(|a| !a.is_empty())
    })
}

pub(crate) fn read_services(cfg: &SensorCfg) -> Vec<(Svc, ProbeResult)> {
    let lo = IpAddr::V4(Ipv4Addr::LOCALHOST);
    cfg.svcs
        .iter()
        .map(|s| {
            (
                s.clone(),
                probe_tcp(SocketAddr::new(lo, s.port), cfg.probe_timeout),
            )
        })
        .collect()
}

impl Sensors {
    /// Starts four threads (battery, Wi-Fi, addresses, probes), each running its job at once
    /// and then every `interval` (Wi-Fi 2×, addresses 3×, probes `probe_interval`) or on `kick`.
    pub fn spawn(cfg: SensorCfg) -> (Sensors, Arc<Shared>) {
        let shared = Arc::new(Shared::default());
        let wake = Arc::new(Wake {
            ctl: Mutex::new(Ctl {
                stop: false,
                paused: false,
                resumes: 0,
                kicks: 0,
            }),
            cv: Condvar::new(),
        });
        let [battery_every, wifi_every, addrs_every] = intervals(cfg.interval);
        let cfg = Arc::new(cfg);
        let mut threads = Vec::new();
        let mut start = |name: &str, every: Duration, job: Job| {
            let w = Arc::clone(&wake);
            let t = std::thread::Builder::new()
                .name(name.into())
                .stack_size(STACK)
                .spawn(move || worker(&w, every, job));
            threads.extend(t.ok());
        };
        let (c, sh) = (Arc::clone(&cfg), Arc::clone(&shared));
        let mut eta = EtaState::default();
        start(
            "battery",
            battery_every,
            Box::new(move |resumed| {
                if resumed {
                    eta.reset(); // old discharge current must not blend into the new average
                }
                *lock(&sh.battery) =
                    run_parse(&c.battery_cmd, c.cmd_timeout, parse_battery).map(|r| eta.update(&r));
            }),
        );
        let (c, sh) = (Arc::clone(&cfg), Arc::clone(&shared));
        start(
            "wifi",
            wifi_every,
            Box::new(move |_| {
                *lock(&sh.wifi) = run_parse(&c.wifi_cmd, c.cmd_timeout, parse_wifi);
            }),
        );
        let (c, sh) = (Arc::clone(&cfg), Arc::clone(&shared));
        start(
            "addrs",
            addrs_every,
            Box::new(move |_| {
                *lock(&sh.addrs) = read_addrs(&c);
            }),
        );
        let (c, sh) = (Arc::clone(&cfg), Arc::clone(&shared));
        start(
            "probes",
            cfg.probe_interval,
            Box::new(move |_| {
                if !c.svcs.is_empty() {
                    *lock(&sh.services) = Some(read_services(&c));
                }
                if let Some(addr) = c.ping {
                    *lock(&sh.ping) = Some(probe_tcp(addr, c.probe_timeout));
                }
            }),
        );
        (
            Sensors {
                wake,
                threads: Mutex::new(threads),
            },
            shared,
        )
    }

    #[cfg(test)]
    /// Run every job now (after a pause or resume) instead of waiting out its interval.
    pub fn kick(&self) {
        lock(&self.wake.ctl).kicks += 1;
        self.wake.cv.notify_all();
    }

    /// Pauses (no polls, no forks) or resumes (every sensor polls at once and the battery
    /// average restarts).
    pub fn set_paused(&self, paused: bool) {
        let mut c = lock(&self.wake.ctl);
        if c.paused == paused {
            return;
        }
        c.paused = paused;
        if !paused {
            c.resumes += 1;
            c.kicks += 1; // poll everything now rather than after the rest of the interval
        }
        drop(c);
        self.wake.cv.notify_all();
    }

    /// Stops the threads. A job stuck in a slow command is left to die with the process after
    /// a short grace period rather than delaying exit. Idempotent.
    pub fn stop(&self) {
        lock(&self.wake.ctl).stop = true;
        self.wake.cv.notify_all();
        let handles = std::mem::take(&mut *lock(&self.threads));
        let t = std::time::Instant::now();
        while t.elapsed() < STOP_GRACE && !handles.iter().all(JoinHandle::is_finished) {
            std::thread::sleep(Duration::from_millis(5));
        }
        for h in handles.into_iter().filter(JoinHandle::is_finished) {
            let _ = h.join();
        }
    }
}

fn worker(w: &Wake, every: Duration, mut job: Job) {
    let every = every.max(MIN_EVERY);
    let mut seen_resumes = lock(&w.ctl).resumes;
    loop {
        // `kicks` is read before the job runs: a kick that lands while a slow command is in
        // flight must still trigger another poll afterwards.
        let (resumed, seen_kicks) = {
            let mut g = lock(&w.ctl);
            if g.paused && !g.stop {
                g =
                    w.cv.wait_while(g, |c| c.paused && !c.stop)
                        .unwrap_or_else(|e| e.into_inner());
            }
            if g.stop {
                return;
            }
            (
                std::mem::replace(&mut seen_resumes, g.resumes) != g.resumes,
                g.kicks,
            )
        };
        job(resumed);
        let g = lock(&w.ctl);
        // sleep until the interval ends, or a kick, a pause or a stop arrives
        let _ =
            w.cv.wait_timeout_while(g, every, |c| !c.stop && !c.paused && c.kicks == seen_kicks);
    }
}

impl Drop for Sensors {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::time::Instant;

    fn argv(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn cfg() -> SensorCfg {
        SensorCfg {
            interval: Duration::from_secs(3600),
            cmd_timeout: Duration::from_secs(5),
            probe_interval: Duration::from_secs(3600),
            probe_timeout: Duration::from_secs(1),
            battery_cmd: argv(&["printf", r#"{"percentage":50,"status":"DISCHARGING"}"#]),
            wifi_cmd: argv(&["printf", r#"{"rssi":-55}"#]),
            addr_cmd: argv(&["printf", "1: lo    inet 127.0.0.1/8 scope host lo\\\\\n"]),
            use_netlink: false,
            ping: None,
            svcs: vec![],
        }
    }

    fn wait<T>(mut f: impl FnMut() -> Option<T>, within: Duration) -> Option<T> {
        let t = Instant::now();
        while t.elapsed() < within {
            if let Some(v) = f() {
                return Some(v);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        None
    }

    fn tmp(name: &str) -> crate::testutil::TmpPath {
        crate::testutil::TmpPath::new(&format!("sensors-{name}"))
    }

    #[test]
    fn intervals_are_1x_2x_3x_of_the_sensor_interval() {
        let i = intervals(Duration::from_secs(10));
        assert_eq!(
            i,
            [
                Duration::from_secs(10),
                Duration::from_secs(20),
                Duration::from_secs(30)
            ]
        );
    }

    #[test]
    fn publishes_each_sensor() {
        let (s, sh) = Sensors::spawn(cfg());
        let b = wait(
            || sh.battery.lock().unwrap().clone(),
            Duration::from_secs(2),
        )
        .expect("battery");
        assert_eq!(b.pct, Some(50));
        assert_eq!(
            wait(|| sh.wifi.lock().unwrap().clone(), Duration::from_secs(2))
                .unwrap()
                .rssi_dbm,
            Some(-55)
        );
        let a = wait(|| sh.addrs.lock().unwrap().clone(), Duration::from_secs(2)).expect("addrs");
        assert_eq!(a.len(), 1);
        s.stop();
    }

    #[test]
    fn kick_wakes_the_thread_long_before_its_interval() {
        let f = tmp("kick");
        std::fs::write(&f, r#"{"percentage":50,"status":"DISCHARGING"}"#).unwrap();
        let mut c = cfg();
        c.battery_cmd = argv(&["cat", f.to_str().unwrap()]);
        let (s, sh) = Sensors::spawn(c);
        wait(
            || sh.battery.lock().unwrap().clone(),
            Duration::from_secs(2),
        )
        .expect("first poll");
        std::fs::write(&f, r#"{"percentage":60,"status":"DISCHARGING"}"#).unwrap();
        let t = Instant::now();
        s.kick();
        let got = wait(
            || {
                sh.battery
                    .lock()
                    .unwrap()
                    .clone()
                    .filter(|b| b.pct == Some(60))
            },
            // the interval is an hour: anything near a second proves the kick woke it
            Duration::from_secs(1),
        );
        assert!(
            got.is_some(),
            "no fresh poll within 1 s of a kick ({:?})",
            t.elapsed()
        );
        s.stop();
    }

    #[test]
    fn stop_joins_promptly() {
        let (s, _sh) = Sensors::spawn(cfg());
        std::thread::sleep(Duration::from_millis(100));
        let t = Instant::now();
        s.stop();
        assert!(
            t.elapsed() < Duration::from_millis(300),
            "{:?}",
            t.elapsed()
        );
        s.stop(); // idempotent
    }

    #[test]
    fn hanging_battery_command_does_not_block_other_sensors() {
        let mut c = cfg();
        c.battery_cmd = argv(&["sleep", "5"]);
        c.cmd_timeout = Duration::from_secs(10);
        let (s, sh) = Sensors::spawn(c);
        let t = Instant::now();
        assert!(
            wait(
                || sh.wifi.lock().unwrap().clone(),
                Duration::from_millis(500)
            )
            .is_some(),
            "wifi starved"
        );
        assert!(
            wait(
                || sh.addrs.lock().unwrap().clone(),
                Duration::from_millis(500)
            )
            .is_some(),
            "addrs starved"
        );
        assert!(sh.battery.lock().unwrap().is_none());
        // stopping must not wait for the hung command
        s.stop();
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    }

    #[test]
    fn failed_command_publishes_none_not_stale_or_zero() {
        // succeeds while the flag file is absent, fails once it exists
        let flag = tmp("stale-flag");
        let mut c = cfg();
        c.battery_cmd = argv(&[
            "sh",
            "-c",
            r#"test -e "$0" && exit 1; printf '{"percentage":50,"status":"DISCHARGING"}'"#,
            flag.to_str().unwrap(),
        ]);
        let (s, sh) = Sensors::spawn(c);
        let first = wait(
            || sh.battery.lock().unwrap().clone(),
            Duration::from_secs(2),
        );
        assert_eq!(first.and_then(|b| b.pct), Some(50), "a good first reading");
        std::fs::write(&flag, "").unwrap();
        s.kick();
        let cleared = wait(
            || sh.battery.lock().unwrap().is_none().then_some(()),
            Duration::from_secs(2),
        );
        assert!(
            cleared.is_some(),
            "the old reading was kept after a failure"
        );
        s.stop();
    }

    #[test]
    fn probes_thread_reports_services_and_ping() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let dead = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut c = cfg();
        c.svcs = vec![
            Svc {
                name: "up".into(),
                port: l.local_addr().unwrap().port(),
            },
            Svc {
                name: "down".into(),
                port: dead,
            },
        ];
        c.ping = Some(l.local_addr().unwrap());
        let (s, sh) = Sensors::spawn(c);
        let svcs = wait(
            || sh.services.lock().unwrap().clone(),
            Duration::from_secs(2),
        )
        .expect("services");
        assert!(matches!(svcs[0].1, ProbeResult::Ok(_)));
        assert_eq!(svcs[1].1, ProbeResult::Refused);
        assert!(matches!(
            wait(|| *sh.ping.lock().unwrap(), Duration::from_secs(2)),
            Some(ProbeResult::Ok(_))
        ));
        s.stop();
    }

    /// A command that appends a line to `f` (so runs can be counted) and prints a battery.
    fn counting(f: &std::path::Path, extra: &str) -> Vec<String> {
        argv(&[
            "sh",
            "-c",
            &format!(r#"echo x >> {}; echo '{extra}'"#, f.display()),
        ])
    }

    fn runs(f: &std::path::Path) -> usize {
        std::fs::read_to_string(f).map_or(0, |s| s.lines().count())
    }

    /// Waits until the poll counters stop moving (an in-flight poll has finished).
    fn settle(fb: &std::path::Path, fw: &std::path::Path) -> (usize, usize) {
        let mut last = (runs(fb), runs(fw));
        for _ in 0..50 {
            std::thread::sleep(Duration::from_millis(100));
            let now = (runs(fb), runs(fw));
            if now == last {
                break;
            }
            last = now;
        }
        last
    }

    #[test]
    fn paused_sensors_do_not_poll() {
        let (fb, fw) = (tmp("pause-b"), tmp("pause-w"));
        let mut c = cfg();
        c.interval = Duration::from_millis(40); // polls constantly unless paused
        c.battery_cmd = counting(&fb, r#"{"percentage":50,"status":"DISCHARGING"}"#);
        c.wifi_cmd = counting(&fw, r#"{"rssi":-55}"#);
        let (s, _sh) = Sensors::spawn(c);
        wait(|| (runs(&fb) >= 2).then_some(()), Duration::from_secs(2))
            .expect("polling before the pause");
        s.set_paused(true);
        let before = settle(&fb, &fw);
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!((runs(&fb), runs(&fw)), before, "polled while paused");
        s.set_paused(true); // idempotent
        s.stop();
    }

    #[test]
    fn resuming_polls_every_sensor_at_once_not_at_the_next_interval() {
        let (fb, fw) = (tmp("resume-b"), tmp("resume-w"));
        let mut c = cfg(); // an hour between polls: only the resume itself can cause another
        c.battery_cmd = counting(&fb, r#"{"percentage":50,"status":"DISCHARGING"}"#);
        c.wifi_cmd = counting(&fw, r#"{"rssi":-55}"#);
        let (s, _sh) = Sensors::spawn(c);
        wait(
            || (runs(&fb) >= 1 && runs(&fw) >= 1).then_some(()),
            Duration::from_secs(2),
        )
        .expect("the first poll");
        s.set_paused(true);
        let (b0, w0) = settle(&fb, &fw);
        s.set_paused(false);
        let t = Instant::now();
        wait(
            || (runs(&fb) > b0 && runs(&fw) > w0).then_some(()),
            Duration::from_secs(2),
        )
        .unwrap_or_else(|| panic!("no poll after resume ({:?})", t.elapsed()));
        s.stop();
    }

    #[test]
    fn battery_thread_owns_the_eta_average_and_resume_restarts_it() {
        let f = tmp("eta");
        let put = |ua: i32| {
            std::fs::write(&f, format!(r#"{{"status":"DISCHARGING","percentage":50,"voltage":4000,"current":{ua},"current_average":{ua},"charge_counter":1000000}}"#)).unwrap();
        };
        put(-100_000);
        let mut c = cfg();
        c.battery_cmd = argv(&["cat", f.to_str().unwrap()]);
        let (s, sh) = Sensors::spawn(c);
        let eta = |want: u64| {
            wait(
                || {
                    sh.battery
                        .lock()
                        .unwrap()
                        .clone()
                        .filter(|b| b.eta_s == Some(want))
                },
                Duration::from_millis(400),
            )
            .map(|b| b.eta_s)
        };
        assert!(eta(36_000).is_some(), "first reading: 1 Ah / 100 mA = 10 h");
        put(-50_000);
        s.kick(); // blended: 0.3*50 mA + 0.7*100 mA = 85 mA
        assert!(eta(42_353).is_some(), "EMA blends a new poll in");
        put(-10_000);
        s.set_paused(true);
        s.set_paused(false); // resume forgets the pre-pause average
        assert!(
            eta(360_000).is_some(),
            "after resume the average restarts at the new reading"
        );
        s.stop();
    }

    #[test]
    fn dropping_sensors_stops_the_threads() {
        let (s, sh) = Sensors::spawn(cfg());
        wait(|| sh.wifi.lock().unwrap().clone(), Duration::from_secs(2)).unwrap();
        drop(s);
        let gone = wait(
            || (Arc::strong_count(&sh) == 1).then_some(()),
            Duration::from_secs(1),
        );
        assert!(gone.is_some(), "worker threads still hold the shared state");
    }

    #[test]
    fn garbage_ip_output_is_none_not_an_empty_list() {
        let mut c = cfg();
        for (out, want) in [
            ("garbage\\n", None),
            ("", None),
            ("1: lo    inet 127.0.0.1/8 scope host lo\\\\\n", Some(1)),
        ] {
            c.addr_cmd = argv(&["printf", out]);
            let got = read_addrs(&c).map(|a| a.len());
            assert_eq!(got, want, "{out:?}");
        }
    }

    #[test]
    fn zero_interval_does_not_spin() {
        let f = tmp("zero");
        let mut c = cfg();
        c.interval = Duration::ZERO;
        c.battery_cmd = counting(&f, r#"{"percentage":50}"#);
        let (s, _sh) = Sensors::spawn(c);
        std::thread::sleep(Duration::from_millis(400));
        s.stop();
        let n = runs(&f);
        assert!((1..=10).contains(&n), "{n} runs in 400 ms");
    }

    #[test]
    fn kick_during_a_slow_poll_is_not_swallowed() {
        let f = tmp("inflight");
        let mut c = cfg(); // interval 1 h: only a kick can cause a second run
        c.battery_cmd = argv(&[
            "sh",
            "-c",
            &format!(
                r#"echo x >> {}; sleep 0.3; echo '{{"percentage":50}}'"#,
                f.display()
            ),
        ]);
        let (s, _sh) = Sensors::spawn(c);
        wait(|| (runs(&f) == 1).then_some(()), Duration::from_secs(2)).expect("first poll started");
        s.kick(); // arrives while that poll is still sleeping
        let again = wait(
            || (runs(&f) >= 2).then_some(()),
            Duration::from_millis(1500),
        );
        assert!(again.is_some(), "the in-flight kick was absorbed");
        s.stop();
    }
}
