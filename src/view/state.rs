//! Everything the panels read: plain data, filled by `collect`, drawn by `panels`.

use crate::controls::Ui;
use crate::graph::Ring;
use crate::net::netlink::Addr;
use crate::net::probes::{ProbeResult, Svc};
use crate::net::wifi::Wifi;
use crate::sample::battery::Battery;
use crate::sample::cpu::CpuSnapshot;
use crate::sample::mem::MemInfo;
use crate::sample::proc::Proc;
use crate::snapshot::{GpuSnap, IfaceSnap};
use crate::sys::Disk;
use std::collections::HashMap;

/// History length: enough for the widest braille graph (2 samples per column).
pub const HIST: usize = 240;

pub struct State {
    pub color: bool,
    /// Hidden `--selftest-status`: the header becomes a machine-readable counter line.
    pub debug_header: bool,
    pub host: String,
    pub unix_now: i64,
    pub utc_offset_s: i64,
    pub uptime_s: Option<u64>,
    pub load: Option<[f64; 3]>,
    pub load_floor: f64,
    pub cpu: Option<CpuSnapshot>,
    pub cpu_hist: Ring<f32>,
    pub mem: MemInfo,
    pub mem_hist: Ring<f32>,
    pub disk: Option<Disk>,
    pub disk_path: String,
    pub battery: Option<Battery>,
    pub wifi: Option<Wifi>,
    pub addrs: Vec<Addr>,
    /// `None` until the addresses have been read.
    pub tailscale: Option<bool>,
    pub ping_on: bool,
    pub ping: Option<ProbeResult>,
    pub services: Vec<(Svc, ProbeResult)>,
    pub ifaces: Vec<IfaceSnap>,
    pub all_ifaces: bool,
    /// Receive and transmit rate history per interface name (bytes/s).
    pub net_hist: HashMap<String, (Ring<f32>, Ring<f32>)>,
    pub gpu: GpuSnap,
    /// `--gpu` was given: live counters are wanted.
    pub gpu_live: bool,
    pub gpu_hist: Ring<f32>,
    pub gpu_clients: usize,
    pub procs: Vec<Proc>,
    /// Command line of the selected process (`None` with `--no-cmdline` or when unreadable).
    pub cmdline: Option<String>,
    pub ui: Ui,
    pub ticks: u64,
    pub cols: u16,
    pub rows: u16,
}

/// Where an interface sorts in the net box's cycle (lower first); equal ranks keep their order.
fn iface_rank(name: &str) -> u8 {
    const GROUPS: [&[&str]; 3] = [
        &["wlan", "swlan", "eth"],
        &["tun", "tailscale", "wg"],
        &["rmnet", "ccmni"],
    ];
    if name == "lo" {
        return 9;
    }
    GROUPS
        .iter()
        .position(|g| g.iter().any(|p| name.starts_with(p)))
        .map_or(3, |i| i as u8)
}

impl State {
    pub fn new() -> State {
        State {
            color: true,
            debug_header: false,
            host: String::new(),
            unix_now: 0,
            utc_offset_s: 0,
            uptime_s: None,
            load: None,
            load_floor: 0.0,
            cpu: None,
            cpu_hist: Ring::new(HIST),
            mem: MemInfo::default(),
            mem_hist: Ring::new(HIST),
            disk: None,
            disk_path: "/data".into(),
            battery: None,
            wifi: None,
            addrs: Vec::new(),
            tailscale: None,
            ping_on: false,
            ping: None,
            services: Vec::new(),
            ifaces: Vec::new(),
            all_ifaces: false,
            net_hist: HashMap::new(),
            gpu: GpuSnap::Absent,
            gpu_live: false,
            gpu_hist: Ring::new(HIST),
            gpu_clients: 0,
            procs: Vec::new(),
            cmdline: None,
            ui: Ui::new(),
            ticks: 0,
            cols: 80,
            rows: 24,
        }
    }

