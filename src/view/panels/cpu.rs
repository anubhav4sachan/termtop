//! CPU box: one bar per core, then a summary line (total, load, per-cluster clock).

use super::{bar, fit, heat, paint};
use crate::graph::sparkline;
use crate::sample::cpu::CoreStat;
use crate::view::state::State;
use crate::view::text::{pad, visible_width};

fn ghz(khz: u32) -> String {
    if khz >= 1_000_000 {
        format!("{:.1}G", f64::from(khz) / 1e6)
    } else {
        format!("{}M", khz / 1000)
    }
}

fn pct_text(c: &CoreStat, tilde: bool) -> String {
    match (c.online, c.busy_pct) {
        (false, _) => "n/a".into(),
        (true, None) => "?".into(),
        (true, Some(p)) => format!("{}{p:.0}%", if tilde { "~" } else { "" }),
    }
}

/// `c3 ███▍      ~41%  1.2G`, shortened to `cw` columns by dropping the clock, then the bar.
fn core_cell(st: &State, c: &CoreStat, tilde: bool, cw: usize) -> String {
    let label = format!("c{:<2}", c.id);
    let pct = format!("{:>5}", pct_text(c, tilde));
    let freq = c
        .cur_khz
        .filter(|_| c.online)
        .map_or("     ".into(), |k| format!("{:>5}", ghz(k)));
    let fixed = label.len() + 1 + pct.len() + 1 + freq.len();
    let (with_freq, bw) = if cw >= fixed + 6 {
        (true, (cw - fixed - 1).min(24))
    } else {
        (
            false,
            cw.saturating_sub(label.len() + 1 + pct.len() + 1).min(24),
        )
    };
    let colored = match c.busy_pct.filter(|_| c.online) {
        Some(p) => paint(st.color, heat(p), &pct),
        None => pct,
    };
    let b = bar(st, c.busy_pct.filter(|_| c.online).unwrap_or(0.0), bw);
    let mut s = format!("{label} {b} {colored}");
    if with_freq {
        s += &format!(" {freq}");
    }
    s
}

/// Mean clock of the online cores of each cluster, slowest cluster first: `little 1.2G  big 2.0G`.
fn clusters(cores: &[CoreStat]) -> String {
    let mut ids: Vec<usize> = cores.iter().map(|c| c.cluster).collect();
    ids.sort_unstable();
    ids.dedup();
    let names: Vec<String> = ids
        .iter()
        .enumerate()
        .map(|(rank, &id)| {
            let khz: Vec<u32> = cores
                .iter()
                .filter(|c| c.cluster == id && c.online)
                .filter_map(|c| c.cur_khz)
                .collect();
            let name = match (ids.len(), rank) {
                (2, 0) => "little".to_string(),
                (2, 1) => "big".to_string(),
                (1, _) => "clock".to_string(),
                _ => format!("cl{id}"),
            };
            match khz.len() {
                0 => format!("{name} n/a"),
                n => format!(
                    "{name} {}",
                    ghz((khz.iter().map(|&k| u64::from(k)).sum::<u64>() / n as u64) as u32)
                ),
            }
        })
        .collect();
    names.join("  ")
}

