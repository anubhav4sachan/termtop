//! Slow-sensor threads (battery, Wi-Fi, addresses, probes), one thread each so a hung
//! `termux-*` command can only stall its own sensor.

use super::cmd::run_cmd;
use super::netlink::{link_names, parse_addrs, parse_links, Addr};
use super::probes::{probe_tcp, ProbeResult, Svc};
use super::wifi::{parse_ip_addr, parse_wifi, Wifi};
use crate::netlink_sys::netlink_dump;
use crate::sample::battery::{parse_battery, RawBattery};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

const STACK: usize = 64 * 1024;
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

#[derive(Default)]
pub struct Shared {
    pub battery: Mutex<Option<RawBattery>>,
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

/// Battery 1×, Wi-Fi 2×, addresses 3× the sensor interval.
fn intervals(base: Duration) -> [Duration; 3] {
    [base, base * 2, base * 3]
}

fn argv(v: &[String]) -> Vec<&str> {
    v.iter().map(String::as_str).collect()
}

/// `run_cmd` then parse; `None` (shown as n/a) when the command or the parse fails.
fn run_parse<T>(cmd: &[String], timeout: Duration, parse: impl Fn(&str) -> Option<T>) -> Option<T> {
    let out = run_cmd(&argv(cmd), timeout)?;
    parse(&String::from_utf8_lossy(&out))
}

/// Addresses without a fork: `RTM_GETLINK` for names, then `RTM_GETADDR`. If the kernel
/// refuses either, fall back to `ip -o addr`.
fn read_addrs(cfg: &SensorCfg) -> Option<Vec<Addr>> {
    if cfg.use_netlink {
        let links = netlink_dump(crate::net::netlink::DumpKind::Links).ok();
        let addrs = netlink_dump(crate::net::netlink::DumpKind::Addrs).ok();
        if let (Some(l), Some(a)) = (links, addrs) {
            return Some(parse_addrs(&a, &link_names(&parse_links(&l))));
        }
    }
    run_parse(&cfg.addr_cmd, cfg.cmd_timeout, |s| Some(parse_ip_addr(s)))
}

fn read_services(cfg: &SensorCfg) -> Vec<(Svc, ProbeResult)> {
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
                kicks: 0,
            }),
            cv: Condvar::new(),
        });
        let [battery_every, wifi_every, addrs_every] = intervals(cfg.interval);
        let cfg = Arc::new(cfg);
        let mut threads = Vec::new();
        let mut start = |name: &str, every: Duration, job: Box<dyn Fn() + Send>| {
            let w = Arc::clone(&wake);
            let t = std::thread::Builder::new()
                .name(name.into())
                .stack_size(STACK)
                .spawn(move || worker(&w, every, job));
            threads.extend(t.ok());
        };
        let (c, sh) = (Arc::clone(&cfg), Arc::clone(&shared));
        start(
            "battery",
            battery_every,
            Box::new(move || {
                *lock(&sh.battery) = run_parse(&c.battery_cmd, c.cmd_timeout, parse_battery);
            }),
        );
        let (c, sh) = (Arc::clone(&cfg), Arc::clone(&shared));
        start(
            "wifi",
            wifi_every,
            Box::new(move || {
                *lock(&sh.wifi) = run_parse(&c.wifi_cmd, c.cmd_timeout, parse_wifi);
            }),
        );
        let (c, sh) = (Arc::clone(&cfg), Arc::clone(&shared));
        start(
            "addrs",
            addrs_every,
            Box::new(move || {
                *lock(&sh.addrs) = read_addrs(&c);
            }),
        );
        let (c, sh) = (Arc::clone(&cfg), Arc::clone(&shared));
        start(
            "probes",
            cfg.probe_interval,
            Box::new(move || {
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

    /// Run every job now (after a pause or resume) instead of waiting out its interval.
    pub fn kick(&self) {
        lock(&self.wake.ctl).kicks += 1;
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

fn worker(w: &Wake, every: Duration, job: Box<dyn Fn() + Send>) {
    let mut seen = lock(&w.ctl).kicks;
    loop {
        if lock(&w.ctl).stop {
            return;
        }
        job();
        let g = lock(&w.ctl);
        let (g, _) =
            w.cv.wait_timeout_while(g, every, |c| !c.stop && c.kicks == seen)
                .unwrap_or_else(|e| e.into_inner());
        if g.stop {
            return;
        }
        seen = g.kicks;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::path::PathBuf;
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

    fn tmp(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("termtop-sensors-{}-{name}", std::process::id()))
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
    fn kick_wakes_thread_within_100ms() {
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
            Duration::from_millis(100),
        );
        assert!(
            got.is_some(),
            "no fresh poll within 100 ms ({:?})",
            t.elapsed()
        );
        s.stop();
        let _ = std::fs::remove_file(&f);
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
        let mut c = cfg();
        c.battery_cmd = argv(&["/nonexistent/termux-battery-status"]);
        let (s, sh) = Sensors::spawn(c);
        wait(|| sh.wifi.lock().unwrap().clone(), Duration::from_secs(2)).unwrap();
        assert!(sh.battery.lock().unwrap().is_none());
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
}
