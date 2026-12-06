//! Fills [`State`] each tick: cheap files and one netlink dump on the UI thread, everything
//! slow (battery, Wi-Fi, addresses, probes, GPU counters) read from the threads that own it.

use crate::cli::Config;
use crate::gpu::{self, GpuHandle, GpuOpen};
use crate::graph::Ring;
use crate::net::cmd::run_cmd;
use crate::net::netlink::{parse_links, DumpKind, LinkStats};
use crate::net::rates::RateTracker;
use crate::net::sensors::{SensorCfg, Sensors, Shared};
use crate::net::wifi::tailscale_up;
use crate::netlink_sys::netlink_dump;
use crate::sample::cpu::CpuSampler;
use crate::sample::mem::{disk_usage, read_meminfo};
use crate::sample::proc::{read_cmdline, ProcSampler};
use crate::snapshot::{GpuSnap, IfaceSnap, Sources};
use crate::sys;
use crate::view::fmt::resolve_utc_offset;
use crate::view::state::{State, HIST};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Own-UID `/proc/<pid>/fd` scans for GPU clients are slow-ish: every this many ticks.
const GPU_CLIENT_EVERY: u64 = 5;

pub type LinkSource = Box<dyn FnMut() -> Vec<LinkStats>>;

pub struct Collector {
    src: Sources,
    cpu: CpuSampler,
    procs: ProcSampler,
    rates: RateTracker,
    links: LinkSource,
    sensors: Sensors,
    shared: Arc<Shared>,
    gpu: Option<GpuHandle>,
    gpu_ts: u64,
    disk: String,
    cmdline: bool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The kernel's per-interface counters over netlink; empty when it is refused.
pub fn netlink_links() -> LinkSource {
    Box::new(|| {
        netlink_dump(DumpKind::Links)
            .map(|b| parse_links(&b))
            .unwrap_or_default()
    })
}

fn utc_offset() -> i64 {
    resolve_utc_offset(
        sys::local_utc_offset_s(),
        std::env::var_os("TZ").is_some(),
        std::path::Path::new("/etc/localtime").exists(),
        || {
            run_cmd(&["date", "+%z"], Duration::from_secs(2))
                .map(|b| String::from_utf8_lossy(&b).into_owned())
        },
    )
}

impl Collector {
    /// Starts the sensors (and, with `--gpu`, the GPU thread) and returns the first state.
    pub fn new(
        cfg: &Config,
        src: Sources,
        sensors: SensorCfg,
        links: LinkSource,
        gpu_open: GpuOpen,
    ) -> (Collector, State) {
        let (sensors, shared) = Sensors::spawn(sensors);
        let mut st = State::new();
        st.color = std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty());
        st.debug_header = cfg.selftest_status;
        st.host = cfg.name.clone().unwrap_or_else(sys::hostname);
        st.utc_offset_s = utc_offset();
        st.load_floor = cfg.load_floor;
        st.disk_path = cfg.disk.clone();
        st.all_ifaces = cfg.all_ifaces;
        st.ping_on = cfg.ping.is_some();
        st.gpu_live = cfg.gpu;
        let mut handle = None;
        st.gpu = match gpu_open {
            GpuOpen::Absent => GpuSnap::Absent,
            GpuOpen::Unsupported(why) => GpuSnap::Unsupported(why),
            GpuOpen::Ready(g) if cfg.gpu => {
                let info = g.info().clone();
                handle = Some(gpu::spawn_sampler(g, cfg.interval));
                GpuSnap::Live { info, sample: None }
            }
            // static facts only: the device is released again right here
            GpuOpen::Ready(g) => GpuSnap::Info(g.info().clone()),
        };
        let c = Collector {
            cpu: CpuSampler::new(&src.cpu_root, src.proc_stat.as_deref()),
            procs: ProcSampler::new(&src.proc_root),
            src,
            rates: RateTracker::default(),
            links,
            sensors,
            shared,
            gpu: handle,
            gpu_ts: 0,
            disk: cfg.disk.clone(),
            cmdline: !cfg.no_cmdline,
        };
        (c, st)
    }

