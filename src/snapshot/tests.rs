use super::*;
use crate::gpu::GpuInfo;
use crate::sample::battery::Battery;
use crate::view::once::OnceData;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::Arc;

fn fixtures() -> PathBuf {
    crate::testutil::manifest_dir().join("tests/fixtures")
}

fn src() -> Sources {
    Sources {
        cpu_root: fixtures().join("cpu"),
        proc_stat: None,
        proc_root: fixtures().join("proc"),
        meminfo: fixtures().join("meminfo"),
    }
}

fn battery() -> Battery {
    Battery {
        pct: Some(72),
        status: "DISCHARGING".into(),
        temp_c: Some(23.4),
        voltage_mv: Some(4100),
        current_ua: Some(-54_300),
        watts: Some(0.22),
        eta_s: Some(3600),
        charging: false,
        plugged: Some(false),
    }
}

fn link(name: &str, rx: u64, tx: u64) -> LinkStats {
    LinkStats {
        index: 1,
        name: name.into(),
        rx_bytes: rx,
        tx_bytes: tx,
        rx_packets: 0,
        tx_packets: 0,
        rx_errors: 0,
        tx_errors: 0,
        rx_dropped: 0,
        tx_dropped: 0,
        up: true,
    }
}

/// Every source answers "nothing" at once.
fn empty() -> Deps {
    Deps {
        battery: Box::new(|| None),
        wifi: Box::new(|| None),
        links: Box::new(Vec::new),
        addrs: Box::new(|| Some(Vec::new())),
        probes: Box::new(Probed::default),
        gpu: Box::new(|_, _| GpuSnap::Absent),
    }
}

fn cfg() -> Config {
    Config {
        name: Some("motonas".into()),
        disk: "/".into(),
        ..Config::default()
    }
}

/// A `Deps` whose every call is counted.
fn counting() -> (Deps, Arc<[AtomicUsize; 6]>) {
    let n: Arc<[AtomicUsize; 6]> = Arc::new(Default::default());
    let c = |i: usize| {
        let n = n.clone();
        move || {
            n[i].fetch_add(1, SeqCst);
        }
    };
    let (b, w, l, a, p, g) = (c(0), c(1), c(2), c(3), c(4), c(5));
    let d = Deps {
        battery: Box::new(move || {
            b();
            Some(battery())
        }),
        wifi: Box::new(move || {
            w();
            None
        }),
        links: Box::new(move || {
            l();
            Vec::new()
        }),
        addrs: Box::new(move || {
            a();
            Some(Vec::new())
        }),
        probes: Box::new(move || {
            p();
            Probed::default()
        }),
        gpu: Box::new(move |_, _| {
            g();
            GpuSnap::Absent
        }),
    };
    (d, n)
}

#[test]
fn once_takes_no_cpu_window() {
    let t = Instant::now();
    let d: OnceData = take_once(&cfg(), || Some(battery()));
    assert!(
        t.elapsed() < Duration::from_millis(100),
        "{:?}",
        t.elapsed()
    );
    assert_eq!(d.name, "motonas");
    assert_eq!(d.battery.unwrap().pct, Some(72));
    assert!(d.mem.total_kb > 0 || !Path::new("/proc/meminfo").exists());
}

#[test]
fn once_does_not_open_gpu_netlink_or_run_wifi() {
    let (deps, n) = counting();
    let t = Instant::now();
    let d = take_once_with(&cfg(), &src(), &deps);
    assert!(
        t.elapsed() < Duration::from_millis(100),
        "{:?}",
        t.elapsed()
    );
    let calls: Vec<usize> = n.iter().map(|c| c.load(SeqCst)).collect();
    assert_eq!(
        calls,
        [1, 0, 0, 0, 0, 0],
        "battery, wifi, links, addrs, probes, gpu"
    );
    assert_eq!(d.cores, 3, "counted from the cpu fixture");
    assert_eq!(d.mem.total_kb, 5_745_172, "read from the fixture");
}

#[test]
fn json_runs_probes_in_parallel_with_cpu_window() {
    let sleepy = |ms: u64| Duration::from_millis(ms);
    let mut deps = empty();
    deps.probes = Box::new(move || {
        std::thread::sleep(sleepy(2000));
        Probed::default()
    });
    deps.battery = Box::new(move || {
        std::thread::sleep(sleepy(1000));
        None
    });
    deps.wifi = Box::new(move || {
        std::thread::sleep(sleepy(1000));
        None
    });
    deps.addrs = Box::new(move || {
        std::thread::sleep(sleepy(1000));
        Some(Vec::new())
    });
    let t = Instant::now();
    take_snapshot_with(&cfg(), &src(), &deps, WINDOW);
    let took = t.elapsed();
    assert!(took >= Duration::from_millis(2000), "{took:?}");
    assert!(
        took < Duration::from_millis(3500),
        "serial would be 5.3 s: {took:?}"
    );
}

