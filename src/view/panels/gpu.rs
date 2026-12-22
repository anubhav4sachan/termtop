//! GPU box: static facts always, live counters unless switched off with `--no-gpu`.

use super::{fit, heat, paint};
use crate::gpu::GpuInfo;
use crate::graph::sparkline;
use crate::snapshot::GpuSnap;
use crate::view::state::State;
use crate::view::text::{clean, visible_width};

/// `r32p1` out of `K:r32p1-00bet4(GPL)`.
fn driver(ddk: &str) -> String {
    let d = ddk.strip_prefix("K:").unwrap_or(ddk);
    clean(d.split(['-', '(']).next().unwrap_or(d))
}

fn facts(i: &GpuInfo) -> String {
    format!(
        "{} · {} cores · {}K L2",
        driver(&i.ddk),
        i.shader_cores,
        i.l2_kb
    )
}

pub fn gpu_panel(st: &State, w: usize, h: usize) -> Vec<String> {
    let lines = match &st.gpu {
        GpuSnap::Absent => vec!["GPU n/a (no Mali device)".to_string()],
        GpuSnap::Unsupported(why) => vec!["GPU driver not supported".to_string(), clean(why)],
        GpuSnap::Error(e) => vec![format!("GPU: {}", clean(e))],
        GpuSnap::Info(i) => vec![
            format!("{}  {}", clean(&i.name), facts(i)),
            if st.gpu_live {
                "waiting for the first counter sample".to_string()
            } else {
                "live counters off (--no-gpu)".to_string()
            },
        ],
        GpuSnap::Live { info, sample } => {
            let util = sample.as_ref().and_then(|s| s.util_pct);
            let eff = sample.as_ref().and_then(|s| s.eff_mhz);
            let mut first = match util {
                // an estimate (the real maximum clock is not readable), hence the `~`
                Some(u) => format!(
                    "util {}",
                    paint(st.color, heat(u), &format!("{:>4}", format!("~{u:.0}%")))
                ),
                None => "util  n/a".to_string(),
            };
            if let Some(e) = eff {
                let peak = sample.as_ref().map_or(0.0, |s| s.peak_mhz);
                first += &format!("  {e:.0}/{peak:.0}MHz (eff/peak)");
            }
            let room = w.saturating_sub(visible_width(&first) + 2).min(30);
            if room >= 6 {
                let hist: Vec<f32> = st.gpu_hist.iter().copied().collect();
                first += &format!("  {}", sparkline(&hist, room, 100.0));
            }
            let clients = match st.gpu_clients {
                0 => String::new(),
                n => format!("  · {n} client{}", if n == 1 { "" } else { "s" }),
            };
            vec![first, format!("{}{clients}", facts(info))]
        }
    };
    fit(lines, w, h)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::GpuSample;
    use crate::view::state::demo;

    #[test]
    fn gpu_panel_absent_shows_na() {
        let mut st = demo::state();
        st.gpu = GpuSnap::Absent;
        assert!(gpu_panel(&st, 60, 2)[0].contains("n/a"));
    }

    #[test]
    fn gpu_panel_static_block_without_gpu_flag() {
        let st = demo::state();
        let l = gpu_panel(&st, 70, 2);
        assert!(
            l[0].contains("Mali-G57")
                && l[0].contains("r32p1")
                && l[0].contains("3 cores")
                && l[0].contains("512K L2"),
            "{l:?}"
        );
        assert!(l[1].contains("--no-gpu"), "{l:?}");
        assert!(
            !l.iter().any(|x| x.contains("util")),
            "no counters when switched off: {l:?}"
        );
    }

    #[test]
    fn gpu_panel_live_block_with_flag() {
        let mut st = demo::state();
        st.gpu_live = true;
        st.gpu_clients = 2;
        st.gpu = GpuSnap::Live {
            info: demo::gpu_info(),
            sample: Some(GpuSample {
                ts_ns: 1,
                util_pct: Some(42.0),
                eff_mhz: Some(400.0),
                peak_mhz: 940.0,
                raw_blocks: vec![],
            }),
        };
        for v in [10.0, 20.0, 42.0] {
            st.gpu_hist.push(v);
        }
        let l = gpu_panel(&st, 80, 2);
        assert!(
            l[0].contains("util ~42%") && l[0].contains("400/940MHz (eff/peak)"),
            "{l:?}"
        );
        assert!(
            l[1].contains("r32p1") && l[1].contains("2 clients"),
            "{l:?}"
        );
        // before the first interval there is no number, never a 0
        st.gpu = GpuSnap::Live {
            info: demo::gpu_info(),
            sample: None,
        };
        assert!(gpu_panel(&st, 80, 2)[0].contains("util  n/a"));
    }

    #[test]
    fn unsupported_and_error_say_why_cleaned() {
        let mut st = demo::state();
        st.gpu = GpuSnap::Unsupported("K:r99p9\x1b[2J".into());
        let l = gpu_panel(&st, 60, 2);
        assert!(
            l[1].contains("K:r99p9[2J") && !l[1].contains('\x1b'),
            "{l:?}"
        );
        st.gpu = GpuSnap::Error("counters unavailable (errno 22)".into());
        assert!(gpu_panel(&st, 60, 2)[0].contains("errno 22"));
    }

    #[test]
    fn the_utilisation_history_appears_once_six_columns_are_free() {
        let mut st = demo::state();
        st.gpu_live = true;
        st.gpu = GpuSnap::Live {
            info: match demo::state().gpu {
                GpuSnap::Info(i) => i,
                _ => panic!("demo has a static GPU"),
            },
            sample: None,
        };
        st.gpu_hist.push(50.0);
        let first = |w| gpu_panel(&st, w, 2).remove(0);
        let text = "util  n/a";
        let spark = |c| ('▁'..='█').contains(&c);
        assert!(!first(text.len() + 2 + 5).contains(spark));
        assert!(first(text.len() + 2 + 6).contains(spark));
    }
}
