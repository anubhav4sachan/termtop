//! Memory box: RAM, swap and the storage volume.

use super::{bar, fit};
use crate::view::fmt;
use crate::view::state::State;
use crate::view::text::{clean, visible_width};

pub fn mem_panel(st: &State, w: usize, h: usize) -> Vec<String> {
    let m = &st.mem;
    let ram = if m.total_kb == 0 {
        "mem n/a".to_string()
    } else {
        let pct = m.used_kb() as f32 / m.total_kb as f32 * 100.0;
        let used = format!("used {}/{}", fmt::kb(m.used_kb()), fmt::kb(m.total_kb));
        let rest = format!(
            "{pct:.0}%  swap {}/{}",
            fmt::kb(m.swap_used_kb()),
            fmt::kb(m.swap_total_kb)
        );
        // the bar belongs to RAM: it sits right after "used a/b" and takes what is left
        let room = w
            .saturating_sub(visible_width(&used) + visible_width(&rest) + 2)
            .min(16);
        if room >= 4 {
            format!("{used} {} {rest}", bar(st, pct, room))
        } else {
            format!("{used} {rest}")
        }
    };
    let disk = match st.disk {
        Some((total, avail)) if total > 0 => {
            let used = total.saturating_sub(avail);
            format!(
                "{} {}/{}",
                clean(&st.disk_path),
                fmt::bytes(used),
                fmt::bytes(total)
            )
        }
        _ => format!("{} n/a", clean(&st.disk_path)),
    };
    let lines = if h >= 2 {
        vec![ram, disk]
    } else {
        vec![format!("{ram}  {disk}")]
    };
    fit(lines, w, h)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::state::demo;

    #[test]
    fn mem_panel_shows_used_total_swap_disk() {
        let l = mem_panel(&demo::state(), 80, 2);
        assert!(
            l[0].contains("used 3.1G/5.5G") && l[0].contains("swap 105M/2.0G"),
            "{l:?}"
        );
        assert!(l[1].starts_with("/data 38G/108G"), "{l:?}");
        let one = mem_panel(&demo::state(), 100, 1);
        assert!(
            one[0].contains("used 3.1G") && one[0].contains("/data 38G/108G"),
            "{one:?}"
        );
    }

    #[test]
    fn unavailable_memory_and_disk_are_na_not_zero() {
        let mut st = demo::state();
        st.mem = Default::default();
        st.disk = None;
        let l = mem_panel(&st, 80, 2);
        assert_eq!(l, vec!["mem n/a", "/data n/a"]);
    }
}
