//! Process box: a table of this user's processes and, when there is room, a detail line.

use super::fit;
use crate::sample::proc::Proc;
use crate::view::fmt;
use crate::view::state::State;
use crate::view::text::{clean, pad, trunc};

const NAME_MIN: usize = 8;
/// Detail line needs the box to be at least 10 rows (8 inside): never at 80×24.
const DETAIL_MIN_H: usize = 8;

#[derive(Clone, Copy)]
enum Col {
    Pid,
    Name,
    State,
    Cpu,
    MemPct,
    Rss,
    Threads,
    Io,
}

impl Col {
    fn width(self) -> usize {
        match self {
            Col::Pid => 7,
            Col::Name => 0,
            Col::State => 1,
            Col::Cpu => 5,
            Col::MemPct => 5,
            Col::Rss => 6,
            Col::Threads => 4,
            Col::Io => 9,
        }
    }
    fn head(self) -> &'static str {
        match self {
            Col::Pid => "PID",
            Col::Name => "NAME",
            Col::State => "S",
            Col::Cpu => "CPU%",
            Col::MemPct => "MEM%",
            Col::Rss => "RSS",
            Col::Threads => "THR",
            Col::Io => "IO",
        }
    }
}

/// Columns that fit in `w`, dropping I/O, threads, MEM%, RSS, state, CPU% in that order.
fn columns(w: usize) -> Vec<Col> {
    let mut cols = vec![
        Col::Pid,
        Col::Name,
        Col::State,
        Col::Cpu,
        Col::MemPct,
        Col::Rss,
        Col::Threads,
        Col::Io,
    ];
    let used = |c: &[Col]| 1 + c.iter().map(|c| c.width() + 1).sum::<usize>();
    for drop in [
        Col::Io,
        Col::Threads,
        Col::MemPct,
        Col::Rss,
        Col::State,
        Col::Cpu,
    ] {
        if used(&cols) + NAME_MIN <= w {
            break;
        }
        cols.retain(|c| !std::mem::discriminant(c).eq(&std::mem::discriminant(&drop)));
    }
    cols
}

fn cell(st: &State, p: &Proc, depth: u16, c: Col, name_w: usize) -> String {
    let right = |s: String, w: usize| format!("{s:>w$}");
    match c {
        Col::Pid => right(p.pid.to_string(), 7),
        Col::Name => pad(
            &trunc(
                &format!(
                    "{}{}",
                    "  ".repeat(usize::from(depth.min(8))),
                    clean(&p.name)
                ),
                name_w,
            ),
            name_w,
        ),
        Col::State => p.state.to_string(),
        Col::Cpu => right(p.cpu_pct.map_or("-".into(), |v| format!("{v:.1}")), 5),
        Col::MemPct => right(
            if st.mem.total_kb == 0 {
                "n/a".into()
            } else {
                format!("{:.1}", p.rss_kb as f64 / st.mem.total_kb as f64 * 100.0)
            },
            5,
        ),
        Col::Rss => right(fmt::kb(p.rss_kb), 6),
        Col::Threads => right(p.threads.to_string(), 4),
        Col::Io => right(
            match (p.io_read_bps, p.io_write_bps) {
                (None, None) => "n/a".into(),
                (r, w) => fmt::rate(Some(r.unwrap_or(0.0) + w.unwrap_or(0.0))),
            },
            9,
        ),
    }
}

fn detail(st: &State, p: &Proc) -> String {
    let mut s = format!(
        "pid {} · {} thr · {} rss",
        p.pid,
        p.threads,
        fmt::kb(p.rss_kb)
    );
    if let Some(c) = &st.cmdline {
        s += &format!(" · {}", clean(c));
    }
    s
}