    /// Interfaces worth listing: all of them with `--all-ifaces`, otherwise those that have
    /// ever carried a byte (the idle `ccmni*` and `dummy0` stay hidden), loopback last.
    pub fn visible_ifaces(&self) -> Vec<&IfaceSnap> {
        let mut v: Vec<&IfaceSnap> = self
            .ifaces
            .iter()
            .filter(|i| self.all_ifaces || i.rx_bytes.saturating_add(i.tx_bytes) > 0)
            .collect();
        // the box opens on the first: Wi-Fi, then VPN, then cellular, then the rest; loopback last
        v.sort_by_key(|i| iface_rank(&i.name));
        v
    }

    /// The 1-minute load as a percent of the cores' capacity, above `load_floor`; `None`
    /// without a reading. It is clamped to 0..=100: a load of 2 on 8 cores is 25%.
    pub fn load_pct(&self) -> Option<f64> {
        let cores = self.cpu.as_ref().map_or(0, |c| c.cores.len());
        let l = self.load?[0];
        (cores > 0).then(|| ((l - self.load_floor) / cores as f64 * 100.0).clamp(0.0, 100.0))
    }

    /// The interface the net box shows (`n` cycles through [`Self::visible_ifaces`]).
    pub fn selected_iface(&self) -> Option<&IfaceSnap> {
        let v = self.visible_ifaces();
        (!v.is_empty()).then(|| v[self.ui.iface_sel % v.len()])
    }

    /// Own-UID `sshd-session` processes (what is visible to this user).
    pub fn ssh_sessions(&self) -> usize {
        self.procs
            .iter()
            .filter(|p| p.name.starts_with("sshd-session"))
            .count()
    }

    pub fn core_count(&self) -> u16 {
        self.cpu
            .as_ref()
            .map_or(0, |c| c.cores.len().min(256) as u16)
    }
}

#[cfg(test)]
pub mod demo {
    //! A populated state for the panel tests.
    use super::*;
    use crate::gpu::GpuInfo;
    use crate::sample::cpu::CoreStat;
    use std::net::{IpAddr, Ipv4Addr};
    use std::time::Duration;

    pub fn core(id: usize, pct: Option<f32>, khz: u32, cluster: usize, online: bool) -> CoreStat {
        CoreStat {
            id,
            online,
            busy_pct: pct,
            cur_khz: online.then_some(khz),
            max_khz: Some(2_000_000),
            cluster,
            time_in_state: Vec::new(),
        }
    }

    pub fn gpu_info() -> GpuInfo {
        GpuInfo {
            name: "Mali-G57".into(),
            product_id: 0x9093,
            shader_cores: 3,
            l2_kb: 512,
            ddk: "K:r32p1-00bet4(GPL)".into(),
        }
    }

    pub fn proc_named(pid: u32, name: &str, cpu: Option<f32>) -> Proc {
        Proc {
            pid,
            ppid: 1,
            name: name.into(),
            state: 'S',
            cpu_pct: cpu,
            rss_kb: 51_200,
            threads: 4,
            start_ticks: 1,
            io_read_bps: Some(1024.0),
            io_write_bps: None,
        }
    }

