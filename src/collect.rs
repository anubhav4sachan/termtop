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
        st.host = crate::snapshot::host_name(cfg);
        st.utc_offset_s = utc_offset();
        st.load_floor = crate::sample::cpu::load_floor(cfg.load_floor, &src.cpu_root);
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
        let disk = disk_usage(&self.disk);
        st.disk_path = disk.map_or(self.disk.as_str(), |d| d.1).to_string();
        st.disk = disk.map(|d| d.0);
        self.net(now, st);
        self.sensors_into(st);

        st.procs = self.procs.sample(now);
        st.ui.table.update(&st.procs);
        self.refresh_cmdline(st);
        self.gpu_into(st); // after the process list: the clients are looked for among those
    }

    /// The detail line's command line, for whichever process the cursor is on now.
    pub fn refresh_cmdline(&self, st: &mut State) {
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
        let addrs = lock(&s.addrs).clone();
        st.tailscale = addrs.as_deref().map(tailscale_up);
        st.addrs = addrs.unwrap_or_default();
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
            st.gpu_clients =
                gpu::gpu_pids(&self.src.proc_root, st.procs.iter().map(|p| p.pid)).len();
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::sensor_cfg;
    use crate::gpu::mock::Mock;
    use crate::gpu::open_at;
    use std::path::PathBuf;

    fn fixtures() -> PathBuf {
        crate::testutil::manifest_dir().join("tests/fixtures")
    }

    fn collector(cfg: &Config, gpu: GpuOpen, battery: &[&str]) -> (Collector, State) {
        let mut sc = sensor_cfg(cfg);
        sc.battery_cmd = battery.iter().map(|s| s.to_string()).collect();
        sc.wifi_cmd = vec!["/nonexistent/sensor".into()];
        sc.addr_cmd = vec!["/nonexistent/sensor".into()];
        sc.use_netlink = false;
        sc.svcs.clear();
        let src = Sources {
            cpu_root: fixtures().join("cpu"),
            proc_stat: None,
            proc_root: fixtures().join("proc"),
            meminfo: fixtures().join("meminfo"),
        };
        Collector::new(cfg, src, sc, Box::new(Vec::new), gpu)
    }

    fn mock_gpu(m: Mock) -> GpuOpen {
        let g = open_at(Box::new(m), "/dev/mali0");
        assert!(matches!(g, GpuOpen::Ready(_)));
        g
    }

    fn fast() -> Config {
        Config {
            interval: Duration::from_millis(30),
            ..Config::default()
        }
    }

    /// Ticks until `done(state)` or `within` has passed.
    fn tick_until(
        c: &mut Collector,
        st: &mut State,
        within: Duration,
        done: impl Fn(&State) -> bool,
    ) -> bool {
        let t = Instant::now();
        while t.elapsed() < within {
            c.tick(Instant::now(), st);
            if done(st) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        false
    }

    #[test]
    fn a_disk_path_that_does_not_exist_is_not_the_label_of_root_figures() {
        let cfg = Config {
            disk: "/definitely/not/a/path".into(),
            ..fast()
        };
        let (mut c, mut st) = collector(&cfg, GpuOpen::Absent, &["/nonexistent/sensor"]);
        c.tick(Instant::now(), &mut st);
        assert!(st.disk.is_some(), "root fallback");
        assert_eq!(st.disk_path, "/");
        c.stop();
    }

    #[test]
    fn a_network_nobody_could_read_is_not_reported_as_tailscale_down() {
        let (mut c, mut st) = collector(&fast(), GpuOpen::Absent, &["/nonexistent/sensor"]);
        c.tick(Instant::now(), &mut st);
        st.cols = 120;
        let line = crate::view::panels::header(&st, 120, 1).remove(0);
        assert!(!line.contains("ts:"), "{line}");
        c.stop();
    }

    #[test]
    fn no_cmdline_means_no_command_line_is_ever_read() {
        for no_cmdline in [false, true] {
            let cfg = Config {
                no_cmdline,
                ..fast()
            };
            let (mut c, mut st) = collector(&cfg, GpuOpen::Absent, &["/nonexistent/sensor"]);
            c.tick(Instant::now(), &mut st);
            st.ui.table.update(&st.procs);
            c.refresh_cmdline(&mut st);
            assert_eq!(st.cmdline.is_none(), no_cmdline, "{:?}", st.cmdline);
            c.stop();
        }
    }

    #[test]
    fn live_gpu_samples_reach_the_state_and_its_history() {
        let (mut c, mut st) = collector(&fast(), mock_gpu(Mock::new()), &["/nonexistent/sensor"]);
        assert!(
            matches!(st.gpu, GpuSnap::Live { sample: None, .. }),
            "live, nothing sampled yet"
        );
        let ok = tick_until(&mut c, &mut st, Duration::from_secs(3), |s| {
            matches!(
                &s.gpu,
                GpuSnap::Live {
                    sample: Some(_),
                    ..
                }
            ) && s.gpu_hist.iter().count() > 0
        });
        assert!(ok, "no GPU sample reached the state");
        c.stop();
    }

    #[test]
    fn a_failing_gpu_reader_shows_up_as_an_error_in_the_state() {
        let mut m = Mock::new();
        m.readable = false;
        let GpuOpen::Ready(mut g) = open_at(Box::new(m), "/dev/mali0") else {
            panic!("mock gpu did not open")
        };
        g.set_poll_timeout_ms(5);
        let (mut c, mut st) = collector(&fast(), GpuOpen::Ready(g), &["/nonexistent/sensor"]);
        let ok = tick_until(
            &mut c,
            &mut st,
            Duration::from_secs(3),
            |s| matches!(&s.gpu, GpuSnap::Error(m) if m.starts_with("counters unavailable")),
        );
        assert!(ok, "{:?}", st.gpu);
        c.stop();
    }

    #[test]
    fn without_live_counters_the_gpu_is_read_once_and_released() {
        let m = Mock::new();
        let log = m.log.clone();
        let cfg = Config {
            gpu: false,
            ..fast()
        };
        let (mut c, st) = collector(&cfg, mock_gpu(m), &["/nonexistent/sensor"]);
        assert!(matches!(st.gpu, GpuSnap::Info(_)));
        assert!(c.gpu.is_none(), "no sampler thread without live counters");
        assert_eq!(
            crate::gpu::mock::calls(&log).last().map(String::as_str),
            Some("close:dev"),
            "the device is released right away"
        );
        c.stop();
    }

    #[test]
    fn a_hung_sensor_never_delays_the_gpu_or_the_tick() {
        // the battery command hangs for 6 s; the GPU thread and the tick must not care
        let (mut c, mut st) = collector(&fast(), mock_gpu(Mock::new()), &["sleep", "6"]);
        let t = Instant::now();
        let mut longest = Duration::ZERO;
        let ok = tick_until(&mut c, &mut st, Duration::from_secs(2), |s| {
            s.gpu_hist.iter().count() >= 3
        });
        for _ in 0..3 {
            let s = Instant::now();
            c.tick(Instant::now(), &mut st);
            longest = longest.max(s.elapsed());
        }
        assert!(ok, "GPU history did not grow while a sensor hung");
        assert!(st.battery.is_none(), "the sensor is still hanging");
        assert!(
            longest < Duration::from_millis(500),
            "a tick waited for the sensor: {longest:?}"
        );
        // the 2 s wait plus three ticks stays well under the 6 s hang
        assert!(t.elapsed() < Duration::from_secs(5));
        c.stop();
    }
}

/// On-device cost per sampling phase: `cargo test --release --target <t> --no-run`, copy the
/// test binary to the phone and run `./termtop-… bench_phases --ignored --nocapture`.
#[cfg(test)]
mod bench {
    use super::*;
    use crate::sample::cpu::CpuSampler;
    use crate::sample::proc::ProcSampler;
    use std::time::Duration;

    fn time(label: &str, n: u32, mut f: impl FnMut()) {
        f();
        let t = Instant::now();
        for _ in 0..n {
            f();
        }
        let per = t.elapsed() / n;
        println!("{label:<12} {per:>10.2?} per call");
    }

    #[test]
    #[ignore = "device benchmark"]
    fn bench_phases() {
        let src = Sources::real();
        let mut cpu = CpuSampler::new(&src.cpu_root, src.proc_stat.as_deref());
        let mut procs = ProcSampler::new(&src.proc_root);
        let mut now = Instant::now();
        let mut step = || {
            now += Duration::from_secs(1);
            now
        };
        time("sysinfo", 200, || {
            let _ = sys::sysinfo();
        });
        time("cpu", 100, || {
            let _ = cpu.sample(step());
        });
        time("procs", 100, || {
            let _ = procs.sample(step());
        });
        time("meminfo", 200, || {
            let _ = read_meminfo(&src.meminfo);
        });
        time("statvfs", 200, || {
            let _ = disk_usage("/data");
        });
        let mut links = netlink_links();
        time("netlink", 100, || {
            let _ = links();
        });
        // the whole pass, as the app runs it, plus drawing the frame
        let cfg = crate::cli::Config::default();
        let (mut col, mut st) = Collector::new(
            &cfg,
            Sources::real(),
            SensorCfg::from_config(&cfg),
            netlink_links(),
            GpuOpen::Absent,
        );
        let mut t = Instant::now();
        time("Collector::tick", 100, || {
            t += Duration::from_secs(1);
            col.tick(t, &mut st);
        });
        let mut buf = Vec::new();
        time("frame 80x24", 200, || {
            buf.clear();
            crate::view::panels::frame(&st, 80, 24, &mut buf);
        });
        println!("frame bytes {}", buf.len());
        col.stop();
    }

    /// One tick a second, like the app: the cost on a core that has gone back to sleep.
    #[test]
    #[ignore = "device benchmark"]
    fn bench_cold_ticks() {
        let cfg = crate::cli::Config::default();
        let (mut col, mut st) = Collector::new(
            &cfg,
            Sources::real(),
            SensorCfg::from_config(&cfg),
            netlink_links(),
            GpuOpen::Absent,
        );
        let src = Sources::real();
        let mut cpu = CpuSampler::new(&src.cpu_root, src.proc_stat.as_deref());
        let mut procs = ProcSampler::new(&src.proc_root);
        let mut links = netlink_links();
        let mut buf = Vec::new();
        let (mut whole, mut c, mut p, mut n, mut f) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for i in 0..14 {
            std::thread::sleep(Duration::from_secs(1));
            let now = Instant::now();
            let t0 = Instant::now();
            col.tick(now, &mut st);
            let t1 = Instant::now();
            buf.clear();
            crate::view::panels::frame(&st, 80, 24, &mut buf);
            let t2 = Instant::now();
            std::thread::sleep(Duration::from_secs(1));
            let now = Instant::now();
            let a = Instant::now();
            let _ = cpu.sample(now);
            let b = Instant::now();
            let _ = procs.sample(now);
            let c2 = Instant::now();
            let _ = links();
            let d = Instant::now();
            if i > 2 {
                whole.push(t1 - t0);
                f.push(t2 - t1);
                c.push(b - a);
                p.push(c2 - b);
                n.push(d - c2);
            }
        }
        for (name, v) in [
            ("Collector::tick", &mut whole),
            ("frame", &mut f),
            ("cpu", &mut c),
            ("procs", &mut p),
            ("netlink", &mut n),
        ] {
            v.sort();
            println!(
                "cold {name:<16} median {:?} max {:?}",
                v[v.len() / 2],
                v[v.len() - 1]
            );
        }
        col.stop();
    }

    #[test]
    #[ignore = "device benchmark"]
    fn bench_open_vs_pread() {
        use std::os::unix::fs::FileExt;
        let mut paths = Vec::new();
        for c in 0..8 {
            let d = format!("/sys/devices/system/cpu/cpu{c}");
            paths.push(format!("{d}/cpufreq/scaling_cur_freq"));
            for s in 0..5 {
                paths.push(format!("{d}/cpuidle/state{s}/time"));
                paths.push(format!("{d}/cpuidle/state{s}/usage"));
            }
        }
        let kept: Vec<std::fs::File> = paths
            .iter()
            .filter_map(|p| std::fs::File::open(p).ok())
            .collect();
        let mut buf = [0u8; 64];
        let (mut open_t, mut pread_t) = (Vec::new(), Vec::new());
        let mut first = String::new();
        let mut last = String::new();
        for i in 0..10 {
            std::thread::sleep(Duration::from_secs(1));
            let t = Instant::now();
            for p in &paths {
                let _ = crate::sample::read::read_bounded(std::path::Path::new(p));
            }
            let t1 = Instant::now();
            for f in &kept {
                let _ = f.read_at(&mut buf, 0);
            }
            let t2 = Instant::now();
            if i > 1 {
                open_t.push(t1 - t);
                pread_t.push(t2 - t1);
            }
            // is a kept fd fresh? idle time of cpu0 state1 must keep growing
            let n = f_n(&kept[2], &mut buf);
            if i == 0 {
                first = n.clone();
            }
            last = n;
        }
        open_t.sort();
        pread_t.sort();
        println!(
            "files {}  open+read+close median {:?}   pread median {:?}",
            paths.len(),
            open_t[open_t.len() / 2],
            pread_t[pread_t.len() / 2]
        );
        println!("kept fd freshness: first {first} last {last}");
    }

    fn f_n(f: &std::fs::File, buf: &mut [u8]) -> String {
        use std::os::unix::fs::FileExt;
        let n = f.read_at(buf, 0).unwrap_or(0);
        String::from_utf8_lossy(&buf[..n]).trim().to_string()
    }

    #[test]
    #[ignore = "device benchmark"]
    fn bench_proc_parts() {
        use crate::sample::read::Kept;
        let root = std::path::Path::new("/proc");
        let pids: Vec<u32> = std::fs::read_dir(root)
            .unwrap()
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.parse().ok())
            .collect();
        let mut stat: Vec<Kept> = pids
            .iter()
            .map(|p| Kept::new(&root.join(format!("{p}/stat"))))
            .collect();
        let mut io: Vec<Kept> = pids
            .iter()
            .map(|p| Kept::new(&root.join(format!("{p}/io"))))
            .collect();
        let mut buf = Vec::new();
        let (mut dir, mut st, mut io_t, mut parse) = (vec![], vec![], vec![], vec![]);
        for i in 0..10 {
            std::thread::sleep(Duration::from_secs(1));
            let t0 = Instant::now();
            let n = std::fs::read_dir(root).unwrap().flatten().count();
            let t1 = Instant::now();
            for k in &mut stat {
                let _ = k.read(4096, &mut buf);
            }
            let t2 = Instant::now();
            for k in &mut io {
                let _ = k.read(4096, &mut buf);
            }
            let s = std::fs::read_to_string("/proc/self/stat").unwrap(); // a real stat line
            let t3 = Instant::now();
            for _ in 0..pids.len() {
                let _ = crate::sample::proc::parse_stat(&s);
            }
            let t4 = Instant::now();
            if i > 1 {
                dir.push(t1 - t0);
                st.push(t2 - t1);
                io_t.push(t3 - t2);
                parse.push(t4 - t3);
            }
            if i == 0 {
                println!("entries in /proc: {n}, pids {}", pids.len());
            }
        }
        for (n, v) in [
            ("readdir", &mut dir),
            ("stat reads", &mut st),
            ("io reads", &mut io_t),
            ("parse", &mut parse),
        ] {
            v.sort();
            println!("cold {n:<12} median {:?}", v[v.len() / 2]);
        }
    }
}
