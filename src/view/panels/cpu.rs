//! CPU box: one bar per core, then a summary line (total, load, per-cluster clock).

use super::{bar, fit, fit_hints, heat, paint};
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

/// The core that carries its cluster's clock: the first online one that reports it. A cluster
/// shares one clock, so showing it on every core would repeat the same number.
fn clock_core(cores: &[CoreStat], cluster: usize) -> Option<&CoreStat> {
    cores
        .iter()
        .find(|c| c.cluster == cluster && c.online && c.cur_khz.is_some())
}

/// `c3 ███▍      ~41%  1.2G/2.0G`, shortened to `cw` columns: the maximum clock goes first,
/// then the current one, then the bar. `lead` is the cluster's clock core: only that core's
/// row shows the clock, the others keep the same blank space so the bars line up.
fn core_cell(st: &State, c: &CoreStat, lead: Option<&CoreStat>, tilde: bool, cw: usize) -> String {
    let label = format!("c{:<2}", c.id);
    let pct = format!("{:>5}", pct_text(c, tilde));
    let src = lead.unwrap_or(c);
    let cur = src.cur_khz.filter(|_| src.online);
    let cur_only = cur.map_or("     ".into(), |k| format!("{:>5}", ghz(k)));
    let both = match (cur, src.max_khz) {
        (Some(k), Some(m)) => format!("{:>9}", format!("{}/{}", ghz(k), ghz(m))),
        _ => cur_only.clone(),
    };
    let head = label.len() + 1 + pct.len() + 1;
    let freq = [both, cur_only]
        .into_iter()
        .find(|f| cw >= head + f.len() + 6);
    let (with_freq, bw) = match &freq {
        Some(f) => (true, (cw - head - f.len() - 1).min(24)),
        None => (false, cw.saturating_sub(head).min(24)),
    };
    let colored = match c.busy_pct.filter(|_| c.online) {
        Some(p) => paint(st.color, heat(p), &pct),
        None => pct,
    };
    let b = bar(st, c.busy_pct.filter(|_| c.online).unwrap_or(0.0), bw);
    let mut s = format!("{label} {b} {colored}");
    if let (true, Some(f)) = (with_freq, freq) {
        let shown = lead.is_some_and(|l| l.id == c.id);
        s += &format!(" {}", if shown { f } else { " ".repeat(f.len()) });
    }
    s
}