pub fn cpu_panel(st: &State, w: usize, h: usize) -> Vec<String> {
    let Some(cpu) = &st.cpu else {
        return fit(vec!["cpu n/a".into()], w, h);
    };
    let tilde = cpu.method == "cpuidle";
    let n = cpu.cores.len();
    // the layout gives one core per line when it has the room, otherwise two
    let single = h > n;
    let per_line = if single { 1 } else { 2 };
    let cw = if single { w } else { w / 2 };
    let mut lines: Vec<String> = Vec::new();
    if h >= 2 {
        for chunk in cpu.cores.chunks(per_line).take(h - 1) {
            let cells: Vec<String> = chunk.iter().map(|c| core_cell(st, c, tilde, cw)).collect();
            let mut line = String::new();
            for (i, cell) in cells.iter().enumerate() {
                line += &if i + 1 < cells.len() {
                    pad(cell, cw)
                } else {
                    cell.clone()
                };
            }
            lines.push(line);
        }
    }
    let total = cpu.total_pct.map_or("?".to_string(), |p| {
        format!("{}{p:.0}%", if tilde { "~" } else { "" })
    });
    let load = st.load.map_or(String::new(), |l| {
        format!("  load {:.1}", (l[0] - st.load_floor).max(0.0))
    });
    let mut summary = format!("{total} total{load}  {}", clusters(&cpu.cores));
    if tilde && visible_width(&summary) + 14 <= w {
        summary += "  (cpuidle est.)";
    }
    if single && w >= 60 {
        let room = w.saturating_sub(visible_width(&summary) + 2).min(24);
        if room >= 6 {
            let hist: Vec<f32> = st.cpu_hist.iter().copied().collect();
            summary += &format!("  {}", sparkline(&hist, room, 100.0));
        }
    }
    while lines.len() + 1 < h {
        lines.push(String::new());
    }
    lines.push(summary);
    fit(lines, w, h)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::state::demo;

    #[test]
    fn cpu_panel_shows_tilde_label_and_per_core_rows() {
        let st = demo::state();
        let l = cpu_panel(&st, 80, 9); // 8 cores + summary: one per line
        assert_eq!(l.len(), 9);
        assert!(l[0].starts_with("c0"), "{:?}", l[0]);
        assert!(
            l[0].contains("~10%"),
            "approximate values carry ~: {:?}",
            l[0]
        );
        assert!(l[6].contains("~41%") && l[6].contains("2.0G"), "{:?}", l[6]);
        let last = l.last().unwrap();
        assert!(
            last.contains("~12% total") && last.contains("load 0.4"),
            "{last:?}"
        );
        assert!(
            last.contains("little 1.2G") && last.contains("big 2.0G"),
            "{last:?}"
        );
    }

    #[test]
    fn proc_stat_method_has_no_tilde() {
        let mut st = demo::state();
        st.cpu.as_mut().unwrap().method = "proc_stat";
        assert!(cpu_panel(&st, 80, 9).iter().all(|l| !l.contains('~')));
    }

    #[test]
    fn cpu_panel_offline_core_shows_na() {
        let st = demo::state();
        let l = cpu_panel(&st, 80, 9);
        assert!(l[7].starts_with("c7") && l[7].contains("n/a"), "{:?}", l[7]);
        let mut st = demo::state();
        st.cpu.as_mut().unwrap().cores[1].busy_pct = None;
        assert!(cpu_panel(&st, 80, 9)[1].contains('?'));
    }

    #[test]
    fn two_cores_per_line_when_short() {
        let st = demo::state();
        let l = cpu_panel(&st, 80, 5); // 4 core lines + summary
        assert!(l[0].contains("c0") && l[0].contains("c1"), "{:?}", l[0]);
        assert!(l[3].contains("c6") && l[3].contains("c7"), "{:?}", l[3]);
    }

    #[test]
    fn one_line_shows_only_the_summary() {
        let l = cpu_panel(&demo::state(), 60, 1);
        assert_eq!(l.len(), 1);
        assert!(l[0].contains("total"), "{l:?}");
    }

    #[test]
    fn a_single_cluster_is_just_the_clock() {
        let mut st = demo::state();
        for c in &mut st.cpu.as_mut().unwrap().cores {
            c.cluster = 0;
            c.cur_khz = c.online.then_some(1_500_000);
        }
        let last = cpu_panel(&st, 80, 9).pop().unwrap();
        assert!(
            last.contains("clock 1.5G") && !last.contains("cl0"),
            "{last:?}"
        );
    }

    #[test]
    fn no_data_is_na() {
        let mut st = demo::state();
        st.cpu = None;
        assert_eq!(cpu_panel(&st, 30, 3), vec!["cpu n/a", "", ""]);
    }
}
