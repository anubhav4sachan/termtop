//! The boxes of the main screen. Each panel is a pure function of [`State`] that returns
//! exactly `h` lines, none wider than `w`; [`frame`] lays them out and draws the borders.

mod cpu;
mod gpu;
mod mem;
mod net;
mod procs;

pub use cpu::cpu_panel;
pub use gpu::gpu_panel;
pub use mem::mem_panel;
pub use net::net_panel;
pub use procs::proc_panel;

use super::fmt;
use super::layout::{layout, BoxKind, BoxSpec, Detail, LayoutOpts, Mode};
use super::state::State;
use super::text::{clean, pad, trunc, visible_width};
use crate::controls::Mode as Input;

/// Wraps `s` in an SGR colour when colours are on.
fn paint(on: bool, code: &str, s: &str) -> String {
    if on {
        format!("\x1b[{code}m{s}\x1b[0m")
    } else {
        s.to_string()
    }
}

/// Green below 50, yellow below 80, red above.
fn heat(pct: f32) -> &'static str {
    match pct {
        p if p < 50.0 => "32",
        p if p < 80.0 => "33",
        _ => "31",
    }
}

const EIGHTHS: [char; 7] = ['▏', '▎', '▍', '▌', '▋', '▊', '▉'];

/// A horizontal bar `w` cells wide; `pct` is clamped to 0-100.
fn bar(st: &State, pct: f32, w: usize) -> String {
    if w == 0 {
        return String::new();
    }
    let pct = if pct.is_nan() {
        0.0
    } else {
        pct.clamp(0.0, 100.0)
    };
    let eighths = (pct / 100.0 * w as f32 * 8.0).round() as usize;
    let (full, part) = (eighths / 8, eighths % 8);
    let mut s = "█".repeat(full);
    if part > 0 {
        s.push(EIGHTHS[part - 1]);
    }
    let used = visible_width(&s);
    let filled = paint(st.color, heat(pct), &s);
    filled + &" ".repeat(w.saturating_sub(used))
}

/// Exactly `h` lines, each cut to `w` columns (missing lines are empty).
fn fit(mut lines: Vec<String>, w: usize, h: usize) -> Vec<String> {
    lines.truncate(h);
    let mut out: Vec<String> = lines.iter().map(|l| trunc(l, w)).collect();
    out.resize(h, String::new());
    out
}

/// One text line from the pieces that fit, widest-priority first: pieces are added in order
/// until the next would not fit.
fn join_fitting(parts: &[String], sep: &str, w: usize) -> String {
    let mut out = String::new();
    for p in parts.iter().filter(|p| !p.is_empty()) {
        let next = if out.is_empty() {
            p.clone()
        } else {
            format!("{out}{sep}{p}")
        };
        if visible_width(&next) > w {
            break;
        }
        out = next;
    }
    out
}

/// `bat 71% ▼`: the arrow is the direction (▼ draining, ▲ charging, ‖ held, ● full) and
/// brackets around it mean a cable is in, e.g. `(▲)`. Its colour is the urgency.
fn battery_text(st: &State) -> Option<String> {
    let b = st.battery.as_ref()?;
    let pct = b.pct?;
    let mut s = format!("bat {pct}%");
    let status = b.status.to_ascii_uppercase();
    let (mark, color) = match status.as_str() {
        "DISCHARGING" => (
            "▼",
            if pct < 15 {
                "31"
            } else if pct < 30 {
                "33"
            } else {
                ""
            },
        ),
        "CHARGING" => ("▲", "32"),
        "NOT_CHARGING" => ("‖", ""),
        "FULL" => ("●", "32"),
        _ => return Some(s),
    };
    let mark = if b.plugged == Some(true) {
        format!("({mark})")
    } else {
        mark.to_string()
    };
    s.push(' ');
    // the header line is bold: reset, then bold again so the rest of it stays bold
    s += &if st.color && !color.is_empty() {
        format!("\x1b[1;{color}m{mark}\x1b[0;1m")
    } else {
        mark
    };
    Some(s)
}