pub fn proc_panel(st: &State, w: usize, h: usize) -> Vec<String> {
    if h == 0 {
        return Vec::new();
    }
    let cols = columns(w);
    let fixed: usize = 1
        + cols
            .iter()
            .filter(|c| !matches!(c, Col::Name))
            .map(|c| c.width() + 1)
            .sum::<usize>()
        + 1;
    let name_w = w.saturating_sub(fixed).max(1);
    let line = |f: &dyn Fn(Col) -> String| {
        let mut s = String::from(" ");
        for c in &cols {
            s += &f(*c);
            s.push(' ');
        }
        s
    };
    let mut lines = vec![line(&|c| match c {
        Col::Name => pad(c.head(), name_w),
        c => format!("{:>w$}", c.head(), w = c.width()),
    })];

    let rows = st.ui.table.rows(&st.procs);
    let with_detail = h >= DETAIL_MIN_H;
    let avail = h.saturating_sub(1 + usize::from(with_detail));
    let sel = rows
        .iter()
        .position(|r| Some(st.procs[r.idx].pid) == st.ui.table.selected());
    let start = sel.map_or(0, |i| (i + 1).saturating_sub(avail));
    for r in rows.iter().skip(start).take(avail) {
        let p = &st.procs[r.idx];
        let mark = if Some(p.pid) == st.ui.table.selected() {
            '>'
        } else {
            ' '
        };
        let mut row = line(&|c| cell(st, p, r.depth, c, name_w));
        row.replace_range(0..1, &mark.to_string());
        lines.push(row);
    }
    if with_detail {
        while lines.len() < h - 1 {
            lines.push(String::new());
        }
        let d = st
            .ui
            .table
            .selected()
            .and_then(|pid| st.procs.iter().find(|p| p.pid == pid))
            .map_or(String::new(), |p| detail(st, p));
        lines.push(d);
    }
    fit(lines, w, h)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::layout::BoxKind;
    use crate::view::panels::footer;
    use crate::view::state::demo;

    #[test]
    fn proc_panel_lists_columns_and_marks_the_selection() {
        let st = demo::state();
        let l = proc_panel(&st, 80, 6);
        assert!(
            l[0].contains("PID")
                && l[0].contains("NAME")
                && l[0].contains("CPU%")
                && l[0].contains("IO"),
            "{l:?}"
        );
        assert!(
            l[1].starts_with('>') && l[1].contains("termtop"),
            "highest cpu first and selected: {:?}",
            l[1]
        );
        assert!(
            l.iter().any(|x| x.contains("bash") && x.contains(" -")),
            "unknown cpu is '-': {l:?}"
        );
        assert!(l[1].contains("1.0K/s"), "io rate: {:?}", l[1]);
    }

    #[test]
    fn unreadable_io_is_na_never_zero() {
        let mut st = demo::state();
        st.procs[0].io_read_bps = None;
        st.procs[0].io_write_bps = None;
        assert!(proc_panel(&st, 80, 6)[1].contains("n/a"));
    }

    #[test]
    fn proc_panel_footer_says_own_uid_only() {
        let st = demo::state();
        let f = footer(BoxKind::Proc, &st, 80).unwrap();
        assert!(f.starts_with("own UID only"), "{f}");
        assert!(footer(BoxKind::Cpu, &st, 80).is_none());
    }

    #[test]
    fn narrow_widths_drop_columns_but_keep_the_name() {
        for w in [20, 30, 40, 60] {
            let l = proc_panel(&demo::state(), w, 4);
            assert!(l[1].contains("termtop") || w < 28, "{w}: {l:?}");
        }
        let wide = proc_panel(&demo::state(), 100, 4);
        assert!(wide[0].contains("THR") && wide[0].contains("RSS"));
        let narrow = proc_panel(&demo::state(), 30, 4);
        assert!(
            !narrow[0].contains("THR") && !narrow[0].contains("IO"),
            "{narrow:?}"
        );
    }

    #[test]
    fn detail_line_only_when_the_box_is_tall_enough() {
        let mut st = demo::state();
        st.cmdline = Some("/bin/termtop --gpu".into());
        assert!(
            proc_panel(&st, 100, 7).iter().all(|l| !l.contains("--gpu")),
            "box under 10 rows: no detail"
        );
        let tall = proc_panel(&st, 100, 8);
        assert!(
            tall[7].contains("pid 100") && tall[7].contains("/bin/termtop --gpu"),
            "{tall:?}"
        );
        st.cmdline = None;
        assert!(
            proc_panel(&st, 100, 8)[7].contains("pid 100")
                && !proc_panel(&st, 100, 8)[7].contains("termtop --")
        );
    }

    #[test]
    fn the_detail_line_takes_one_row_from_the_list_not_from_the_header() {
        let mut st = demo::state();
        st.procs = (1..=30)
            .map(|i| demo::proc_named(i, &format!("p{i}"), Some(100.0 - i as f32)))
            .collect();
        st.ui.table.update(&st.procs);
        let listed = |h| {
            proc_panel(&st, 100, h)
                .iter()
                .filter(|l| l.contains(" p") && !l.contains("pid "))
                .count()
        };
        // header + rows (+ detail): every row of the box is used, none is lost or doubled
        assert_eq!(listed(7), 6);
        assert_eq!(listed(8), 6, "the detail line costs one list row");
        assert_eq!(listed(12), 10);
        assert!(proc_panel(&st, 100, 8)[0].contains("PID"));
        assert!(proc_panel(&st, 100, 8)[7].contains("pid "));
    }

    #[test]
    fn selection_stays_in_view() {
        let mut st = demo::state();
        st.procs = (1..=30)
            .map(|i| demo::proc_named(i, &format!("p{i}"), Some(100.0 - i as f32)))
            .collect();
        st.ui.table.update(&st.procs);
        for _ in 0..20 {
            st.ui.table.move_cursor(1);
        }
        let l = proc_panel(&st, 80, 6);
        assert!(
            l.iter().any(|x| x.starts_with('>') && x.contains("p21")),
            "{l:?}"
        );
    }

    #[test]
    fn hostile_process_names_never_reach_the_screen() {
        let mut st = demo::state();
        st.procs[0].name = "evil\x1b[2Jname".into();
        st.ui.table.update(&st.procs);
        let l = proc_panel(&st, 80, 6).join("");
        assert!(!l.contains('\x1b'), "{l:?}");
    }

    #[test]
    fn a_column_is_dropped_only_when_the_name_would_get_too_narrow() {
        let all = columns(1000);
        let used = 1 + all.iter().map(|c| c.width() + 1).sum::<usize>();
        assert_eq!(columns(used + NAME_MIN).len(), all.len());
        assert_eq!(columns(used + NAME_MIN - 1).len(), all.len() - 1);
    }
}
