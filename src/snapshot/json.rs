//! `--json` output. Strings are `clean()`ed and then escaped; unavailable values are `null`,
//! never `0`. No command line is ever included; SSID and BSSID only with `--wifi-details`.

use super::{GpuSnap, Snapshot};
use crate::json::JsonOut;
use crate::net::probes::ProbeResult;
use crate::view::text::clean;

fn s(j: &mut JsonOut, v: &str) {
    j.str(&clean(v));
}

fn num(j: &mut JsonOut, v: Option<f64>) {
    match v {
        Some(v) => j.num(v),
        None => j.null(),
    }
}

fn int<T: Into<i64>>(j: &mut JsonOut, v: Option<T>) {
    match v {
        Some(v) => j.int(v.into()),
        None => j.null(),
    }
}

fn kv_num(j: &mut JsonOut, k: &str, v: Option<f64>) {
    j.key(k);
    num(j, v);
}

fn kv_int<T: Into<i64>>(j: &mut JsonOut, k: &str, v: Option<T>) {
    j.key(k);
    int(j, v);
}

fn kv_str(j: &mut JsonOut, k: &str, v: &str) {
    j.key(k);
    s(j, v);
}

fn probe_state(r: ProbeResult) -> (&'static str, Option<f64>) {
    match r {
        ProbeResult::Ok(d) => ("up", Some(d.as_secs_f64() * 1000.0)),
        ProbeResult::Refused => ("refused", None),
        ProbeResult::Timeout => ("timeout", None),
    }
}

fn cpu(j: &mut JsonOut, sn: &Snapshot) {
    j.key("cpu");
    j.obj_start();
    kv_str(j, "method", sn.cpu.method);
    kv_num(j, "total_pct", sn.cpu.total_pct.map(f64::from));
    j.key("cores");
    j.arr_start();
    for c in &sn.cpu.cores {
        j.obj_start();
        kv_int(j, "id", Some(c.id as i64));
        j.key("online");
        j.bool(c.online);
        kv_num(j, "busy_pct", c.busy_pct.map(f64::from));
        kv_int(j, "cur_khz", c.cur_khz);
        kv_int(j, "max_khz", c.max_khz);
        kv_int(j, "cluster", Some(c.cluster as i64));
        j.obj_end();
    }
    j.arr_end();
    j.obj_end();
}

fn memory(j: &mut JsonOut, sn: &Snapshot) {
    let m = &sn.mem;
    j.key("mem");
    if m.total_kb == 0 {
        j.null();
    } else {
        j.obj_start();
        kv_int(j, "total_kb", Some(m.total_kb as i64));
        kv_int(j, "used_kb", Some(m.used_kb() as i64));
        kv_int(j, "avail_kb", Some(m.avail_kb as i64));
        j.obj_end();
    }
    j.key("swap");
    if m.total_kb == 0 {
        j.null();
    } else {
        j.obj_start();
        kv_int(j, "total_kb", Some(m.swap_total_kb as i64));
        kv_int(j, "used_kb", Some(m.swap_used_kb() as i64));
        j.obj_end();
    }
    j.key("disk");
    match sn.disk {
        Some(d) => {
            j.obj_start();
            kv_int(j, "total_bytes", Some(d.total as i64));
            kv_int(j, "used_bytes", Some(d.used as i64));
            kv_int(j, "avail_bytes", Some(d.avail as i64));
            j.obj_end();
        }
        None => j.null(),
    }
}

fn battery(j: &mut JsonOut, sn: &Snapshot) {
    j.key("battery");
    let Some(b) = &sn.battery else {
        return j.null();
    };
    j.obj_start();
    kv_int(j, "percentage", b.pct);
    kv_str(j, "status", &b.status);
    kv_num(j, "temp_c", b.temp_c.map(f64::from));
    kv_int(j, "voltage_mv", b.voltage_mv);
    kv_int(j, "current_ua", b.current_ua);
    kv_num(j, "watts", b.watts.map(f64::from));
    kv_int(j, "eta_s", b.eta_s.map(|v| v as i64));
    j.obj_end();
}