/// Watts and time to empty/full, each its own piece so the header can drop them separately.
fn battery_extras(st: &State) -> (Option<String>, Option<String>) {
    let Some(b) = st.battery.as_ref().filter(|b| b.pct.is_some()) else {
        return (None, None);
    };
    let watts = b.watts.map(|w| format!("{w:.1}W"));
    // while charging the end is a taper, so the time is only approximate
    let time = b
        .eta_s
        .map(|s| format!("{}{}", fmt::eta(s), if b.charging { "~" } else { "" }));
    (watts, time)
}

/// The top line: host, clock, uptime, Tailscale, Wi-Fi, battery. When it does not fit, the
/// least important pieces (Wi-Fi first, then uptime, ...) are dropped, never cut mid-word.
pub fn header(st: &State, w: usize, h: usize) -> Vec<String> {
    if st.debug_header {
        let known = st.procs.iter().filter(|p| p.cpu_pct.is_some()).count();
        let line = format!(
            "termtop {}x{} tick={} procs={} cpu={known} paused={}",
            st.cols,
            st.rows,
            st.ticks,
            st.procs.len(),
            u8::from(st.ui.paused)
        );
        return fit(vec![line], w, h);
    }
    // (drop order: higher goes first, text)
    let mut parts: Vec<(u8, String)> = vec![
        (9, "termtop".into()),
        (9, clean(&st.host)),
        (9, fmt::clock(st.unix_now, st.utc_offset_s)),
    ];
    if let Some(up) = st.uptime_s {
        parts.push((3, format!("up {}", fmt::uptime_short(up))));
    }
    if let Some(up) = st.tailscale {
        parts.push((2, format!("ts:{}", if up { "up" } else { "down" })));
    }
    if let Some(r) = st.wifi.as_ref().and_then(|w| w.rssi_dbm) {
        parts.push((4, format!("wifi {r}dBm")));
    }
    if let Some(b) = battery_text(st) {
        parts.push((1, b));
        let (watts, time) = battery_extras(st);
        parts.extend(watts.map(|w| (5, w)));
        parts.extend(time.map(|t| (6, t)));
    }
    if st.ui.paused {
        parts.push((0, "PAUSED".into()));
    }
    let width = |p: &[(u8, String)]| p.iter().map(|x| visible_width(&x.1) + 2).sum::<usize>();
    while width(&parts) > w + 2 && parts.iter().any(|p| p.0 < 9) {
        let drop = parts
            .iter()
            .enumerate()
            .filter(|(_, p)| p.0 < 9)
            .max_by_key(|(_, p)| p.0)
            .map(|(i, _)| i);
        if let Some(i) = drop {
            parts.remove(i);
        }
    }
    let text: Vec<String> = parts.into_iter().map(|p| p.1).collect();
    let line = text.join("  ");
    fit(vec![paint(st.color, "1", &line)], w, h)
}

fn proc_title(st: &State) -> String {
    use crate::input::Sort;
    let sort = match st.ui.table.sort {
        Sort::Cpu => "cpu",
        Sort::Mem => "mem",
        Sort::Pid => "pid",
        Sort::Io => "io",
    };
    let mut t = format!("PROC · sort {sort}");
    if st.ui.table.tree {
        t += " · tree";
    }
    if !st.ui.table.filter().is_empty() {
        t += &format!(" · /{}", clean(st.ui.table.filter()));
    }
    t
}

fn title(kind: BoxKind, st: &State) -> String {
    match kind {
        BoxKind::Header => String::new(),
        BoxKind::Cpu => match st.cpu.as_ref().and_then(|c| c.total_pct) {
            Some(p) if st.cpu.as_ref().is_some_and(|c| c.method == "cpuidle") => {
                format!("CPU ~{p:.0}%")
            }
            Some(p) => format!("CPU {p:.0}%"),
            None => "CPU".into(),
        },
        BoxKind::Gpu => match crate::snapshot::gpu_name(&st.gpu) {
            Some(n) => format!("GPU {}", clean(n)),
            None => "GPU".into(),
        },
        BoxKind::Mem => "MEM".into(),
        BoxKind::Net => match st.visible_ifaces().len() {
            0 | 1 => "NET".into(),
            n => format!("NET · {} of {n} · n cycles", st.ui.iface_sel % n + 1),
        },
        BoxKind::Proc => proc_title(st),
    }
}

