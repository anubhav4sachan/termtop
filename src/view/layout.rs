//! Responsive box layout: a pure function of terminal size and core count.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    TwoCol,
    Stacked,
    Compact,
    TooSmall,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoxKind {
    Header,
    Cpu,
    Gpu,
    Mem,
    Net,
    Proc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoxSpec {
    pub kind: BoxKind,
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayoutOpts {
    pub cores: u16,
}

/// What the panels may still draw at this size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Detail {
    pub graphs: bool,
    pub storage: bool,
    /// Boxes are single borderless lines.
    pub collapsed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    pub mode: Mode,
    pub boxes: Vec<BoxSpec>,
    pub detail: Detail,
}

/// Narrowest terminal we draw anything on.
const MIN_COLS: u16 = 20;
/// Process box: 2 border rows + column header + 5 process rows.
const PROC_MIN_H: u32 = 8;
/// Rows each (bordered) box needs beyond its content, and the fixed contents.
const BORDER: u32 = 2;
const GPU_H: u32 = 4;

/// One step down the "drop detail" ladder, tried in order until everything fits:
/// graphs, then the net box, then storage detail, then boxes collapse to single lines.
#[derive(Clone, Copy)]
struct Level {
    graphs: bool,
    net: bool,
    storage: bool,
    collapsed: bool,
}

const LEVELS: [Level; 5] = [
    Level {
        graphs: true,
        net: true,
        storage: true,
        collapsed: false,
    },
    Level {
        graphs: false,
        net: true,
        storage: true,
        collapsed: false,
    },
    Level {
        graphs: false,
        net: false,
        storage: true,
        collapsed: false,
    },
    Level {
        graphs: false,
        net: false,
        storage: false,
        collapsed: false,
    },
    Level {
        graphs: false,
        net: false,
        storage: false,
        collapsed: true,
    },
];

struct Heights {
    cpu: u32,
    gpu: u32,
    mem: u32,
    net: u32,
}

fn heights(l: Level, cores: u32) -> Heights {
    if l.collapsed {
        return Heights {
            cpu: 1,
            gpu: 1,
            mem: 1,
            net: 1,
        };
    }
    let per_line = if l.graphs { 1 } else { 2 };
    Heights {
        // core lines + one summary line
        cpu: BORDER + cores.div_ceil(per_line).max(1) + 1,
        gpu: GPU_H,
        mem: BORDER + if l.storage { 2 } else { 1 },
        net: BORDER + if l.graphs { 3 } else { 2 },
    }
}

pub fn layout(cols: u16, rows: u16, opts: &LayoutOpts) -> Layout {
    let too_small = Layout {
        mode: Mode::TooSmall,
        boxes: Vec::new(),
        detail: Detail {
            graphs: false,
            storage: false,
            collapsed: true,
        },
    };
    if cols < MIN_COLS {
        return too_small;
    }
    let mode = match cols {
        100.. => Mode::TwoCol,
        60.. => Mode::Stacked,
        _ => Mode::Compact,
    };
    let two = mode == Mode::TwoCol;
    // The compact screen is too narrow for graphs or a net box (the header carries net).
    let first = if mode == Mode::Compact { 2 } else { 0 };
    let (screen_rows, cores) = (u32::from(rows), u32::from(opts.cores));

    for l in &LEVELS[first..] {
        let h = heights(*l, cores);
        // (kind, height) rows from the top; a row in two-column mode holds a pair.
        let mut stack: Vec<(Vec<BoxKind>, u32)> = vec![(vec![BoxKind::Header], 1)];
        if two {
            stack.push((vec![BoxKind::Cpu, BoxKind::Gpu], h.cpu.max(h.gpu)));
            if l.net {
                stack.push((vec![BoxKind::Mem, BoxKind::Net], h.mem.max(h.net)));
            } else {
                stack.push((vec![BoxKind::Mem], h.mem));
            }
        } else {
            stack.push((vec![BoxKind::Cpu], h.cpu));
            stack.push((vec![BoxKind::Gpu], h.gpu));
            stack.push((vec![BoxKind::Mem], h.mem));
            if l.net {
                stack.push((vec![BoxKind::Net], h.net));
            }
        }
        let used: u32 = stack.iter().map(|(_, r)| r).sum();
        if used + PROC_MIN_H > screen_rows {
            continue;
        }
        let mut boxes = Vec::new();
        let mut y = 0u32;
        for (kinds, rows_here) in stack {
            // two boxes share a row: left half, right half; one box takes the full width
            let widths: Vec<(u16, u16)> = if kinds.len() == 2 {
                let left = cols / 2;
                vec![(0, left), (left, cols - left)]
            } else {
                vec![(0, cols)]
            };
            for (kind, (x, w)) in kinds.into_iter().zip(widths) {
                boxes.push(BoxSpec {
                    kind,
                    x,
                    y: y as u16,
                    w,
                    h: rows_here as u16,
                });
            }
            y += rows_here;
        }
        boxes.push(BoxSpec {
            kind: BoxKind::Proc,
            x: 0,
            y: y as u16,
            w: cols,
            h: (screen_rows - y) as u16,
        });
        return Layout {
            mode,
            boxes,
            detail: Detail {
                graphs: l.graphs,
                storage: l.storage,
                collapsed: l.collapsed,
            },
        };
    }
    too_small
}

#[cfg(test)]
mod tests {
    use super::*;

    const O8: LayoutOpts = LayoutOpts { cores: 8 };

    fn find(l: &Layout, k: BoxKind) -> Option<BoxSpec> {
        l.boxes.iter().copied().find(|b| b.kind == k)
    }

    #[test]
    fn two_col_at_100() {
        let l = layout(100, 40, &O8);
        assert_eq!(l.mode, Mode::TwoCol);
        let (cpu, gpu) = (
            find(&l, BoxKind::Cpu).unwrap(),
            find(&l, BoxKind::Gpu).unwrap(),
        );
        let (mem, net) = (
            find(&l, BoxKind::Mem).unwrap(),
            find(&l, BoxKind::Net).unwrap(),
        );
        assert_eq!((cpu.x, cpu.w, gpu.x, gpu.w), (0, 50, 50, 50));
        assert_eq!(cpu.y, gpu.y);
        assert_eq!((mem.y, net.y), (cpu.y + cpu.h, cpu.y + cpu.h));
        assert_eq!(find(&l, BoxKind::Proc).unwrap().w, 100);
        assert_eq!(layout(99, 40, &O8).mode, Mode::Stacked);
    }

    #[test]
    fn stacked_at_60_to_99() {
        for cols in [60, 80, 99] {
            let l = layout(cols, 50, &O8);
            assert_eq!(l.mode, Mode::Stacked, "{cols}");
            let ys: Vec<u16> = l.boxes.iter().map(|b| b.y).collect();
            assert!(
                ys.windows(2).all(|w| w[0] < w[1]),
                "one box per row: {ys:?}"
            );
            assert!(l.boxes.iter().all(|b| b.x == 0 && b.w == cols));
        }
        assert_eq!(layout(59, 50, &O8).mode, Mode::Compact);
    }

    #[test]
    fn compact_below_60() {
        for cols in [20, 40, 59] {
            let l = layout(cols, 40, &O8);
            assert_eq!(l.mode, Mode::Compact, "{cols}");
            assert!(
                find(&l, BoxKind::Net).is_none(),
                "net lives in the header here"
            );
            assert!(!l.detail.graphs);
            assert!(l.boxes.iter().all(|b| b.x == 0 && b.w == cols));
        }
        assert_eq!(layout(19, 40, &O8).mode, Mode::TooSmall);
    }

    #[test]
    fn drops_graphs_then_net_then_storage_as_rows_shrink() {
        // 80 cols, 8 cores: thresholds follow from the box heights (see module constants)
        let at = |rows| layout(80, rows, &O8);
        let (l33, l32) = (at(33), at(32));
        assert!(l33.detail.graphs && !l32.detail.graphs);
        assert!(find(&at(28), BoxKind::Net).is_some() && find(&at(27), BoxKind::Net).is_none());
        assert!(at(24).detail.storage && !at(23).detail.storage);
        assert!(!at(23).detail.collapsed && at(22).detail.collapsed);
        assert_eq!(at(11).mode, Mode::TooSmall);
        assert_ne!(at(12).mode, Mode::TooSmall);
        // monotone: once a feature is gone it never comes back as rows shrink
        let mut seen = (true, true, true, false); // graphs, net, storage, collapsed
        for rows in (12..=60).rev() {
            let l = at(rows);
            let now = (
                l.detail.graphs,
                find(&l, BoxKind::Net).is_some(),
                l.detail.storage,
                l.detail.collapsed,
            );
            assert!(
                now.0 <= seen.0 && now.1 <= seen.1 && now.2 <= seen.2 && now.3 >= seen.3,
                "{rows}"
            );
            seen = now;
        }
    }

    #[test]
    fn process_table_keeps_5_rows_at_80x24() {
        let l = layout(80, 24, &O8);
        for k in [BoxKind::Header, BoxKind::Cpu, BoxKind::Mem, BoxKind::Proc] {
            assert!(find(&l, k).is_some(), "{k:?}");
        }
        let p = find(&l, BoxKind::Proc).unwrap();
        assert!(
            p.h - 3 >= 5,
            "border x2 + column header leave {} rows",
            p.h - 3
        );
        assert_eq!(p.y + p.h, 24);
    }

    #[test]
    fn process_table_keeps_5_rows_wherever_it_fits_at_all() {
        for cols in [20, 40, 60, 80, 100, 160] {
            for rows in 12..=60 {
                let l = layout(cols, rows, &O8);
                assert_ne!(l.mode, Mode::TooSmall, "{cols}x{rows}");
                assert!(find(&l, BoxKind::Proc).unwrap().h >= 8, "{cols}x{rows}");
            }
        }
    }

    #[test]
    fn zero_size_is_too_small_no_panic() {
        for (c, r) in [(0, 0), (0, 24), (80, 0), (0, 0)] {
            let l = layout(c, r, &O8);
            assert_eq!(l.mode, Mode::TooSmall);
            assert!(l.boxes.is_empty());
        }
    }

    #[test]
    fn one_by_one_no_panic() {
        assert_eq!(layout(1, 1, &O8).mode, Mode::TooSmall);
        assert_eq!(
            layout(u16::MAX, u16::MAX, &LayoutOpts { cores: u16::MAX }).mode,
            Mode::TwoCol
        );
    }

    #[test]
    fn boxes_never_overlap_or_exceed_screen() {
        for cores in [0, 1, 4, 8, 16, 64] {
            for cols in 0..200u16 {
                for rows in 0..60u16 {
                    let l = layout(cols, rows, &LayoutOpts { cores });
                    for (i, a) in l.boxes.iter().enumerate() {
                        assert!(a.w > 0 && a.h > 0, "{a:?} at {cols}x{rows}");
                        assert!(
                            a.x + a.w <= cols && a.y + a.h <= rows,
                            "{a:?} at {cols}x{rows}"
                        );
                        for b in &l.boxes[i + 1..] {
                            let apart = a.x + a.w <= b.x
                                || b.x + b.w <= a.x
                                || a.y + a.h <= b.y
                                || b.y + b.h <= a.y;
                            assert!(apart, "{a:?} overlaps {b:?} at {cols}x{rows}");
                        }
                    }
                    if l.mode != Mode::TooSmall {
                        assert!(
                            find(&l, BoxKind::Header).is_some()
                                && find(&l, BoxKind::Proc).is_some()
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn many_cores_shrink_detail_instead_of_overflowing() {
        let l = layout(120, 30, &LayoutOpts { cores: 64 });
        let p = find(&l, BoxKind::Proc).unwrap();
        assert!(p.h >= 8 && p.y + p.h == 30);
    }
}