#[test]
fn the_cpu_window_is_respected_even_when_everything_is_instant() {
    let t = Instant::now();
    let s = take_snapshot_with(&cfg(), &src(), &empty(), Duration::from_millis(200));
    assert!(t.elapsed() >= Duration::from_millis(200));
    assert_eq!(s.cpu.cores.len(), 3);
}

#[test]
fn json_has_null_not_zero_for_unavailable() {
    let mut s = src();
    s.meminfo = "/nonexistent/meminfo".into();
    let mut c = cfg();
    c.disk = "/nonexistent/disk".into(); // statvfs falls back to "/", so force the None below
    let mut snap = take_snapshot_with(&c, &s, &empty(), Duration::from_millis(60));
    snap.disk = None;
    snap.uptime_s = None;
    snap.load = None;
    let j = to_json(&snap);
    for want in [
        "\"battery\":null",
        "\"mem\":null",
        "\"swap\":null",
        "\"disk\":null",
        "\"uptime_s\":null",
        "\"load\":null",
        "\"wifi\":null",
        "\"ping_ms\":null",
        "\"gpu\":{\"state\":\"absent\"",
    ] {
        assert!(j.contains(want), "{want} missing in {j}");
    }
    assert!(!j.contains("NaN") && !j.contains("inf"), "{j}");
}

#[test]
fn json_omits_cmdline_ssid_bssid_by_default() {
    let mut deps = empty();
    deps.wifi = Box::new(|| {
        Some(Wifi {
            rssi_dbm: Some(-52),
            link_mbps: Some(866),
            band: Some("5G"),
            ssid: Some("HomeNet".into()),
            bssid: Some("aa:bb:cc:dd:ee:ff".into()),
        })
    });
    let snap = take_snapshot_with(&cfg(), &src(), &deps, Duration::from_millis(60));
    let j = to_json(&snap);
    for no in ["ssid", "bssid", "HomeNet", "aa:bb", "cmdline", "mac"] {
        assert!(!j.to_lowercase().contains(no), "{no} leaked: {j}");
    }
    assert!(
        j.contains("\"rssi_dbm\":-52") && j.contains("\"band\":\"5G\""),
        "{j}"
    );

    let mut c = cfg();
    c.wifi_details = true;
    let j = to_json(&take_snapshot_with(
        &c,
        &src(),
        &deps,
        Duration::from_millis(60),
    ));
    assert!(
        j.contains("\"ssid\":\"HomeNet\"") && j.contains("\"bssid\":\"aa:bb:cc:dd:ee:ff\""),
        "{j}"
    );
}

#[test]
fn json_includes_cpu_method_gpu_and_ifaces() {
    let calls = Arc::new(AtomicUsize::new(0));
    let c2 = calls.clone();
    let mut deps = empty();
    // 1 MB/s on wlan0 across the window
    deps.links = Box::new(move || {
        let n = c2.fetch_add(1, SeqCst) as u64;
        vec![
            link("wlan0", 1_000_000 + n * 1_000_000, 500),
            link("ccmni0", 0, 0),
        ]
    });
    deps.gpu = Box::new(|live, _| {
        assert!(!live);
        GpuSnap::Info(GpuInfo {
            name: "Mali-G57".into(),
            product_id: 0x9093,
            shader_cores: 3,
            l2_kb: 512,
            ddk: "K:r32p1-00bet4(GPL)".into(),
        })
    });
    let off = Config {
        gpu: false,
        ..cfg()
    };
    let snap = take_snapshot_with(&off, &src(), &deps, Duration::from_millis(100));
    let j = to_json(&snap);
    assert!(j.contains("\"cpu\":{\"method\":\"cpuidle\""), "{j}");
    assert!(
        j.contains("\"gpu\":{\"state\":\"static\",\"name\":\"Mali-G57\""),
        "{j}"
    );
    assert!(
        j.contains("\"name\":\"wlan0\"") && j.contains("\"name\":\"ccmni0\""),
        "{j}"
    );
    let wlan = snap.ifaces.iter().find(|i| i.name == "wlan0").unwrap();
    let bps = wlan.rx_bps.expect("two link dumps give a rate");
    // 1 MB between two dumps at least 0.1 s apart: never above 1e7; a loaded machine only
    // makes the gap longer, so the floor allows a multi-second stall
    assert!((2e5..1.2e7).contains(&bps), "1 MB over >= 0.1 s: {bps}");
    assert_eq!(wlan.tx_bps, Some(0.0));
}