/// Text on a box's bottom border. The process box says it only lists this user's processes
/// (Android hides the rest) and doubles as the prompt line for filter and kill.
pub fn footer(kind: BoxKind, st: &State, room: usize) -> Option<String> {
    if kind != BoxKind::Proc {
        return None;
    }
    Some(match &st.ui.mode {
        Input::Filter => {
            let typed = format!("{}_", clean(st.ui.table.filter()));
            format!("filter: {}", tail(&typed, room.saturating_sub(8)))
        }
        Input::Kill(k) if k.need_name => {
            let name = clean(&k.target.name);
            // measured with the whole name typed, so the prompt does not change while typing
            let long = format!("type '{name}' to confirm: ");
            let prompt = if visible_width(&long) + visible_width(&name) < room {
                long
            } else {
                format!("type '{name}': ")
            };
            tail(&format!("{prompt}{}_", clean(&k.typed)), room)
        }
        Input::Kill(k) => {
            let name = clean(&k.target.name);
            let long = format!("kill {name} ({})? [y/N]", k.target.pid);
            if visible_width(&long) <= room {
                long
            } else {
                format!("kill {name}? [y/N]")
            }
        }
        Input::Normal if !st.ui.status.is_empty() => clean(&st.ui.status),
        Input::Normal => fit_hints(
            "own UID only · q quit  space pause  c m p i sort  / filter  k K kill  t tree  n net",
            room,
        ),
    })
}

/// The end of `text` that fits in `room` columns: what was typed last stays in view.
fn tail(text: &str, room: usize) -> String {
    let mut start = 0;
    while visible_width(&text[start..]) > room {
        start += text[start..].chars().next().map_or(1, char::len_utf8);
    }
    text[start..].to_string()
}

/// `text` made of parts separated by two spaces, cut to `room` columns by dropping whole parts
/// from the end (never in the middle of a hint). If even the first part is too long it is
/// shortened.
pub(super) fn fit_hints(text: &str, room: usize) -> String {
    let mut out = String::new();
    for (i, part) in text.split("  ").enumerate() {
        let next = if i == 0 {
            part.to_string()
        } else {
            format!("{out}  {part}")
        };
        if visible_width(&next) > room {
            break;
        }
        out = next;
    }
    if out.is_empty() {
        trunc(text, room)
    } else {
        out
    }
}

/// A rounded box of exactly `w`×`h` cells around `inner` (already `w-2` wide, `h-2` tall).
fn boxed(title: &str, footer: Option<&str>, inner: &[String], w: usize, h: usize) -> Vec<String> {
    let edge = |l: char, text: &str, r: char| {
        let room = w.saturating_sub(2);
        let t = if text.is_empty() || room < 5 {
            String::new()
        } else {
            format!(" {} ", trunc(&clean(text), room - 4))
        };
        format!(
            "{l}{t}{}{r}",
            "─".repeat(room.saturating_sub(visible_width(&t)))
        )
    };
    let mut out = vec![edge('┌', title, '┐')];
    for i in 0..h.saturating_sub(2) {
        let line = inner.get(i).map_or("", String::as_str);
        out.push(format!("│{}│", pad(&trunc(line, w - 2), w - 2)));
    }
    out.push(edge('└', footer.unwrap_or(""), '┘'));
    out
}

fn collapsed_label(kind: BoxKind) -> &'static str {
    match kind {
        BoxKind::Cpu => "CPU ",
        BoxKind::Gpu => "GPU ",
        BoxKind::Mem => "MEM ",
        BoxKind::Net => "NET ",
        _ => "",
    }
}

fn panel(kind: BoxKind, st: &State, w: usize, h: usize) -> Vec<String> {
    match kind {
        BoxKind::Header => header(st, w, h),
        BoxKind::Cpu => cpu_panel(st, w, h),
        BoxKind::Gpu => gpu_panel(st, w, h),
        BoxKind::Mem => mem_panel(st, w, h),
        BoxKind::Net => net_panel(st, w, h),
        BoxKind::Proc => proc_panel(st, w, h),
    }
}