fn net(j: &mut JsonOut, sn: &Snapshot) {
    j.key("net");
    j.obj_start();
    j.key("addresses");
    match &sn.addrs {
        Some(addrs) => {
            j.arr_start();
            for a in addrs {
                j.obj_start();
                kv_str(j, "iface", &a.iface);
                kv_str(j, "ip", &a.ip.to_string());
                kv_int(j, "prefix", Some(i64::from(a.prefix)));
                j.obj_end();
            }
            j.arr_end();
        }
        None => j.null(),
    }
    j.key("tailscale_up");
    match sn.tailscale_up {
        Some(up) => j.bool(up),
        None => j.null(),
    }
    j.key("wifi");
    match &sn.wifi {
        Some(w) => {
            j.obj_start();
            kv_int(j, "rssi_dbm", w.rssi_dbm);
            kv_int(j, "link_mbps", w.link_mbps);
            j.key("band");
            match w.band {
                Some(b) => s(j, b),
                None => j.null(),
            }
            if sn.wifi_details {
                for (k, v) in [("ssid", &w.ssid), ("bssid", &w.bssid)] {
                    j.key(k);
                    match v {
                        Some(v) => s(j, v),
                        None => j.null(),
                    }
                }
            }
            j.obj_end();
        }
        None => j.null(),
    }
    let ping = sn.ping.map(probe_state);
    kv_num(j, "ping_ms", ping.and_then(|p| p.1));
    j.key("ping_state");
    match ping {
        Some((st, _)) => s(j, st),
        None => j.null(),
    }
    kv_int(j, "ssh_sessions", Some(sn.ssh_sessions as i64));
    j.key("ifaces");
    j.arr_start();
    for i in &sn.ifaces {
        j.obj_start();
        kv_str(j, "name", &i.name);
        j.key("up");
        j.bool(i.up);
        kv_int(j, "rx_bytes", Some(i.rx_bytes as i64));
        kv_int(j, "tx_bytes", Some(i.tx_bytes as i64));
        kv_num(j, "rx_bps", i.rx_bps);
        kv_num(j, "tx_bps", i.tx_bps);
        j.obj_end();
    }
    j.arr_end();
    j.obj_end();
}

fn services(j: &mut JsonOut, sn: &Snapshot) {
    j.key("services");
    j.arr_start();
    for (svc, r) in &sn.services {
        let (st, ms) = probe_state(*r);
        j.obj_start();
        kv_str(j, "name", &svc.name);
        kv_int(j, "port", Some(i64::from(svc.port)));
        kv_str(j, "state", st);
        kv_num(j, "ms", ms);
        j.obj_end();
    }
    j.arr_end();
}

fn gpu(j: &mut JsonOut, g: &GpuSnap) {
    j.key("gpu");
    j.obj_start();
    let (state, info, sample, detail) = match g {
        GpuSnap::Absent => ("absent", None, None, None),
        GpuSnap::Unsupported(w) => ("unsupported", None, None, Some(w.as_str())),
        GpuSnap::Info(i) => ("static", Some(i), None, None),
        GpuSnap::Live { info, sample } => ("live", Some(info), sample.as_ref(), None),
        GpuSnap::Error(e) => ("error", None, None, Some(e.as_str())),
    };
    kv_str(j, "state", state);
    j.key("name");
    match info {
        Some(i) => s(j, &i.name),
        None => j.null(),
    }
    j.key("driver");
    match info {
        Some(i) => s(j, &i.ddk),
        None => j.null(),
    }
    kv_int(j, "shader_cores", info.map(|i| i.shader_cores));
    kv_int(j, "l2_kb", info.map(|i| i.l2_kb));
    kv_num(
        j,
        "util_pct",
        sample.and_then(|x| x.util_pct).map(f64::from),
    );
    kv_num(j, "eff_mhz", sample.and_then(|x| x.eff_mhz).map(f64::from));
    j.key("detail");
    match detail {
        Some(d) => s(j, d),
        None => j.null(),
    }
    j.obj_end();
}

fn procs(j: &mut JsonOut, sn: &Snapshot) {
    j.key("procs");
    j.arr_start();
    for p in &sn.procs {
        j.obj_start();
        kv_int(j, "pid", Some(i64::from(p.pid)));
        kv_int(j, "ppid", Some(i64::from(p.ppid)));
        kv_str(j, "name", &p.name);
        kv_str(j, "state", &p.state.to_string());
        kv_num(j, "cpu_pct", p.cpu_pct.map(f64::from));
        kv_int(j, "rss_kb", Some(p.rss_kb as i64));
        kv_int(j, "threads", Some(i64::from(p.threads)));
        kv_num(j, "io_read_bps", p.io_read_bps);
        kv_num(j, "io_write_bps", p.io_write_bps);
        j.obj_end();
    }
    j.arr_end();
}

/// One JSON object followed by a newline-free string; the caller adds the newline.
pub fn to_json(sn: &Snapshot) -> String {
    let mut j = JsonOut::new();
    j.obj_start();
    kv_int(&mut j, "time", Some(sn.time_unix));
    kv_str(&mut j, "host", &sn.host);
    kv_int(&mut j, "uptime_s", sn.uptime_s.map(|v| v as i64));
    j.key("load");
    match sn.load {
        Some(l) => {
            j.arr_start();
            l.iter().for_each(|&v| j.num(v));
            j.arr_end();
        }
        None => j.null(),
    }
    cpu(&mut j, sn);
    memory(&mut j, sn);
    battery(&mut j, sn);
    net(&mut j, sn);
    services(&mut j, sn);
    gpu(&mut j, &sn.gpu);
    procs(&mut j, sn);
    j.obj_end();
    j.finish()
}