/// Mean clock of the online cores of each cluster, slowest cluster first, with its maximum
/// when `with_max`: `little 1.2G/2.0G  big 2.0G/2.4G`.
fn clusters(cores: &[CoreStat], with_max: bool) -> String {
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
                n => {
                    let cur =
                        ghz((khz.iter().map(|&k| u64::from(k)).sum::<u64>() / n as u64) as u32);
                    let max = cores
                        .iter()
                        .filter(|c| c.cluster == id)
                        .filter_map(|c| c.max_khz)
                        .max()
                        .filter(|_| with_max);
                    match max {
                        Some(m) => format!("{name} {cur}/{}", ghz(m)),
                        None => format!("{name} {cur}"),
                    }
                }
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
            // two to a line: one column stays free between the cells
            let cell_w = if per_line > 1 {
                cw.saturating_sub(1)
            } else {
                cw
            };
            let cells: Vec<String> = chunk
                .iter()
                .map(|c| core_cell(st, c, clock_core(&cpu.cores, c.cluster), tilde, cell_w))
                .collect();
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
    let load = st
        .load_pct()
        .map_or(String::new(), |p| format!("  load {p:.0}%"));
    let summary_with = |max| format!("{total} total{load}  {}", clusters(&cpu.cores, max));
    // the maximum clocks are the first thing to give way on a narrow box
    let mut summary = summary_with(true);
    if visible_width(&summary) > w {
        // then whole values from the end, never half of one
        summary = fit_hints(&summary_with(false), w);
    }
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
        assert!(last.contains("~12% total"), "{last:?}");
        assert!(
            last.contains("little 1.2G/2.0G") && last.contains("big 2.0G/2.0G"),
            "{last:?}"
        );
    }

    #[test]
    fn the_clock_and_its_maximum_show_once_per_cluster_on_its_first_core() {
        // a cluster shares one clock, so only its first core carries it; usage is per core
        let l = cpu_panel(&demo::state(), 80, 9);
        assert!(l[0].contains("1.2G/2.0G"), "{:?}", l[0]);
        assert!(
            l[6].contains("2.0G/2.0G") || l[6].contains("/2.0G"),
            "{:?}",
            l[6]
        );
        for i in [1, 2, 3, 4, 5, 7] {
            assert!(
                !l[i].contains(['M', 'G']),
                "c{i} repeats the clock: {:?}",
                l[i]
            );
            assert!(
                l[i].contains('%') || l[i].contains("n/a"),
                "usage stays: {:?}",
                l[i]
            );
        }
        // the bars keep their width, so the columns line up whether or not a row has the clock
        let col = |i: usize| l[i].chars().position(|ch| ch == '%').unwrap();
        assert!((1..=5).all(|i| col(i) == col(0)), "{l:?}");
    }

    #[test]
    fn the_clock_moves_to_the_next_online_core_when_the_first_is_offline() {
        let mut st = demo::state();
        {
            let cores = &mut st.cpu.as_mut().unwrap().cores;
            cores[0].online = false;
            cores[0].cur_khz = None;
        }
        let l = cpu_panel(&st, 80, 9);
        assert!(!l[0].contains(['M', 'G']), "{:?}", l[0]);
        assert!(l[1].contains("/2.0G"), "{:?}", l[1]);
        assert!(!l[2].contains(['M', 'G']), "{:?}", l[2]);
    }

    #[test]
    fn tight_boxes_drop_the_maximum_then_the_clock_on_the_lead_core() {
        // the maximum goes first, then the current clock, so nothing is cut mid-number
        let tight = cpu_panel(&demo::state(), 48, 5); // two cores per 24-column cell
        assert!(
            tight[0].contains("1.2G") && !tight[0].contains('/'),
            "{:?}",
            tight[0]
        );
        let mut st = demo::state();
        st.cpu.as_mut().unwrap().cores[0].max_khz = None;
        assert!(
            !cpu_panel(&st, 80, 9)[0].contains('/'),
            "unknown max is left out"
        );
    }

    #[test]
    fn two_cores_on_a_line_never_touch() {
        for w in 30..=100 {
            let l = cpu_panel(&demo::state(), w, 5); // 4 core lines: two cores each
            for line in &l[..4] {
                let second = line.find(" c").map(|i| i + 1);
                let any_glued = line.char_indices().any(|(i, ch)| {
                    ch == 'c' && i > 0 && Some(i) != second && {
                        let prev = line[..i].chars().last().unwrap();
                        prev != ' ' && line[i..].chars().nth(1).is_some_and(|d| d.is_ascii_digit())
                    }
                });
                assert!(!any_glued, "{w}: {line:?}");
            }
        }
    }

    #[test]
    fn load_shows_as_a_percent_of_capacity() {
        let mut st = demo::state();
        st.load_floor = 15.0;
        st.load = Some([19.0, 0.0, 0.0]);
        let last = cpu_panel(&st, 80, 9).pop().unwrap();
        assert!(last.contains("load 50%"), "{last:?}");
        st.load = None;
        assert!(!cpu_panel(&st, 80, 9).pop().unwrap().contains("load"));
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

    #[test]
    fn a_narrow_summary_drops_whole_values_never_half_of_one() {
        let st = demo::state();
        let last = |w| cpu_panel(&st, w, 9).pop().unwrap();
        let wide = last(59);
        let known: Vec<&str> = wide
            .split_whitespace()
            .flat_map(|t| std::iter::once(t).chain(t.split('/')))
            .collect();
        for w in 16..59 {
            let line = last(w);
            for token in line.split_whitespace() {
                assert!(known.contains(&token), "width {w}: {token:?} in {line:?}");
            }
            assert!(line.contains("total"), "width {w}: {line:?}");
        }
    }

    #[test]
    fn clock_switches_to_gigahertz_at_exactly_one() {
        assert_eq!(
            [ghz(999_999), ghz(1_000_000)],
            ["999M".to_string(), "1.0G".into()]
        );
    }

    #[test]
    fn a_narrow_core_row_uses_the_whole_width() {
        let l = cpu_panel(&demo::state(), 20, 9);
        assert_eq!(visible_width(l[0].trim_end()), 20, "{:?}", l[0]);
    }

    #[test]
    fn a_narrow_summary_keeps_both_clocks_and_gives_up_the_maxima_first() {
        let st = demo::state();
        let last = |w| cpu_panel(&st, w, 9).pop().unwrap();
        let wide = last(59);
        let full = wide.split("  (cpuidle").next().unwrap().trim_end();
        let exact = last(visible_width(full));
        assert!(
            exact.contains("little 1.2G/2.0G  big 2.0G/2.0G"),
            "{exact:?}"
        );
        let narrow = last(visible_width(full) - 1);
        assert!(narrow.contains("little 1.2G  big 2.0G"), "{narrow:?}");
    }

    #[test]
    fn the_history_appears_once_six_columns_are_free_and_fills_up_to_24() {
        let mut st = demo::state();
        st.cpu_hist.push(50.0);
        let (mut with, mut without) = (0, 0);
        for w in 60..120 {
            let line = cpu_panel(&st, w, 9).pop().unwrap();
            let spark = |c| ('▁'..='█').contains(&c);
            let text = line.split(spark).next().unwrap().trim_end();
            let room = w.saturating_sub(visible_width(text) + 2);
            assert_eq!(line.contains(spark), room >= 6, "width {w}: {line:?}");
            if room >= 6 {
                with += 1;
                let want = visible_width(text) + 2 + room.min(24);
                assert_eq!(visible_width(line.trim_end()), want, "width {w}: {line:?}");
            } else {
                without += 1;
            }
        }
        assert!(with > 0 && without > 0, "both sides of the limit were seen");
    }
}
