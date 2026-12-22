//! One-shot data for `--json` and `--once`. Every source is injected through [`Deps`] and
//! [`Sources`], so the timing rules (parallel collection, no CPU window for `--once`) are
//! tested without hardware.

mod json;
mod real;
#[cfg(test)]
mod tests;

pub use json::to_json;

use crate::cli::Config;
use crate::gpu::{GpuInfo, GpuSample};
use crate::net::cmd::run_cmd;
use crate::net::netlink::{Addr, LinkStats};
use crate::net::probes::{ProbeResult, Svc};
use crate::net::rates::RateTracker;
use crate::net::wifi::{tailscale_up, Wifi};
use crate::sample::battery::Battery;
use crate::sample::cpu::{load_floor, CpuSampler, CpuSnapshot};
use crate::sample::mem::{disk_usage, read_meminfo, MemInfo};
use crate::sample::proc::{Proc, ProcSampler};
use crate::sys;
use crate::sys::Disk;
use crate::view::fmt::resolve_host;
use crate::view::once::OnceData;
use std::path::PathBuf;
use std::thread::{Builder, Scope, ScopedJoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Gap between the two CPU samples (rates need a window).
pub const WINDOW: Duration = Duration::from_millis(300);
/// Most processes listed in `--json`.
const MAX_JSON_PROCS: usize = 256;
const THREAD_STACK: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct IfaceSnap {
    pub name: String,
    pub up: bool,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub rx_bps: Option<f64>,
    pub tx_bps: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum GpuSnap {
    Absent,
    Unsupported(String),
    /// Static info only (no `--gpu`).
    Info(GpuInfo),
    Live {
        info: GpuInfo,
        sample: Option<GpuSample>,
    },
    Error(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub time_unix: i64,
    pub host: String,
    pub uptime_s: Option<u64>,
    pub load: Option<[f64; 3]>,
    pub cpu: CpuSnapshot,
    pub mem: MemInfo,
    pub disk: Option<Disk>,
    pub battery: Option<Battery>,
    pub wifi: Option<Wifi>,
    /// Include SSID and BSSID in the JSON (`--wifi-details`).
    pub wifi_details: bool,
    /// `None` when neither netlink nor `ip` could read them.
    pub addrs: Option<Vec<Addr>>,
    pub tailscale_up: Option<bool>,
    pub ifaces: Vec<IfaceSnap>,
    pub ping: Option<ProbeResult>,
    pub services: Vec<(Svc, ProbeResult)>,
    pub ssh_sessions: usize,
    pub gpu: GpuSnap,
    pub procs: Vec<Proc>,
}

#[derive(Default)]
pub struct Probed {
    pub ping: Option<ProbeResult>,
    pub services: Vec<(Svc, ProbeResult)>,
}

type Src<T> = Box<dyn Fn() -> T + Send + Sync>;

/// The slow or privileged sources. `real()` wires the production ones.
pub struct Deps {
    pub battery: Src<Option<Battery>>,
    pub wifi: Src<Option<Wifi>>,
    pub links: Src<Vec<LinkStats>>,
    pub addrs: Src<Option<Vec<Addr>>>,
    pub probes: Src<Probed>,
    /// `(live counters wanted, window)`.
    pub gpu: Box<dyn Fn(bool, Duration) -> GpuSnap + Send + Sync>,
}

/// Where the cheap files live (a fixture tree in tests).
pub struct Sources {
    pub cpu_root: PathBuf,
    pub proc_stat: Option<PathBuf>,
    pub proc_root: PathBuf,
    pub meminfo: PathBuf,
}

impl Sources {
    pub fn real() -> Sources {
        Sources {
            cpu_root: "/sys/devices/system/cpu".into(),
            proc_stat: Some("/proc/stat".into()),
            proc_root: "/proc".into(),
            meminfo: "/proc/meminfo".into(),
        }
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// The header/JSON name: `--name`, else the host name, else the device model when Android's
/// host name is just `localhost` (one `getprop` fork, only then).
pub(crate) fn host_name(cfg: &Config) -> String {
    resolve_host(cfg.name.as_deref(), sys::hostname(), || {
        run_cmd(&["getprop", "ro.product.model"], Duration::from_secs(2))
            .map(|b| String::from_utf8_lossy(&b).into_owned())
    })
}

fn count_cpus(root: &std::path::Path) -> usize {
    std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_str()
                .and_then(|n| n.strip_prefix("cpu"))
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
        .count()
}

/// `--once`: battery, `sysinfo`, meminfo and `statvfs` only. No CPU window, Wi-Fi command,
/// netlink, probes or GPU. The battery source is injected (tests need no `termux-api`).
pub fn take_once(cfg: &Config, battery: impl FnOnce() -> Option<Battery>) -> OnceData {
    once_data(cfg, &Sources::real(), battery)
}

#[cfg(test)]
/// Same as [`take_once`] with every source injected; only `deps.battery` is ever called.
pub fn take_once_with(cfg: &Config, src: &Sources, deps: &Deps) -> OnceData {
    once_data(cfg, src, || (deps.battery)())
}

fn once_data(cfg: &Config, src: &Sources, battery: impl FnOnce() -> Option<Battery>) -> OnceData {
    let si = sys::sysinfo();
    OnceData {
        name: host_name(cfg),
        battery: battery(),
        load: si.map(|s| s.load),
        load_floor: load_floor(cfg.load_floor, &src.cpu_root),
        cores: count_cpus(&src.cpu_root),
        mem: read_meminfo(&src.meminfo).unwrap_or_default(),
        disk: disk_usage(&cfg.disk).map(|d| d.0),
        uptime_s: si.map(|s| s.uptime_s),
    }
}

/// `--json`: two CPU samples [`WINDOW`] apart. Everything slow runs on its own thread inside
/// that window, so the whole snapshot takes about the window plus the slowest source's
/// excess, not the sum of them.
pub fn take_snapshot(cfg: &Config) -> Snapshot {
    take_snapshot_with(cfg, &Sources::real(), &Deps::real(cfg), WINDOW)
}

fn spawn<'s, T: Send + 's>(
    sc: &'s Scope<'s, '_>,
    f: impl FnOnce() -> T + Send + 's,
) -> Option<ScopedJoinHandle<'s, T>> {
    Builder::new()
        .stack_size(THREAD_STACK)
        .spawn_scoped(sc, f)
        .ok()
}

fn join<T: Default>(h: Option<ScopedJoinHandle<'_, T>>) -> T {
    h.and_then(|h| h.join().ok()).unwrap_or_default()
}

pub fn take_snapshot_with(cfg: &Config, src: &Sources, deps: &Deps, window: Duration) -> Snapshot {
    let mut cpu = CpuSampler::new(&src.cpu_root, src.proc_stat.as_deref());
    let mut procs = ProcSampler::new(&src.proc_root);
    let mut rates = RateTracker::default();
    let (live_gpu, gpu_window) = (cfg.gpu, window);
    let (cpu1, procs1, links1, rates1, battery, wifi, addrs, probed, gpu) =
        std::thread::scope(|sc| {
            let hb = spawn(sc, || (deps.battery)());
            let hw = spawn(sc, || (deps.wifi)());
            let ha = spawn(sc, || (deps.addrs)());
            let hp = spawn(sc, || (deps.probes)());
            let hg = spawn(sc, move || (deps.gpu)(live_gpu, gpu_window));

            let t0 = Instant::now();
            cpu.sample(t0);
            procs.sample(t0);
            rates.update(t0, &(deps.links)());
            std::thread::sleep(window);
            let t1 = Instant::now();
            let cpu1 = cpu.sample(t1);
            let procs1 = procs.sample(t1);
            let links1 = (deps.links)();
            let rates1 = rates.update(t1, &links1);
            (
                cpu1,
                procs1,
                links1,
                rates1,
                join(hb),
                join(hw),
                join(ha),
                join(hp),
                hg.and_then(|h| h.join().ok()).unwrap_or(GpuSnap::Absent),
            )
        });

    let si = sys::sysinfo();
    let ifaces = links1
        .iter()
        .map(|l| {
            let r = rates1.iter().find(|r| r.name == l.name);
            IfaceSnap {
                name: l.name.clone(),
                up: l.up,
                rx_bytes: l.rx_bytes,
                tx_bytes: l.tx_bytes,
                rx_bps: r.and_then(|r| r.rx_bps),
                tx_bps: r.and_then(|r| r.tx_bps),
            }
        })
        .collect();
    let mut procs1 = procs1;
    procs1.sort_by(by_cpu_then_pid);
    let ssh_sessions = procs1
        .iter()
        .filter(|p| p.name.starts_with("sshd-session"))
        .count();
    procs1.truncate(MAX_JSON_PROCS);
    Snapshot {
        time_unix: unix_now(),
        host: host_name(cfg),
        uptime_s: si.map(|s| s.uptime_s),
        load: si.map(|s| {
            s.load
                .map(|l| (l - load_floor(cfg.load_floor, &src.cpu_root)).max(0.0))
        }),
        cpu: cpu1,
        mem: read_meminfo(&src.meminfo).unwrap_or_default(),
        disk: disk_usage(&cfg.disk).map(|d| d.0),
        battery,
        wifi,
        wifi_details: cfg.wifi_details,
        tailscale_up: addrs.as_deref().map(tailscale_up),
        addrs,
        ifaces,
        ping: probed.ping,
        services: probed.services,
        ssh_sessions,
        gpu,
        procs: procs1,
    }
}

/// Busiest first; unknown CPU% after known; ties by PID so the output is stable.
fn by_cpu_then_pid(a: &Proc, b: &Proc) -> std::cmp::Ordering {
    b.cpu_pct
        .partial_cmp(&a.cpu_pct)
        .unwrap_or(std::cmp::Ordering::Equal)
        .then(a.pid.cmp(&b.pid))
}

/// The GPU's marketing name, when we know it.
pub fn gpu_name(g: &GpuSnap) -> Option<&str> {
    match g {
        GpuSnap::Info(i) | GpuSnap::Live { info: i, .. } => Some(&i.name),
        _ => None,
    }
}