#[test]
fn live_gpu_is_requested_unless_no_gpu() {
    let live = Arc::new(AtomicUsize::new(9));
    let l2 = live.clone();
    let mut deps = empty();
    deps.gpu = Box::new(move |live, _| {
        l2.store(usize::from(live), SeqCst);
        GpuSnap::Absent
    });
    take_snapshot_with(&cfg(), &src(), &deps, Duration::from_millis(30));
    assert_eq!(live.load(SeqCst), 1, "on by default");
    let c = Config {
        gpu: false,
        ..cfg()
    };
    take_snapshot_with(&c, &src(), &deps, Duration::from_millis(30));
    assert_eq!(live.load(SeqCst), 0);
}

#[test]
fn json_strings_are_cleaned() {
    let mut c = cfg();
    c.name = Some("evil\x1b[2J\u{9b}host".into());
    let snap = take_snapshot_with(&c, &src(), &empty(), Duration::from_millis(30));
    let j = to_json(&snap);
    assert!(!j.contains(['\x1b', '\u{9b}']), "{j:?}");
    assert!(j.contains("\"host\":\"evil[2Jhost\""), "{j}");
    assert!(j.starts_with('{') && j.ends_with('}') && !j.contains('\n'));
}

/// A scratch `/proc` that is removed again even when the test panics.
struct ScratchProc(std::path::PathBuf);
impl ScratchProc {
    fn new(name: &str, procs: &[(u32, &str)]) -> ScratchProc {
        let root = std::env::temp_dir().join(format!("termtop-snap-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (pid, comm) in procs {
            let d = root.join(pid.to_string());
            std::fs::create_dir_all(&d).unwrap();
            let stat = format!(
                "{pid} ({comm}) S 1 1 0 0 -1 0 0 0 0 0 5 0 0 0 20 0 1 0 100 1000000 250 0\n"
            );
            std::fs::write(d.join("stat"), stat).unwrap();
        }
        ScratchProc(root)
    }
}
impl Drop for ScratchProc {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn ssh_sessions_counts_only_sshd_session_processes() {
    let sc = ScratchProc::new(
        "ssh",
        &[
            (10, "sshd-session"),
            (11, "sshd-session"),
            (12, "sshd"), // the listener is not a session
            (13, "bash"),
        ],
    );
    let mut s = src();
    s.proc_root = sc.0.clone();
    let snap = take_snapshot_with(&cfg(), &s, &empty(), Duration::from_millis(30));
    assert_eq!(snap.ssh_sessions, 2);
    assert!(to_json(&snap).contains("\"ssh_sessions\":2"));
    assert_eq!(snap.procs.len(), 4, "the count does not shrink the list");
}

#[test]
fn json_load_follows_load_floor_like_once_and_the_tui() {
    let mut c = cfg();
    c.load_floor = Some(1.0e9); // above any real load average: everything clamps to 0
    let snap = take_snapshot_with(&c, &src(), &empty(), Duration::from_millis(30));
    assert_eq!(snap.load, Some([0.0; 3]));
}

#[test]
fn processes_are_listed_without_cmdline() {
    let snap = take_snapshot_with(&cfg(), &src(), &empty(), Duration::from_millis(60));
    assert_eq!(snap.procs.len(), 2);
    let j = to_json(&snap);
    assert!(
        j.contains("\"pid\":5320") && j.contains("\"pid\":6001"),
        "{j}"
    );
    assert!(!j.contains("cmdline"));
}

#[test]
fn processes_sort_by_cpu_then_pid_with_unknown_last() {
    let p = |pid, cpu| Proc {
        pid,
        ppid: 1,
        name: String::new(),
        state: 'S',
        cpu_pct: cpu,
        rss_kb: 0,
        threads: 1,
        start_ticks: 0,
        io_read_bps: None,
        io_write_bps: None,
    };
    let mut v = [
        p(9, None),
        p(5, Some(1.0)),
        p(7, Some(50.0)),
        p(3, Some(1.0)),
    ];
    v.sort_by(by_cpu_then_pid);
    let pids: Vec<u32> = v.iter().map(|p| p.pid).collect();
    assert_eq!(pids, [7, 3, 5, 9]);
}

#[test]
fn json_says_null_not_down_when_the_addresses_could_not_be_read() {
    let mut deps = empty();
    deps.addrs = Box::new(|| None);
    let s = take_snapshot_with(&cfg(), &src(), &deps, Duration::from_millis(10));
    let j = to_json(&s);
    assert!(j.contains("\"addresses\":null"), "{j}");
    assert!(j.contains("\"tailscale_up\":null"), "{j}");
    // read and empty is a real answer
    let s = take_snapshot_with(&cfg(), &src(), &empty(), Duration::from_millis(10));
    let j = to_json(&s);
    assert!(j.contains("\"addresses\":[]"), "{j}");
    assert!(j.contains("\"tailscale_up\":false"), "{j}");
}
