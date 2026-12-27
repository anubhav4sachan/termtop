//! History ring buffer and text graphs (braille area graph, block sparkline).

use std::collections::VecDeque;

/// Fixed-capacity history; the oldest sample is dropped when full.
pub struct Ring<T> {
    items: VecDeque<T>,
    cap: usize,
}

impl<T> Ring<T> {
    /// A capacity of 0 is treated as 1 so `push` is always meaningful.
    pub fn new(cap: usize) -> Self {
        let cap = cap.max(1);
        Ring {
            items: VecDeque::with_capacity(cap),
            cap,
        }
    }
    pub fn push(&mut self, v: T) {
        if self.items.len() == self.cap {
            self.items.pop_front();
        }
        self.items.push_back(v);
    }
    /// Oldest first.
    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.items.iter()
    }
}

/// Value as a fraction of `max` in 0..=1; NaN, negative or a non-positive `max` give 0.
fn fraction(v: f32, max: f32) -> f32 {
    if v.is_nan() || max.is_nan() || max <= 0.0 || v <= 0.0 {
        0.0
    } else {
        (v.min(max) / max).clamp(0.0, 1.0)
    }
}

/// Braille bit for the dot `p` rows above the cell bottom (0..4) in the left/right column.
const LEFT: [u32; 4] = [0x40, 0x04, 0x02, 0x01];
const RIGHT: [u32; 4] = [0x80, 0x20, 0x10, 0x08];

/// An area graph `w` cells wide and `h` cells tall (each cell is 2 samples by 4 dots), newest
/// sample at the right, scaled so `max` fills the height. Any non-zero value shows one dot.
/// Fewer samples than columns are padded on the left; extra old samples are ignored.
pub fn braille(series: &[f32], w: usize, h: usize, max: f32) -> Vec<String> {
    if w == 0 || h == 0 {
        return Vec::new();
    }
    let cols = w.saturating_mul(2);
    let recent = &series[series.len().saturating_sub(cols)..];
    let pad = cols - recent.len();
    let total_dots = h * 4;
    let dots: Vec<usize> = (0..cols)
        .map(|c| match c.checked_sub(pad) {
            Some(i) => {
                let f = fraction(recent[i], max);
                if f > 0.0 {
                    ((f * total_dots as f32).ceil() as usize).clamp(1, total_dots)
                } else {
                    0
                }
            }
            None => 0,
        })
        .collect();
    (0..h)
        .map(|row| {
            let base = (h - 1 - row) * 4; // dots below this cell
            (0..w)
                .map(|cell| {
                    let bits = (0..4).fold(0, |acc, p| {
                        acc | if dots[cell * 2] > base + p {
                            LEFT[p]
                        } else {
                            0
                        } | if dots[cell * 2 + 1] > base + p {
                            RIGHT[p]
                        } else {
                            0
                        }
                    });
                    char::from_u32(0x2800 + bits).unwrap_or(' ')
                })
                .collect()
        })
        .collect()
}