/// The lines of one box, each exactly `b.w` columns wide.
fn render_box(st: &State, b: &BoxSpec, detail: &Detail) -> Vec<String> {
    let (w, h) = (usize::from(b.w), usize::from(b.h));
    match b.kind {
        BoxKind::Header => fit(header(st, w, h), w, h)
            .into_iter()
            .map(|l| pad(&l, w))
            .collect(),
        k if detail.collapsed && k != BoxKind::Proc => {
            let label = collapsed_label(k);
            let body = panel(k, st, w.saturating_sub(label.len()), h);
            body.into_iter()
                .map(|l| pad(&trunc(&format!("{label}{l}"), w), w))
                .collect()
        }
        k => {
            let inner = panel(k, st, w.saturating_sub(2), h.saturating_sub(2));
            // the border text has the box width minus corners and one space either side
            let room = w.saturating_sub(6);
            boxed(&title(k, st), footer(k, st, room).as_deref(), &inner, w, h)
        }
    }
}

/// Appends the full screen for `cols`×`rows` to `out`: every line is positioned and exactly
/// as wide as its box, so nothing needs clearing unless the terminal is too small to draw.
pub fn frame(st: &State, cols: u16, rows: u16, out: &mut Vec<u8>) {
    let lay = layout(
        cols,
        rows,
        &LayoutOpts {
            cores: st.core_count().max(1),
        },
    );
    if lay.mode == Mode::TooSmall {
        out.extend_from_slice(b"\x1b[2J\x1b[1;1Htermtop: terminal too small");
        return;
    }
    for b in &lay.boxes {
        for (i, line) in render_box(st, b, &lay.detail).iter().enumerate() {
            out.extend_from_slice(
                format!("\x1b[{};{}H{line}", b.y + i as u16 + 1, b.x + 1).as_bytes(),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::state::demo;

    fn bat(status: &str, plugged: Option<bool>, pct: u8) -> State {
        let mut st = demo::state();
        st.color = false;
        let b = st.battery.as_mut().unwrap();
        b.status = status.into();
        b.plugged = plugged;
        b.pct = Some(pct);
        b.charging = status == "CHARGING";
        st
    }

    #[test]
    fn the_battery_mark_shows_direction_and_brackets_mean_a_cable_is_in() {
        for (status, plugged, want) in [
            ("DISCHARGING", Some(false), "bat 50% ▼"),
            ("DISCHARGING", Some(true), "bat 50% (▼)"), // weak charger: plugged, still falling
            ("DISCHARGING", None, "bat 50% ▼"),
            ("CHARGING", Some(true), "bat 50% (▲)"),
            ("CHARGING", None, "bat 50% ▲"),
            ("NOT_CHARGING", Some(true), "bat 50% (‖)"),
            ("FULL", Some(true), "bat 50% (●)"),
            ("UNKNOWN", Some(false), "bat 50%"),
            ("UNKNOWN", Some(true), "bat 50%"),
        ] {
            let st = bat(status, plugged, 50);
            let l = header(&st, 120, 1);
            assert!(
                l[0].contains(want),
                "{status} {plugged:?}: {want} in {:?}",
                l[0]
            );
            if want == "bat 50%" {
                assert!(
                    !l[0].contains("bat 50% ") || !l[0].contains(['▼', '▲', '‖', '●']),
                    "{l:?}"
                );
            }
        }
    }

    #[test]
    fn the_header_shows_watts_and_time_and_marks_charging_time_approximate() {
        let l = header(&bat("DISCHARGING", Some(false), 87), 120, 1);
        assert!(l[0].contains("0.2W") && l[0].contains("2h00m"), "{l:?}");
        assert!(!l[0].contains("2h00m~"), "{l:?}");
        let l = header(&bat("CHARGING", Some(true), 50), 120, 1);
        assert!(l[0].contains("2h00m~"), "{l:?}");
        let mut st = bat("DISCHARGING", Some(false), 87);
        st.battery.as_mut().unwrap().eta_s = None;
        let l = header(&st, 120, 1);
        assert!(l[0].contains("0.2W") && !l[0].contains("2h00m"), "{l:?}");
    }

    #[test]
    fn narrow_headers_drop_the_time_then_the_watts_before_the_arrow() {
        let st = bat("DISCHARGING", Some(false), 87);
        let full = visible_width(header(&st, 200, 1)[0].trim_end());
        let mut seen = vec![];
        for w in (20..=full).rev() {
            let l = &header(&st, w, 1)[0];
            assert!(visible_width(l) <= w, "{w}: {l:?}");
            seen.push((
                l.contains("2h00m"),
                l.contains("0.2W"),
                l.contains("bat 87% ▼"),
            ));
        }
        // once something is gone it never comes back as the room shrinks, in this order
        let first = |f: fn(&(bool, bool, bool)) -> bool| seen.iter().position(|s| !f(s));
        let (t, w, a) = (first(|s| s.0), first(|s| s.1), first(|s| s.2));
        assert!(t.is_some() && w.is_some(), "{seen:?}");
        assert!(t < w, "time goes before watts: {seen:?}");
        assert!(a.is_none() || w < a, "watts go before the arrow: {seen:?}");
    }

    #[test]
    fn the_arrow_is_coloured_by_how_urgent_it_is_and_keeps_the_line_bold() {
        let col = |status, plugged, pct| {
            let mut st = bat(status, plugged, pct);
            st.color = true;
            header(&st, 120, 1).remove(0)
        };
        assert!(
            col("DISCHARGING", Some(false), 10).contains("\x1b[1;31m▼"),
            "red under 15"
        );
        assert!(
            col("DISCHARGING", Some(false), 20).contains("\x1b[1;33m▼"),
            "yellow under 30"
        );
        assert!(
            col("CHARGING", Some(true), 20).contains("\x1b[1;32m(▲)"),
            "green charging"
        );
        let plain = col("DISCHARGING", Some(false), 80);
        assert!(
            plain.contains("▼") && !plain.contains("\x1b[1;3"),
            "{plain:?}"
        );
        let l = col("DISCHARGING", Some(false), 10);
        assert!(l.contains("▼\x1b[0;1m"), "re-bold after the colour: {l:?}");
    }

    #[test]
    fn the_colour_thresholds_switch_exactly_at_15_and_30_percent() {
        let col = |pct| {
            let mut st = bat("DISCHARGING", Some(false), pct);
            st.color = true;
            header(&st, 120, 1).remove(0)
        };
        assert!(col(14).contains("\x1b[1;31m▼"));
        assert!(col(15).contains("\x1b[1;33m▼"));
        assert!(col(29).contains("\x1b[1;33m▼"));
        assert!(!col(30).contains("\x1b[1;3"));
    }

    #[test]
    fn header_shows_host_uptime_tailscale_battery() {
        let l = header(&demo::state(), 100, 1);
        assert_eq!(l.len(), 1);
        for want in [
            "termtop",
            "motonas",
            "14:02",
            "up 18h",
            "ts:up",
            "wifi -52dBm",
            "bat 87% ▼",
            "0.2W",
        ] {
            assert!(l[0].contains(want), "{want} in {:?}", l[0]);
        }
        let mut st = demo::state();
        st.tailscale = Some(false);
        st.ui.paused = true;
        let l = header(&st, 100, 1);
        assert!(l[0].contains("ts:down") && l[0].contains("PAUSED"), "{l:?}");
    }

    #[test]
    fn header_drops_the_least_important_pieces_first() {
        let st = demo::state();
        let mid = header(&st, 48, 1);
        assert!(
            mid[0].contains("bat 87%") && !mid[0].contains("wifi"),
            "{mid:?}"
        );
        let tiny = header(&st, 24, 1);
        assert!(
            tiny[0].contains("termtop") && tiny[0].contains("motonas"),
            "{tiny:?}"
        );
        assert!(visible_width(&tiny[0]) <= 24);
    }

    /// Every ESC in `s` starts a colour code (`ESC [ digits/; m`) and nothing else.
    fn only_sgr(s: &str) -> bool {
        let mut it = s.chars();
        while let Some(c) = it.next() {
            if c == '\x1b' {
                if it.next() != Some('[') {
                    return false;
                }
                loop {
                    match it.next() {
                        Some('m') => break,
                        Some(d) if d.is_ascii_digit() || d == ';' => {}
                        _ => return false,
                    }
                }
            }
        }
        true
    }

    #[test]
    fn every_panel_fits_width_at_40_60_80_120() {
        let mut hostile = demo::state();
        hostile.host = "ho\x1b]0;st\u{9b}名前名前名前".into();
        hostile.procs[0].name = "名前名前名前名前名前名前".into();
        hostile.ifaces[0].name = "wl\x1b[2Jan0".into();
        hostile.color = true;
        hostile.ui.table.update(&hostile.procs);
        for st in [demo::state(), hostile] {
            for w in [40usize, 60, 80, 120] {
                for h in [0usize, 1, 2, 3, 5, 8, 12] {
                    type P = fn(&State, usize, usize) -> Vec<String>;
                    let panels: [(&str, P); 6] = [
                        ("header", header),
                        ("cpu", cpu_panel),
                        ("gpu", gpu_panel),
                        ("mem", mem_panel),
                        ("net", net_panel),
                        ("proc", proc_panel),
                    ];
                    for (name, f) in panels {
                        let l = f(&st, w, h);
                        assert_eq!(l.len(), h, "{name} {w}x{h}");
                        for line in &l {
                            assert!(visible_width(line) <= w, "{name} {w}x{h}: {line:?}");
                            assert!(only_sgr(line), "{name}: stray escape: {line:?}");
                            assert!(!line.contains('\u{9b}'), "{name}: {line:?}");
                        }
                    }
                }
            }
        }
    }

    /// A tiny terminal: applies `ESC[r;cH` moves and text, skipping colour codes.
    fn paint_screen(out: &[u8], cols: usize, rows: usize) -> Vec<Vec<Option<char>>> {
        let s = String::from_utf8_lossy(out).into_owned();
        let mut grid = vec![vec![None; cols]; rows];
        let (mut r, mut c) = (0usize, 0usize);
        let mut it = s.chars().peekable();
        while let Some(ch) = it.next() {
            if ch == '\x1b' {
                assert_eq!(it.next(), Some('['), "only CSI sequences");
                let mut body = String::new();
                let fin = loop {
                    let x = it.next().expect("unterminated escape");
                    if x.is_ascii_alphabetic() {
                        break x;
                    }
                    body.push(x);
                };
                if fin == 'H' {
                    let (a, b) = body.split_once(';').expect("row;col");
                    r = a.parse::<usize>().unwrap() - 1;
                    c = b.parse::<usize>().unwrap() - 1;
                    assert!(r < rows && c < cols, "cursor move off screen: {body}");
                } else {
                    assert_eq!(fin, 'm', "only SGR and cursor moves: {fin} {body}");
                }
            } else {
                assert!(r < rows && c < cols, "text off screen at {r},{c}: {ch:?}");
                grid[r][c] = Some(ch);
                c += 1;
            }
        }
        grid
    }

    #[test]
    fn frame_covers_the_whole_screen_at_every_size() {
        let mut st = demo::state();
        st.color = true;
        for (cols, rows) in [
            (120, 50),
            (100, 40),
            (100, 24),
            (80, 24),
            (80, 40),
            (60, 24),
            (40, 20),
            (40, 14),
            (30, 12),
            (20, 12),
            (80, 12),
        ] {
            let mut out = Vec::new();
            frame(&st, cols, rows, &mut out);
            let grid = paint_screen(&out, usize::from(cols), usize::from(rows));
            for (y, row) in grid.iter().enumerate() {
                assert!(
                    row.iter().all(Option::is_some),
                    "{cols}x{rows}: row {y} has holes: {:?}",
                    row.iter().map(|c| c.unwrap_or('·')).collect::<String>()
                );
            }
        }
    }

    #[test]
    fn frame_at_80x24_has_header_cores_memory_and_five_processes() {
        let st = demo::state();
        let mut out = Vec::new();
        frame(&st, 80, 24, &mut out);
        let grid = paint_screen(&out, 80, 24);
        let text: Vec<String> = grid
            .iter()
            .map(|r| r.iter().map(|c| c.unwrap()).collect())
            .collect();
        assert!(text[0].contains("motonas"), "{}", text[0]);
        for want in [
            "CPU", "c0 ", "c7 ", "GPU", "MEM", "used", "PROC", "PID", "termtop",
        ] {
            assert!(
                text.iter().any(|l| l.contains(want)),
                "{want} missing:\n{}",
                text.join("\n")
            );
        }
        let rows_with_pid = text
            .iter()
            .filter(|l| l.contains("sshd-session") || l.contains("bash") || l.contains("termtop"))
            .count();
        assert!(rows_with_pid >= 4, "{rows_with_pid}");
        assert!(
            text[23].starts_with("└")
                && text[23].contains("own UID only · q quit  space pause  c m p i sort"),
            "{}",
            text[23]
        );
        assert!(
            text.iter().all(|l| !l.contains("cmdline")),
            "no detail line at 80x24"
        );
    }

    #[test]
    fn collapsed_boxes_are_one_labelled_row_each_and_the_process_box_keeps_its_border() {
        let st = demo::state();
        let lay = layout(
            80,
            20,
            &LayoutOpts {
                cores: st.core_count().max(1),
            },
        );
        assert!(lay.detail.collapsed, "20 rows collapse the boxes");
        let mut seen = Vec::new();
        for b in &lay.boxes {
            let lines = render_box(&st, b, &lay.detail);
            assert_eq!(lines.len(), usize::from(b.h), "{:?}", b.kind);
            assert!(
                lines.iter().all(|l| visible_width(l) == usize::from(b.w)),
                "{:?}: every line is exactly the box width",
                b.kind
            );
            match b.kind {
                BoxKind::Proc => assert!(lines[0].starts_with('┌'), "{lines:?}"),
                BoxKind::Header => {}
                k => {
                    assert!(
                        !lines.iter().any(|l| l.contains('┌')),
                        "{k:?} has no border"
                    );
                    assert!(
                        lines[0].starts_with(collapsed_label(k)),
                        "{k:?}: {:?}",
                        lines[0]
                    );
                    // the body is laid out for the room left after the label, not cut to fit
                    let label = collapsed_label(k);
                    let body = panel(k, &st, usize::from(b.w) - label.len(), usize::from(b.h));
                    assert_eq!(
                        lines[0].trim_end(),
                        format!("{label}{}", body[0]).trim_end()
                    );
                    seen.push(k);
                }
            }
        }
        assert!(
            seen.contains(&BoxKind::Cpu) && seen.contains(&BoxKind::Mem),
            "{seen:?}"
        );
    }

    #[test]
    fn too_small_says_so_and_draws_nothing_else() {
        let mut out = Vec::new();
        frame(&demo::state(), 19, 30, &mut out);
        let s = String::from_utf8(out).unwrap();
        assert!(s.contains("too small") && !s.contains('┌'), "{s:?}");
    }

    #[test]
    fn prompts_replace_the_footer() {
        use crate::controls::Mode;
        let mut st = demo::state();
        st.ui.mode = Mode::Filter;
        st.ui.table.push_filter('x');
        assert_eq!(footer(BoxKind::Proc, &st, 80).unwrap(), "filter: x_");
        st.ui.mode = Mode::Normal;
        st.ui.status = "kill cancelled".into();
        assert_eq!(footer(BoxKind::Proc, &st, 80).unwrap(), "kill cancelled");
        assert!(proc_title(&st).contains("/x"), "{}", proc_title(&st));
    }

    #[test]
    fn the_key_hints_drop_whole_instead_of_ending_mid_word() {
        let st = demo::state();
        let all = footer(BoxKind::Proc, &st, 200).unwrap();
        assert!(all.ends_with("n net") && all.contains("t tree"), "{all}");
        for room in 21..=all.len() {
            let f = footer(BoxKind::Proc, &st, room).unwrap();
            assert!(visible_width(&f) <= room, "{room}: {f:?}");
            assert!(all.starts_with(&f), "{room}: a prefix of the full text");
            let rest = &all[f.len()..];
            assert!(
                rest.is_empty() || rest.starts_with("  "),
                "{room}: cut inside a hint: {f:?} | {rest:?}"
            );
        }
        assert_eq!(
            footer(BoxKind::Proc, &st, 36).unwrap(),
            "own UID only · q quit  space pause"
        );
        // too narrow for even the first part: shortened, never longer than the room
        assert!(visible_width(&footer(BoxKind::Proc, &st, 10).unwrap()) <= 10);
    }

    #[test]
    fn what_you_type_stays_visible_on_a_40_column_screen() {
        let room = 40 - 6;
        let mut st = demo::state();
        st.ui.mode = Input::Kill(crate::controls::KillPrompt {
            target: demo::state().procs[0].clone(),
            sig: libc::SIGTERM,
            need_name: true,
            typed: "sshd-ses".into(),
        });
        if let Input::Kill(k) = &mut st.ui.mode {
            k.target.name = "sshd-session".into();
        }
        let f = footer(BoxKind::Proc, &st, room).unwrap();
        assert!(visible_width(&f) <= room, "{f:?}");
        assert!(
            f.contains("sshd-session") && f.ends_with("sshd-ses_"),
            "{f:?}"
        );

        // the longest name a process can have still leaves the answer keys on screen
        let mut target = demo::state().procs[0].clone();
        (target.name, target.pid) = ("123456789012345".into(), 4_194_304);
        st.ui.mode = Input::Kill(crate::controls::KillPrompt {
            target,
            sig: libc::SIGTERM,
            need_name: false,
            typed: String::new(),
        });
        let f = footer(BoxKind::Proc, &st, room).unwrap();
        assert!(visible_width(&f) <= room && f.ends_with("[y/N]"), "{f:?}");

        st.ui.mode = Input::Filter;
        for c in "a-very-long-filter-that-cannot-fit-END".chars() {
            st.ui.table.push_filter(c);
        }
        let f = footer(BoxKind::Proc, &st, room).unwrap();
        assert!(visible_width(&f) <= room, "{f:?}");
        assert!(f.starts_with("filter: ") && f.ends_with("-END_"), "{f:?}");
    }

    #[test]
    fn heat_turns_yellow_at_50_and_red_at_80() {
        assert_eq!([49.9, 50.0, 79.9, 80.0].map(heat), ["32", "33", "33", "31"]);
    }

    #[test]
    fn a_half_full_bar_fills_half_its_cells() {
        let full = |pct| bar(&demo::state(), pct, 4).matches('█').count();
        assert_eq!([full(0.0), full(50.0), full(100.0)], [0, 2, 4]);
    }

    #[test]
    fn a_border_is_titled_from_5_inner_columns_and_plain_without_a_title() {
        let top = |title, w| boxed(title, None, &[], w, 2).remove(0);
        assert_eq!(top("AB", 6), "┌────┐");
        assert_ne!(top("AB", 7), "┌─────┐");
        assert_eq!(top("", 20), format!("┌{}┐", "─".repeat(18)));
    }

    #[test]
    fn text_that_fits_exactly_is_kept_whole() {
        assert_eq!(fit_hints("ab  cd", 6), "ab  cd");
        assert_eq!(fit_hints("ab  cd", 5), "ab");
        let parts = ["ab".to_string(), "cd".to_string()];
        assert_eq!(join_fitting(&parts, " ", 5), "ab cd");
        assert_eq!(join_fitting(&parts, " ", 4), "ab");
    }

    #[test]
    fn the_wifi_name_is_never_drawn() {
        let mut st = demo::state();
        let w = st.wifi.as_mut().expect("demo has wifi");
        w.ssid = Some("SecretNet".into());
        w.bssid = Some("aa:bb:cc:dd:ee:ff".into());
        for (cols, rows) in [(40, 30), (80, 30), (160, 50)] {
            let mut out = Vec::new();
            frame(&st, cols, rows, &mut out);
            let text = String::from_utf8_lossy(&out);
            assert!(
                !text.contains("SecretNet") && !text.contains("aa:bb"),
                "{cols}"
            );
        }
    }
}