    pub fn state() -> State {
        let mut s = State::new();
        s.color = false;
        s.host = "motonas".into();
        s.unix_now = 14 * 3600 + 2 * 60;
        s.uptime_s = Some(18 * 3600 + 120);
        s.load = Some([0.4, 0.3, 0.2]);
        let mut cores: Vec<CoreStat> = (0..6)
            .map(|i| core(i, Some(10.0 + i as f32), 1_200_000, 0, true))
            .collect();
        cores.push(core(6, Some(41.0), 2_000_000, 1, true));
        cores.push(core(7, None, 0, 1, false));
        s.cpu = Some(CpuSnapshot {
            cores,
            total_pct: Some(12.0),
            method: "cpuidle",
        });
        s.mem = MemInfo {
            total_kb: 5_767_168,
            avail_kb: 2_500_000,
            swap_total_kb: 2_097_152,
            swap_free_kb: 1_990_000,
        };
        s.disk = Some(Disk {
            total: 116_000_000_000,
            used: 41_000_000_000,
            avail: 75_000_000_000,
        });
        s.battery = Some(Battery {
            pct: Some(87),
            status: "DISCHARGING".into(),
            temp_c: Some(23.4),
            voltage_mv: Some(4100),
            current_ua: Some(-54_300),
            watts: Some(0.22),
            eta_s: Some(7200),
            charging: false,
            plugged: Some(false),
        });
        s.wifi = Some(Wifi {
            rssi_dbm: Some(-52),
            link_mbps: Some(866),
            band: Some("5G"),
            ssid: None,
            bssid: None,
        });
        s.tailscale = Some(true);
        s.addrs = vec![Addr {
            iface: "wlan0".into(),
            ip: IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20)),
            prefix: 24,
        }];
        s.ping_on = true;
        s.ping = Some(ProbeResult::Ok(Duration::from_millis(12)));
        s.services = vec![
            (
                Svc {
                    name: "sshd".into(),
                    port: 8022,
                },
                ProbeResult::Ok(Duration::from_millis(1)),
            ),
            (
                Svc {
                    name: "ntfy".into(),
                    port: 8095,
                },
                ProbeResult::Refused,
            ),
        ];
        s.ifaces = vec![
            IfaceSnap {
                name: "wlan0".into(),
                up: true,
                rx_bytes: 3_328_599_654,
                tx_bytes: 209_715_200,
                rx_bps: Some(1_258_291.0),
                tx_bps: Some(81_920.0),
            },
            IfaceSnap {
                name: "ccmni0".into(),
                up: true,
                rx_bytes: 0,
                tx_bytes: 0,
                rx_bps: Some(0.0),
                tx_bps: Some(0.0),
            },
        ];
        s.gpu = GpuSnap::Info(gpu_info());
        s.procs = vec![
            proc_named(100, "termtop", Some(1.5)),
            proc_named(200, "sshd-session", Some(0.1)),
            proc_named(300, "sshd-session", Some(0.0)),
            proc_named(400, "bash", None),
        ];
        s.ui.table.update(&s.procs);
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn iface(name: &str, bytes: u64) -> IfaceSnap {
        IfaceSnap {
            name: name.into(),
            up: true,
            rx_bytes: bytes,
            tx_bytes: 0,
            rx_bps: None,
            tx_bps: None,
        }
    }

    #[test]
    fn load_is_a_percent_of_the_cores_above_the_floor() {
        let mut st = demo::state(); // 8 cores
        st.load_floor = 15.0;
        st.load = Some([15.0, 0.0, 0.0]);
        assert_eq!(st.load_pct(), Some(0.0), "idle MediaTek");
        st.load = Some([19.0, 0.0, 0.0]);
        assert_eq!(st.load_pct(), Some(50.0), "4 of 8 cores busy");
        st.load = Some([40.0, 0.0, 0.0]);
        assert_eq!(st.load_pct(), Some(100.0), "clamped");
        st.load = Some([10.0, 0.0, 0.0]);
        assert_eq!(st.load_pct(), Some(0.0), "below the floor clamps at 0");
        st.load_floor = 0.0;
        st.load = Some([2.0, 0.0, 0.0]);
        assert_eq!(st.load_pct(), Some(25.0), "no floor: 2 runnable on 8 cores");
        st.load = None;
        assert_eq!(st.load_pct(), None);
    }

    #[test]
    fn the_net_box_opens_on_wifi_then_vpn_then_cellular_with_loopback_last() {
        let mut st = State::new();
        st.ifaces = vec![
            iface("lo", 5),
            iface("dummy0", 5),
            iface("rmnet_data1", 7),
            iface("tun0", 50),
            iface("wlan0", 100),
            iface("ccmni0", 0), // never carried a byte: hidden
        ];
        let names: Vec<&str> = st
            .visible_ifaces()
            .iter()
            .map(|i| i.name.as_str())
            .collect();
        assert_eq!(names, ["wlan0", "tun0", "rmnet_data1", "dummy0", "lo"]);
        assert_eq!(st.selected_iface().unwrap().name, "wlan0");
        st.ifaces = vec![iface("lo", 5)];
        assert_eq!(
            st.selected_iface().unwrap().name,
            "lo",
            "lo alone is still shown"
        );
    }

    #[test]
    fn load_has_no_percentage_until_the_cores_are_known() {
        let mut st = State::new();
        st.load = Some([2.0, 2.0, 2.0]);
        assert_eq!(st.load_pct(), None);
    }
}
