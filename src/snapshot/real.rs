//! The production [`Deps`]: the same commands and netlink calls the sensors threads use.

use super::{Deps, GpuSnap, Probed};
use crate::cli::Config;
use crate::gpu::{self, GpuOpen};
use crate::net::netlink::{parse_links, DumpKind};
use crate::net::probes::probe_tcp;
use crate::net::sensors::{read_addrs, read_services, run_parse, SensorCfg};
use crate::net::wifi::parse_wifi;
use crate::netlink_sys::netlink_dump;
use crate::sample::battery::{parse_battery, EtaState};
use std::time::Duration;

impl Deps {
    pub fn real(cfg: &Config) -> Deps {
        let (b, w, a, p) = (
            SensorCfg::from_config(cfg),
            SensorCfg::from_config(cfg),
            SensorCfg::from_config(cfg),
            SensorCfg::from_config(cfg),
        );
        Deps {
            battery: Box::new(move || {
                run_parse(&b.battery_cmd, b.cmd_timeout, |s| {
                    parse_battery(s).map(|raw| EtaState::default().update(&raw))
                })
            }),
            wifi: Box::new(move || run_parse(&w.wifi_cmd, w.cmd_timeout, parse_wifi)),
            links: Box::new(|| {
                netlink_dump(DumpKind::Links)
                    .map(|b| parse_links(&b))
                    .unwrap_or_default()
            }),
            addrs: Box::new(move || read_addrs(&a).unwrap_or_default()),
            probes: Box::new(move || Probed {
                services: read_services(&p),
                ping: p.ping.map(|addr| probe_tcp(addr, p.probe_timeout)),
            }),
            gpu: Box::new(real_gpu),
        }
    }
}

/// Opens the GPU for this process only. Static info always; with `--gpu` two counter dumps
/// `window` apart give a utilisation number.
fn real_gpu(live: bool, window: Duration) -> GpuSnap {
    match gpu::open() {
        GpuOpen::Absent => GpuSnap::Absent,
        GpuOpen::Unsupported(why) => GpuSnap::Unsupported(why),
        GpuOpen::Ready(mut g) => {
            let info = g.info().clone();
            if !live {
                return GpuSnap::Info(info);
            }
            let run = |g: &mut gpu::Gpu| -> std::io::Result<gpu::GpuSample> {
                g.start_counters()?;
                g.sample()?;
                std::thread::sleep(window);
                g.sample()
            };
            let result = run(&mut g);
            g.stop_counters();
            match result {
                Ok(sample) => GpuSnap::Live {
                    info,
                    sample: Some(sample),
                },
                Err(e) => GpuSnap::Error(match e.raw_os_error() {
                    Some(n) => format!("counters unavailable (errno {n})"),
                    None => format!("counters unavailable ({})", e.kind()),
                }),
            }
        }
    }
}
