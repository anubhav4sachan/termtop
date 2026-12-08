//! The `--once` summary: the same five lines the bash `status` function printed.

use super::fmt;
use super::text::clean;
use crate::sample::battery::Battery;
use crate::sample::mem::MemInfo;
use crate::sys::Disk;

/// Everything `--once` shows. Built by `snapshot::take_once`; plain data so it is testable.
pub struct OnceData {
    pub name: String,
    pub battery: Option<Battery>,
    pub load: Option<[f64; 3]>,
    pub load_floor: f64,
    pub cores: usize,
    pub mem: MemInfo,
    /// `(total, available)` bytes.
    pub disk: Option<Disk>,
    pub uptime_s: Option<u64>,
}

fn gib(kb: u64) -> f64 {
    kb as f64 / 1_048_576.0
}

fn power(b: Option<&Battery>) -> String {
    match b.and_then(|b| Some((b.pct?, b))) {
        Some((pct, b)) => {
            let temp = b.temp_c.map_or(String::new(), |t| format!(" | {t:.1}°C"));
            format!("{pct}% ({}){temp}", clean(&b.status))
        }
        None => "unavailable (timeout)".into(),
    }
}

fn load(d: &OnceData) -> String {
    let Some(l) = d.load else {
        return "n/a".into();
    };
    let f = |v: f64| (v - d.load_floor).max(0.0);
    format!(
        "{:.2} (1m avg), {:.2} (5m avg), {:.2} (15m avg) / {} cores",
        f(l[0]),
        f(l[1]),
        f(l[2]),
        d.cores
    )
}

fn memory(m: &MemInfo) -> String {
    if m.total_kb == 0 {
        return "n/a".into();
    }
    format!(
        "{:.1}/{:.1} GiB avail (Swap: {:.1}/{:.1} GiB used)",
        gib(m.avail_kb),
        gib(m.total_kb),
        gib(m.swap_used_kb()),
        gib(m.swap_total_kb)
    )
}

fn storage(disk: Option<Disk>) -> String {
    match disk {
        Some(d) if d.total > 0 => format!(
            "{} / {} used ({} free)",
            fmt::bytes(d.used),
            fmt::bytes(d.total),
            fmt::bytes(d.avail)
        ),
        _ => "n/a".into(),
    }
}

/// Banner and five labelled lines, framed by blank lines like the bash function. No Wi-Fi line.
pub fn once_text(d: &OnceData) -> String {
    let up = d.uptime_s.map_or("n/a".into(), fmt::uptime_long);
    format!(
        "\n--- {} Status ---\nPower   : {}\nCPU Load: {}\nMemory  : {}\nStorage : {}\nUptime  : {up}\n\n",
        clean(&d.name),
        power(d.battery.as_ref()),
        load(d),
        memory(&d.mem),
        storage(d.disk),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn battery() -> Battery {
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

    fn data() -> OnceData {
        OnceData {
            name: "motonas".into(),
            battery: Some(battery()),
            load: Some([15.27, 15.12, 15.05]),
            load_floor: 15.0,
            cores: 8,
            mem: MemInfo {
                total_kb: 5_767_168,
                avail_kb: 3_984_588,
                swap_total_kb: 4_299_161,
                swap_free_kb: 3_565_158,
            },
            disk: Some(Disk {
                total: 111_669_149_696,
                used: 16_106_127_360,
                avail: 95_563_022_336,
            }),
            uptime_s: Some(23 * 3600 + 45 * 60 + 7),
        }
    }

    #[test]
    fn once_text_is_5_lines() {
        let t = once_text(&data());
        assert_eq!(
            t,
            "\n--- motonas Status ---\n\
             Power   : 72% (DISCHARGING) | 23.4°C\n\
             CPU Load: 0.27 (1m avg), 0.12 (5m avg), 0.05 (15m avg) / 8 cores\n\
             Memory  : 3.8/5.5 GiB avail (Swap: 0.7/4.1 GiB used)\n\
             Storage : 15G / 104G used (89G free)\n\
             Uptime  : 23 hrs 45 mins\n\n"
        );
        let labels = ["Power", "CPU Load", "Memory", "Storage", "Uptime"];
        assert_eq!(
            t.lines()
                .filter(|l| labels.iter().any(|k| l.starts_with(k)))
                .count(),
            5
        );
        assert!(!t.to_lowercase().contains("wifi"));
    }

    #[test]
    fn unavailable_things_say_so_never_zero() {
        let d = OnceData {
            battery: None,
            load: None,
            mem: MemInfo::default(),
            disk: None,
            uptime_s: None,
            ..data()
        };
        let t = once_text(&d);
        assert!(t.contains("Power   : unavailable (timeout)"), "{t}");
        for l in [
            "CPU Load: n/a",
            "Memory  : n/a",
            "Storage : n/a",
            "Uptime  : n/a",
        ] {
            assert!(t.contains(l), "{l}\n{t}");
        }
        let no_pct = Battery {
            pct: None,
            ..battery()
        };
        assert!(once_text(&OnceData {
            battery: Some(no_pct),
            ..data()
        })
        .contains("unavailable"));
    }

    #[test]
    fn load_floor_never_goes_negative() {
        let d = OnceData {
            load: Some([1.0, 20.0, 15.0]),
            ..data()
        };
        assert!(once_text(&d).contains("0.00 (1m avg), 5.00 (5m avg), 0.00 (15m avg)"));
    }

    #[test]
    fn once_text_cleans_hostile_name() {
        let mut d = data();
        d.name = "evil\x1b]0;pwn\x07host\u{9b}31m".into();
        d.battery = Some(Battery {
            status: "OK\x1b[2J".into(),
            ..battery()
        });
        let t = once_text(&d);
        assert!(!t.contains(['\x1b', '\x07', '\u{9b}']), "{t:?}");
        assert!(t.contains("evil]0;pwnhost31m"), "{t:?}");
    }
}