    /// One sampling pass (not called while paused).
    pub fn tick(&mut self, now: Instant, st: &mut State) {
        st.ticks += 1;
        st.unix_now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        if let Some(si) = sys::sysinfo() {
            st.uptime_s = Some(si.uptime_s);
            st.load = Some(si.load);
        }
        let cpu = self.cpu.sample(now);
        if let Some(p) = cpu.total_pct {
            st.cpu_hist.push(p);
        }
        st.cpu = Some(cpu);
        st.mem = read_meminfo(&self.src.meminfo).unwrap_or_default();
        if st.mem.total_kb > 0 {
            st.mem_hist
                .push(st.mem.used_kb() as f32 / st.mem.total_kb as f32 * 100.0);
        }
        st.disk = disk_usage(&self.disk);
        self.net(now, st);
        self.sensors_into(st);
        self.gpu_into(st);

        st.procs = self.procs.sample(now);
        st.ui.table.update(&st.procs);
        st.cmdline = self
            .cmdline
            .then(|| st.ui.table.selected())
            .flatten()
            .map(|pid| read_cmdline(&self.src.proc_root, pid))
            .filter(|c| !c.is_empty());
    }

    fn net(&mut self, now: Instant, st: &mut State) {
        let links = (self.links)();
        let rates = self.rates.update(now, &links);
        st.ifaces = links
            .iter()
            .map(|l| {
                let r = rates.iter().find(|r| r.name == l.name);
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
        st.net_hist
            .retain(|name, _| links.iter().any(|l| &l.name == name));
        for i in &st.ifaces {
            let (rx, tx) = st
                .net_hist
                .entry(i.name.clone())
                .or_insert_with(|| (Ring::new(HIST), Ring::new(HIST)));
            rx.push(i.rx_bps.unwrap_or(0.0) as f32);
            tx.push(i.tx_bps.unwrap_or(0.0) as f32);
        }
    }

    fn sensors_into(&self, st: &mut State) {
        let s = &*self.shared;
        st.battery = lock(&s.battery).clone();
        st.wifi = lock(&s.wifi).clone();
        st.addrs = lock(&s.addrs).clone().unwrap_or_default();
        st.tailscale = tailscale_up(&st.addrs);
        st.ping = *lock(&s.ping);
        st.services = lock(&s.services).clone().unwrap_or_default();
    }

    fn gpu_into(&mut self, st: &mut State) {
        let Some(h) = &self.gpu else { return };
        if let Some(e) = h.error() {
            st.gpu = GpuSnap::Error(format!("counters unavailable ({e})"));
            return;
        }
        let sample = h.latest();
        if let Some(s) = sample.as_ref().filter(|s| s.ts_ns != self.gpu_ts) {
            self.gpu_ts = s.ts_ns;
            if let Some(u) = s.util_pct {
                st.gpu_hist.push(u);
            }
        }
        st.gpu = GpuSnap::Live {
            info: h.info().clone(),
            sample,
        };
        if st.ticks % GPU_CLIENT_EVERY == 1 {
            st.gpu_clients = gpu::gpu_pids(&self.src.proc_root).len();
        }
    }

    /// Pause: no sensor polls and the GPU reader is released. Resume: every rate starts a
    /// fresh baseline (a pause is not a window) and the sensors poll at once.
    pub fn set_paused(&mut self, paused: bool) {
        self.sensors.set_paused(paused);
        if let Some(g) = &self.gpu {
            g.visible(!paused);
        }
        if !paused {
            self.procs.reset();
            self.cpu.reset();
            self.rates = RateTracker::default();
        }
    }

    #[cfg(test)]
    pub fn cpu_has_baseline(&self) -> bool {
        self.cpu.has_baseline()
    }

    /// Stops the helper threads and releases the GPU.
    pub fn stop(&mut self) {
        self.sensors.stop();
        if let Some(g) = self.gpu.take() {
            g.stop();
        }
    }
}