const BLOCKS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// One row of block glyphs, `w` wide, newest at the right; left-padded with spaces.
pub fn sparkline(series: &[f32], w: usize, max: f32) -> String {
    let recent = &series[series.len().saturating_sub(w)..];
    let mut out = " ".repeat(w - recent.len());
    out.extend(
        recent
            .iter()
            .map(|&v| BLOCKS[(fraction(v, max) * 7.0).round() as usize]),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_wraps_oldest_first() {
        let mut r = Ring::new(3);
        for v in 1..=5 {
            r.push(v);
        }
        assert_eq!(r.iter().copied().collect::<Vec<_>>(), vec![3, 4, 5]);
        let mut r = Ring::new(3);
        r.push(1);
        r.push(2);
        assert_eq!(r.iter().copied().collect::<Vec<_>>(), vec![1, 2]);
    }

    #[test]
    fn ring_capacity_zero_still_holds_one() {
        let mut r = Ring::new(0);
        r.push(1);
        r.push(2);
        assert_eq!(r.iter().copied().collect::<Vec<_>>(), vec![2]);
    }

    #[test]
    fn braille_dimensions_match() {
        let series: Vec<f32> = (0..50).map(|i| i as f32).collect();
        for (w, h) in [(1, 1), (10, 3), (30, 2), (80, 4)] {
            let g = braille(&series, w, h, 50.0);
            assert_eq!(g.len(), h);
            assert!(g.iter().all(|row| row.chars().count() == w), "{w}x{h}");
        }
        assert!(braille(&series, 0, 3, 50.0).is_empty());
        assert!(braille(&series, 5, 0, 50.0).is_empty());
        assert_eq!(braille(&[], 4, 2, 1.0), vec!["\u{2800}".repeat(4); 2]);
    }

    #[test]
    fn braille_known_cells() {
        // one cell = 2 samples wide, 4 dots tall; newest sample is the right column
        assert_eq!(braille(&[1.0, 1.0], 1, 1, 1.0), vec!["⣿"]);
        assert_eq!(braille(&[1.0], 1, 1, 1.0), vec!["⢸"]); // left column empty-padded
        assert_eq!(braille(&[0.5, 0.5], 1, 1, 1.0), vec!["⣤"]); // two bottom dots per column
        assert_eq!(braille(&[0.0, 0.0], 1, 1, 1.0), vec!["\u{2800}"]);
    }

    #[test]
    fn braille_spans_rows_and_keeps_newest() {
        // 2 rows = 8 dots tall: a full-scale column fills both cells in that column
        assert_eq!(braille(&[1.0, 1.0], 1, 2, 1.0), vec!["⣿", "⣿"]);
        // more samples than columns: only the newest 2*w are drawn
        let long = [1.0, 1.0, 1.0, 1.0, 0.0, 0.0];
        assert_eq!(braille(&long, 1, 1, 1.0), vec!["\u{2800}"]);
    }

    #[test]
    fn braille_partial_heights_fill_the_bottom_row_first() {
        let up = "\u{2800}";
        // 2 rows = 8 dots: a quarter is 2 dots (bottom row only), three quarters is 6
        assert_eq!(braille(&[0.25, 0.25], 1, 2, 1.0), vec![up, "⣤"]);
        assert_eq!(braille(&[0.75, 0.75], 1, 2, 1.0), vec!["⣤", "⣿"]);
        // 3 rows: half is 6 of 12 dots, so the bottom row is full and the middle is half
        assert_eq!(braille(&[0.5, 0.5], 1, 3, 1.0), vec![up, "⣤", "⣿"]);
        // each column of the cell is drawn independently: left empty, right a quarter
        assert_eq!(braille(&[0.0, 0.25], 1, 2, 1.0), vec![up, "⢠"]);
    }

    #[test]
    fn braille_clamps_and_survives_bad_values() {
        assert_eq!(braille(&[9.0, 9.0], 1, 1, 1.0), vec!["⣿"]); // over max clamps
        assert_eq!(braille(&[-5.0, f32::NAN], 1, 1, 1.0), vec!["\u{2800}"]);
        assert_eq!(braille(&[1.0, f32::INFINITY], 1, 1, 1.0).len(), 1);
        assert_eq!(braille(&[1.0, 1.0], 1, 1, 0.0), vec!["\u{2800}"]); // max 0: nothing to scale
        assert_eq!(braille(&[1.0, 1.0], 1, 1, f32::NAN), vec!["\u{2800}"]);
        // a tiny non-zero value still shows one dot
        assert_eq!(braille(&[0.001, 0.001], 1, 1, 1.0), vec!["⣀"]);
        // partial dots round up: 0.3 of 4 dots is 1.2, drawn as 2
        assert_eq!(braille(&[0.3, 0.3], 1, 1, 1.0), vec!["⣤"]);
    }

    #[test]
    fn sparkline_flat_zero_is_lowest_glyph() {
        assert_eq!(sparkline(&[0.0, 0.0, 0.0], 3, 1.0), "▁▁▁");
    }

    #[test]
    fn sparkline_scales_pads_and_truncates() {
        assert_eq!(sparkline(&[0.0, 0.5, 1.0], 3, 1.0), "▁▅█");
        assert_eq!(sparkline(&[0.0, 0.5, 1.0], 5, 1.0), "  ▁▅█");
        assert_eq!(sparkline(&[1.0, 0.0, 0.5, 1.0], 3, 1.0), "▁▅█");
        assert_eq!(sparkline(&[1.0], 0, 1.0), "");
        assert_eq!(sparkline(&[9.0], 1, 1.0), "█"); // clamps
        assert_eq!(sparkline(&[1.0, f32::NAN], 2, 1.0), "█▁");
        assert_eq!(sparkline(&[1.0], 1, 0.0), "▁");
    }

    #[test]
    fn unknown_or_meaningless_values_draw_nothing() {
        for (v, max) in [
            (f32::NAN, 100.0),
            (50.0, f32::NAN),
            (50.0, 0.0),
            (0.0, 100.0),
            (-1.0, 100.0),
        ] {
            assert_eq!(fraction(v, max), 0.0, "{v} of {max}");
        }
        assert_eq!(fraction(50.0, 100.0), 0.5);
    }
}
